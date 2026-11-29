//! Landlock confinement for guarded commands. Unprivileged: no root, no
//! namespaces, works for any user on a stock kernel.
//!
//! * **Network** (Linux 6.7+, Landlock ABI 4): TCP connect only to the guard
//!   proxy and ports the user allowed, so the proxy cannot be bypassed.
//! * **Files** (Linux 5.13+): the whole system stays readable, except
//!   credential stores in $HOME (`~/.ssh`, `~/.aws`, gh/gcloud config, other
//!   agents' sign-in files, onyx-server's own data dir with its auth token).
//!   Writes are allowed only in the project directory, temp dirs, build
//!   caches and the agent's own state dir, so an agent cannot plant code in
//!   `~/.bashrc` or `~/.ssh/authorized_keys`.
//!
//! Landlock rules only *grant* access beneath a directory, so "everything
//! except ~/.ssh" is built by walking from `/` down to each hidden path and
//! granting every sibling along the way (see [`fs_rules`]).

#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

use std::collections::HashSet;
use std::path::{Path, PathBuf};

/// Paths under $HOME that a guarded command can neither read nor write.
const HIDDEN: &[&str] = &[
    ".ssh",
    ".gnupg",
    ".aws",
    ".azure",
    ".kube",
    ".docker/config.json",
    ".netrc",
    ".git-credentials",
    ".pgpass",
    ".npmrc",
    ".pypirc",
    ".vault-token",
    ".password-store",
    ".terraform.d",
    ".config/gcloud",
    ".config/gh",
    ".config/hub",
    ".config/op",
    ".cargo/credentials",
    ".cargo/credentials.toml",
    ".gem/credentials",
    ".local/share/keyrings",
];

/// Agents' own sign-in files: hidden from every guarded command, except an
/// agent may read its own when no secret replaces it.
const AGENT_CREDS: &[(&str, &str)] = &[
    ("claude", ".claude/.credentials.json"),
    ("codex", ".codex/auth.json"),
    ("gemini", ".gemini/oauth_creds.json"),
];

/// Secrets that replace an agent's sign-in file.
pub fn signs_in_agent(agent: &str, secret: &str) -> bool {
    match agent {
        "claude" => matches!(
            secret,
            "ANTHROPIC_API_KEY" | "ANTHROPIC_AUTH_TOKEN" | "CLAUDE_CODE_OAUTH_TOKEN"
        ),
        "codex" => secret == "OPENAI_API_KEY",
        "gemini" => matches!(secret, "GEMINI_API_KEY" | "GOOGLE_API_KEY"),
        _ => false,
    }
}

/// Writable under $HOME: package/build caches and agents' state.
const WRITABLE_IN_HOME: &[&str] = &[
    ".cache",
    ".npm",
    ".pnpm-store",
    ".local/share/pnpm",
    ".yarn",
    ".bun",
    ".deno",
    ".cargo",
    ".rustup",
    "go",
    ".gradle",
    ".m2",
    ".local/state",
    ".claude",
    ".claude.json",
    ".local/share/claude",
    ".codex",
    ".gemini",
    ".aider",
];

const WRITABLE_SYSTEM: &[&str] = &["/tmp", "/var/tmp", "/dev/shm", "/dev"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    /// Read and execute everything beneath.
    Read,
    /// Full access beneath.
    Write,
    /// List entries only: a directory that holds something hidden.
    List,
    /// List, create and remove entries: a writable directory that holds
    /// something hidden. Moving a file to gain access is refused by Landlock.
    WriteList,
}

pub struct Plan {
    pub ports: Vec<u16>,
    pub home: PathBuf,
    /// Writable working directory, if it is a real project directory.
    pub project: Option<PathBuf>,
    pub extra_write: Vec<PathBuf>,
    /// Command name, e.g. `claude`.
    pub agent: String,
    /// Names of the secrets the command gets (as placeholders).
    pub secret_names: Vec<String>,
    /// onyx-server's data dir: hidden (it holds the server's auth token).
    pub data_dir: PathBuf,
    /// Readable exceptions inside the data dir (guard CA files, shims).
    pub data_exceptions: Vec<PathBuf>,
}

impl Plan {
    /// A working directory is writable unless it is $HOME, `/`, or an
    /// ancestor of $HOME (granting that would expose everything).
    pub fn project_for(cwd: &Path, home: &Path) -> Option<PathBuf> {
        let cwd = std::fs::canonicalize(cwd).ok()?;
        let home = std::fs::canonicalize(home).unwrap_or_else(|_| home.to_path_buf());
        if home.starts_with(&cwd) {
            None
        } else {
            Some(cwd)
        }
    }

    fn hidden(&self) -> Vec<PathBuf> {
        let home = canon(&self.home);
        let mut v: Vec<PathBuf> = HIDDEN.iter().map(|h| home.join(h)).collect();
        for (agent, file) in AGENT_CREDS {
            let replaced = self.secret_names.iter().any(|s| signs_in_agent(agent, s));
            if *agent != self.agent || replaced {
                v.push(home.join(file));
            }
        }
        v.push(canon(&self.data_dir));
        v
    }

    /// Whether the agent can read its own sign-in file (shown in the banner).
    pub fn agent_creds_visible(&self) -> Option<&'static str> {
        AGENT_CREDS
            .iter()
            .find(|(a, _)| *a == self.agent)
            .filter(|(a, _)| !self.secret_names.iter().any(|s| signs_in_agent(a, s)))
            .map(|(_, f)| *f)
    }
}

fn canon(p: &Path) -> PathBuf {
    std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
}

/// The filesystem rules for `plan`, starting the walk at `root` (`/`).
pub fn fs_rules(plan: &Plan, root: &Path) -> Vec<(PathBuf, Access)> {
    let hidden = plan.hidden();
    let mut rules = Vec::new();
    let mut seen = HashSet::new();
    grant(root, Access::Read, &hidden, &mut rules, &mut seen);

    let home = canon(&plan.home);
    let mut writable: Vec<PathBuf> = WRITABLE_SYSTEM
        .iter()
        .map(|p| root.join(p.trim_start_matches('/')))
        .collect();
    writable.extend(WRITABLE_IN_HOME.iter().map(|p| home.join(p)));
    writable.extend(plan.project.iter().cloned());
    writable.extend(plan.extra_write.iter().cloned());
    for w in writable {
        if w.exists() {
            seen.clear();
            grant(&w, Access::Write, &hidden, &mut rules, &mut seen);
        }
    }
    for p in &plan.data_exceptions {
        if p.exists() {
            rules.push((canon(p), Access::Read));
        }
    }
    rules
}

fn grant(
    path: &Path,
    access: Access,
    hidden: &[PathBuf],
    rules: &mut Vec<(PathBuf, Access)>,
    seen: &mut HashSet<PathBuf>,
) {
    // Compare real paths, so a symlink cannot smuggle in a hidden directory.
    let Ok(real) = std::fs::canonicalize(path) else {
        return;
    };
    if hidden.iter().any(|h| real.starts_with(h)) {
        return;
    }
    let holds_hidden = hidden.iter().any(|h| h.starts_with(&real) && *h != real);
    if !holds_hidden {
        rules.push((real, access));
        return;
    }
    if !seen.insert(real.clone()) {
        return;
    }
    let dir_access = match access {
        Access::Write | Access::WriteList => Access::WriteList,
        _ => Access::List,
    };
    rules.push((real.clone(), dir_access));
    let Ok(entries) = std::fs::read_dir(&real) else {
        return;
    };
    for e in entries.flatten() {
        grant(&e.path(), access, hidden, rules, seen);
    }
}

// ── Landlock syscalls ───────────────────────────────────────────────────

pub struct Ruleset {
    pub fd: i32,
    pub net: bool,
    pub fs: bool,
}

impl Drop for Ruleset {
    fn drop(&mut self) {
        unsafe {
            libc::close(self.fd);
        }
    }
}

impl Ruleset {
    /// One line for the guard banner.
    pub fn describe(rs: Option<&Ruleset>, plan: &Plan) -> String {
        let mut s = String::new();
        s.push_str(match rs {
            Some(r) if r.net => " · egress locked by Landlock",
            _ => " · egress via proxy only (Landlock network rules need Linux 6.7+)",
        });
        match rs {
            Some(r) if r.fs => {
                match &plan.project {
                    Some(p) => s.push_str(&format!(" · files: writable only in {} and caches", p.display())),
                    None => s.push_str(" · files: read-only (run from your project dir to let it write there)"),
                }
                s.push_str(", ~/.ssh and other credentials hidden");
                if let Some(f) = plan.agent_creds_visible() {
                    s.push_str(&format!(" (~/{f} stays readable: no secret replaces it)"));
                }
            }
            _ => s.push_str(" · files not locked (Landlock needs Linux 5.13+)"),
        }
        s
    }
}

/// Short lines for the end-of-session receipt: what stayed out of reach.
pub fn receipt_notes(rs: Option<&Ruleset>, plan: &Plan) -> Vec<String> {
    let home = canon(&plan.home);
    let tilde = |p: &Path| match p.strip_prefix(&home) {
        Ok(rel) if rel.as_os_str().is_empty() => "~".to_string(),
        Ok(rel) => format!("~/{}", rel.display()),
        Err(_) => p.display().to_string(),
    };
    let mut notes = Vec::new();
    if !plan.secret_names.is_empty() {
        notes.push(format!(
            "it only ever saw placeholders for {}",
            plan.secret_names.join(", ")
        ));
    }
    match rs {
        Some(r) if r.fs => {
            notes.push(format!(
                "kernel-hidden: ~/.ssh, ~/.aws, ~/.kube, cloud and git tokens, onyx's own token (+{} more)",
                HIDDEN.len().saturating_sub(3)
            ));
            notes.push(match &plan.project {
                Some(p) => format!("writes only in {}, /tmp and build caches", tilde(p)),
                None => "no writes outside /tmp and build caches".to_string(),
            });
        }
        _ => notes.push("files not locked (Landlock needs Linux 5.13+)".to_string()),
    }
    notes.push(match rs {
        Some(r) if r.net => "egress locked by the kernel: no way around the proxy".to_string(),
        _ => "egress via the proxy (kernel lock needs Linux 6.7+)".to_string(),
    });
    notes
}

#[cfg(target_os = "linux")]
mod ll {
    pub const SYS_CREATE_RULESET: libc::c_long = 444;
    pub const SYS_ADD_RULE: libc::c_long = 445;
    pub const SYS_RESTRICT_SELF: libc::c_long = 446;
    pub const CREATE_RULESET_VERSION: u32 = 1;
    pub const RULE_PATH_BENEATH: u32 = 1;
    pub const RULE_NET_PORT: u32 = 2;
    pub const ACCESS_NET_CONNECT_TCP: u64 = 1 << 1;

    pub const EXECUTE: u64 = 1 << 0;
    pub const WRITE_FILE: u64 = 1 << 1;
    pub const READ_FILE: u64 = 1 << 2;
    pub const READ_DIR: u64 = 1 << 3;
    pub const REMOVE_DIR: u64 = 1 << 4;
    pub const REMOVE_FILE: u64 = 1 << 5;
    pub const MAKE_DIR: u64 = 1 << 7;
    pub const MAKE_REG: u64 = 1 << 8;
    pub const MAKE_SOCK: u64 = 1 << 9;
    pub const MAKE_FIFO: u64 = 1 << 10;
    pub const MAKE_SYM: u64 = 1 << 12;
    pub const REFER: u64 = 1 << 13;
    pub const TRUNCATE: u64 = 1 << 14;
    pub const FILE_ONLY: u64 = EXECUTE | WRITE_FILE | READ_FILE | TRUNCATE;

    #[repr(C)]
    pub struct RulesetAttr {
        pub handled_access_fs: u64,
        pub handled_access_net: u64,
    }

    #[repr(C, packed)]
    pub struct PathBeneathAttr {
        pub allowed_access: u64,
        pub parent_fd: i32,
    }

    #[repr(C, packed)]
    pub struct NetPortAttr {
        pub allowed_access: u64,
        pub port: u64,
    }
}

/// Build the ruleset in the parent. None when the kernel has no Landlock.
#[cfg(target_os = "linux")]
pub fn build(plan: &Plan) -> Option<Ruleset> {
    use ll::*;
    use std::os::unix::ffi::OsStrExt;
    unsafe {
        let abi = libc::syscall(
            SYS_CREATE_RULESET,
            std::ptr::null::<RulesetAttr>(),
            0usize,
            CREATE_RULESET_VERSION,
        );
        if abi < 1 {
            return None;
        }
        let mut handled_fs: u64 = (1 << 13) - 1;
        if abi >= 2 {
            handled_fs |= REFER;
        }
        if abi >= 3 {
            handled_fs |= TRUNCATE;
        }
        let net = abi >= 4;
        let attr = RulesetAttr {
            handled_access_fs: handled_fs,
            handled_access_net: if net { ACCESS_NET_CONNECT_TCP } else { 0 },
        };
        let attr_size = if net {
            std::mem::size_of::<RulesetAttr>()
        } else {
            std::mem::size_of::<u64>()
        };
        let fd = libc::syscall(SYS_CREATE_RULESET, &attr as *const RulesetAttr, attr_size, 0u32);
        if fd < 0 {
            return None;
        }
        let rs = Ruleset {
            fd: fd as i32,
            net,
            fs: true,
        };
        if net {
            for &port in &plan.ports {
                let rule = NetPortAttr {
                    allowed_access: ACCESS_NET_CONNECT_TCP,
                    port: port as u64,
                };
                if libc::syscall(SYS_ADD_RULE, rs.fd, RULE_NET_PORT, &rule as *const NetPortAttr, 0u32) != 0 {
                    return None;
                }
            }
        }
        for (path, access) in fs_rules(plan, Path::new("/")) {
            let bits = match access {
                Access::Read => EXECUTE | READ_FILE | READ_DIR,
                Access::Write => handled_fs,
                Access::List => READ_DIR,
                Access::WriteList => {
                    READ_DIR | MAKE_REG | MAKE_DIR | MAKE_SYM | MAKE_SOCK | MAKE_FIFO | REMOVE_FILE | REMOVE_DIR | REFER
                }
            } & handled_fs;
            let Ok(c) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
                continue;
            };
            let pfd = libc::open(c.as_ptr(), libc::O_PATH | libc::O_CLOEXEC);
            if pfd < 0 {
                continue;
            }
            let mut st: libc::stat = std::mem::zeroed();
            let is_dir = libc::fstat(pfd, &mut st) == 0 && (st.st_mode & libc::S_IFMT) == libc::S_IFDIR;
            let rule = PathBeneathAttr {
                allowed_access: if is_dir { bits } else { bits & FILE_ONLY },
                parent_fd: pfd,
            };
            // A rule that fails (e.g. an odd filesystem) only means less access.
            libc::syscall(SYS_ADD_RULE, rs.fd, RULE_PATH_BENEATH, &rule as *const PathBeneathAttr, 0u32);
            libc::close(pfd);
        }
        Some(rs)
    }
}

#[cfg(not(target_os = "linux"))]
pub fn build(_plan: &Plan) -> Option<Ruleset> {
    None
}

/// Confine the calling process. Async-signal-safe, so it can run in a
/// forked child before exec.
#[cfg(target_os = "linux")]
pub fn apply(fd: i32) -> std::io::Result<()> {
    unsafe {
        if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
            return Err(std::io::Error::last_os_error());
        }
        if libc::syscall(ll::SYS_RESTRICT_SELF, fd, 0u32) != 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
pub fn apply(_fd: i32) -> std::io::Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(PathBuf);
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn tree() -> (TempDir, PathBuf, PathBuf) {
        use std::sync::atomic::{AtomicU32, Ordering};
        static N: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "onyx-sandbox-test-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let t = TempDir(dir);
        let root = std::fs::canonicalize(&t.0).unwrap();
        let home = root.join("home/u");
        for d in [
            "usr/bin",
            "home/other",
            "home/u/.ssh",
            "home/u/.config/gh",
            "home/u/.config/nvim",
            "home/u/.claude/projects",
            "home/u/.cargo/registry",
            "home/u/.local/share/onyx/guard/j1",
            "home/u/.local/share/onyx/bin",
            "home/u/proj",
            "tmp",
        ] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        for f in [
            "home/u/.claude/.credentials.json",
            "home/u/.cargo/credentials.toml",
            "home/u/.bashrc",
        ] {
            std::fs::write(root.join(f), "x").unwrap();
        }
        std::os::unix::fs::symlink(root.join("home/u/.ssh"), root.join("home/u/proj/sneaky")).unwrap();
        (t, root, home)
    }

    fn plan(home: &Path, agent: &str, secrets: &[&str]) -> Plan {
        Plan {
            ports: vec![],
            home: home.to_path_buf(),
            project: Some(home.join("proj")),
            extra_write: vec![],
            agent: agent.into(),
            secret_names: secrets.iter().map(|s| s.to_string()).collect(),
            data_dir: home.join(".local/share/onyx"),
            data_exceptions: vec![home.join(".local/share/onyx/guard/j1")],
        }
    }

    fn access_of(rules: &[(PathBuf, Access)], p: &Path) -> Vec<Access> {
        rules.iter().filter(|(r, _)| r == p).map(|(_, a)| *a).collect()
    }

    /// Effective rights at `p`: the union of rules on `p` and its ancestors
    /// (List/WriteList only apply to the directory itself for reading).
    fn can_read(rules: &[(PathBuf, Access)], p: &Path) -> bool {
        rules
            .iter()
            .any(|(r, a)| p.starts_with(r) && matches!(a, Access::Read | Access::Write))
    }
    fn can_write(rules: &[(PathBuf, Access)], p: &Path) -> bool {
        rules.iter().any(|(r, a)| p.starts_with(r) && *a == Access::Write)
    }

    #[test]
    fn hides_credentials_and_limits_writes() {
        let (_t, root, home) = tree();
        let rules = fs_rules(&plan(&home, "claude", &[]), &root);
        assert!(can_read(&rules, &root.join("usr/bin")));
        assert!(can_read(&rules, &home.join(".config/nvim")));
        assert!(can_read(&rules, &home.join(".bashrc")));
        assert!(!can_read(&rules, &home.join(".ssh")));
        assert!(!can_read(&rules, &home.join(".config/gh")));
        assert!(!can_read(&rules, &home.join(".cargo/credentials.toml")));
        assert!(!can_read(&rules, &home.join(".local/share/onyx")));
        assert!(can_read(&rules, &home.join(".local/share/onyx/guard/j1")));
        // Its own sign-in file stays readable when no secret replaces it.
        assert!(can_read(&rules, &home.join(".claude/.credentials.json")));

        assert!(can_write(&rules, &home.join("proj")));
        assert!(can_write(&rules, &home.join(".cargo/registry")));
        assert!(can_write(&rules, &root.join("tmp")));
        assert!(!can_write(&rules, &home.join(".bashrc")));
        assert!(!can_write(&rules, &home));
        // Directories holding hidden entries can be listed, not read through.
        assert_eq!(access_of(&rules, &home), vec![Access::List]);
        assert!(access_of(&rules, &home.join(".cargo")).contains(&Access::WriteList));
    }

    #[test]
    fn secret_hides_the_agents_own_sign_in_file() {
        let (_t, root, home) = tree();
        let p = plan(&home, "claude", &["CLAUDE_CODE_OAUTH_TOKEN"]);
        assert_eq!(p.agent_creds_visible(), None);
        let rules = fs_rules(&p, &root);
        assert!(!can_read(&rules, &home.join(".claude/.credentials.json")));
        assert!(can_write(&rules, &home.join(".claude/projects")));
        // Another agent never sees claude's file.
        let rules = fs_rules(&plan(&home, "codex", &[]), &root);
        assert!(!can_read(&rules, &home.join(".claude/.credentials.json")));
    }

    #[test]
    fn home_is_never_a_writable_project() {
        let (_t, root, home) = tree();
        assert_eq!(Plan::project_for(&home, &home), None);
        assert_eq!(Plan::project_for(&root, &home), None);
        assert_eq!(Plan::project_for(&home.join("proj"), &home), Some(home.join("proj")));
    }
}
