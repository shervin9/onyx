//! Onyx Guard: a secrets broker and egress gate for agent jobs.
//!
//! An agent gets same-length *placeholders* instead of real secrets. Its
//! HTTPS traffic goes through a small proxy inside onyx-server:
//!
//! * a host on the allowlist that has no secret is tunnelled untouched;
//! * a host a secret is bound to is intercepted with a per-job CA, and the
//!   placeholder is swapped for the real value **in request headers only**
//!   (never in bodies, so an agent cannot publish the real value by posting
//!   its placeholder somewhere). Responses are scrubbed the other way, so an
//!   echoed header never reveals the real value;
//! * everything else is refused with a 403 and reported in the job's output.
//!
//! The job is also confined with Landlock (see `sandbox.rs`): on Linux 6.7+
//! it can only open TCP connections to the proxy (plus ports the user
//! allowed), so the proxy cannot be bypassed, and credential files in $HOME
//! are hidden. No root needed. Real values live only in
//! this process's memory, never on disk, and the process is marked
//! non-dumpable so other same-user processes cannot read its memory.

use anyhow::{bail, Context, Result};
use ring::rand::{SecureRandom, SystemRandom};
use rustls::pki_types::{pem::PemObject, CertificateDer, PrivateKeyDer, ServerName};
use crate::sandbox;
use shared::{GuardHostStat, GuardSecret, GuardSpec, SecretInfo};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;

const MAX_HEAD: usize = 64 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
/// After this many block reports for one host, stop repeating them.
const MAX_BLOCK_REPORTS: u32 = 3;

const CA_BUNDLE_PATHS: &[&str] = &[
    "/etc/ssl/certs/ca-certificates.crt",
    "/etc/pki/tls/certs/ca-bundle.crt",
    "/etc/ssl/ca-bundle.pem",
    "/etc/ssl/cert.pem",
];

// ── Policy ──────────────────────────────────────────────────────────────

struct Secret {
    name: String,
    real: Vec<u8>,
    fake: Vec<u8>,
    hosts: Vec<String>,
}

struct Policy {
    secrets: Vec<Secret>,
    allow: Vec<String>,
}

impl Policy {
    fn allowed(&self, host: &str) -> bool {
        self.allow.iter().any(|p| host_matches(p, host))
            || self
                .secrets
                .iter()
                .any(|s| s.hosts.iter().any(|p| host_matches(p, host)))
    }

    fn secrets_for(&self, host: &str) -> Vec<&Secret> {
        self.secrets
            .iter()
            .filter(|s| s.hosts.iter().any(|p| host_matches(p, host)))
            .collect()
    }
}

/// `example.com` matches only itself; `*.example.com` matches any subdomain.
pub fn host_matches(pattern: &str, host: &str) -> bool {
    let pattern = pattern.trim().trim_end_matches('.').to_ascii_lowercase();
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    if let Some(suffix) = pattern.strip_prefix("*.") {
        host.len() > suffix.len() + 1
            && host.ends_with(suffix)
            && host.as_bytes()[host.len() - suffix.len() - 1] == b'.'
    } else {
        pattern == host
    }
}

/// Same-length stand-in for `real`. A well-known, non-secret prefix such as
/// `sk-ant-api03-` or `ghp_` is kept so SDKs that sniff key formats still
/// work; the rest is random.
pub fn make_placeholder(real: &str) -> Result<String> {
    if real.len() < 8 {
        bail!("secret is too short to protect (need at least 8 characters)");
    }
    if !real.bytes().all(|b| b.is_ascii_graphic()) {
        bail!("secret must be printable ASCII without spaces");
    }
    let head = &real[..real.len().min(14)];
    let keep = head
        .rfind(['-', '_'])
        .map(|i| i + 1)
        .filter(|&i| {
            real.len() - i >= 12
                && real[..i]
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
        })
        .unwrap_or(0);
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
    let rng = SystemRandom::new();
    loop {
        let mut raw = vec![0u8; real.len() - keep];
        rng.fill(&mut raw)
            .map_err(|_| anyhow::anyhow!("random generator failed"))?;
        let mut out = real[..keep].to_string();
        out.extend(raw.iter().map(|b| ALPHABET[*b as usize % ALPHABET.len()] as char));
        if out != real {
            return Ok(out);
        }
    }
}

// ── Streaming replacement ───────────────────────────────────────────────

/// Replaces equal-length byte patterns in a stream. Only holds back a tail
/// that could still become a match, so streamed responses are not delayed.
pub struct Replacer {
    pairs: Vec<(Vec<u8>, Vec<u8>)>,
    carry: Vec<u8>,
}

impl Replacer {
    pub fn new(pairs: Vec<(Vec<u8>, Vec<u8>)>) -> Self {
        debug_assert!(pairs.iter().all(|(a, b)| a.len() == b.len() && !a.is_empty()));
        Self { pairs, carry: Vec::new() }
    }

    pub fn feed(&mut self, input: &[u8]) -> Vec<u8> {
        self.carry.extend_from_slice(input);
        let mut buf = std::mem::take(&mut self.carry);
        replace_all(&mut buf, &self.pairs);
        let hold = self
            .pairs
            .iter()
            .map(|(from, _)| partial_suffix(&buf, from))
            .max()
            .unwrap_or(0);
        self.carry = buf.split_off(buf.len() - hold);
        buf
    }

    pub fn finish(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.carry)
    }
}

fn replace_all(buf: &mut [u8], pairs: &[(Vec<u8>, Vec<u8>)]) {
    for (from, to) in pairs {
        let mut i = 0;
        while i + from.len() <= buf.len() {
            if &buf[i..i + from.len()] == from.as_slice() {
                buf[i..i + from.len()].copy_from_slice(to);
                i += from.len();
            } else {
                i += 1;
            }
        }
    }
}

/// Length of the longest suffix of `buf` that is a proper prefix of `pat`.
fn partial_suffix(buf: &[u8], pat: &[u8]) -> usize {
    let max = buf.len().min(pat.len() - 1);
    (1..=max).rev().find(|&n| buf[buf.len() - n..] == pat[..n]).unwrap_or(0)
}

// ── Guard lifecycle ─────────────────────────────────────────────────────

pub struct Guard {
    /// Environment for the job: placeholders, proxy and CA settings.
    pub env: Vec<(String, String)>,
    /// One-line description of what is enforced, for the job's output.
    pub banner: String,
    /// TCP ports the job may connect to: the proxy, then allowed ports.
    pub ports: Vec<u16>,
    pub secret_names: Vec<String>,
    ruleset: Option<sandbox::Ruleset>,
    /// What the file/network lock enforces, for the receipt (set by `confine`).
    pub lock_notes: Vec<String>,
    pub dir: PathBuf,
    stats: Stats,
    listener_task: tokio::task::JoinHandle<()>,
}

impl Drop for Guard {
    fn drop(&mut self) {
        self.listener_task.abort();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl Guard {
    /// Start the proxy for one job. Guard events (allowed/blocked hosts) are
    /// sent to `events` as ready-to-print lines.
    pub async fn start(
        spec: GuardSpec,
        job_dir: &Path,
        events: mpsc::UnboundedSender<String>,
    ) -> Result<Self> {
        // Keep same-user processes (including the agent) out of our memory.
        #[cfg(target_os = "linux")]
        unsafe {
            libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0);
        }

        let mut env = Vec::new();
        let mut secrets = Vec::new();
        let mut seen = HashSet::new();
        for s in spec.secrets {
            if !valid_env_name(&s.name) {
                bail!("guard: invalid secret name '{}'", s.name);
            }
            if !seen.insert(s.name.clone()) {
                bail!("guard: secret '{}' given twice", s.name);
            }
            if s.hosts.is_empty() {
                bail!("guard: secret '{}' has no allowed hosts", s.name);
            }
            for h in &s.hosts {
                if h.trim_start_matches("*.").parse::<std::net::IpAddr>().is_ok() {
                    bail!("guard: secret '{}' must be bound to host names, not IPs", s.name);
                }
            }
            let fake = make_placeholder(&s.value)
                .with_context(|| format!("guard: secret '{}'", s.name))?;
            env.push((s.name.clone(), fake.clone()));
            secrets.push(Secret {
                name: s.name,
                real: s.value.into_bytes(),
                fake: fake.into_bytes(),
                hosts: s.hosts,
            });
        }
        let policy = Policy {
            secrets,
            allow: spec.allow_hosts,
        };

        std::fs::create_dir_all(job_dir)?;
        let ca = Ca::new()?;
        let ca_path = job_dir.join("guard-ca.pem");
        std::fs::write(&ca_path, ca.cert.pem())?;
        let bundle_path = job_dir.join("guard-bundle.pem");
        let system_bundle = CA_BUNDLE_PATHS.iter().find(|p| Path::new(p).is_file());
        let roots = load_roots(system_bundle.copied())?;
        if let Some(sys) = system_bundle {
            let mut bundle = std::fs::read(sys)?;
            bundle.extend_from_slice(b"\n");
            bundle.extend_from_slice(ca.cert.pem().as_bytes());
            std::fs::write(&bundle_path, bundle)?;
        }

        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let port = listener.local_addr()?.port();

        let proxy = format!("http://127.0.0.1:{port}");
        for k in ["HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy"] {
            env.push((k.into(), proxy.clone()));
        }
        for k in ["NO_PROXY", "no_proxy"] {
            env.push((k.into(), "localhost,127.0.0.1,::1".into()));
        }
        // Node 24+ only honours proxy variables for fetch() with this set.
        env.push(("NODE_USE_ENV_PROXY".into(), "1".into()));
        env.push(("NODE_EXTRA_CA_CERTS".into(), ca_path.display().to_string()));
        if system_bundle.is_some() {
            let b = bundle_path.display().to_string();
            for k in ["SSL_CERT_FILE", "CURL_CA_BUNDLE", "REQUESTS_CA_BUNDLE", "GIT_SSL_CAINFO", "DENO_CERT"] {
                env.push((k.into(), b.clone()));
            }
        }
        env.push(("ONYX_GUARD".into(), "1".into()));

        let mut ports: Vec<u16> = vec![port];
        ports.extend(spec.allow_ports.iter().copied());
        let secret_names: Vec<String> = policy.secrets.iter().map(|s| s.name.clone()).collect();

        let names: Vec<String> = policy
            .secrets
            .iter()
            .map(|s| format!("{} → {}", s.name, s.hosts.join(",")))
            .collect();
        let mut banner = String::from("[onyx guard] on");
        if !names.is_empty() {
            banner.push_str(&format!(" · secrets: {}", names.join("; ")));
        }
        if !policy.allow.is_empty() {
            banner.push_str(&format!(" · also allowed: {}", policy.allow.join(", ")));
        }

        let stats = Stats::default();
        let state = Arc::new(ProxyState {
            stats: stats.clone(),
            policy,
            ca,
            leaf_cache: Mutex::new(HashMap::new()),
            upstream: Arc::new(upstream_config(roots)?),
            events,
            reported: Mutex::new(HashMap::new()),
        });
        let listener_task = tokio::spawn(async move {
            loop {
                let Ok((sock, _)) = listener.accept().await else { break };
                let state = state.clone();
                tokio::spawn(async move {
                    let _ = handle_client(sock, state).await;
                });
            }
        });

        Ok(Guard {
            env,
            banner,
            ports,
            secret_names,
            ruleset: None,
            lock_notes: Vec::new(),
            dir: job_dir.to_path_buf(),
            stats,
            listener_task,
        })
    }

    /// What a command run under this guard may touch. `agent` is the
    /// command's name; `cwd` becomes writable if it is a project directory.
    pub fn plan(&self, agent: &str, cwd: &Path, extra_write: &[String]) -> sandbox::Plan {
        sandbox_plan(&self.ports, &self.secret_names, &self.dir, agent, cwd, extra_write)
    }

    /// Prepare the child so it confines itself (network and files) right
    /// before exec, and finish the banner with what is enforced.
    pub fn confine(&mut self, cmd: &mut tokio::process::Command, agent: &str, cwd: &Path, extra_write: &[String]) {
        let plan = self.plan(agent, cwd, extra_write);
        let rs = sandbox::build(&plan);
        self.banner.push_str(&sandbox::Ruleset::describe(rs.as_ref(), &plan));
        self.lock_notes = sandbox::receipt_notes(rs.as_ref(), &plan);
        if let Some(rs) = &rs {
            let fd = rs.fd;
            // SAFETY: only async-signal-safe syscalls run in the child.
            unsafe {
                cmd.pre_exec(move || sandbox::apply(fd));
            }
        }
        self.ruleset = rs;
    }

    /// A handle that reads this guard's activity, usable after it moves.
    pub fn stats(&self) -> GuardStats {
        GuardStats(self.stats.clone())
    }

    pub fn report(&self) -> Vec<GuardHostStat> {
        self.stats().report()
    }
}

#[derive(Clone)]
pub struct GuardStats(Stats);

impl GuardStats {
    /// Per-host activity so far: allowed hosts by traffic, then blocked ones.
    pub fn report(&self) -> Vec<GuardHostStat> {
        let stats = self.0.lock().unwrap();
        let mut v: Vec<GuardHostStat> = stats
            .iter()
            .map(|(host, h)| GuardHostStat {
                host: host.clone(),
                allowed: h.allowed,
                count: h.count,
                injected: h.injected.iter().map(|(k, n)| (k.clone(), *n)).collect(),
            })
            .collect();
        v.sort_by(|a, b| b.allowed.cmp(&a.allowed).then(b.count.cmp(&a.count)).then(a.host.cmp(&b.host)));
        v
    }
}

// ── Receipt ─────────────────────────────────────────────────────────────

#[derive(Default)]
struct HostStat {
    allowed: bool,
    count: u32,
    injected: BTreeMap<String, u32>,
}

type Stats = Arc<Mutex<BTreeMap<String, HostStat>>>;

/// Rows shown before the rest are summarised as "+N more".
const RECEIPT_ROWS: usize = 12;

/// The end-of-session summary: what the command reached, what was blocked,
/// which secrets were used where, and what the lock kept out of reach.
pub fn receipt(agent: &str, elapsed: Duration, hosts: &[GuardHostStat], notes: &[String], color: bool) -> String {
    let (green, red, dim, reset) = if color {
        ("\x1b[32m", "\x1b[31m", "\x1b[2m", "\x1b[0m")
    } else {
        ("", "", "", "")
    };
    let secs = elapsed.as_secs();
    let took = if secs >= 3600 {
        format!("{}h{:02}m", secs / 3600, secs / 60 % 60)
    } else if secs >= 60 {
        format!("{}m{:02}s", secs / 60, secs % 60)
    } else {
        format!("{secs}s")
    };
    let title = format!("── onyx guard · {agent} · {took} ");
    let width = 60usize.max(title.chars().count() + 4);
    let mut out = format!("{dim}{title}{}{reset}\n", "─".repeat(width - title.chars().count()));

    let col = hosts.iter().take(RECEIPT_ROWS).map(|h| h.host.chars().count()).max().unwrap_or(0).min(36);
    if hosts.is_empty() {
        out.push_str(&format!("  {dim}no network activity{reset}\n"));
    }
    for h in hosts.iter().take(RECEIPT_ROWS) {
        let host: String = h.host.chars().take(36).collect();
        if h.allowed {
            let mut line = format!(
                "  {green}✓{reset} {host:<col$}  {:>4} {}",
                h.count,
                if h.count == 1 { "connection" } else { "connections" }
            );
            for (name, n) in &h.injected {
                line.push_str(&format!(" · {name} injected ×{n}"));
            }
            out.push_str(&line);
        } else {
            out.push_str(&format!(
                "  {red}✗ {host:<col$}  BLOCKED{reset}{}",
                if h.count > 1 { format!(" ×{}", h.count) } else { String::new() }
            ));
        }
        out.push('\n');
    }
    if hosts.len() > RECEIPT_ROWS {
        let rest = &hosts[RECEIPT_ROWS..];
        let blocked = rest.iter().filter(|h| !h.allowed).count();
        out.push_str(&format!(
            "  {dim}+{} more hosts ({} allowed, {blocked} blocked) · see ~/.local/share/onyx/guard.log{reset}\n",
            rest.len(),
            rest.len() - blocked
        ));
    }
    for n in notes {
        out.push_str(&format!("  {green}🔒{reset} {n}\n"));
    }
    out.push_str(&format!("{dim}{}{reset}\n", "─".repeat(width)));
    out
}

/// The sandbox plan for a guarded command (also used by `onyx-guard`,
/// which confines itself without holding a [`Guard`]).
pub fn sandbox_plan(
    ports: &[u16],
    secret_names: &[String],
    guard_dir: &Path,
    agent: &str,
    cwd: &Path,
    extra_write: &[String],
) -> sandbox::Plan {
    let home = PathBuf::from(std::env::var("HOME").unwrap_or_else(|_| "/root".into()));
    let data_dir = home.join(".local/share/onyx");
    sandbox::Plan {
        ports: ports.to_vec(),
        project: sandbox::Plan::project_for(cwd, &home),
        extra_write: extra_write.iter().map(PathBuf::from).collect(),
        agent: agent.to_string(),
        secret_names: secret_names.to_vec(),
        data_exceptions: vec![guard_dir.to_path_buf(), data_dir.join("bin")],
        data_dir,
        home,
    }
}

// ── Secret vault ────────────────────────────────────────────────────────
//
// `onyx secret add` stores secrets here, in this process's memory only (never
// on disk), for `onyx-guard` and guarded agent jobs. A restart forgets them.

static VAULT: Mutex<std::collections::BTreeMap<String, GuardSecret>> =
    Mutex::new(std::collections::BTreeMap::new());

pub fn vault_set(secret: GuardSecret) -> Result<()> {
    if !valid_env_name(&secret.name) {
        bail!("invalid secret name '{}'", secret.name);
    }
    if secret.hosts.is_empty() {
        bail!("secret '{}' has no allowed hosts", secret.name);
    }
    make_placeholder(&secret.value).with_context(|| format!("secret '{}'", secret.name))?;
    VAULT.lock().unwrap().insert(secret.name.clone(), secret);
    Ok(())
}

pub fn vault_remove(name: &str) -> bool {
    VAULT.lock().unwrap().remove(name).is_some()
}

pub fn vault_list() -> Vec<SecretInfo> {
    VAULT
        .lock()
        .unwrap()
        .values()
        .map(|s| SecretInfo {
            name: s.name.clone(),
            hosts: s.hosts.clone(),
        })
        .collect()
}

/// Add stored secrets the spec does not already name.
pub fn with_vault(mut spec: GuardSpec) -> GuardSpec {
    for s in VAULT.lock().unwrap().values() {
        if !spec.secrets.iter().any(|x| x.name == s.name) {
            spec.secrets.push(s.clone());
        }
    }
    spec
}

fn valid_env_name(name: &str) -> bool {
    !name.is_empty()
        && !name.as_bytes()[0].is_ascii_digit()
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

// ── Proxy ───────────────────────────────────────────────────────────────

struct ProxyState {
    policy: Policy,
    ca: Ca,
    leaf_cache: Mutex<HashMap<String, Arc<rustls::ServerConfig>>>,
    upstream: Arc<rustls::ClientConfig>,
    events: mpsc::UnboundedSender<String>,
    stats: Stats,
    /// host → number of times reported (allowed hosts are reported once).
    reported: Mutex<HashMap<String, u32>>,
}

impl ProxyState {
    fn count(&self, host: &str, allowed: bool) {
        let mut s = self.stats.lock().unwrap();
        let h = s.entry(host.to_string()).or_default();
        h.allowed = allowed;
        h.count += 1;
    }

    fn count_injected(&self, host: &str, secret: &str) {
        let mut s = self.stats.lock().unwrap();
        *s.entry(host.to_string()).or_default().injected.entry(secret.to_string()).or_insert(0) += 1;
    }

    fn report_allowed(&self, host: &str, secrets: &[&Secret]) {
        let mut r = self.reported.lock().unwrap();
        let key = format!("+{host}");
        if r.contains_key(&key) {
            return;
        }
        r.insert(key, 1);
        let line = if secrets.is_empty() {
            format!("[onyx guard] allowed {host}\n")
        } else {
            let names: Vec<&str> = secrets.iter().map(|s| s.name.as_str()).collect();
            format!("[onyx guard] allowed {host} · injecting {}\n", names.join(", "))
        };
        let _ = self.events.send(line);
    }

    fn report_blocked(&self, what: &str) {
        let mut r = self.reported.lock().unwrap();
        let n = r.entry(format!("-{what}")).or_insert(0);
        *n += 1;
        if *n <= MAX_BLOCK_REPORTS {
            let more = if *n == MAX_BLOCK_REPORTS { " (further attempts not shown)" } else { "" };
            let _ = self
                .events
                .send(format!("[onyx guard] BLOCKED {what}{more}\n"));
        }
    }
}

async fn handle_client(mut sock: TcpStream, state: Arc<ProxyState>) -> Result<()> {
    let head = read_head(&mut sock).await?;
    let line = head.split(|&b| b == b'\n').next().unwrap_or_default();
    let line = String::from_utf8_lossy(line);
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or_default().to_string();
    let target = parts.next().unwrap_or_default().to_string();

    if !method.eq_ignore_ascii_case("CONNECT") {
        let host = target
            .strip_prefix("http://")
            .and_then(|r| r.split(['/', ':']).next())
            .unwrap_or(&target)
            .to_string();
        state.count(&format!("http://{host}"), false);
        state.report_blocked(&format!("http://{host} (plain HTTP)"));
        return deny(
            &mut sock,
            &format!("onyx guard: plain HTTP to {host} is blocked; use https\n"),
        )
        .await;
    }

    let Some((host, port)) = split_host_port(&target) else {
        return deny(&mut sock, "onyx guard: bad CONNECT target\n").await;
    };
    let label = if port == 443 { host.clone() } else { format!("{host}:{port}") };
    if !state.policy.allowed(&host) {
        state.count(&label, false);
        state.report_blocked(&format!("{host}:{port}"));
        return deny(
            &mut sock,
            &format!(
                "onyx guard: {host} is not on this job's allowlist. \
                 Ask the user to rerun with --allow {host}\n"
            ),
        )
        .await;
    }

    let upstream = match tokio::time::timeout(CONNECT_TIMEOUT, TcpStream::connect((host.as_str(), port))).await {
        Ok(Ok(s)) => s,
        _ => {
            sock.write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await?;
            return Ok(());
        }
    };
    sock.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n").await?;

    let secrets = state.policy.secrets_for(&host);
    state.count(&label, true);
    state.report_allowed(&host, &secrets);
    if secrets.is_empty() {
        let (mut a, mut b) = (sock, upstream);
        let _ = tokio::io::copy_bidirectional(&mut a, &mut b).await;
        return Ok(());
    }
    intercept(sock, upstream, &host, &secrets, &state).await
}

async fn intercept(
    sock: TcpStream,
    upstream: TcpStream,
    host: &str,
    secrets: &[&Secret],
    state: &ProxyState,
) -> Result<()> {
    let server_cfg = state.leaf_for(host)?;
    let agent_tls = tokio_rustls::TlsAcceptor::from(server_cfg).accept(sock).await?;
    let name = ServerName::try_from(host.to_string())?;
    let up_tls = tokio_rustls::TlsConnector::from(state.upstream.clone())
        .connect(name, upstream)
        .await?;

    let inject: Vec<(Vec<u8>, Vec<u8>)> =
        secrets.iter().map(|s| (s.fake.clone(), s.real.clone())).collect();
    // Scrub *every* real value from responses, not just this host's.
    let scrub: Vec<(Vec<u8>, Vec<u8>)> = state
        .policy
        .secrets
        .iter()
        .map(|s| (s.real.clone(), s.fake.clone()))
        .collect();

    let (agent_r, mut agent_w) = tokio::io::split(agent_tls);
    let (mut up_r, mut up_w) = tokio::io::split(up_tls);

    let requests = async move {
        let names: Vec<&str> = secrets.iter().map(|s| s.name.as_str()).collect();
        let mark = |i: usize| state.count_injected(host, names[i]);
        let r = forward_requests(BufReader::new(agent_r), &mut up_w, &inject, &mark).await;
        let _ = up_w.shutdown().await;
        r
    };
    let responses = async move {
        let mut rep = Replacer::new(scrub);
        let mut buf = vec![0u8; 16 * 1024];
        loop {
            let n = up_r.read(&mut buf).await?;
            if n == 0 {
                break;
            }
            let out = rep.feed(&buf[..n]);
            agent_w.write_all(&out).await?;
        }
        agent_w.write_all(&rep.finish()).await?;
        agent_w.shutdown().await?;
        anyhow::Ok(())
    };
    let _ = tokio::join!(requests, responses);
    Ok(())
}

/// Forward HTTP/1.1 requests, substituting placeholders in header blocks
/// only. Bodies (Content-Length or chunked) pass through byte for byte.
async fn forward_requests<R, W>(
    mut r: BufReader<R>,
    w: &mut W,
    inject: &[(Vec<u8>, Vec<u8>)],
    injected: &(dyn Fn(usize) + Sync),
) -> Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    loop {
        let mut head = Vec::new();
        loop {
            let n = r.read_until(b'\n', &mut head).await?;
            if n == 0 {
                return Ok(());
            }
            if head == b"\r\n" || head == b"\n" {
                head.clear(); // stray CRLF between requests
                continue;
            }
            if head.ends_with(b"\r\n\r\n") || head.ends_with(b"\n\n") {
                break;
            }
            if head.len() > MAX_HEAD {
                bail!("request head too large");
            }
        }
        for (i, (fake, _)) in inject.iter().enumerate() {
            if head.windows(fake.len()).any(|w| w == fake.as_slice()) {
                injected(i);
            }
        }
        replace_all(&mut head, inject);
        w.write_all(&head).await?;

        let info = parse_head(&head);
        if info.upgrade {
            tokio::io::copy(&mut r, w).await?;
            return Ok(());
        }
        if info.chunked {
            loop {
                let mut line = Vec::new();
                if r.read_until(b'\n', &mut line).await? == 0 {
                    return Ok(());
                }
                w.write_all(&line).await?;
                let size_str = String::from_utf8_lossy(&line);
                let size_str = size_str.split(';').next().unwrap_or("").trim();
                let size = u64::from_str_radix(size_str, 16).context("bad chunk size")?;
                if size == 0 {
                    // trailers, then the empty line
                    loop {
                        let mut t = Vec::new();
                        if r.read_until(b'\n', &mut t).await? == 0 {
                            return Ok(());
                        }
                        w.write_all(&t).await?;
                        if t == b"\r\n" || t == b"\n" {
                            break;
                        }
                    }
                    break;
                }
                copy_exact(&mut r, w, size + 2).await?; // data + CRLF
            }
        } else if let Some(n) = info.content_length {
            copy_exact(&mut r, w, n).await?;
        }
        w.flush().await?;
    }
}

async fn copy_exact<R: AsyncRead + Unpin, W: AsyncWrite + Unpin>(r: &mut R, w: &mut W, n: u64) -> Result<()> {
    let copied = tokio::io::copy(&mut r.take(n), w).await?;
    if copied != n {
        bail!("body ended early");
    }
    Ok(())
}

struct HeadInfo {
    content_length: Option<u64>,
    chunked: bool,
    upgrade: bool,
}

fn parse_head(head: &[u8]) -> HeadInfo {
    let text = String::from_utf8_lossy(head);
    let mut info = HeadInfo { content_length: None, chunked: false, upgrade: false };
    for line in text.lines().skip(1) {
        let Some((k, v)) = line.split_once(':') else { continue };
        let (k, v) = (k.trim().to_ascii_lowercase(), v.trim().to_ascii_lowercase());
        match k.as_str() {
            "content-length" => info.content_length = v.parse().ok(),
            "transfer-encoding" => info.chunked = v.split(',').any(|t| t.trim() == "chunked"),
            "connection" => info.upgrade |= v.split(',').any(|t| t.trim() == "upgrade"),
            _ => {}
        }
    }
    info
}

async fn read_head(sock: &mut TcpStream) -> Result<Vec<u8>> {
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    // Byte-at-a-time so nothing after the CONNECT head is consumed.
    while !head.ends_with(b"\r\n\r\n") && !head.ends_with(b"\n\n") {
        if sock.read(&mut byte).await? == 0 {
            bail!("client closed");
        }
        head.push(byte[0]);
        if head.len() > 8192 {
            bail!("proxy request head too large");
        }
    }
    Ok(head)
}

async fn deny(sock: &mut TcpStream, msg: &str) -> Result<()> {
    let resp = format!(
        "HTTP/1.1 403 Forbidden\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{msg}",
        msg.len()
    );
    sock.write_all(resp.as_bytes()).await?;
    let _ = sock.shutdown().await;
    Ok(())
}

pub fn split_host_port(target: &str) -> Option<(String, u16)> {
    let (host, port) = if let Some(rest) = target.strip_prefix('[') {
        let (h, p) = rest.split_once("]:")?;
        (h, p)
    } else {
        target.rsplit_once(':')?
    };
    let port = port.parse().ok()?;
    if host.is_empty() {
        return None;
    }
    Some((host.trim_end_matches('.').to_ascii_lowercase(), port))
}

// ── TLS ─────────────────────────────────────────────────────────────────

struct Ca {
    cert: rcgen::Certificate,
    key: rcgen::KeyPair,
}

impl Ca {
    fn new() -> Result<Self> {
        use rcgen::{BasicConstraints, CertificateParams, DnType, IsCa, KeyPair, KeyUsagePurpose};
        let key = KeyPair::generate()?;
        let mut p = CertificateParams::new(Vec::<String>::new())?;
        p.distinguished_name
            .push(DnType::CommonName, "Onyx Guard per-job CA");
        p.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
        p.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::DigitalSignature];
        let cert = p.self_signed(&key)?;
        Ok(Self { cert, key })
    }
}

impl ProxyState {
    fn leaf_for(&self, host: &str) -> Result<Arc<rustls::ServerConfig>> {
        if let Some(c) = self.leaf_cache.lock().unwrap().get(host) {
            return Ok(c.clone());
        }
        use rcgen::{CertificateParams, DnType, ExtendedKeyUsagePurpose, KeyPair};
        let key = KeyPair::generate()?;
        let mut p = CertificateParams::new(vec![host.to_string()])?;
        p.distinguished_name.push(DnType::CommonName, host);
        p.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        let leaf = p.signed_by(&key, &self.ca.cert, &self.ca.key)?;
        let chain = vec![leaf.der().clone(), self.ca.cert.der().clone()];
        let key_der = PrivateKeyDer::try_from(key.serialize_der()).map_err(|e| anyhow::anyhow!(e))?;
        let mut cfg = rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()?
        .with_no_client_auth()
        .with_single_cert(chain, key_der)?;
        // HTTP/1.1 keeps headers as plain text we can rewrite.
        cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
        let cfg = Arc::new(cfg);
        self.leaf_cache.lock().unwrap().insert(host.to_string(), cfg.clone());
        Ok(cfg)
    }
}

fn load_roots(bundle: Option<&str>) -> Result<rustls::RootCertStore> {
    let mut roots = rustls::RootCertStore::empty();
    if let Some(path) = bundle {
        for cert in CertificateDer::pem_file_iter(path)?.flatten() {
            let _ = roots.add(cert);
        }
    }
    Ok(roots)
}

fn upstream_config(roots: rustls::RootCertStore) -> Result<rustls::ClientConfig> {
    let mut cfg = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()?
    .with_root_certificates(roots)
    .with_no_client_auth();
    cfg.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(cfg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_patterns() {
        assert!(host_matches("api.github.com", "API.GitHub.com."));
        assert!(!host_matches("github.com", "api.github.com"));
        assert!(host_matches("*.github.com", "api.github.com"));
        assert!(!host_matches("*.github.com", "github.com"));
        assert!(!host_matches("*.github.com", "evilgithub.com"));
    }

    #[test]
    fn placeholder_keeps_length_and_public_prefix_only() {
        let real = "sk-ant-api03-AbCdEfGhIjKlMnOpQrStUvWxYz0123456789";
        let fake = make_placeholder(real).unwrap();
        assert_eq!(fake.len(), real.len());
        assert!(fake.starts_with("sk-ant-api03-"));
        assert_ne!(fake, real);

        let real = "ghp_A1b2C3d4E5f6G7h8I9j0K1l2M3n4O5p6Q7r8";
        let fake = make_placeholder(real).unwrap();
        assert!(fake.starts_with("ghp_") && fake.len() == real.len() && fake != real);

        // Mixed-case or short tails: keep nothing.
        let real = "Secret_abcdefghijklmnop";
        assert!(!make_placeholder(real).unwrap().starts_with("Secret_"));
        assert!(make_placeholder("short").is_err());
        assert!(make_placeholder("has space in it").is_err());
    }

    #[test]
    fn replacer_handles_split_patterns_without_holding_unrelated_bytes() {
        let mut r = Replacer::new(vec![(b"SECRET42".to_vec(), b"xxxxxxxx".to_vec())]);
        let mut out = r.feed(b"data: hello\n");
        assert_eq!(out, b"data: hello\n"); // nothing held back
        out = r.feed(b"key=SEC");
        assert_eq!(out, b"key="); // possible prefix held
        out.extend(r.feed(b"RET42 end"));
        out.extend(r.finish());
        assert_eq!(out, b"key=xxxxxxxx end");
    }

    #[test]
    fn connect_targets() {
        assert_eq!(split_host_port("api.github.com:443"), Some(("api.github.com".into(), 443)));
        assert_eq!(split_host_port("[::1]:8080"), Some(("::1".into(), 8080)));
        assert_eq!(split_host_port("nohost"), None);
    }

    #[tokio::test]
    async fn headers_get_secrets_bodies_do_not() {
        let inject = vec![(b"FAKEFAKE".to_vec(), b"REALREAL".to_vec())];
        let req = b"POST /gists HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer FAKEFAKE\r\nContent-Length: 8\r\n\r\nFAKEFAKE\
GET / HTTP/1.1\r\nTransfer-Encoding: chunked\r\nX-Key: FAKEFAKE\r\n\r\n8\r\nFAKEFAKE\r\n0\r\n\r\n";
        let mut out = Vec::new();
        let hits = std::sync::atomic::AtomicUsize::new(0);
        let mark = |_| {
            hits.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        };
        forward_requests(BufReader::new(&req[..]), &mut out, &inject, &mark).await.unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("Authorization: Bearer REALREAL"));
        assert!(text.contains("X-Key: REALREAL"));
        assert!(text.contains("\r\n\r\nFAKEFAKE")); // CL body untouched
        assert!(text.contains("8\r\nFAKEFAKE\r\n0")); // chunked body untouched
        assert_eq!(text.len(), req.len());
        assert_eq!(hits.load(std::sync::atomic::Ordering::Relaxed), 2, "one per request head, none for bodies");
    }

    #[test]
    fn receipt_lists_allowed_then_blocked() {
        let hosts = vec![
            GuardHostStat { host: "api.anthropic.com".into(), allowed: true, count: 38, injected: vec![] },
            GuardHostStat {
                host: "api.github.com".into(),
                allowed: true,
                count: 3,
                injected: vec![("GITHUB_TOKEN".into(), 3)],
            },
            GuardHostStat { host: "attacker.example".into(), allowed: false, count: 2, injected: vec![] },
        ];
        let notes = vec!["hidden from it: ~/.ssh".to_string()];
        let r = receipt("claude", Duration::from_secs(252), &hosts, &notes, false);
        assert!(r.starts_with("── onyx guard · claude · 4m12s "));
        assert!(r.contains("✓ api.anthropic.com    38 connections\n"));
        assert!(r.contains("GITHUB_TOKEN injected ×3"));
        assert!(r.contains("✗ attacker.example   BLOCKED ×2"));
        assert!(r.contains("🔒 hidden from it: ~/.ssh"));
        assert!(!r.contains('\x1b'));
    }
}
