mod db;
mod guard;
mod sandbox;
mod ports;
mod replay;

use anyhow::{Context, Result};
use quinn::{Endpoint, ServerConfig};
use ring::rand::{SecureRandom, SystemRandom};
use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
use shared::{AuditRecord, JobStatus, JobSummary, Message, SessionSummary, StdStream, DEFAULT_PORT};
use std::{
    collections::{HashMap, VecDeque},
    ffi::CStr,
    net::SocketAddr,
    os::unix::{io::FromRawFd, process::CommandExt},
    process::Stdio,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{broadcast, mpsc, oneshot, watch, Notify};

// ---------------------------------------------------------------------------
// Session retention tuning
// ---------------------------------------------------------------------------
//
// Retention windows govern how long a detached session's in-process state
// (PTY task, output broadcast, resume token) is kept alive waiting for the
// client to reconnect. These are **best-effort, in-memory** guarantees:
//
//   - If the onyx-server process dies (host reboot, OOM, kill), every
//     detached session is lost regardless of retention window.
//   - If the shell process under the PTY exits on its own, the session
//     ends immediately — retention has no bearing.
//
// Interactive retention is long because the session is cheap to keep
// around and the user-facing cost of losing it is high. Proxy retention is
// shorter because the SSH session underneath won't survive a long gap
// anyway (TCPKeepAlive, proto timers), so pretending otherwise would
// mislead users. See SECURITY.md / README.md for the documented claim.

/// How long a detached interactive session's state is retained
/// before GC reaps it.
const DETACHED_SESSION_TTL: Duration = Duration::from_secs(12 * 60 * 60); // 12h
/// How long a detached proxy session's target TCP socket is kept alive
/// waiting for the client to resume. Longer than before, but still
/// short — SSH state above us rarely survives longer gaps.
const DETACHED_PROXY_TTL: Duration = Duration::from_secs(120);
/// How often the GC sweep runs.
const GC_INTERVAL: Duration = Duration::from_secs(60);

// ---------------------------------------------------------------------------
// Exec (job) tuning
// ---------------------------------------------------------------------------
//
// `onyx exec` runs a command as a resumable job. The server owns the child
// process; the client streams output over a QUIC stream. A client disconnect
// does NOT terminate the job — the user can reattach with `onyx attach` or
// read captured output with `onyx logs` until the retention window expires.
//
// Guarantees:
//   * Jobs survive client disconnect (strong — the child keeps running).
//   * Output is preserved in a bounded ring buffer per job; anything beyond
//     the cap is dropped oldest-first and the attach path reports the gap.
//   * Jobs do NOT survive onyx-server restart or host reboot (in-memory).

/// Upper bound on buffered output per job. Picked so typical CI-ish commands
/// (build logs, test output) fit comfortably, while a pathological job that
/// prints GiB/s doesn't exhaust the server's memory. Chunks are dropped
/// oldest-first once the buffer is full; the attach path reports the gap.
const JOB_BUFFER_CAP_BYTES: usize = 4 * 1024 * 1024; // 4 MiB per job

/// Retention for a job after its child process exits. During this window
/// `onyx jobs`, `onyx logs`, and `onyx attach` can still reach it.
const FINISHED_JOB_TTL: Duration = Duration::from_secs(60 * 60); // 1h

/// Max jobs to keep in memory total. New submissions past this cap reap the
/// oldest finished job first; if all jobs are running, the request is
/// rejected with a clear error.
const JOB_REGISTRY_CAP: usize = 256;

// ---------------------------------------------------------------------------
// TLS / QUIC setup
// ---------------------------------------------------------------------------

/// SHA-256 of the cert DER, formatted as "sha256:<hex>".
fn cert_fingerprint(cert_der: &[u8]) -> String {
    let hash = ring::digest::digest(&ring::digest::SHA256, cert_der);
    format!(
        "sha256:{}",
        hash.as_ref()
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
    )
}

fn write_private_file(path: &std::path::Path, bytes: &[u8]) -> Result<()> {
    use std::fs::OpenOptions;
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;

    let mut file = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .mode(0o600)
        .open(path)
        .with_context(|| format!("opening {}", path.display()))?;
    file.write_all(bytes)
        .with_context(|| format!("writing {}", path.display()))?;
    Ok(())
}

fn random_token() -> Result<String> {
    let mut buf = [0u8; 32];
    SystemRandom::new()
        .fill(&mut buf)
        .map_err(|_| anyhow::anyhow!("generating random session token failed"))?;
    Ok(buf.iter().map(|b| format!("{b:02x}")).collect())
}

/// Load a persistent self-signed cert and auth token from disk, or generate
/// and save new values.
/// Returns (ServerConfig, fingerprint_string, auth_token).
/// The fingerprint is also written to server.fingerprint so the client can
/// read it during bootstrap and perform TOFU cert pinning.
/// The on-disk directory for onyx-server state (cert, auth token, job database).
fn onyx_data_dir() -> std::path::PathBuf {
    let home = std::env::var("HOME").unwrap_or_else(|_| "/root".into());
    std::path::PathBuf::from(home).join(".local/share/onyx")
}

fn make_server_config() -> Result<(ServerConfig, String, String)> {
    let data_dir = onyx_data_dir();
    std::fs::create_dir_all(&data_dir).context("creating data dir")?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&data_dir, std::fs::Permissions::from_mode(0o700))
            .context("setting data dir permissions")?;
    }

    let cert_path = data_dir.join("server.crt");
    let key_path = data_dir.join("server.key");
    let auth_token_path = data_dir.join("server.auth_token");

    // Load existing cert+key, or generate and persist a new pair.
    let (cert_der, key_der): (Vec<u8>, Vec<u8>) = if cert_path.exists() && key_path.exists() {
        (
            std::fs::read(&cert_path).context("reading server.crt")?,
            std::fs::read(&key_path).context("reading server.key")?,
        )
    } else {
        let certified = rcgen::generate_simple_self_signed(vec![
            "localhost".to_string(),
            "127.0.0.1".to_string(),
        ])
        .context("generating self-signed certificate")?;
        let cert = certified.cert.der().to_vec();
        let key = certified.key_pair.serialize_der();
        write_private_file(&cert_path, &cert)?;
        write_private_file(&key_path, &key)?;
        (cert, key)
    };

    let fingerprint = cert_fingerprint(&cert_der);
    // Write fingerprint so bootstrap can read it via SSH and send to client.
    write_private_file(&data_dir.join("server.fingerprint"), fingerprint.as_bytes())?;
    let auth_token = if auth_token_path.exists() {
        std::fs::read_to_string(&auth_token_path)
            .context("reading server.auth_token")?
            .trim()
            .to_string()
    } else {
        let token = random_token()?;
        write_private_file(&auth_token_path, token.as_bytes())?;
        token
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&auth_token_path, std::fs::Permissions::from_mode(0o600))
            .context("setting server.auth_token permissions")?;
    }
    anyhow::ensure!(
        auth_token.len() >= 64 && auth_token.bytes().all(|b| b.is_ascii_hexdigit()),
        "server.auth_token is invalid"
    );

    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key_der));
    let cert = rustls::pki_types::CertificateDer::from(cert_der);
    let mut tls = rustls::ServerConfig::builder()
        .with_no_client_auth()
        .with_single_cert(vec![cert], key)
        .context("building TLS config")?;
    tls.alpn_protocols = vec![b"onyx".to_vec()];
    let quic =
        quinn::crypto::rustls::QuicServerConfig::try_from(tls).context("wrapping for QUIC")?;
    let mut server_cfg = ServerConfig::with_crypto(Arc::new(quic));
    // Clients send a keep-alive every 5s. Declaring a client dead after 15s
    // of silence (instead of quinn's 30s default) means a session whose
    // laptop crashed shows up as detached quickly, so `onyx <host>` resumes
    // it with a plain Enter.
    let mut transport = quinn::TransportConfig::default();
    transport.max_idle_timeout(Some(
        Duration::from_secs(15).try_into().expect("15s is a valid idle timeout"),
    ));
    server_cfg.transport_config(Arc::new(transport));
    Ok((server_cfg, fingerprint, auth_token))
}

// ---------------------------------------------------------------------------
// Message framing
// ---------------------------------------------------------------------------

/// A message stream's write half: a QUIC send stream, or the write half of a
/// local socket used by the SSH bridge transport.
trait MsgSink: tokio::io::AsyncWrite + Unpin + Send {
    /// Signal end-of-stream (best effort).
    fn finish_stream(&mut self);
}

impl MsgSink for quinn::SendStream {
    fn finish_stream(&mut self) {
        self.finish().ok();
    }
}

impl MsgSink for tokio::net::unix::OwnedWriteHalf {
    fn finish_stream(&mut self) {
        // The socket closes when the half is dropped.
    }
}

async fn send_msg<W: tokio::io::AsyncWrite + Unpin>(stream: &mut W, msg: &Message) -> Result<()> {
    let payload = shared::encode(msg)?;
    stream
        .write_all(&(payload.len() as u32).to_le_bytes())
        .await?;
    stream.write_all(&payload).await?;
    Ok(())
}

async fn recv_msg<R: tokio::io::AsyncRead + Unpin>(stream: &mut R) -> Result<Message> {
    let mut len_buf = [0u8; 4];
    stream.read_exact(&mut len_buf).await?;
    let mut buf = vec![0u8; u32::from_le_bytes(len_buf) as usize];
    stream.read_exact(&mut buf).await?;
    Ok(shared::decode(&buf)?)
}

// ---------------------------------------------------------------------------
// PTY helpers
// ---------------------------------------------------------------------------

fn open_pty() -> Result<(libc::c_int, libc::c_int)> {
    let master = unsafe { libc::posix_openpt(libc::O_RDWR | libc::O_NOCTTY) };
    anyhow::ensure!(master >= 0, "posix_openpt failed");
    anyhow::ensure!(unsafe { libc::grantpt(master) } == 0, "grantpt failed");
    anyhow::ensure!(unsafe { libc::unlockpt(master) } == 0, "unlockpt failed");
    let slave_path = unsafe {
        let ptr = libc::ptsname(master);
        anyhow::ensure!(!ptr.is_null(), "ptsname failed");
        CStr::from_ptr(ptr).to_owned()
    };
    let slave = unsafe { libc::open(slave_path.as_ptr(), libc::O_RDWR | libc::O_NOCTTY) };
    if slave < 0 {
        unsafe { libc::close(master) };
        anyhow::bail!("open slave pty failed");
    }
    Ok((master, slave))
}

fn sane_terminal_size(cols: Option<u16>, rows: Option<u16>) -> (u16, u16) {
    let cols = cols.filter(|v| *v > 0).unwrap_or(80);
    let rows = rows.filter(|v| *v > 0).unwrap_or(24);
    (cols, rows)
}

fn sane_term(term: Option<String>) -> String {
    let term = term.unwrap_or_default();
    let term = term.trim();
    let valid = !term.is_empty()
        && term != "unknown"
        && term != "dumb"
        && term.len() <= 64
        && term
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'+'));
    if valid {
        term.to_string()
    } else {
        "xterm-256color".to_string()
    }
}

fn set_pty_size(fd: libc::c_int, cols: u16, rows: u16) {
    let ws = libc::winsize {
        ws_col: cols,
        ws_row: rows,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    unsafe {
        libc::ioctl(fd, libc::TIOCSWINSZ as _, &ws);
    }
}

fn set_sane_slave_termios(fd: libc::c_int) {
    unsafe {
        let mut t: libc::termios = std::mem::zeroed();
        if libc::tcgetattr(fd, &mut t) != 0 {
            return;
        }
        t.c_lflag |= libc::ECHO | libc::ICANON | libc::ISIG | libc::IEXTEN;
        t.c_oflag |= libc::OPOST;
        let _ = libc::tcsetattr(fd, libc::TCSANOW, &t);
    }
}

/// Give a spawned shell default signal handling. onyx-server is usually
/// started in the background by a non-interactive shell (`nohup … &`), which
/// makes it ignore SIGINT/SIGQUIT, and ignored signals survive exec. Without
/// this, Ctrl-C reaches the PTY but never stops `sleep`, a dev server, etc.
/// (tmux used to hide this by resetting signals for its panes.)
/// Async-signal-safe: only signal(2)/sigprocmask(2); call in pre_exec.
unsafe fn reset_signal_state() {
    for sig in [
        libc::SIGINT,
        libc::SIGQUIT,
        libc::SIGTSTP,
        libc::SIGTTIN,
        libc::SIGTTOU,
        libc::SIGHUP,
        libc::SIGTERM,
        libc::SIGPIPE,
        libc::SIGCHLD,
    ] {
        libc::signal(sig, libc::SIG_DFL);
    }
    let mut empty: libc::sigset_t = std::mem::zeroed();
    libc::sigemptyset(&mut empty);
    libc::sigprocmask(libc::SIG_SETMASK, &empty, std::ptr::null_mut());
}

fn login_shell() -> String {
    unsafe {
        let pw = libc::getpwuid(libc::geteuid());
        if !pw.is_null() && !(*pw).pw_shell.is_null() {
            if let Ok(shell) = CStr::from_ptr((*pw).pw_shell).to_str() {
                if shell.starts_with('/') && std::path::Path::new(shell).exists() {
                    return shell.to_string();
                }
            }
        }
    }
    for shell in ["/bin/bash", "/bin/sh"] {
        if std::path::Path::new(shell).exists() {
            return shell.to_string();
        }
    }
    "/bin/sh".to_string()
}

/// Owns a raw fd; closes on drop.
struct OwnedFd(libc::c_int);
impl std::os::unix::io::AsRawFd for OwnedFd {
    fn as_raw_fd(&self) -> libc::c_int {
        self.0
    }
}
impl Drop for OwnedFd {
    fn drop(&mut self) {
        unsafe { libc::close(self.0) };
    }
}

// ---------------------------------------------------------------------------
// Session types
// ---------------------------------------------------------------------------

enum PtyCmd {
    Input(Vec<u8>),
    Resize(u16, u16),
}

struct SessionMeta {
    resume_token: String,
    pty_cmd_tx: mpsc::Sender<PtyCmd>,
    output_tx: broadcast::Sender<(u64, Vec<u8>)>,
    /// Replay ring + screen model. `pty_task` appends and broadcasts while
    /// holding this lock, and attachers compute their catch-up and subscribe
    /// under it too, so no chunk is ever missed or duplicated.
    output: Arc<Mutex<replay::SessionOutput>>,
    /// TCP ports listening inside this session (updated by a watcher task).
    ports_rx: watch::Receiver<Vec<u16>>,
    /// Out-of-band messages for the attached client (e.g. OpenUrl).
    control_tx: broadcast::Sender<Message>,
    /// Sending on this kills the PTY task (used by GC).
    shutdown_tx: Option<oneshot::Sender<()>>,
    /// Set when client disconnects; None while a client is attached.
    detached_at: Option<Instant>,
    /// Unix-time twin of `detached_at`/session creation, for `onyx`'s
    /// resume picker (`Message::SessionsList`) — `Instant` can't be sent
    /// over the wire. Mirrors the `finished_at`/`finished_at_unix` pattern
    /// used for jobs.
    started_at_unix: u64,
    detached_at_unix: Option<u64>,
    /// Forced-takeover channel: when a new Hello/Resume arrives, it
    /// signals this to evict whatever handler currently owns the session
    /// stream. The old handler exits without touching `detached_at` or
    /// `takeover_tx` (those are now owned by the new handler), so a client
    /// that reconnects after a transport drop can reclaim its session
    /// immediately instead of waiting for the server to notice the dead
    /// TCP path.
    ///
    /// This is what fixes the "stuck on session already attached" loop:
    /// previously, if the old handler was blocked on `output_rx.recv()`
    /// with no PTY output, it never set `detached_at`, and every Resume
    /// was rejected. Takeover breaks that deadlock deterministically.
    takeover_tx: Option<oneshot::Sender<()>>,
    /// Monotonic attach counter. Each Hello/Resume bumps this and
    /// captures its own value; on exit the handler only writes back to
    /// `detached_at`/`takeover_tx` if it is still current (epoch
    /// matches). Ensures an evicted old handler cannot race-overwrite
    /// state owned by the new handler.
    attach_epoch: u64,
}

type Sessions = Arc<Mutex<HashMap<String, SessionMeta>>>;

struct ProxySessionMeta {
    input_tx: mpsc::Sender<Vec<u8>>,
    output_tx: broadcast::Sender<Vec<u8>>,
    shutdown_tx: watch::Sender<bool>,
    detached_at: Option<Instant>,
    attached: Arc<AtomicBool>,
    attach_notify: Arc<Notify>,
}

type ProxySessions = Arc<Mutex<HashMap<String, ProxySessionMeta>>>;

// ---------------------------------------------------------------------------
// Exec — one job per `onyx exec` invocation
// ---------------------------------------------------------------------------
//
// A job owns:
//   * the running child process (spawned under `sh -c <joined cmd>`)
//   * a bounded ring buffer of output chunks, each tagged (seq, stream)
//   * a `version` watch channel that ticks on every append and on finish
//
// Attachers read from the buffer under the mutex (no races on seq allocation
// or buffer ordering) and then wait on `version_rx.changed()` for the next
// update. This avoids the duplicate-or-miss window that `broadcast` has when
// a new subscriber joins while a send is in flight.

#[derive(Clone)]
struct OutputChunk {
    seq: u64,
    stream: StdStream,
    data: Vec<u8>,
}

struct JobMeta {
    job_id: String,
    /// Raw argv the job was spawned with. Kept alongside command_display so
    /// future features (re-run, export) can reconstruct the original
    /// argument list losslessly instead of re-parsing the display string.
    #[allow(dead_code)]
    command: Vec<String>,
    command_display: String,
    status: JobStatus,
    started_at: Instant,
    started_at_unix: u64,
    finished_at: Option<Instant>,
    finished_at_unix: Option<u64>,
    exit_code: Option<i32>,
    /// Ring of output chunks ordered oldest-to-newest. Total `data` byte
    /// count never exceeds JOB_BUFFER_CAP_BYTES.
    buffer: VecDeque<OutputChunk>,
    buffer_bytes: usize,
    /// seq of the oldest chunk still in `buffer`. 1-indexed; 0 means empty.
    oldest_seq: u64,
    /// seq of the newest chunk ever produced (whether or not still buffered).
    last_seq: u64,
    /// Monotonically increases on every append and on finish. Attachers
    /// subscribe to this watch to be woken on new activity; the actual
    /// payload is read from `buffer` under the lock.
    version_tx: watch::Sender<u64>,
    /// Number of stream handlers currently attached to this job.
    attach_count: u32,
    /// Send `()` to kill the job early.
    shutdown_tx: Option<oneshot::Sender<()>>,
    /// Set by job_runner when the server-side timeout fires.
    timed_out: bool,
}

type Jobs = Arc<Mutex<HashMap<String, JobMeta>>>;

fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn new_job_id() -> Result<String> {
    let mut buf = [0u8; 8];
    SystemRandom::new()
        .fill(&mut buf)
        .map_err(|_| anyhow::anyhow!("generating random job id failed"))?;
    Ok(format!(
        "job_{}",
        buf.iter().map(|b| format!("{b:02x}")).collect::<String>()
    ))
}

/// Append a chunk to a job's ring buffer, evicting oldest entries until the
/// byte cap is respected, and bump the version watch so attachers wake.
///
/// Caller must hold the `Jobs` lock. The chunk's `seq` must equal
/// `meta.last_seq + 1`.
fn job_push_chunk(meta: &mut JobMeta, stream: StdStream, data: Vec<u8>) {
    meta.last_seq += 1;
    let seq = meta.last_seq;
    let len = data.len();
    meta.buffer.push_back(OutputChunk { seq, stream, data });
    meta.buffer_bytes += len;

    while meta.buffer_bytes > JOB_BUFFER_CAP_BYTES {
        if let Some(evicted) = meta.buffer.pop_front() {
            meta.buffer_bytes = meta.buffer_bytes.saturating_sub(evicted.data.len());
            meta.oldest_seq = meta
                .buffer
                .front()
                .map(|c| c.seq)
                .unwrap_or(meta.last_seq + 1);
        } else {
            break;
        }
    }
    if meta.oldest_seq == 0 {
        meta.oldest_seq = seq;
    }
    let _ = meta.version_tx.send(meta.last_seq);
}

fn summarize_job(meta: &JobMeta) -> JobSummary {
    JobSummary {
        job_id: meta.job_id.clone(),
        command: meta.command_display.clone(),
        status: meta.status,
        started_at_unix: meta.started_at_unix,
        finished_at_unix: meta.finished_at_unix,
        exit_code: meta.exit_code,
        attached: meta.attach_count > 0,
        buffered_bytes: meta.buffer_bytes as u64,
    }
}

// ---------------------------------------------------------------------------
// PTY task — runs for the lifetime of the shell, independent of any connection
// ---------------------------------------------------------------------------

async fn pty_task(
    async_master: tokio::io::unix::AsyncFd<std::fs::File>,
    mut child: std::process::Child,
    mut cmd_rx: mpsc::Receiver<PtyCmd>,
    output_tx: broadcast::Sender<(u64, Vec<u8>)>,
    output: Arc<Mutex<replay::SessionOutput>>,
    mut shutdown_rx: oneshot::Receiver<()>,
    sessions: Sessions,
    session_id: String,
) {
    use std::os::unix::io::AsRawFd;
    let mut buf = [0u8; 4096];

    'pump: loop {
        tokio::select! {
            biased;

            // GC / explicit shutdown signal
            _ = &mut shutdown_rx => break 'pump,

            // PTY has output → record it for replay, then broadcast to the
            // attached client (if any).
            guard = async_master.readable() => {
                let mut guard = match guard { Ok(g) => g, Err(_) => break 'pump };
                match guard.try_io(|inner| {
                    let n = unsafe {
                        libc::read(
                            inner.get_ref().as_raw_fd(),
                            buf.as_mut_ptr() as *mut libc::c_void,
                            buf.len(),
                        )
                    };
                    if n == -1 { Err(std::io::Error::last_os_error()) } else { Ok(n as usize) }
                }) {
                    Ok(Ok(0)) => break 'pump,
                    Ok(Ok(n)) => {
                        // Always drain the PTY so the shell never stalls. The
                        // chunk is kept in the replay ring even with no client
                        // attached; that is what lets a reconnect catch up.
                        let mut out = output.lock().unwrap();
                        let seq = out.push(&buf[..n]);
                        // Ignore SendError: no receivers means no client is attached.
                        let _ = output_tx.send((seq, buf[..n].to_vec()));
                    }
                    Ok(Err(e)) if e.kind() != std::io::ErrorKind::WouldBlock => break 'pump,
                    _ => {} // WouldBlock or TryIoError: retry
                }
            }

            // Input / resize from client
            Some(cmd) = cmd_rx.recv() => {
                let fd = async_master.get_ref().as_raw_fd();
                match cmd {
                    PtyCmd::Input(data) => {
                        let mut off = 0;
                        while off < data.len() {
                            let n = unsafe {
                                libc::write(
                                    fd,
                                    data[off..].as_ptr() as *const libc::c_void,
                                    data.len() - off,
                                )
                            };
                            if n <= 0 { break 'pump; }
                            off += n as usize;
                        }
                    }
                    PtyCmd::Resize(cols, rows) => {
                        let (cols, rows) = sane_terminal_size(Some(cols), Some(rows));
                        set_pty_size(fd, cols, rows);
                        output.lock().unwrap().resize(rows, cols);
                        println!("[server] resize → {cols}×{rows}");
                    }
                }
            }
        }
    }

    let _ = child.kill();
    let _ = child.wait();
    sessions.lock().unwrap().remove(&session_id);
    println!("[server] session {session_id}: shell exited");
}

// ---------------------------------------------------------------------------
// Port forwarding — one task per individual TCP connection
// ---------------------------------------------------------------------------

/// Connects to localhost:remote_port on the server, sends ForwardAck, then
/// pipes bytes between the QUIC stream and the TCP connection until either
/// side closes.
async fn run_forward(
    mut send: quinn::SendStream,
    mut recv: quinn::RecvStream,
    remote_port: u16,
) -> Result<()> {
    // Dev servers bind to 127.0.0.1, 0.0.0.0, or only ::1 ("localhost" on
    // newer Node); try IPv4 loopback first, then IPv6.
    let v4 = std::net::SocketAddr::from(([127, 0, 0, 1], remote_port));
    let v6 = std::net::SocketAddr::from((std::net::Ipv6Addr::LOCALHOST, remote_port));
    let tcp = match match tokio::net::TcpStream::connect(v4).await {
        Ok(s) => Ok(s),
        Err(_) => tokio::net::TcpStream::connect(v6).await,
    } {
        Ok(s) => {
            send_msg(&mut send, &Message::ForwardAck).await?;
            s
        }
        Err(e) => {
            send_msg(
                &mut send,
                &Message::ForwardError {
                    reason: e.to_string(),
                },
            )
            .await
            .ok();
            return Ok(());
        }
    };
    let (mut tcp_r, mut tcp_w) = tcp.into_split();
    let _ = tokio::join!(
        tokio::io::copy(&mut recv, &mut tcp_w),
        tokio::io::copy(&mut tcp_r, &mut send),
    );
    Ok(())
}

fn shutdown_changed(
    shutdown_rx: &mut watch::Receiver<bool>,
) -> impl std::future::Future<Output = Result<(), watch::error::RecvError>> + '_ {
    shutdown_rx.changed()
}

async fn proxy_reader_task(
    mut tcp_r: tokio::net::tcp::OwnedReadHalf,
    output_tx: broadcast::Sender<Vec<u8>>,
    attached: Arc<AtomicBool>,
    attach_notify: Arc<Notify>,
    shutdown_tx: watch::Sender<bool>,
    proxy_sessions: ProxySessions,
    proxy_session_id: String,
) {
    let mut shutdown_rx = shutdown_tx.subscribe();
    let mut buf = [0u8; 4096];

    loop {
        if !attached.load(Ordering::SeqCst) {
            tokio::select! {
                _ = attach_notify.notified() => continue,
                res = shutdown_changed(&mut shutdown_rx) => {
                    if res.is_err() || *shutdown_rx.borrow() {
                        break;
                    }
                }
            }
        }

        let n = tokio::select! {
            res = tcp_r.read(&mut buf) => match res {
                Ok(n) => n,
                Err(_) => break,
            },
            res = shutdown_changed(&mut shutdown_rx) => {
                if res.is_err() || *shutdown_rx.borrow() {
                    break;
                }
                continue;
            }
        };

        if n == 0 {
            break;
        }

        let _ = output_tx.send(buf[..n].to_vec());
    }

    let _ = shutdown_tx.send(true);
    proxy_sessions.lock().unwrap().remove(&proxy_session_id);
}

async fn proxy_writer_task(
    mut tcp_w: tokio::net::tcp::OwnedWriteHalf,
    mut input_rx: mpsc::Receiver<Vec<u8>>,
    shutdown_tx: watch::Sender<bool>,
) {
    let mut shutdown_rx = shutdown_tx.subscribe();
    loop {
        tokio::select! {
            maybe = input_rx.recv() => match maybe {
                Some(data) => {
                    if tcp_w.write_all(&data).await.is_err() {
                        break;
                    }
                }
                None => break,
            },
            res = shutdown_changed(&mut shutdown_rx) => {
                if res.is_err() || *shutdown_rx.borrow() {
                    break;
                }
            }
        }
    }
    let _ = shutdown_tx.send(true);
    let _ = tcp_w.shutdown().await;
}

async fn run_proxy_stream(
    mut send: quinn::SendStream,
    mut recv: quinn::RecvStream,
    proxy_sessions: ProxySessions,
    proxy_session_id: String,
    last_attach: bool,
) -> Result<()> {
    let (input_tx, mut output_rx, attach_notify) = {
        let mut locked = proxy_sessions.lock().unwrap();
        let meta = locked
            .get_mut(&proxy_session_id)
            .ok_or_else(|| anyhow::anyhow!("proxy session not found"))?;
        meta.detached_at = None;
        meta.attached.store(true, Ordering::SeqCst);
        (
            meta.input_tx.clone(),
            meta.output_tx.subscribe(),
            meta.attach_notify.clone(),
        )
    };
    attach_notify.notify_waiters();

    send_msg(
        &mut send,
        &Message::ProxySessionReady {
            proxy_session_id: proxy_session_id.clone(),
        },
    )
    .await?;

    if !last_attach {
        eprintln!("[proxy {proxy_session_id}] resumed");
    }

    let input_task = tokio::spawn(async move {
        let mut buf = [0u8; 4096];
        loop {
            match recv.read(&mut buf).await {
                Ok(Some(0)) | Ok(None) => break,
                Ok(Some(n)) => {
                    if input_tx.send(buf[..n].to_vec()).await.is_err() {
                        break;
                    }
                }
                Err(_) => break,
            }
        }
    });

    loop {
        match output_rx.recv().await {
            Ok(data) => {
                if send.write_all(&data).await.is_err() {
                    break;
                }
            }
            Err(broadcast::error::RecvError::Closed) => {
                send.finish().ok();
                input_task.abort();
                return Ok(());
            }
            Err(broadcast::error::RecvError::Lagged(_)) => {}
        }
    }

    input_task.abort();
    let became_detached = {
        let mut locked = proxy_sessions.lock().unwrap();
        match locked.get_mut(&proxy_session_id) {
            Some(meta) => {
                meta.detached_at = Some(Instant::now());
                meta.attached.store(false, Ordering::SeqCst);
                true
            }
            None => false,
        }
    };
    if became_detached {
        let secs = DETACHED_PROXY_TTL.as_secs();
        println!("[proxy {proxy_session_id}] detached (resume grace {secs}s)");
    }
    send.finish().ok();
    Ok(())
}

async fn handle_proxy_message(
    mut send: quinn::SendStream,
    recv: quinn::RecvStream,
    proxy_sessions: ProxySessions,
    msg: Message,
) -> Result<()> {
    match msg {
        Message::ProxyConnect {
            proxy_session_id,
            target_host,
            target_port,
            ..
        } => {
            if proxy_sessions
                .lock()
                .unwrap()
                .contains_key(&proxy_session_id)
            {
                send_msg(
                    &mut send,
                    &Message::ForwardError {
                        reason: "proxy session already exists".into(),
                    },
                )
                .await
                .ok();
                anyhow::bail!("proxy session already exists");
            }

            let tcp =
                match tokio::net::TcpStream::connect((target_host.as_str(), target_port)).await {
                    Ok(s) => s,
                    Err(e) => {
                        let mut send = send;
                        send_msg(
                            &mut send,
                            &Message::ForwardError {
                                reason: e.to_string(),
                            },
                        )
                        .await
                        .ok();
                        return Ok(());
                    }
                };

            let (tcp_r, tcp_w) = tcp.into_split();
            let (input_tx, input_rx) = mpsc::channel::<Vec<u8>>(128);
            let (output_tx, _) = broadcast::channel::<Vec<u8>>(128);
            let (shutdown_tx, _) = watch::channel(false);
            let attached = Arc::new(AtomicBool::new(false));
            let attach_notify = Arc::new(Notify::new());

            proxy_sessions.lock().unwrap().insert(
                proxy_session_id.clone(),
                ProxySessionMeta {
                    input_tx,
                    output_tx: output_tx.clone(),
                    shutdown_tx: shutdown_tx.clone(),
                    detached_at: None,
                    attached: attached.clone(),
                    attach_notify: attach_notify.clone(),
                },
            );

            tokio::spawn(proxy_reader_task(
                tcp_r,
                output_tx,
                attached,
                attach_notify,
                shutdown_tx.clone(),
                proxy_sessions.clone(),
                proxy_session_id.clone(),
            ));
            tokio::spawn(proxy_writer_task(tcp_w, input_rx, shutdown_tx));

            let ttl = DETACHED_PROXY_TTL.as_secs();
            println!(
                "[proxy {proxy_session_id}] started → {target_host}:{target_port} \
                 (resume grace {ttl}s)"
            );
            run_proxy_stream(send, recv, proxy_sessions, proxy_session_id, true).await
        }
        Message::ProxyResume {
            proxy_session_id, ..
        } => {
            let can_resume = {
                let locked = proxy_sessions.lock().unwrap();
                matches!(
                    locked.get(&proxy_session_id),
                    Some(meta) if meta.detached_at.is_some() && !meta.attached.load(Ordering::SeqCst)
                )
            };
            if !can_resume {
                let mut send = send;
                send_msg(
                    &mut send,
                    &Message::ForwardError {
                        reason: "proxy session not resumable".into(),
                    },
                )
                .await
                .ok();
                anyhow::bail!("proxy resume rejected");
            }

            run_proxy_stream(send, recv, proxy_sessions, proxy_session_id, false).await
        }
        other => anyhow::bail!("unexpected proxy message: {other:?}"),
    }
}

// ---------------------------------------------------------------------------
// Exec — job runner + handlers
// ---------------------------------------------------------------------------
//
// The job runner drains stdout and stderr from the child into the ring
// buffer. We read both pipes concurrently under a single tokio::select! so
// order-of-arrival between the two streams is preserved (every chunk still
// gets a unique seq, so attachers can distinguish them).

#[allow(clippy::too_many_arguments)]
async fn job_runner(
    jobs: Jobs,
    job_id: String,
    mut child: tokio::process::Child,
    mut stdout: tokio::process::ChildStdout,
    mut stderr: tokio::process::ChildStderr,
    mut shutdown_rx: oneshot::Receiver<()>,
    timeout_secs: Option<u64>,
    mut epilogue: Option<Box<dyn FnOnce() -> String + Send>>,
) {
    let timeout_fut = async {
        match timeout_secs {
            Some(s) => tokio::time::sleep(Duration::from_secs(s)).await,
            None => std::future::pending::<()>().await,
        }
    };
    tokio::pin!(timeout_fut);

    let mut out_buf = [0u8; 8192];
    let mut err_buf = [0u8; 8192];
    let mut stdout_done = false;
    let mut stderr_done = false;

    loop {
        tokio::select! {
            biased;

            _ = &mut shutdown_rx => {
                let _ = child.start_kill();
                break;
            }

            _ = &mut timeout_fut => {
                {
                    let mut locked = jobs.lock().unwrap();
                    if let Some(meta) = locked.get_mut(&job_id) {
                        meta.timed_out = true;
                    }
                }
                let _ = child.start_kill();
                break;
            }

            n = stdout.read(&mut out_buf), if !stdout_done => {
                match n {
                    Ok(0) | Err(_) => stdout_done = true,
                    Ok(n) => {
                        let mut locked = jobs.lock().unwrap();
                        if let Some(meta) = locked.get_mut(&job_id) {
                            job_push_chunk(meta, StdStream::Stdout, out_buf[..n].to_vec());
                        }
                    }
                }
            }

            n = stderr.read(&mut err_buf), if !stderr_done => {
                match n {
                    Ok(0) | Err(_) => stderr_done = true,
                    Ok(n) => {
                        let mut locked = jobs.lock().unwrap();
                        if let Some(meta) = locked.get_mut(&job_id) {
                            job_push_chunk(meta, StdStream::Stderr, err_buf[..n].to_vec());
                        }
                    }
                }
            }

            // Only wait() once both pipes are drained so we don't miss
            // late output between exit-notification and pipe close.
            status = child.wait(), if stdout_done && stderr_done => {
                let (code, status_enum) = match status {
                    Ok(s) => {
                        let code = s.code();
                        let st = match code {
                            Some(0) => JobStatus::Succeeded,
                            _ => JobStatus::Failed,
                        };
                        (code, st)
                    }
                    Err(_) => (None, JobStatus::Failed),
                };

                let finished_at_unix = unix_now();
                let tail = epilogue.take().map(|f| f());
                let mut locked = jobs.lock().unwrap();
                let durable = locked.get_mut(&job_id).map(|meta| {
                    if let Some(text) = tail {
                        job_push_chunk(meta, StdStream::Stderr, text.into_bytes());
                    }
                    meta.status = status_enum;
                    meta.exit_code = code;
                    meta.finished_at = Some(Instant::now());
                    meta.finished_at_unix = Some(finished_at_unix);
                    // Bump version one last time so attachers wake and see
                    // the finished state.
                    let v = meta.last_seq + 1;
                    let _ = meta.version_tx.send(v);
                    println!(
                        "[job {}] finished exit={:?} status={:?}",
                        meta.job_id, meta.exit_code, meta.status
                    );
                    (meta.timed_out, meta.last_seq)
                });
                drop(locked);
                // Persist the terminal state outside the jobs lock (best-effort).
                if let Some((timed_out, last_seq)) = durable {
                    db::record_finished(
                        &job_id,
                        status_enum,
                        code,
                        finished_at_unix,
                        timed_out,
                        last_seq,
                    );
                }
                return;
            }
        }
    }

    // Shutdown path — drain as much as we can, then record as Failed.
    let _ = child.wait().await;
    let mut locked = jobs.lock().unwrap();
    if let Some(meta) = locked.get_mut(&job_id) {
        if matches!(meta.status, JobStatus::Running | JobStatus::Detached) {
            meta.status = JobStatus::Failed;
            meta.finished_at = Some(Instant::now());
            meta.finished_at_unix = Some(unix_now());
            let v = meta.last_seq + 1;
            let _ = meta.version_tx.send(v);
            println!("[job {}] killed by server shutdown", meta.job_id);
        }
    }
}

/// Evict the oldest finished job if the registry is full. Returns true if we
/// made room, false if the registry is entirely full of running jobs (in
/// which case the caller should refuse the new submission).
fn evict_oldest_finished(jobs: &mut HashMap<String, JobMeta>) -> bool {
    if jobs.len() < JOB_REGISTRY_CAP {
        return true;
    }
    let victim = jobs
        .iter()
        .filter(|(_, m)| matches!(m.status, JobStatus::Succeeded | JobStatus::Failed))
        .min_by_key(|(_, m)| m.finished_at.unwrap_or(m.started_at))
        .map(|(id, _)| id.clone());
    if let Some(id) = victim {
        jobs.remove(&id);
        true
    } else {
        false
    }
}

/// PATH for exec jobs: the onyx shim dir, then existing per-user bin dirs
/// that are missing from the server's PATH, then the server's PATH.
fn job_path() -> String {
    let base = std::env::var("PATH").unwrap_or_else(|_| "/usr/local/bin:/usr/bin:/bin".into());
    let have: std::collections::HashSet<&str> = base.split(':').collect();
    let mut parts: Vec<String> = Vec::new();
    let mut push = |d: std::path::PathBuf| {
        let s = d.to_string_lossy().into_owned();
        if d.is_dir() && !have.contains(s.as_str()) && !parts.contains(&s) {
            parts.push(s);
        }
    };
    push(onyx_data_dir().join("bin"));
    if let Some(home) = std::env::var_os("HOME").map(std::path::PathBuf::from) {
        for sub in [".local/bin", "bin", ".cargo/bin", ".bun/bin", ".npm-global/bin", ".deno/bin"] {
            push(home.join(sub));
        }
    }
    parts.push(base);
    parts.join(":")
}

#[allow(clippy::too_many_arguments)]
async fn handle_exec_start(
    mut send: quinn::SendStream,
    mut recv: quinn::RecvStream,
    jobs: Jobs,
    command: Vec<String>,
    cwd: Option<String>,
    env: Vec<(String, String)>,
    timeout_secs: Option<u64>,
    guard_spec: Option<shared::GuardSpec>,
) -> Result<()> {
    if command.is_empty() {
        send_msg(
            &mut send,
            &Message::ExecError {
                reason: "exec: command is empty".into(),
            },
        )
        .await
        .ok();
        anyhow::bail!("empty exec command");
    }

    if let Some(dir) = &cwd {
        if !std::path::Path::new(dir).is_dir() {
            send_msg(
                &mut send,
                &Message::ExecError {
                    reason: format!("exec: cwd not found: {dir}"),
                },
            )
            .await
            .ok();
            anyhow::bail!("cwd not found: {dir}");
        }
    }

    let job_id = new_job_id()?;
    let command_display = command.join(" ");

    // Onyx Guard: start the per-job secrets proxy before spawning the job.
    let (guard_tx, mut guard_rx) = mpsc::unbounded_channel::<String>();
    let allow_paths = guard_spec.as_ref().map(|g| g.allow_paths.clone()).unwrap_or_default();
    let mut guard = match guard_spec {
        Some(spec) => {
            let dir = onyx_data_dir().join("guard").join(&job_id);
            match guard::Guard::start(guard::with_vault(spec), &dir, guard_tx).await {
                Ok(g) => Some(g),
                Err(e) => {
                    let reason = format!("exec: {e:#}");
                    send_msg(&mut send, &Message::ExecError { reason: reason.clone() })
                        .await
                        .ok();
                    anyhow::bail!(reason);
                }
            }
        }
        None => {
            drop(guard_tx);
            None
        }
    };

    // Spawn the child. We run argv directly (no shell) for predictability —
    // users who need pipes or redirects pass `sh -c '<pipeline>'` as argv
    // explicitly. Matches kubectl / docker exec semantics.
    let mut cmd = tokio::process::Command::new(&command[0]);
    cmd.args(&command[1..]);
    if let Some(dir) = &cwd {
        cmd.current_dir(dir);
    }
    // The server is started from a non-login SSH shell, so its PATH usually
    // lacks per-user bin dirs where agents install themselves (Claude Code
    // lives in ~/.local/bin). The child's PATH is also used to find argv[0].
    cmd.env("PATH", job_path());
    for (k, v) in &env {
        cmd.env(k, v);
    }
    if let Some(g) = &guard {
        for (k, v) in &g.env {
            cmd.env(k, v);
        }
    }
    cmd.stdin(Stdio::null());
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    // Prevent stray PTY inheritance; this is a non-interactive job.
    cmd.kill_on_drop(true);
    // Jobs (and agents they start) should see normal signal behavior too.
    // SAFETY: reset_signal_state only calls async-signal-safe functions.
    unsafe {
        cmd.pre_exec(|| {
            reset_signal_state();
            Ok(())
        });
    }
    if let Some(g) = &mut guard {
        let agent = std::path::Path::new(&command[0])
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let job_cwd = match &cwd {
            Some(d) => std::path::PathBuf::from(d),
            None => std::env::current_dir().unwrap_or_else(|_| "/".into()),
        };
        g.confine(&mut cmd, &agent, &job_cwd, &allow_paths);
    }

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            let reason = format!("exec: spawn failed: {e}");
            send_msg(
                &mut send,
                &Message::ExecError {
                    reason: reason.clone(),
                },
            )
            .await
            .ok();
            anyhow::bail!(reason);
        }
    };

    let stdout = child.stdout.take().expect("stdout piped");
    let stderr = child.stderr.take().expect("stderr piped");
    let (shutdown_tx, shutdown_rx) = oneshot::channel();
    let (version_tx, _version_rx) = watch::channel(0u64);
    let started_at_unix = unix_now();

    let had_room = {
        let mut locked = jobs.lock().unwrap();
        evict_oldest_finished(&mut locked)
    };
    if !had_room {
        let _ = child.start_kill();
        let reason = format!(
            "exec: job registry full ({JOB_REGISTRY_CAP} live jobs); \
             finish/clear some before submitting more"
        );
        send_msg(
            &mut send,
            &Message::ExecError {
                reason: reason.clone(),
            },
        )
        .await
        .ok();
        anyhow::bail!(reason);
    }
    {
        let mut locked = jobs.lock().unwrap();
        locked.insert(
            job_id.clone(),
            JobMeta {
                job_id: job_id.clone(),
                command: command.clone(),
                command_display: command_display.clone(),
                status: JobStatus::Running,
                started_at: Instant::now(),
                started_at_unix,
                finished_at: None,
                finished_at_unix: None,
                exit_code: None,
                buffer: VecDeque::new(),
                buffer_bytes: 0,
                oldest_seq: 0,
                last_seq: 0,
                version_tx,
                attach_count: 0,
                shutdown_tx: Some(shutdown_tx),
                timed_out: false,
            },
        );
    }

    db::record_started(&job_id, &command, &command_display, started_at_unix);
    println!("[job {job_id}] started: {command_display}");

    if let Some(g) = &guard {
        println!("[job {job_id}] {}", g.banner);
        if let Some(meta) = jobs.lock().unwrap().get_mut(&job_id) {
            job_push_chunk(meta, StdStream::Stderr, format!("{}\n", g.banner).into_bytes());
        }
        let jobs_ev = jobs.clone();
        let job_id_ev = job_id.clone();
        tokio::spawn(async move {
            while let Some(line) = guard_rx.recv().await {
                if let Some(meta) = jobs_ev.lock().unwrap().get_mut(&job_id_ev) {
                    if matches!(meta.status, JobStatus::Running | JobStatus::Detached) {
                        job_push_chunk(meta, StdStream::Stderr, line.into_bytes());
                    }
                }
            }
        });
    }

    // Ack so the client gets the id immediately (important for --detach).
    send_msg(
        &mut send,
        &Message::ExecStarted {
            job_id: job_id.clone(),
            started_at_unix,
        },
    )
    .await?;

    // Spawn the runner — it lives past this stream handler's exit, so
    // `--detach` works: the client can drop the stream and come back later.
    let jobs_bg = jobs.clone();
    let job_id_bg = job_id.clone();
    let epilogue: Option<Box<dyn FnOnce() -> String + Send>> = guard.as_ref().map(|g| {
        let stats = g.stats();
        let notes = g.lock_notes.clone();
        let agent = std::path::Path::new(&command[0])
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let started = Instant::now();
        Box::new(move || format!("\n{}", guard::receipt(&agent, started.elapsed(), &stats.report(), &notes, false)))
            as Box<dyn FnOnce() -> String + Send>
    });
    tokio::spawn(async move {
        job_runner(
            jobs_bg,
            job_id_bg,
            child,
            stdout,
            stderr,
            shutdown_rx,
            timeout_secs,
            epilogue,
        )
        .await;
        // The proxy (and the real secrets it holds) dies with the job.
        drop(guard);
    });

    // Stream live output until either the client drops or the job finishes.
    stream_job_output(&mut send, &mut recv, &jobs, &job_id, 0).await
}

/// Core streaming loop used by both `ExecStart` (foreground exec) and
/// `ExecAttach`. Reads chunks > `last_seen` from the job buffer and streams
/// them to the client; waits on the version watch for new activity; ends by
/// sending `ExecFinished` once the job has exited.
async fn stream_job_output(
    send: &mut quinn::SendStream,
    recv: &mut quinn::RecvStream,
    jobs: &Jobs,
    job_id: &str,
    mut last_seen: u64,
) -> Result<()> {
    let attach_subscribe: Option<watch::Receiver<u64>> = {
        let mut locked = jobs.lock().unwrap();
        locked.get_mut(job_id).map(|meta| {
            meta.attach_count += 1;
            meta.version_tx.subscribe()
        })
    };
    let (mut version_rx, _attach_guard) = match attach_subscribe {
        Some(rx) => (rx, AttachGuard::new(jobs.clone(), job_id.to_string())),
        None => {
            send_msg(
                send,
                &Message::ExecError {
                    reason: format!("job {job_id} not found"),
                },
            )
            .await
            .ok();
            anyhow::bail!("attach: unknown job {job_id}");
        }
    };

    // Report replay gap if client asked for seqs older than we have.
    let mut replay_gap: Option<u64> = None;
    {
        let locked = jobs.lock().unwrap();
        if let Some(meta) = locked.get(job_id) {
            if meta.oldest_seq > 0 && last_seen + 1 < meta.oldest_seq {
                replay_gap = Some(meta.oldest_seq);
            }
        }
    }
    if let Some(oldest_seq) = replay_gap {
        send_msg(send, &Message::ExecGap { oldest_seq }).await?;
        last_seen = oldest_seq - 1;
    }

    // Also listen for client-side Close so we exit the loop if the user
    // interrupts the stream but the job continues.
    let recv_done = false;

    loop {
        // Snapshot new chunks + finished state under the lock, then send
        // outside the lock.
        #[allow(clippy::type_complexity)]
        let (batch, finished_marker): (Vec<OutputChunk>, Option<(Option<i32>, u64, bool)>) = {
            let locked = jobs.lock().unwrap();
            let meta = match locked.get(job_id) {
                Some(m) => m,
                None => break,
            };
            let batch: Vec<OutputChunk> = meta
                .buffer
                .iter()
                .filter(|c| c.seq > last_seen)
                .cloned()
                .collect();
            let finished = matches!(
                meta.status,
                JobStatus::Succeeded | JobStatus::Failed | JobStatus::Expired
            );
            let marker = if finished {
                Some((
                    meta.exit_code,
                    meta.finished_at_unix.unwrap_or(unix_now()),
                    meta.timed_out,
                ))
            } else {
                None
            };
            (batch, marker)
        };

        for chunk in batch {
            send_msg(
                send,
                &Message::ExecOutput {
                    seq: chunk.seq,
                    stream: chunk.stream,
                    data: chunk.data,
                },
            )
            .await?;
            last_seen = chunk.seq;
        }

        if let Some((exit_code, finished_at_unix, timed_out)) = finished_marker {
            if timed_out {
                send_msg(send, &Message::ExecTimedOut).await?;
            }
            send_msg(
                send,
                &Message::ExecFinished {
                    exit_code,
                    finished_at_unix,
                },
            )
            .await?;
            return Ok(());
        }

        // Block until either the job produces more or the client closes.
        tokio::select! {
            res = version_rx.changed() => {
                if res.is_err() {
                    // watch sender was dropped — the job was removed from
                    // the registry (expired / evicted). Treat as finished.
                    send_msg(
                        send,
                        &Message::ExecFinished {
                            exit_code: None,
                            finished_at_unix: unix_now(),
                        },
                    )
                    .await
                    .ok();
                    return Ok(());
                }
            }
            _ = recv.read_chunk(1, false), if !recv_done => {
                // Client closed the request stream — that's OK, the job
                // keeps running. In practice clients hold the recv-side
                // open until done, so this only fires when the user
                // SIGINTs the CLI. We treat it as "no more client
                // interest" and return early; the job continues in the
                // background, reachable via onyx attach / onyx logs.
                return Ok(());
            }
        }
    }

    Ok(())
}

/// Decrements the attach counter on drop so `JobSummary.attached` stays
/// accurate across normal exits, client cancellations, and panics.
struct AttachGuard {
    jobs: Jobs,
    job_id: String,
    active: bool,
}

impl AttachGuard {
    fn new(jobs: Jobs, job_id: String) -> Self {
        Self {
            jobs,
            job_id,
            active: true,
        }
    }
}

impl Drop for AttachGuard {
    fn drop(&mut self) {
        if !self.active {
            return;
        }
        if let Some(meta) = self.jobs.lock().unwrap().get_mut(&self.job_id) {
            if meta.attach_count > 0 {
                meta.attach_count -= 1;
            }
            // If the job is still live and nobody is attached, surface it
            // as Detached for `onyx jobs`.
            if meta.attach_count == 0 && matches!(meta.status, JobStatus::Running) {
                meta.status = JobStatus::Detached;
            } else if meta.attach_count > 0 && matches!(meta.status, JobStatus::Detached) {
                meta.status = JobStatus::Running;
            }
        }
    }
}

async fn handle_exec_attach(
    mut send: quinn::SendStream,
    mut recv: quinn::RecvStream,
    jobs: Jobs,
    job_id: String,
    last_seq: u64,
) -> Result<()> {
    // Flip Detached → Running on the metadata side when a client reattaches;
    // AttachGuard handles the reverse on drop.
    let exists = {
        let mut locked = jobs.lock().unwrap();
        match locked.get_mut(&job_id) {
            Some(meta) => {
                if matches!(meta.status, JobStatus::Detached) {
                    meta.status = JobStatus::Running;
                }
                true
            }
            None => false,
        }
    };
    if !exists {
        send_msg(
            &mut send,
            &Message::ExecError {
                reason: format!("job {job_id} not found"),
            },
        )
        .await
        .ok();
        anyhow::bail!("attach: unknown job {job_id}");
    }
    stream_job_output(&mut send, &mut recv, &jobs, &job_id, last_seq).await
}

async fn handle_exec_logs(
    mut send: quinn::SendStream,
    _recv: quinn::RecvStream,
    jobs: Jobs,
    job_id: String,
) -> Result<()> {
    #[allow(clippy::type_complexity)]
    let snapshot: Option<(Vec<OutputChunk>, u64, Option<(Option<i32>, u64)>)> = {
        let locked = jobs.lock().unwrap();
        locked.get(&job_id).map(|meta| {
            let chunks: Vec<OutputChunk> = meta.buffer.iter().cloned().collect();
            let finished = matches!(
                meta.status,
                JobStatus::Succeeded | JobStatus::Failed | JobStatus::Expired
            );
            let marker = if finished {
                Some((meta.exit_code, meta.finished_at_unix.unwrap_or(unix_now())))
            } else {
                None
            };
            (chunks, meta.oldest_seq, marker)
        })
    };
    let (chunks, oldest_seq, finished_state) = match snapshot {
        Some(s) => s,
        None => {
            send_msg(
                &mut send,
                &Message::ExecError {
                    reason: format!("job {job_id} not found"),
                },
            )
            .await
            .ok();
            anyhow::bail!("logs: unknown job {job_id}");
        }
    };

    if oldest_seq > 1 {
        // The buffer doesn't start from seq 1 → output was truncated. Tell
        // the client so it can note the gap to the user.
        send_msg(&mut send, &Message::ExecGap { oldest_seq }).await?;
    }

    for chunk in chunks {
        send_msg(
            &mut send,
            &Message::ExecOutput {
                seq: chunk.seq,
                stream: chunk.stream,
                data: chunk.data,
            },
        )
        .await?;
    }

    if let Some((exit_code, finished_at_unix)) = finished_state {
        send_msg(
            &mut send,
            &Message::ExecFinished {
                exit_code,
                finished_at_unix,
            },
        )
        .await?;
    }
    send.finish().ok();
    Ok(())
}

async fn handle_jobs_list(mut send: quinn::SendStream, jobs: Jobs) -> Result<()> {
    let summaries: Vec<JobSummary> = {
        let locked = jobs.lock().unwrap();
        let mut v: Vec<JobSummary> = locked.values().map(summarize_job).collect();
        v.sort_by_key(|s| std::cmp::Reverse(s.started_at_unix));
        v
    };
    send_msg(&mut send, &Message::JobsListResponse { jobs: summaries }).await?;
    send.finish().ok();
    Ok(())
}

/// Serve `onyx audit` — durable job history from the SQLite store, newest
/// first. Independent of the in-memory registry, so it includes jobs evicted
/// or expired after their in-memory retention window.
async fn handle_audit_list(mut send: quinn::SendStream, limit: Option<u32>) -> Result<()> {
    let limit = limit.unwrap_or(100).clamp(1, 1000);
    let records: Vec<AuditRecord> = db::recent(limit)
        .into_iter()
        .map(|r| AuditRecord {
            job_id: r.job_id,
            command: r.command_display,
            status: r.status,
            started_at_unix: r.started_at_unix,
            finished_at_unix: r.finished_at_unix,
            exit_code: r.exit_code,
            timed_out: r.timed_out,
        })
        .collect();
    send_msg(&mut send, &Message::AuditListResponse { records }).await?;
    send.finish().ok();
    Ok(())
}

/// Detached interactive sessions only — an attached session is in use and
/// isn't offerable as a resume target — newest-detached-first. Pure so it's
/// unit-testable without a stream.
fn detached_summaries(sessions: &HashMap<String, SessionMeta>) -> Vec<SessionSummary> {
    let mut v: Vec<SessionSummary> = sessions
        .iter()
        .map(|(id, meta)| SessionSummary {
            session_id: id.clone(),
            resume_token: meta.resume_token.clone(),
            started_at_unix: meta.started_at_unix,
            // None = still attached. That is either another live terminal or a
            // client that died without closing (laptop crash, kill -9) and
            // whose connection has not timed out yet. Listed so the user can
            // take it over instead of losing it.
            detached_at_unix: meta.detached_at_unix,
        })
        .collect();
    // Detached sessions first (most recent first), then attached ones.
    v.sort_by_key(|s| (s.detached_at_unix.is_none(), std::cmp::Reverse(s.detached_at_unix)));
    v
}

/// Serve `Message::SessionsList` — lets a fresh client discover a detached
/// interactive session to resume instead of always starting a new one.
async fn handle_sessions_list<W: MsgSink>(mut send: W, sessions: Sessions) -> Result<()> {
    let summaries = {
        let locked = sessions.lock().unwrap();
        detached_summaries(&locked)
    };
    send_msg(&mut send, &Message::SessionsListResponse { sessions: summaries }).await?;
    send.finish_stream();
    Ok(())
}

async fn handle_kill(mut send: quinn::SendStream, jobs: Jobs, job_id: String) -> Result<()> {
    let shutdown_tx = {
        let mut locked = jobs.lock().unwrap();
        locked.get_mut(&job_id).and_then(|meta| {
            if matches!(meta.status, JobStatus::Running | JobStatus::Detached) {
                meta.shutdown_tx.take()
            } else {
                None
            }
        })
    };
    let (killed, message) = match shutdown_tx {
        Some(tx) => {
            let _ = tx.send(());
            (true, format!("job {job_id} killed"))
        }
        None => {
            let exists = jobs.lock().unwrap().contains_key(&job_id);
            if exists {
                (false, format!("job {job_id} already finished"))
            } else {
                (false, format!("job {job_id} not found"))
            }
        }
    };
    send_msg(
        &mut send,
        &Message::KillResult {
            job_id,
            killed,
            message,
        },
    )
    .await?;
    send.finish().ok();
    Ok(())
}

// ---------------------------------------------------------------------------
// Stream dispatcher — reads first message and routes to PTY or forward handler
// ---------------------------------------------------------------------------

async fn handle_stream(
    send: quinn::SendStream,
    mut recv: quinn::RecvStream,
    sessions: Sessions,
    proxy_sessions: ProxySessions,
    jobs: Jobs,
    auth_token: Arc<String>,
) -> Result<()> {
    let first = recv_msg(&mut recv).await.context("reading first message")?;
    if !message_auth_token_matches(&first, auth_token.as_str()) {
        reject_unauthorized(send).await?;
        anyhow::bail!("unauthorized QUIC stream");
    }
    match first {
        Message::ForwardConnect { remote_port, .. } => run_forward(send, recv, remote_port).await,
        Message::ProxyConnect { .. } | Message::ProxyResume { .. } => {
            handle_proxy_message(send, recv, proxy_sessions, first).await
        }
        Message::ExecStart {
            command,
            cwd,
            env,
            timeout_secs,
            guard,
            ..
        } => handle_exec_start(send, recv, jobs, command, cwd, env, timeout_secs, guard).await,
        Message::Kill { job_id, .. } => handle_kill(send, jobs, job_id).await,
        Message::ExecAttach {
            job_id, last_seq, ..
        } => handle_exec_attach(send, recv, jobs, job_id, last_seq).await,
        Message::ExecLogs { job_id, .. } => handle_exec_logs(send, recv, jobs, job_id).await,
        Message::JobsList { .. } => handle_jobs_list(send, jobs).await,
        Message::AuditList { limit, .. } => handle_audit_list(send, limit).await,
        Message::SessionsList { .. } => handle_sessions_list(send, sessions).await,
        msg @ (Message::SecretSet { .. } | Message::SecretRemove { .. } | Message::SecretsList { .. }) => {
            let mut send = send;
            if let Some(reply) = secret_reply(&msg) {
                send_msg(&mut send, &reply).await.ok();
            }
            send.finish().ok();
            Ok(())
        }
        msg => run_session(send, recv, sessions, msg).await,
    }
}

/// Answer a secret-vault message (`onyx secret ...`); None for others.
fn secret_reply(msg: &Message) -> Option<Message> {
    Some(match msg {
        Message::SecretSet { secret, .. } => Message::Close {
            reason: match guard::vault_set(secret.clone()) {
                Ok(()) => "ok".into(),
                Err(e) => format!("{e:#}"),
            },
        },
        Message::SecretRemove { name, .. } => Message::Close {
            reason: if guard::vault_remove(name) {
                "ok".into()
            } else {
                format!("no secret named {name}")
            },
        },
        Message::SecretsList { .. } => Message::SecretsListResponse {
            secrets: guard::vault_list(),
        },
        _ => return None,
    })
}

fn message_auth_token_matches(msg: &Message, expected: &str) -> bool {
    let supplied = match msg {
        Message::Hello { auth_token, .. }
        | Message::Resume { auth_token, .. }
        | Message::ForwardConnect { auth_token, .. }
        | Message::ProxyConnect { auth_token, .. }
        | Message::ProxyResume { auth_token, .. }
        | Message::ExecStart { auth_token, .. }
        | Message::ExecAttach { auth_token, .. }
        | Message::ExecLogs { auth_token, .. }
        | Message::JobsList { auth_token }
        | Message::AuditList { auth_token, .. }
        | Message::SessionsList { auth_token }
        | Message::Kill { auth_token, .. }
        | Message::OpenUrlRequest { auth_token, .. }
        | Message::SecretSet { auth_token, .. }
        | Message::SecretRemove { auth_token, .. }
        | Message::SecretsList { auth_token }
        | Message::GuardSessionRequest { auth_token, .. } => auth_token.as_str(),
        _ => "",
    };
    !supplied.is_empty() && constant_time_eq(supplied.as_bytes(), expected.as_bytes())
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let mut diff = a.len() ^ b.len();
    for i in 0..a.len().max(b.len()) {
        let av = a.get(i).copied().unwrap_or(0);
        let bv = b.get(i).copied().unwrap_or(0);
        diff |= (av ^ bv) as usize;
    }
    diff == 0
}

async fn reject_unauthorized<W: MsgSink>(mut send: W) -> Result<()> {
    send_msg(
        &mut send,
        &Message::Close {
            reason: "unauthorized".into(),
        },
    )
    .await
    .ok();
    send.finish_stream();
    Ok(())
}

// ---------------------------------------------------------------------------
// Connection stream handler — one per QUIC stream (Hello or Resume)
// ---------------------------------------------------------------------------

async fn run_session<W, R>(
    mut send: W,
    mut recv: R,
    sessions: Sessions,
    msg: Message,
) -> Result<()>
where
    W: MsgSink + 'static,
    R: tokio::io::AsyncRead + Unpin + Send + 'static,
{
    // (session id, last seq the client rendered, client has a blank terminal)
    let (session_id, client_seq, fresh_terminal, features): (String, u64, bool, u32) = match msg {
        // ── New session ──────────────────────────────────────────────────────
        Message::Hello {
            session_id,
            term,
            cols,
            rows,
            features,
            ..
        } => {
            let (master_raw, slave_raw) = open_pty().context("open_pty")?;
            let slave = OwnedFd(slave_raw);
            let term = sane_term(term);
            let (cols, rows) = sane_terminal_size(cols, rows);
            set_pty_size(master_raw, cols, rows);
            set_pty_size(slave_raw, cols, rows);
            set_sane_slave_termios(slave_raw);

            let shell = login_shell();
            // A plain login shell on our own PTY. Persistence and reconnect
            // catch-up are handled natively (see replay.rs), so no tmux.
            let shell_cmd = "exec \"$ONYX_LOGIN_SHELL\" -l".to_string();
            let mut cmd = std::process::Command::new("sh");
            cmd.arg("-c").arg(&shell_cmd);
            // ONYX_MODE=quic is inherited by the exec-$SHELL fallback path.
            cmd.env("ONYX_MODE", "quic");
            cmd.env("ONYX_LOGIN_SHELL", shell);
            cmd.env("TERM", &term);
            cmd.env("COLUMNS", cols.to_string());
            cmd.env("LINES", rows.to_string());
            // Let programs in the session open URLs on the user's machine:
            // `xdg-open` and $BROWSER resolve to `onyx-server open`.
            cmd.env("ONYX_SESSION", &session_id);
            let shim_dir = onyx_data_dir().join("bin");
            let path = std::env::var("PATH").unwrap_or_else(|_| "/usr/bin:/bin".into());
            cmd.env("PATH", format!("{}:{path}", shim_dir.display()));
            cmd.env("BROWSER", shim_dir.join("xdg-open"));
            // SAFETY: runs in the forked child (single-threaded) before exec.
            unsafe {
                cmd.pre_exec(move || {
                    reset_signal_state();
                    libc::setsid();
                    libc::ioctl(slave_raw, libc::TIOCSCTTY as _, 0_i32);
                    libc::dup2(slave_raw, 0);
                    libc::dup2(slave_raw, 1);
                    libc::dup2(slave_raw, 2);
                    if slave_raw > 2 {
                        libc::close(slave_raw);
                    }
                    Ok(())
                });
            }
            use std::process::Stdio;
            let child = cmd
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .context("spawning shell")?;
            drop(slave); // parent closes slave; child has it via dup2
            // setsid() made the shell a session leader: its pid is the
            // session id shared by everything it starts.
            let shell_pid = child.id();

            unsafe {
                let f = libc::fcntl(master_raw, libc::F_GETFL);
                libc::fcntl(master_raw, libc::F_SETFL, f | libc::O_NONBLOCK);
            }
            let async_master =
                tokio::io::unix::AsyncFd::new(unsafe { std::fs::File::from_raw_fd(master_raw) })?;

            let (cmd_tx, cmd_rx) = mpsc::channel::<PtyCmd>(64);
            let (out_tx, _) = broadcast::channel::<(u64, Vec<u8>)>(512);
            let (shut_tx, shut_rx) = oneshot::channel::<()>();
            let output = Arc::new(Mutex::new(replay::SessionOutput::new(rows, cols)));
            let (ports_tx, ports_rx) = watch::channel::<Vec<u16>>(Vec::new());
            let (control_tx, _) = broadcast::channel::<Message>(16);

            // Clone out_tx for the PTY task before moving the original into SessionMeta.
            let out_tx_task = out_tx.clone();

            sessions.lock().unwrap().insert(
                session_id.clone(),
                SessionMeta {
                    resume_token: random_token()?,
                    pty_cmd_tx: cmd_tx,
                    output_tx: out_tx,
                    output: output.clone(),
                    ports_rx,
                    control_tx,
                    shutdown_tx: Some(shut_tx),
                    detached_at: None,
                    started_at_unix: unix_now(),
                    detached_at_unix: None,
                    // Takeover channel + epoch are installed by the
                    // common attach path below, so Hello and Resume share
                    // one path for takeover semantics.
                    takeover_tx: None,
                    attach_epoch: 0,
                },
            );

            let sessions2 = sessions.clone();
            let sid2 = session_id.clone();
            tokio::spawn(pty_task(
                async_master,
                child,
                cmd_rx,
                out_tx_task,
                output,
                shut_rx,
                sessions2,
                sid2,
            ));

            tokio::spawn(watch_session_ports(
                sessions.clone(),
                session_id.clone(),
                shell_pid,
                ports_tx,
            ));
            println!("[session {session_id}] started");
            (session_id, 0, false, features)
        }

        // ── Reconnect ────────────────────────────────────────────────────────
        Message::Resume {
            session_id,
            resume_token,
            last_seq,
            features,
            ..
        } => {
            // Validate under the lock; never hold the guard across an await.
            //
            // We no longer reject a Resume for "session already attached".
            // Instead, the common attach block below always takes over —
            // signals the previous handler's oneshot and claims the
            // session. This makes reconnect after a transport drop
            // deterministic and bounded, instead of waiting for the old
            // handler (which may be blocked on output_rx.recv() with no
            // PTY activity) to notice the dead connection.
            let reject: Option<String> = {
                let locked = sessions.lock().unwrap();
                match locked.get(&session_id) {
                    None => Some("session not found".into()),
                    Some(meta) if meta.resume_token != resume_token => Some("invalid token".into()),
                    Some(_) => None,
                }
            }; // MutexGuard dropped here

            if let Some(reason) = reject {
                send_msg(
                    &mut send,
                    &Message::Close {
                        reason: reason.clone(),
                    },
                )
                .await
                .ok();
                anyhow::bail!("resume rejected: {reason}");
            }
            println!("[session {session_id}] resumed (client seq {last_seq})");
            // last_seq == 0 on a Resume means a new terminal attaching to an
            // existing session (resume picker / `onyx attach`): repaint once.
            (session_id, last_seq, last_seq == 0, features)
        }

        other => {
            send_msg(
                &mut send,
                &Message::Close {
                    reason: "expected Hello or Resume".into(),
                },
            )
            .await
            .ok();
            anyhow::bail!("unexpected first message: {other:?}");
        }
    };

    // Common attach path: signal the previous attach handler to exit
    // (forced takeover), install our takeover channel, bump the attach
    // epoch, and capture channel handles. After this block we own the
    // session's "currently attached" state until we either exit normally
    // (at which point we clear it if we are still current) or are
    // evicted by a newer attach (at which point we leave state alone).
    let (takeover_tx, mut takeover_rx) = oneshot::channel::<()>();
    let (mut output_rx, cmd_tx, resume_token, my_epoch, catch_up, mut sent_seq, output, mut ports_rx, mut control_rx) = {
        let mut locked = sessions.lock().unwrap();
        let meta = locked
            .get_mut(&session_id)
            .ok_or_else(|| anyhow::anyhow!("session disappeared before handshake"))?;

        // Evict the previous handler if one is attached.
        if let Some(old) = meta.takeover_tx.take() {
            let _ = old.send(());
            println!("[session {session_id}] reclaimed (evicted previous attacher)");
        }
        meta.takeover_tx = Some(takeover_tx);
        meta.attach_epoch = meta.attach_epoch.wrapping_add(1);
        meta.detached_at = None;
        meta.detached_at_unix = None;
        let epoch = meta.attach_epoch;

        // Compute catch-up and subscribe under the output lock: pty_task
        // appends + broadcasts under the same lock, so every chunk lands
        // either in the catch-up or on the subscription, never both/neither.
        let out = meta.output.lock().unwrap();
        let catch_up = out.catch_up(client_seq, fresh_terminal);
        let sent_seq = out.last_seq();
        let output_rx = meta.output_tx.subscribe();
        drop(out);

        (
            output_rx,
            meta.pty_cmd_tx.clone(),
            meta.resume_token.clone(),
            epoch,
            catch_up,
            sent_seq,
            meta.output.clone(),
            meta.ports_rx.clone(),
            meta.control_tx.subscribe(),
        )
    };
    let wants_ports = features & shared::FEATURE_PORTS != 0;
    let wants_open = features & shared::FEATURE_OPEN_URL != 0;

    send_msg(
        &mut send,
        &Message::Welcome {
            session_id: session_id.clone(),
            resume_token,
        },
    )
    .await?;

    match catch_up {
        replay::CatchUp::UpToDate => {}
        replay::CatchUp::Replay(data) | replay::CatchUp::Snapshot(data) => {
            send_msg(&mut send, &Message::Output { seq: sent_seq, data }).await?;
        }
    }
    if wants_ports {
        let ports = ports_rx.borrow_and_update().clone();
        if !ports.is_empty() {
            send_msg(&mut send, &Message::PortsUpdate { ports }).await?;
        }
    }

    // Client → PTY (runs in a separate task so we can drive the output loop here)
    let mut input_task = tokio::spawn(async move {
        loop {
            match recv_msg(&mut recv).await {
                Ok(Message::Input { data }) => {
                    if cmd_tx.send(PtyCmd::Input(data)).await.is_err() {
                        break;
                    }
                }
                Ok(Message::Resize { cols, rows }) => {
                    if cmd_tx.send(PtyCmd::Resize(cols, rows)).await.is_err() {
                        break;
                    }
                }
                Ok(Message::Close { .. }) | Err(_) => break,
                Ok(other) => eprintln!("[server] unexpected: {other:?}"),
            }
        }
    });

    // Three-way select: detect eviction by a newer attach, detect a dead
    // client stream (input_task exits as soon as recv_msg errors — faster
    // than waiting for the next PTY output to surface the failed send),
    // and drive PTY→client output. The old single-loop on output_rx.recv()
    // would hang forever on quiet shells after a transport drop; this
    // fixes the "stuck on session already attached" root cause.
    let exit_reason: &'static str = 'pump: loop {
        tokio::select! {
            biased;

            _ = &mut takeover_rx => {
                // Newer attach took over. Leave meta state alone — it is
                // now owned by the new handler. Tell the old client so it
                // exits instead of auto-reconnecting and stealing the
                // session back (two terminals would otherwise ping-pong).
                input_task.abort();
                send_msg(
                    &mut send,
                    &Message::Close {
                        reason: shared::CLOSE_TAKEN_OVER.into(),
                    },
                )
                .await
                .ok();
                send.finish_stream();
                println!(
                    "[session {session_id}] attach epoch {my_epoch} evicted by newer attach"
                );
                return Ok(());
            }

            res = &mut input_task => {
                // Client input stream closed — either a graceful Close or
                // a broken transport. Fall through to the detached path.
                let _ = res;
                break 'pump "client stream closed";
            }

            changed = ports_rx.changed(), if wants_ports => {
                if changed.is_err() {
                    continue;
                }
                let ports = ports_rx.borrow_and_update().clone();
                if send_msg(&mut send, &Message::PortsUpdate { ports }).await.is_err() {
                    break 'pump "send to client failed";
                }
            }

            ctrl = control_rx.recv(), if wants_open => {
                if let Ok(msg) = ctrl {
                    if send_msg(&mut send, &msg).await.is_err() {
                        break 'pump "send to client failed";
                    }
                }
            }

            msg = output_rx.recv() => {
                match msg {
                    Ok((seq, data)) => {
                        // Already delivered as part of the catch-up.
                        if seq <= sent_seq {
                            continue;
                        }
                        sent_seq = seq;
                        if send_msg(&mut send, &Message::Output { seq, data })
                            .await
                            .is_err()
                        {
                            break 'pump "send to client failed";
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => {
                        // Shell exited; pty_task already removed the
                        // session. Nothing to mark as detached.
                        send_msg(
                            &mut send,
                            &Message::Close {
                                reason: "shell exited".into(),
                            },
                        )
                        .await
                        .ok();
                        send.finish_stream();
                        input_task.abort();
                        return Ok(());
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        // Client fell behind the broadcast channel. Recover
                        // the dropped chunks from the replay ring instead of
                        // silently losing output.
                        let (data, seq) = {
                            let out = output.lock().unwrap();
                            let seq = out.last_seq();
                            match out.catch_up(sent_seq, false) {
                                replay::CatchUp::UpToDate => (None, seq),
                                replay::CatchUp::Replay(d) | replay::CatchUp::Snapshot(d) => {
                                    (Some(d), seq)
                                }
                            }
                        };
                        if let Some(data) = data {
                            sent_seq = seq;
                            if send_msg(&mut send, &Message::Output { seq, data })
                                .await
                                .is_err()
                            {
                                break 'pump "send to client failed";
                            }
                        }
                    }
                }
            }
        }
    };

    // Client disconnected. Only update meta if we are still the current
    // attacher — otherwise a newer handler already owns the state and we
    // would race-overwrite it.
    input_task.abort();
    {
        let mut locked = sessions.lock().unwrap();
        if let Some(meta) = locked.get_mut(&session_id) {
            if meta.attach_epoch == my_epoch {
                meta.detached_at = Some(Instant::now());
                meta.detached_at_unix = Some(unix_now());
                meta.takeover_tx = None;
                let hrs = DETACHED_SESSION_TTL.as_secs() / 3600;
                println!(
                    "[session {session_id}] detached (retention {hrs}h, reason: {exit_reason})"
                );
            } else {
                println!(
                    "[session {session_id}] epoch {my_epoch} retired ({exit_reason}; current epoch {})",
                    meta.attach_epoch
                );
            }
        }
    }
    send.finish_stream();
    Ok(())
}

/// Poll the session's listening ports every 2s while the session exists and
/// publish changes. Cheap: a /proc walk filtered by session id.
async fn watch_session_ports(
    sessions: Sessions,
    session_id: String,
    shell_pid: u32,
    ports_tx: watch::Sender<Vec<u16>>,
) {
    let mut ticker = tokio::time::interval(Duration::from_secs(2));
    loop {
        ticker.tick().await;
        if !sessions.lock().unwrap().contains_key(&session_id) {
            break;
        }
        let ports: Vec<u16> =
            tokio::task::spawn_blocking(move || ports::session_listening_ports(shell_pid))
                .await
                .map(|set| set.into_iter().collect())
                .unwrap_or_default();
        ports_tx.send_if_modified(|current| {
            if *current != ports {
                *current = ports;
                true
            } else {
                false
            }
        });
    }
}

// ---------------------------------------------------------------------------
// GC task — reaps sessions detached past their retention window.
//
// Only sessions with a set `detached_at` are ever considered. Healthy
// attached sessions are never touched.
// ---------------------------------------------------------------------------

async fn gc_task(sessions: Sessions, proxy_sessions: ProxySessions, jobs: Jobs) {
    loop {
        tokio::time::sleep(GC_INTERVAL).await;
        let now = Instant::now();
        {
            let mut locked = sessions.lock().unwrap();
            let expired: Vec<String> = locked
                .iter()
                .filter_map(|(id, meta)| {
                    meta.detached_at
                        .filter(|&t| now.duration_since(t) >= DETACHED_SESSION_TTL)
                        .map(|_| id.clone())
                })
                .collect();
            for id in &expired {
                if let Some(mut meta) = locked.remove(id) {
                    if let Some(tx) = meta.shutdown_tx.take() {
                        let _ = tx.send(());
                    }
                    println!("[session {id}] expired");
                }
            }
        }

        let expired_proxy: Vec<String> = {
            let locked = proxy_sessions.lock().unwrap();
            locked
                .iter()
                .filter_map(|(id, meta)| {
                    meta.detached_at
                        .filter(|&t| now.duration_since(t) >= DETACHED_PROXY_TTL)
                        .map(|_| id.clone())
                })
                .collect()
        };
        for id in &expired_proxy {
            if let Some(meta) = proxy_sessions.lock().unwrap().remove(id) {
                let _ = meta.shutdown_tx.send(true);
                println!("[proxy {id}] grace expired");
            }
        }

        // Finished exec jobs stay around for FINISHED_JOB_TTL so `onyx
        // logs` / `onyx jobs` can still see them. Running jobs are never
        // reaped here; they leave the registry when the child exits.
        let expired_jobs: Vec<String> = {
            let locked = jobs.lock().unwrap();
            locked
                .iter()
                .filter_map(|(id, meta)| {
                    meta.finished_at
                        .filter(|&t| now.duration_since(t) >= FINISHED_JOB_TTL)
                        .map(|_| id.clone())
                })
                .collect()
        };
        for id in &expired_jobs {
            if let Some(meta) = jobs.lock().unwrap().remove(id) {
                drop(meta.shutdown_tx);
                println!("[job {id}] expired (retention 1h)");
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Connection handler
// ---------------------------------------------------------------------------

async fn handle_connection(
    incoming: quinn::Incoming,
    sessions: Sessions,
    proxy_sessions: ProxySessions,
    jobs: Jobs,
    auth_token: Arc<String>,
) -> Result<()> {
    let remote = incoming.remote_address();
    println!("[server] incoming from {remote} (pre-handshake)");

    let connecting = incoming.accept().context("accept")?;
    let conn = connecting
        .await
        .map_err(|e| {
            eprintln!("[server] handshake FAILED from {remote}: {e:#}");
            e
        })
        .context("handshake")?;
    println!("[server] handshake OK   from {remote}");

    loop {
        match conn.accept_bi().await {
            Ok((send, recv)) => {
                let s = sessions.clone();
                let p = proxy_sessions.clone();
                let j = jobs.clone();
                let token = auth_token.clone();
                tokio::spawn(async move {
                    if let Err(e) = handle_stream(send, recv, s, p, j, token).await {
                        eprintln!("[server] stream error: {e:#}");
                    }
                });
            }
            Err(e) => {
                println!("[server] connection from {remote} closed: {e}");
                break;
            }
        }
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Local socket + SSH bridge transport
// ---------------------------------------------------------------------------
//
// When UDP is blocked (corporate networks, some countries), QUIC can't reach
// the server. The client then runs `onyx-server bridge` over its existing SSH
// access; the bridge pipes stdin/stdout to this local socket, which speaks
// the same message protocol as a QUIC stream. Sessions live in this server,
// not in the SSH connection, so they survive SSH drops exactly like QUIC
// drops: the client reconnects and resumes with replay.

fn local_socket_path() -> std::path::PathBuf {
    onyx_data_dir().join("onyx.sock")
}

async fn handle_local_stream(
    stream: tokio::net::UnixStream,
    sessions: Sessions,
    auth_token: Arc<String>,
) -> Result<()> {
    let (mut recv, mut send) = stream.into_split();
    let first = recv_msg(&mut recv).await.context("reading first message")?;
    if !message_auth_token_matches(&first, auth_token.as_str()) {
        reject_unauthorized(send).await?;
        anyhow::bail!("unauthorized local stream");
    }
    match first {
        Message::SessionsList { .. } => handle_sessions_list(send, sessions).await,
        msg @ (Message::Hello { .. } | Message::Resume { .. }) => {
            run_session(send, recv, sessions, msg).await
        }
        Message::OpenUrlRequest { session_id, url, .. } => {
            let delivered = {
                let locked = sessions.lock().unwrap();
                match locked.get(&session_id) {
                    Some(meta) if meta.detached_at.is_none() => meta
                        .control_tx
                        .send(Message::OpenUrl { url: url.clone() })
                        .is_ok(),
                    _ => false,
                }
            };
            let reason = if delivered { "ok" } else { "no client attached" };
            send_msg(&mut send, &Message::Close { reason: reason.into() }).await.ok();
            Ok(())
        }
        Message::GuardSessionRequest { spec, .. } => handle_guard_session(send, recv, spec).await,
        msg @ (Message::SecretSet { .. } | Message::SecretRemove { .. } | Message::SecretsList { .. }) => {
            if let Some(reply) = secret_reply(&msg) {
                send_msg(&mut send, &reply).await.ok();
            }
            Ok(())
        }
        _ => {
            send_msg(
                &mut send,
                &Message::Close {
                    reason: "not supported over the SSH bridge".into(),
                },
            )
            .await
            .ok();
            Ok(())
        }
    }
}

fn spawn_local_listener(sessions: Sessions, auth_token: Arc<String>) {
    use std::os::unix::fs::PermissionsExt;
    let path = local_socket_path();
    let _ = std::fs::remove_file(&path);
    let listener = match tokio::net::UnixListener::bind(&path) {
        Ok(l) => l,
        Err(e) => {
            eprintln!("[server] local socket disabled ({}): {e}", path.display());
            return;
        }
    };
    let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
    println!("[server] local socket   {}", path.display());
    tokio::spawn(async move {
        loop {
            match listener.accept().await {
                Ok((stream, _)) => {
                    let s = sessions.clone();
                    let t = auth_token.clone();
                    tokio::spawn(async move {
                        if let Err(e) = handle_local_stream(stream, s, t).await {
                            eprintln!("[server] bridge stream error: {e:#}");
                        }
                    });
                }
                Err(e) => {
                    eprintln!("[server] local accept error: {e}");
                    tokio::time::sleep(Duration::from_millis(200)).await;
                }
            }
        }
    });
}

// ── onyx-guard: guard any command run directly on this machine ──────────
//
// `onyx-guard claude` works from any shell (plain ssh, T3, an IDE terminal).
// The wrapper asks this server for a guard over the local socket, confines
// itself with Landlock (network and files) and execs the command. The guard
// lives until the socket closes, i.e. until the command and its children
// exit. Secrets come from `onyx secret add`, kept in server memory only.

fn guard_log_path() -> std::path::PathBuf {
    onyx_data_dir().join("guard.log")
}

async fn handle_guard_session(
    mut send: tokio::net::unix::OwnedWriteHalf,
    mut recv: tokio::net::unix::OwnedReadHalf,
    spec: shared::GuardSessionSpec,
) -> Result<()> {
    let id = new_job_id()?;
    let dir = onyx_data_dir().join("guard").join(format!("cmd-{id}"));
    let mut allow: Vec<String> = shared::agent_hosts(&spec.agent)
        .iter()
        .map(|h| h.to_string())
        .collect();
    allow.extend(spec.allow_hosts.iter().map(|h| h.trim().to_ascii_lowercase()));
    allow.dedup();
    let gspec = guard::with_vault(shared::GuardSpec {
        allow_hosts: allow,
        allow_ports: spec.allow_ports.clone(),
        ..Default::default()
    });
    let (tx, mut rx) = mpsc::unbounded_channel::<String>();
    let g = match guard::Guard::start(gspec, &dir, tx).await {
        Ok(g) => g,
        Err(e) => {
            send_msg(&mut send, &Message::Close { reason: format!("{e:#}") }).await.ok();
            return Ok(());
        }
    };
    let tag = format!("{} {}", spec.agent, &id[..id.len().min(8)]);
    let log_tag = tag.clone();
    tokio::spawn(async move {
        while let Some(line) = rx.recv().await {
            guard_log(&log_tag, line.trim_start_matches("[onyx guard] "));
        }
    });
    let session = shared::GuardSession {
        env: g.env.clone(),
        banner: g.banner.clone(),
        ports: g.ports.clone(),
        secret_names: g.secret_names.clone(),
        guard_dir: g.dir.display().to_string(),
    };
    send_msg(&mut send, &Message::GuardSessionReady { session }).await?;
    // Hold the guard until every process sharing the socket has exited. The
    // wrapper asks for a report when its command exits. The command holds
    // the socket too, so frames are size-capped and anything odd just ends
    // the conversation (the guard still lives until EOF).
    loop {
        let mut len = [0u8; 4];
        if recv.read_exact(&mut len).await.is_err() {
            break;
        }
        let n = u32::from_le_bytes(len) as usize;
        let mut buf = vec![0u8; n];
        if n > 4096 || recv.read_exact(&mut buf).await.is_err() {
            let mut sink = [0u8; 256];
            while matches!(recv.read(&mut sink).await, Ok(n) if n > 0) {}
            break;
        }
        if let Ok(Message::GuardReportRequest) = shared::decode(&buf) {
            send_msg(&mut send, &Message::GuardReport { hosts: g.report() }).await.ok();
        }
    }
    let hosts = g.report();
    let blocked: u32 = hosts.iter().filter(|h| !h.allowed).map(|h| h.count).sum();
    let allowed: u32 = hosts.iter().filter(|h| h.allowed).map(|h| h.count).sum();
    guard_log(&tag, &format!("ended · {allowed} connections allowed · {blocked} blocked\n"));
    drop(g);
    Ok(())
}

/// Append one line to guard.log, as `HH:MM:SSZ [agent id] line`.
fn guard_log(tag: &str, line: &str) {
    use std::io::Write;
    let secs = unix_now() % 86400;
    let stamp = format!("{:02}:{:02}:{:02}Z", secs / 3600, secs / 60 % 60, secs % 60);
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(guard_log_path()) {
        let _ = f.write_all(format!("{stamp} [{tag}] {line}").as_bytes());
    }
}

const GUARD_USAGE: &str = "usage: onyx-guard [--allow <host>] [--allow-port <n>] [--allow-path <dir>] [--no-receipt] [--] <command> [args...]

Runs <command> with Onyx Guard: it sees placeholders for the secrets stored
with `onyx secret add <host> NAME` (from your machine), reaches only its own
API and hosts you allow, can't read ~/.ssh and other credentials, and can
write only in the current project directory, temp dirs and caches.
When it exits you get a receipt: hosts reached, hosts blocked, where each
secret was used. Guard activity is also logged to ~/.local/share/onyx/guard.log.

  --allow <host>      also allow this host (*.example.com for subdomains)
  --allow-port <n>    allow direct TCP connections to port n (e.g. a local DB)
  --allow-path <dir>  also allow writes under <dir>
  --no-receipt        don't print the summary when the command exits";

/// `onyx-guard [flags] <command>`: confine this process and exec `command`.
fn run_guard_wrapper(args: Vec<String>) -> Result<()> {
    use std::io::{Read, Write};
    use std::os::unix::io::AsRawFd;
    use std::os::unix::process::CommandExt;

    let mut spec = shared::GuardSessionSpec::default();
    let mut allow_paths: Vec<String> = Vec::new();
    let mut receipt = true;
    let mut command: Vec<String> = Vec::new();
    let mut it = args.into_iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--allow" => spec.allow_hosts.push(it.next().context("--allow requires a host")?),
            "--allow-port" => {
                let raw = it.next().context("--allow-port requires a port")?;
                let port = raw.parse::<u16>().ok().filter(|p| *p > 0);
                spec.allow_ports.push(port.with_context(|| format!("--allow-port: invalid port '{raw}'"))?);
            }
            "--allow-path" => allow_paths.push(it.next().context("--allow-path requires a directory")?),
            "--no-receipt" => receipt = false,
            "-h" | "--help" => {
                println!("{GUARD_USAGE}");
                return Ok(());
            }
            "--" => {
                command.extend(it.by_ref());
                break;
            }
            other if other.starts_with('-') => anyhow::bail!("onyx-guard: unknown flag {other}\n\n{GUARD_USAGE}"),
            _ => {
                command.push(a);
                command.extend(it.by_ref());
                break;
            }
        }
    }
    if command.is_empty() {
        anyhow::bail!("{GUARD_USAGE}");
    }
    if std::env::var_os("ONYX_GUARD").is_some() {
        anyhow::bail!("onyx-guard: already running under Onyx Guard");
    }
    let agent = std::path::Path::new(&command[0])
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    spec.agent = agent.clone();

    let token = std::fs::read_to_string(onyx_data_dir().join("server.auth_token"))
        .context("onyx-server has never run here (connect once with `onyx <host>`)")?
        .trim()
        .to_string();
    let mut sock = std::os::unix::net::UnixStream::connect(local_socket_path())
        .context("onyx-server is not running here (connect once with `onyx <host>` to start it)")?;
    let payload = shared::encode(&Message::GuardSessionRequest {
        auth_token: token,
        spec,
    })?;
    sock.write_all(&(payload.len() as u32).to_le_bytes())?;
    sock.write_all(&payload)?;
    let mut len = [0u8; 4];
    sock.read_exact(&mut len)?;
    let mut buf = vec![0u8; u32::from_le_bytes(len) as usize];
    sock.read_exact(&mut buf)?;
    let session = match shared::decode(&buf)? {
        Message::GuardSessionReady { session } => session,
        Message::Close { reason } => anyhow::bail!("onyx-guard: {reason}"),
        other => anyhow::bail!("onyx-guard: unexpected reply {other:?}"),
    };
    // The command inherits the socket; the server ends the guard when the
    // last process holding it exits.
    unsafe {
        let fd = sock.as_raw_fd();
        libc::fcntl(fd, libc::F_SETFD, libc::fcntl(fd, libc::F_GETFD) & !libc::FD_CLOEXEC);
    }

    let cwd = std::env::current_dir().unwrap_or_else(|_| "/".into());
    let plan = guard::sandbox_plan(
        &session.ports,
        &session.secret_names,
        std::path::Path::new(&session.guard_dir),
        &agent,
        &cwd,
        &allow_paths,
    );
    let rs = sandbox::build(&plan);
    let mut banner = session.banner.clone();
    banner.push_str(&sandbox::Ruleset::describe(rs.as_ref(), &plan));
    if session.secret_names.is_empty() {
        banner.push_str(" · no secrets stored (from your machine: onyx secret add <host> NAME)");
    }
    banner.push_str(" · log: ~/.local/share/onyx/guard.log");
    eprintln!("{banner}");
    if let Some(rs) = &rs {
        sandbox::apply(rs.fd).context("onyx-guard: applying Landlock")?;
    }
    let mut cmd = std::process::Command::new(&command[0]);
    cmd.args(&command[1..]).envs(session.env);
    if !receipt {
        let err = cmd.exec();
        anyhow::bail!("onyx-guard: {}: {err}", command[0]);
    }

    // Stay around (confined too) to print the receipt when the command exits.
    let started = std::time::Instant::now();
    let mut child = cmd.spawn().with_context(|| format!("onyx-guard: {}", command[0]))?;
    static CHILD: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);
    extern "C" fn forward(sig: libc::c_int) {
        let pid = CHILD.load(std::sync::atomic::Ordering::Relaxed);
        if pid > 0 {
            unsafe { libc::kill(pid, sig) };
        }
    }
    CHILD.store(child.id() as i32, std::sync::atomic::Ordering::Relaxed);
    // Like `time`: the terminal already sends ^C/^\ to the command; a TERM
    // or HUP aimed at us is passed on.
    unsafe {
        libc::signal(libc::SIGINT, libc::SIG_IGN);
        libc::signal(libc::SIGQUIT, libc::SIG_IGN);
        libc::signal(libc::SIGTERM, forward as *const () as libc::sighandler_t);
        libc::signal(libc::SIGHUP, forward as *const () as libc::sighandler_t);
    }
    let status = child.wait()?;

    let request = shared::encode(&Message::GuardReportRequest)?;
    sock.write_all(&(request.len() as u32).to_le_bytes())?;
    sock.write_all(&request)?;
    sock.read_exact(&mut len)?;
    let mut buf = vec![0u8; (u32::from_le_bytes(len) as usize).min(1 << 20)];
    sock.read_exact(&mut buf)?;
    if let Message::GuardReport { hosts } = shared::decode(&buf)? {
        let color = unsafe { libc::isatty(2) } == 1;
        let notes = sandbox::receipt_notes(rs.as_ref(), &plan);
        eprint!("\n{}", guard::receipt(&agent, started.elapsed(), &hosts, &notes, color));
    }
    use std::os::unix::process::ExitStatusExt;
    std::process::exit(status.code().unwrap_or_else(|| 128 + status.signal().unwrap_or(0)))
}

/// Make `onyx-guard` available: in onyx's shim dir, and in ~/.local/bin
/// (on PATH in most login shells) unless something else already uses it.
fn install_guard_command() {
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let ours = |p: &std::path::Path| match std::fs::read_link(p) {
        Ok(t) => t == exe || t.starts_with(onyx_data_dir()) || t.to_string_lossy().contains("onyx-server"),
        Err(_) => false,
    };
    let home = std::path::PathBuf::from(std::env::var("HOME").unwrap_or_default());
    for dir in [onyx_data_dir().join("bin"), home.join(".local/bin")] {
        if std::fs::create_dir_all(&dir).is_err() {
            continue;
        }
        let link = dir.join("onyx-guard");
        if link.symlink_metadata().is_ok() {
            if !ours(&link) {
                continue;
            }
            if std::fs::read_link(&link).ok().as_deref() == Some(exe.as_path()) {
                continue;
            }
            let _ = std::fs::remove_file(&link);
        }
        let _ = std::os::unix::fs::symlink(&exe, &link);
    }
}

/// Install `<data_dir>/bin/xdg-open`, which session shells find first on
/// PATH (and via $BROWSER). It forwards URLs to `onyx-server open`.
fn install_open_shim() {
    use std::os::unix::fs::PermissionsExt;
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let dir = onyx_data_dir().join("bin");
    if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    let script = format!(
        "#!/bin/sh\n# Installed by onyx-server: opens URLs on the machine you connected from.\nexec '{}' open \"$@\"\n",
        exe.display().to_string().replace('\'', "'\\''")
    );
    let path = dir.join("xdg-open");
    if std::fs::write(&path, script).is_ok() {
        let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755));
    }
}

/// `onyx-server open <url>`: ask the client attached to this session
/// ($ONYX_SESSION) to open the URL locally. Falls back to printing it.
async fn run_open(args: Vec<String>) -> Result<()> {
    let url = args.into_iter().find(|a| !a.starts_with('-')).unwrap_or_default();
    let printable = || eprintln!("[onyx] open this URL on your machine: {url}");
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        printable();
        return Ok(());
    }
    let session_id = std::env::var("ONYX_SESSION").unwrap_or_default();
    let token = std::fs::read_to_string(onyx_data_dir().join("server.auth_token"))
        .unwrap_or_default()
        .trim()
        .to_string();
    let result = async {
        let stream = tokio::net::UnixStream::connect(local_socket_path()).await?;
        let (mut r, mut w) = stream.into_split();
        send_msg(
            &mut w,
            &Message::OpenUrlRequest {
                auth_token: token,
                session_id,
                url: url.clone(),
            },
        )
        .await?;
        anyhow::Ok(recv_msg(&mut r).await?)
    }
    .await;
    match result {
        // Silent on success, like xdg-open; the client shows a notice.
        Ok(Message::Close { reason }) if reason == "ok" => {}
        _ => printable(),
    }
    Ok(())
}

/// `onyx-server bridge`: pipe stdin/stdout to the running server's local
/// socket. Run by the client over SSH when QUIC is unreachable.
async fn run_bridge() -> Result<()> {
    let sock = tokio::net::UnixStream::connect(local_socket_path())
        .await
        .context("connecting to the local onyx-server socket (is onyx-server running?)")?;
    let (mut sock_r, mut sock_w) = sock.into_split();
    // Client → server. On EOF, half-close so the server still gets to send
    // its reply (e.g. a sessions list) before the socket closes.
    tokio::spawn(async move {
        let mut stdin = tokio::io::stdin();
        let mut buf = vec![0u8; 16 * 1024];
        loop {
            match stdin.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if sock_w.write_all(&buf[..n]).await.is_err() {
                        break;
                    }
                }
            }
        }
        let _ = sock_w.shutdown().await;
    });
    let down = async move {
        let mut stdout = tokio::io::stdout();
        let mut buf = vec![0u8; 16 * 1024];
        loop {
            match sock_r.read(&mut buf).await {
                Ok(0) | Err(_) => break,
                Ok(n) => {
                    if stdout.write_all(&buf[..n]).await.is_err() || stdout.flush().await.is_err() {
                        break;
                    }
                }
            }
        }
    };
    // Server → client decides the bridge's lifetime.
    down.await;
    // stdin's blocking reader would otherwise hold runtime shutdown.
    std::process::exit(0);
}

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

#[tokio::main]
async fn main() -> Result<()> {
    let argv0 = std::env::args().next().unwrap_or_default();
    if argv0.rsplit('/').next() == Some("onyx-guard") {
        return run_guard_wrapper(std::env::args().skip(1).collect());
    }
    match std::env::args().nth(1).as_deref() {
        Some("guard") => return run_guard_wrapper(std::env::args().skip(2).collect()),
        Some("bridge") => return run_bridge().await,
        Some("open") => return run_open(std::env::args().skip(2).collect()).await,
        _ => {}
    }

    rustls::crypto::ring::default_provider()
        .install_default()
        .ok();

    let sessions: Sessions = Arc::new(Mutex::new(HashMap::new()));
    let proxy_sessions: ProxySessions = Arc::new(Mutex::new(HashMap::new()));
    let jobs: Jobs = Arc::new(Mutex::new(HashMap::new()));
    tokio::spawn(gc_task(
        sessions.clone(),
        proxy_sessions.clone(),
        jobs.clone(),
    ));

    let quic_port: u16 = {
        let mut args = std::env::args().skip(1);
        let mut port = None;
        while let Some(a) = args.next() {
            if a == "--port" {
                port = args.next().and_then(|v| v.parse::<u16>().ok());
            }
        }
        port.or_else(|| {
            std::env::var("ONYX_PORT")
                .ok()
                .and_then(|v| v.trim().parse::<u16>().ok())
        })
        .unwrap_or(DEFAULT_PORT)
    };
    let addr: SocketAddr = format!("0.0.0.0:{quic_port}").parse()?;
    let (server_cfg, fingerprint, auth_token) = make_server_config()?;
    // Durable job records survive restarts (make_server_config ensured the dir).
    // Best-effort: a failure here disables persistence but never blocks serving.
    db::init(&onyx_data_dir().join("jobs.db"));
    db::recover_interrupted(unix_now());
    let auth_token = Arc::new(auth_token);
    spawn_local_listener(sessions.clone(), auth_token.clone());
    install_open_shim();
    install_guard_command();
    let endpoint = Endpoint::server(server_cfg, addr)?;
    let bound = endpoint.local_addr()?;
    println!("[server] listening on {bound}  (ALPN: onyx)");
    println!("[server] fingerprint  {fingerprint}");

    while let Some(incoming) = endpoint.accept().await {
        let s = sessions.clone();
        let p = proxy_sessions.clone();
        let j = jobs.clone();
        let token = auth_token.clone();
        tokio::spawn(async move {
            if let Err(e) = handle_connection(incoming, s, p, j, token).await {
                eprintln!("[server] connection error: {e:#}");
            }
        });
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Unit tests for the job ring buffer
// ---------------------------------------------------------------------------
//
// These exercise the pure-logic pieces of the exec layer without spawning a
// process or opening a QUIC connection. The ring-buffer invariants are the
// ones most likely to regress silently (gap reporting depends on them).

#[cfg(test)]
mod job_tests {
    use super::*;

    #[test]
    fn stream_auth_rejects_missing_or_wrong_token() {
        let expected = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let missing = Message::JobsList {
            auth_token: String::new(),
        };
        let wrong = Message::JobsList {
            auth_token: "bad".into(),
        };
        let right = Message::JobsList {
            auth_token: expected.into(),
        };

        assert!(!message_auth_token_matches(&missing, expected));
        assert!(!message_auth_token_matches(&wrong, expected));
        assert!(message_auth_token_matches(&right, expected));
    }

    fn mk_meta() -> JobMeta {
        let (tx, _rx) = watch::channel(0u64);
        let (shut_tx, _shut_rx) = oneshot::channel();
        JobMeta {
            job_id: "job_test".into(),
            command: vec!["true".into()],
            command_display: "true".into(),
            status: JobStatus::Running,
            started_at: Instant::now(),
            started_at_unix: 0,
            finished_at: None,
            finished_at_unix: None,
            exit_code: None,
            buffer: VecDeque::new(),
            buffer_bytes: 0,
            oldest_seq: 0,
            last_seq: 0,
            version_tx: tx,
            attach_count: 0,
            shutdown_tx: Some(shut_tx),
            timed_out: false,
        }
    }

    #[test]
    fn seqs_are_monotonic_and_oldest_seq_tracks_first_chunk() {
        let mut m = mk_meta();
        job_push_chunk(&mut m, StdStream::Stdout, b"hello".to_vec());
        job_push_chunk(&mut m, StdStream::Stderr, b"world".to_vec());
        assert_eq!(m.last_seq, 2);
        assert_eq!(m.oldest_seq, 1);
        assert_eq!(m.buffer.len(), 2);
        assert_eq!(m.buffer_bytes, 10);
    }

    #[test]
    fn buffer_evicts_oldest_when_cap_exceeded_and_reports_gap() {
        let mut m = mk_meta();
        // Push chunks just under the cap, then push one that forces eviction.
        let chunk_size = 1024 * 1024; // 1 MiB
        for _ in 0..4 {
            job_push_chunk(&mut m, StdStream::Stdout, vec![0u8; chunk_size]);
        }
        assert_eq!(m.last_seq, 4);
        assert_eq!(m.oldest_seq, 1);
        // Next push triggers at least one eviction.
        job_push_chunk(&mut m, StdStream::Stdout, vec![0u8; chunk_size]);
        assert_eq!(m.last_seq, 5);
        assert!(
            m.oldest_seq > 1,
            "expected gap after cap-triggered eviction, oldest_seq={}",
            m.oldest_seq
        );
        assert!(
            m.buffer_bytes <= JOB_BUFFER_CAP_BYTES,
            "buffer_bytes exceeds cap: {}",
            m.buffer_bytes
        );
    }

    #[test]
    fn version_watch_bumps_on_every_push() {
        let mut m = mk_meta();
        let mut rx = m.version_tx.subscribe();
        assert_eq!(*rx.borrow_and_update(), 0);
        job_push_chunk(&mut m, StdStream::Stdout, b"a".to_vec());
        assert_eq!(*rx.borrow_and_update(), 1);
        job_push_chunk(&mut m, StdStream::Stdout, b"b".to_vec());
        assert_eq!(*rx.borrow_and_update(), 2);
    }

    #[test]
    fn evict_oldest_finished_prefers_finished_jobs() {
        let mut map: HashMap<String, JobMeta> = HashMap::new();
        // Running job, should NOT be evicted.
        let mut r = mk_meta();
        r.job_id = "job_running".into();
        map.insert(r.job_id.clone(), r);
        // Finished job, should be evicted when at cap.
        let mut f = mk_meta();
        f.job_id = "job_finished".into();
        f.status = JobStatus::Succeeded;
        f.finished_at = Some(Instant::now());
        map.insert(f.job_id.clone(), f);

        // Not at cap: no-op, returns true.
        assert!(evict_oldest_finished(&mut map));
        assert_eq!(map.len(), 2);

        // Fake cap by adding placeholders so the map is full. Fast path
        // through the cap check works off `len() < JOB_REGISTRY_CAP`.
        for i in 0..(JOB_REGISTRY_CAP - 2) {
            let mut m = mk_meta();
            m.job_id = format!("job_filler_{i}");
            m.status = JobStatus::Succeeded;
            m.finished_at = Some(Instant::now());
            map.insert(m.job_id.clone(), m);
        }
        assert_eq!(map.len(), JOB_REGISTRY_CAP);
        assert!(evict_oldest_finished(&mut map));
        assert!(map.len() < JOB_REGISTRY_CAP);
        assert!(map.contains_key("job_running"));
    }
}

#[cfg(test)]
mod session_takeover_tests {
    //! Pure-logic tests for the forced-takeover handshake on SessionMeta.
    //! No real QUIC, no real PTY — these exercise the epoch / takeover_tx
    //! state transitions under the mutex, which is where the
    //! "stuck on session already attached" bug lived.
    use super::*;

    fn mk_session() -> SessionMeta {
        // The channels themselves are not exercised by these tests; we
        // only care about takeover_tx / attach_epoch / detached_at state.
        let (pty_tx, _pty_rx) = mpsc::channel::<PtyCmd>(1);
        let (out_tx, _out_rx) = broadcast::channel::<(u64, Vec<u8>)>(1);
        let (shut_tx, _shut_rx) = oneshot::channel::<()>();
        SessionMeta {
            resume_token: "tok".into(),
            pty_cmd_tx: pty_tx,
            output_tx: out_tx,
            output: Arc::new(Mutex::new(replay::SessionOutput::new(24, 80))),
            ports_rx: watch::channel(Vec::new()).1,
            control_tx: broadcast::channel(1).0,
            shutdown_tx: Some(shut_tx),
            detached_at: Some(Instant::now()),
            started_at_unix: 0,
            detached_at_unix: Some(0),
            takeover_tx: None,
            attach_epoch: 0,
        }
    }

    /// Simulates one run_session attach: evict previous takeover (if any),
    /// install our own, bump epoch, clear detached_at. Returns our epoch
    /// and the previous takeover_tx so the test can verify delivery.
    fn do_attach(meta: &mut SessionMeta) -> (u64, oneshot::Receiver<()>) {
        let (tx, rx) = oneshot::channel::<()>();
        let evicted = meta.takeover_tx.take();
        if let Some(evicted) = evicted {
            let _ = evicted.send(());
        }
        meta.takeover_tx = Some(tx);
        meta.attach_epoch = meta.attach_epoch.wrapping_add(1);
        meta.detached_at = None;
        meta.detached_at_unix = None;
        (meta.attach_epoch, rx)
    }

    #[test]
    fn second_attach_signals_first_via_takeover_channel() {
        let mut meta = mk_session();
        let (epoch_a, mut rx_a) = do_attach(&mut meta);
        assert_eq!(epoch_a, 1);
        assert!(meta.detached_at.is_none());
        // rx_a not yet fired.
        assert!(rx_a.try_recv().is_err());

        let (epoch_b, _rx_b) = do_attach(&mut meta);
        assert_eq!(epoch_b, 2);
        // The previous attacher should now observe a takeover signal —
        // exactly the wake-up that rescues the old run_session's
        // blocked output_rx.recv() and lets it exit cleanly.
        assert!(rx_a.try_recv().is_ok());
    }

    #[test]
    fn old_attacher_exit_respects_epoch_and_leaves_newer_state_alone() {
        let mut meta = mk_session();
        let (epoch_a, _rx_a) = do_attach(&mut meta);
        let (epoch_b, _rx_b) = do_attach(&mut meta);
        assert_ne!(epoch_a, epoch_b);

        // Old attacher (epoch_a) now trying to mark detached must find
        // that it's no longer current and leave state alone. Simulate the
        // epoch check from run_session's exit path:
        if meta.attach_epoch == epoch_a {
            panic!("old attacher should not still be current");
        }
        // Takeover is owned by the newer attacher; detached_at stays None.
        assert!(meta.takeover_tx.is_some());
        assert!(meta.detached_at.is_none());
    }

    #[test]
    fn epoch_wraps_monotonically_and_never_collides_in_practice() {
        // We use wrapping_add to avoid panic on overflow — even at one
        // attach/s this would take 500 billion years to roll over, so a
        // real collision is astronomically unlikely, but it's worth
        // locking in the shape of the counter anyway.
        let mut meta = mk_session();
        meta.attach_epoch = u64::MAX - 1;
        let (e0, _) = do_attach(&mut meta);
        let (e1, _) = do_attach(&mut meta);
        let (e2, _) = do_attach(&mut meta);
        assert_eq!(e0, u64::MAX);
        assert_eq!(e1, 0);
        assert_eq!(e2, 1);
    }
}

#[cfg(test)]
mod detached_summaries_tests {
    //! Pure-logic tests for the resume-picker's session listing.
    use super::*;

    fn mk(detached_at_unix: Option<u64>, started_at_unix: u64) -> SessionMeta {
        let (pty_tx, _pty_rx) = mpsc::channel::<PtyCmd>(1);
        let (out_tx, _out_rx) = broadcast::channel::<(u64, Vec<u8>)>(1);
        let (shut_tx, _shut_rx) = oneshot::channel::<()>();
        SessionMeta {
            resume_token: "tok".into(),
            pty_cmd_tx: pty_tx,
            output_tx: out_tx,
            output: Arc::new(Mutex::new(replay::SessionOutput::new(24, 80))),
            ports_rx: watch::channel(Vec::new()).1,
            control_tx: broadcast::channel(1).0,
            shutdown_tx: Some(shut_tx),
            detached_at: detached_at_unix.map(|_| Instant::now()),
            started_at_unix,
            detached_at_unix,
            takeover_tx: None,
            attach_epoch: 0,
        }
    }

    #[test]
    fn empty_map_yields_empty_list() {
        assert!(detached_summaries(&HashMap::new()).is_empty());
    }

    #[test]
    fn lists_detached_newest_first_then_attached() {
        let mut sessions = HashMap::new();
        sessions.insert("attached".to_string(), mk(None, 100));
        sessions.insert("old".to_string(), mk(Some(200), 100));
        sessions.insert("new".to_string(), mk(Some(300), 150));

        let summaries = detached_summaries(&sessions);
        let ids: Vec<&str> = summaries.iter().map(|s| s.session_id.as_str()).collect();
        assert_eq!(ids, ["new", "old", "attached"]);
        assert_eq!(summaries[0].started_at_unix, 150);
        assert_eq!(summaries[0].detached_at_unix, Some(300));
        assert_eq!(summaries[2].detached_at_unix, None);
    }
}

#[cfg(test)]
mod terminal_startup_tests {
    use super::*;

    #[test]
    fn term_fallback_rejects_unknown_and_invalid_values() {
        assert_eq!(sane_term(None), "xterm-256color");
        assert_eq!(sane_term(Some("unknown".into())), "xterm-256color");
        assert_eq!(sane_term(Some("dumb".into())), "xterm-256color");
        assert_eq!(sane_term(Some("xterm-256color".into())), "xterm-256color");
        assert_eq!(sane_term(Some("screen-256color".into())), "screen-256color");
        assert_eq!(sane_term(Some("bad term".into())), "xterm-256color");
    }

    #[test]
    fn initial_resize_defaults_zero_values_before_shell_start() {
        assert_eq!(sane_terminal_size(None, None), (80, 24));
        assert_eq!(sane_terminal_size(Some(0), Some(0)), (80, 24));
        assert_eq!(sane_terminal_size(Some(120), Some(0)), (120, 24));
        assert_eq!(sane_terminal_size(Some(0), Some(40)), (80, 40));
    }
}
