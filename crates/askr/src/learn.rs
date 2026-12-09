//! Sandbox learning (`--sandbox-learn FILE`): watch what the application does under real
//! traffic, and suggest `sandbox_write`, `sandbox_connect` and `sandbox_hide` from it.
//!
//! Like `cache-report`, it doesn't guess; it observes. Each worker, queue worker,
//! scheduler and `[[sidecar]]` process installs a seccomp filter that hands the system
//! calls worth knowing about — opening a file, creating, renaming or removing one, and
//! `connect` — to the master as *user notifications* (Linux 5.5+). The master reads the
//! path or address from the process's memory, notes it, and lets the call go on
//! unchanged. Nothing is refused, so nothing breaks while it learns; the Landlock rules
//! are off meanwhile, because what they refuse could not be seen.
//!
//! Staging only. Every watched call waits for the master, and what is learned is only
//! what the traffic reached: a code path it never took (the e-mail a password reset
//! sends) is not in the suggestions, and would fail under them. `askr sandbox-report`
//! says so with every report.

// Only Linux watches; elsewhere only the report is used.
#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};

/// What a learning run has seen so far. Written to the learn file as JSON, read back by
/// `askr sandbox-report`.
#[derive(Debug, Default, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Learned {
    pub version: u32,
    /// Unix seconds: the start, and the last write of the file.
    pub started: u64,
    pub updated: u64,
    /// Requests served meanwhile, so a report can say how much it rests on.
    pub requests: u64,
    /// What the workers and sidecars did.
    #[serde(flatten)]
    pub workers: Observed,
    /// What the report needs to know about the server that learned it.
    pub context: Context,
    /// What each application Askr runs did (`[server.app]`, `[site.app]`), by name.
    #[serde(default)]
    pub apps: BTreeMap<String, AppLearned>,
}

/// What a group of processes did.
#[derive(Debug, Default, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Observed {
    /// System calls seen.
    pub events: u64,
    /// Directories something was created, written, renamed or removed in, with how often.
    /// For an application, relative to its directory when inside it.
    pub writes: BTreeMap<String, u64>,
    /// Files opened for reading, counted by their top-level directory (`/home`).
    pub reads: BTreeMap<String, u64>,
    /// Connections, by port.
    #[serde(with = "port_keys")]
    pub connects: BTreeMap<u16, Port>,
    /// Calls whose path or address could not be read: the process had made itself
    /// non-dumpable, so the master may not read its memory.
    #[serde(default)]
    pub unreadable: u64,
}

/// Ports as the JSON object's keys, which are strings: spelled out, because a flattened
/// map (see [`Learned::workers`]) can't read a number from a string key by itself.
mod port_keys {
    use super::Port;
    use serde::{de::Error, Deserialize, Deserializer, Serializer};
    use std::collections::BTreeMap;

    pub fn serialize<S: Serializer>(m: &BTreeMap<u16, Port>, s: S) -> Result<S::Ok, S::Error> {
        s.collect_map(m.iter().map(|(port, p)| (port.to_string(), p)))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<BTreeMap<u16, Port>, D::Error> {
        BTreeMap::<String, Port>::deserialize(d)?
            .into_iter()
            .map(|(k, p)| Ok((k.parse().map_err(D::Error::custom)?, p)))
            .collect()
    }
}

/// One application Askr runs.
#[derive(Debug, Default, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct AppLearned {
    #[serde(flatten)]
    pub seen: Observed,
    /// Its directory as configured, as it resolved, and each build that ran: what a
    /// write inside is taken relative to, as `sandbox_write` takes a relative path.
    pub dirs: BTreeSet<String>,
}

#[derive(Debug, Default, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Port {
    pub count: u64,
    /// `tcp`, `udp` or `unknown`. Only TCP is what `sandbox_connect` restricts.
    pub kind: String,
    /// A few of the addresses, for a person to judge; the rules are by port alone.
    pub addrs: BTreeSet<String>,
}

#[derive(Debug, Default, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Context {
    /// The PHP applications' directories: the parent of each docroot.
    pub apps: Vec<String>,
    /// The ports Askr adds to `sandbox_connect` itself.
    pub askr_ports: Vec<u16>,
    /// The ports Askr adds to an application's `sandbox_connect` itself: the egress
    /// proxy's. (Learn files before 1.14.1 don't have it.)
    #[serde(default)]
    pub app_askr_ports: Vec<u16>,
    /// The directories at `/` when learning started: the candidates for hiding.
    pub top_level: Vec<String>,
}

/// Addresses kept per port.
const ADDRS: usize = 5;

/// Top-level directories never suggested for hiding: what a process needs to run at all.
const ESSENTIAL: [&str; 14] = [
    "bin", "sbin", "lib", "lib32", "lib64", "libx32", "usr", "etc", "proc", "sys", "dev", "run",
    "tmp", "var",
];

impl Learned {
    pub fn new(context: Context, now: u64) -> Learned {
        Learned {
            version: 1,
            started: now,
            updated: now,
            context,
            ..Learned::default()
        }
    }

    /// The configuration this run suggests for the workers.
    pub fn suggest(&self) -> Suggestion {
        let apps: Vec<PathBuf> = self.context.apps.iter().map(PathBuf::from).collect();
        // Each directory written in, widened to what a deploy keeps writing to: the
        // first directory inside an application (`storage`), or `/tmp`.
        let write = self.workers.writes.keys().map(|dir| {
            let dir = PathBuf::from(dir);
            apps.iter()
                .filter(|a| dir.starts_with(a) && dir != **a)
                .max_by_key(|a| a.components().count())
                .and_then(|a| {
                    let first = dir.strip_prefix(a).ok()?.components().next()?;
                    Some(a.join(first))
                })
                .unwrap_or_else(|| widened(dir))
        });
        Suggestion {
            write: outermost(write),
            connect: own_ports(&self.workers, &self.context.askr_ports),
            hide: self.hide(&self.workers, &apps),
        }
    }

    /// The top-level directories nothing read or wrote in and no application lives in.
    fn hide(&self, seen: &Observed, apps: &[PathBuf]) -> Vec<String> {
        self.context
            .top_level
            .iter()
            .filter(|t| {
                let name = t.trim_start_matches('/');
                !ESSENTIAL.contains(&name)
                    && !seen.reads.contains_key(*t)
                    && !apps.iter().any(|a| a.starts_with(t))
                    && !seen.writes.keys().any(|w| Path::new(w).starts_with(t))
            })
            .cloned()
            .collect()
    }

    /// What `[server.app]` or a `[site.app]` should say, from what that application did.
    pub fn suggest_app(&self, app: &AppLearned) -> Suggestion {
        // Inside its directory, the first directory there (`storage`), relative as
        // `sandbox_write` takes it: the same in every build. Outside, as for the workers.
        let write = app.seen.writes.keys().map(|dir| {
            let p = PathBuf::from(dir);
            if p.is_absolute() {
                widened(p)
            } else {
                p.components()
                    .next()
                    .map_or(p.clone(), |c| PathBuf::from(c.as_os_str()))
            }
        });
        let mut write = outermost(write);
        // `.` is all of it: what is inside goes without saying.
        if write.iter().any(|w| w == ".") {
            write.retain(|w| w == "." || w.starts_with('/'));
        }
        let dirs: Vec<PathBuf> = app.dirs.iter().map(PathBuf::from).collect();
        Suggestion {
            write,
            connect: own_ports(&app.seen, &self.context.app_askr_ports),
            hide: self.hide(&app.seen, &dirs),
        }
    }

    /// All system calls seen.
    pub fn events(&self) -> u64 {
        self.workers.events + self.apps.values().map(|a| a.seen.events).sum::<u64>()
    }
}

impl Observed {
    /// Something was written at `path` (absolute): the directory it is in is noted.
    pub fn write(&mut self, path: &Path) {
        self.write_in(path.parent().unwrap_or(Path::new("/")));
    }

    /// Something was written in directory `dir` (absolute).
    pub fn write_in(&mut self, dir: &Path) {
        if !kernel_tree(dir) {
            *self
                .writes
                .entry(dir.to_string_lossy().into_owned())
                .or_default() += 1;
        }
    }

    /// A file was opened for reading at `path` (absolute).
    pub fn read(&mut self, path: &Path) {
        let top = match path.components().nth(1) {
            Some(Component::Normal(c)) => format!("/{}", c.to_string_lossy()),
            _ => "/".to_string(),
        };
        *self.reads.entry(top).or_default() += 1;
    }

    pub fn connect(&mut self, port: u16, kind: &str, addr: String) {
        let p = self.connects.entry(port).or_default();
        p.count += 1;
        if p.kind.is_empty() || p.kind == "unknown" {
            p.kind = kind.to_string();
        }
        if p.addrs.len() < ADDRS {
            p.addrs.insert(addr);
        }
    }

    /// The ports `sandbox_connect` would have to list: all but UDP, which it doesn't
    /// restrict.
    fn ports(&self) -> impl Iterator<Item = u16> + '_ {
        self.connects
            .iter()
            .filter(|(_, p)| p.kind != "udp")
            .map(|(port, _)| *port)
    }
}

/// The TCP ports to suggest: those Askr doesn't add itself. Askr adds its ports only to a
/// list with something in it, so one that would come out empty keeps them: an empty
/// `sandbox_connect` restricts nothing.
fn own_ports(seen: &Observed, askr: &[u16]) -> Vec<u16> {
    let all: Vec<u16> = seen.ports().collect();
    let theirs: Vec<u16> = all.iter().copied().filter(|p| !askr.contains(p)).collect();
    if theirs.is_empty() {
        all
    } else {
        theirs
    }
}

impl AppLearned {
    /// Something was written at `path` (absolute): its directory, relative to the
    /// application's when inside it.
    pub fn write(&mut self, path: &Path) {
        self.write_in(path.parent().unwrap_or(Path::new("/")));
    }

    /// Something was written in directory `dir` (absolute).
    pub fn write_in(&mut self, dir: &Path) {
        if kernel_tree(dir) {
            return;
        }
        // In the directory itself: `.`, all of it.
        let inside = self
            .dirs
            .iter()
            .filter_map(|d| dir.strip_prefix(d).ok())
            .min_by_key(|rel| rel.components().count())
            .map(|rel| match rel.as_os_str().is_empty() {
                true => PathBuf::from("."),
                false => rel.to_path_buf(),
            });
        let key = inside.unwrap_or_else(|| dir.to_path_buf());
        *self
            .seen
            .writes
            .entry(key.to_string_lossy().into_owned())
            .or_default() += 1;
    }
}

/// The kernel's own trees, where a write needs no rule: `/dev`, `/proc`, `/sys`.
fn kernel_tree(dir: &Path) -> bool {
    ["/dev", "/proc", "/sys"].iter().any(|d| dir.starts_with(d))
}

/// `/tmp/a/b` → `/tmp`: a temporary file's name is new each time.
fn widened(dir: PathBuf) -> PathBuf {
    ["/tmp", "/var/tmp"]
        .iter()
        .find(|t| dir.starts_with(t))
        .map_or(dir, PathBuf::from)
}

/// Each directory once, and none inside another.
fn outermost(dirs: impl Iterator<Item = PathBuf>) -> Vec<String> {
    let all: BTreeSet<PathBuf> = dirs.collect();
    all.iter()
        .filter(|d| !all.iter().any(|o| o != *d && d.starts_with(o)))
        .map(|d| d.to_string_lossy().into_owned())
        .collect()
}

#[derive(Debug, PartialEq)]
pub struct Suggestion {
    pub write: Vec<String>,
    pub connect: Vec<u16>,
    pub hide: Vec<String>,
}

/// `path` as seen from `base` (the process's working directory, or the directory a file
/// descriptor names), with `.` and `..` taken out by their names, not by following
/// links: what the process asked for, which is what a rule must name.
pub fn resolve(base: &Path, path: &Path) -> PathBuf {
    let joined = if path.is_absolute() {
        path.to_path_buf()
    } else {
        base.join(path)
    };
    let mut out = PathBuf::from("/");
    for c in joined.components() {
        match c {
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(n) => out.push(n),
            Component::RootDir | Component::CurDir | Component::Prefix(_) => {}
        }
    }
    out
}

/// `open` flags that write: what needs a write rule.
pub fn writes(flags: u64) -> bool {
    const O_WRONLY: u64 = 0o1;
    const O_RDWR: u64 = 0o2;
    const O_CREAT: u64 = 0o100;
    const O_TRUNC: u64 = 0o1000;
    flags & (O_WRONLY | O_RDWR | O_CREAT | O_TRUNC) != 0
}

/// The port and address in a `sockaddr` as `connect` got it; `None` for anything but
/// IPv4 and IPv6.
pub fn sockaddr(raw: &[u8]) -> Option<(u16, std::net::IpAddr)> {
    let family = u16::from_ne_bytes([*raw.first()?, *raw.get(1)?]);
    let port = u16::from_be_bytes([*raw.get(2)?, *raw.get(3)?]);
    match family {
        2 => {
            let a: [u8; 4] = raw.get(4..8)?.try_into().ok()?;
            Some((port, std::net::IpAddr::from(a)))
        }
        10 => {
            let a: [u8; 16] = raw.get(8..24)?.try_into().ok()?;
            Some((port, std::net::IpAddr::from(a)))
        }
        _ => None,
    }
}

/// `askr sandbox-report FILE`.
pub fn report(file: &Path) -> anyhow::Result<()> {
    let text =
        std::fs::read_to_string(file).map_err(|e| anyhow::anyhow!("{}: {e}", file.display()))?;
    let l: Learned = serde_json::from_str(&text)
        .map_err(|e| anyhow::anyhow!("{}: not a sandbox-learn file: {e}", file.display()))?;
    print!("{}", render(&l));
    Ok(())
}

/// The report: the suggested configuration, then what it rests on — for the workers,
/// then for each application Askr runs.
pub fn render(l: &Learned) -> String {
    use std::fmt::Write;
    let mut o = String::new();
    let minutes = l.updated.saturating_sub(l.started) / 60;
    let _ = writeln!(
        o,
        "# Learned from {} requests over {} min ({} system calls seen).",
        l.requests,
        minutes,
        l.events()
    );
    let _ = writeln!(
        o,
        "# A starting point, not a verdict: a code path this traffic never took (a password\n\
         # reset e-mail, an export, a webhook) is not in it, and would fail under it. Run the\n\
         # test suite and a staging day through it, and read the lists below.\n"
    );
    let _ = writeln!(o, "[server]");
    section(&mut o, &l.suggest(), &l.workers, &l.context.askr_ports);
    for (name, app) in &l.apps {
        let _ = writeln!(o);
        if name == "server" {
            let _ = writeln!(o, "[server.app]");
        } else {
            let _ = writeln!(o, "# In the [[site]] whose first host is {name:?}:");
            let _ = writeln!(o, "[site.app]");
        }
        section(
            &mut o,
            &l.suggest_app(app),
            &app.seen,
            &l.context.app_askr_ports,
        );
    }
    o
}

/// One section's keys, then the connections, writes and reads they come from.
fn section(o: &mut String, s: &Suggestion, seen: &Observed, askr_ports: &[u16]) {
    use std::fmt::Write;
    let quote = |v: &[String]| {
        v.iter()
            .map(|p| format!("{p:?}"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let _ = writeln!(o, "sandbox_write   = [{}]", quote(&s.write));
    let ports = s.connect.iter().map(u16::to_string).collect::<Vec<_>>();
    let _ = writeln!(o, "sandbox_connect = [{}]", ports.join(", "));
    let _ = writeln!(o, "sandbox_hide    = [{}]", quote(&s.hide));
    if seen.unreadable > 0 {
        let _ = writeln!(
            o,
            "\n# {} system calls could not be read: a process made itself non-dumpable\n\
             # (prctl PR_SET_DUMPABLE), so the master may not read its memory. What it did is\n\
             # missing from the lists below.",
            seen.unreadable
        );
    }

    let _ = writeln!(
        o,
        "\n# Connections, by port. sandbox_connect goes by port, not address."
    );
    if seen.connects.is_empty() {
        let _ = writeln!(o, "#   none");
    }
    for (port, p) in &seen.connects {
        let note = if p.kind == "udp" {
            "  (UDP: sandbox_connect doesn't restrict it)"
        } else if askr_ports.contains(port) {
            "  (Askr adds this itself)"
        } else {
            ""
        };
        let addrs = p.addrs.iter().cloned().collect::<Vec<_>>().join(", ");
        let _ = writeln!(
            o,
            "#   {port:>5} {:<7} {:>8}×  {addrs}{note}",
            p.kind, p.count
        );
    }
    if seen.connects.get(&443).is_some_and(|p| p.kind != "udp") {
        let _ = writeln!(
            o,
            "#   443: if these are calls to APIs that take a key, an [[egress.route]] can make\n\
             #   them instead, with the key out of reach, and 443 can leave sandbox_connect\n\
             #   (the proxy's own port is added for you). See docs/EGRESS.md."
        );
    }
    let _ = writeln!(o, "\n# Directories written in.");
    if seen.writes.is_empty() {
        let _ = writeln!(o, "#   none");
    }
    for (dir, n) in &seen.writes {
        let _ = writeln!(o, "#   {n:>8}×  {dir}");
    }
    let _ = writeln!(o, "\n# Files read, by top-level directory.");
    for (dir, n) in &seen.reads {
        let _ = writeln!(o, "#   {n:>8}×  {dir}");
    }
}

// --- the watching (Linux) ------------------------------------------------------------------

#[cfg(target_os = "linux")]
pub use watch::{exec_watch, flush, learning, observe_here, prepare, start};

#[cfg(not(target_os = "linux"))]
pub fn prepare() -> std::io::Result<()> {
    Err(std::io::Error::other("sandbox learning needs Linux"))
}
#[cfg(not(target_os = "linux"))]
pub fn start(_file: PathBuf, _context: Context, _apps: BTreeMap<String, AppLearned>) {}
#[cfg(not(target_os = "linux"))]
pub fn learning() -> bool {
    false
}
#[cfg(not(target_os = "linux"))]
pub struct Exec;
#[cfg(not(target_os = "linux"))]
impl Exec {
    pub fn enter(&self) -> std::io::Result<()> {
        Ok(())
    }
}
#[cfg(not(target_os = "linux"))]
pub fn exec_watch(_app: &str, _dir: &Path) -> Option<Exec> {
    None
}
#[cfg(not(target_os = "linux"))]
pub fn observe_here() {}
#[cfg(not(target_os = "linux"))]
pub fn flush() {}

#[cfg(target_os = "linux")]
mod watch {
    use super::{resolve, sockaddr, writes, AppLearned, Context, Learned};
    use std::collections::BTreeMap;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::FileExt;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicI32, Ordering};
    use std::sync::{Arc, Mutex, OnceLock};
    use std::time::Duration;

    /// The two ends of the channel a process sends its listener down: the master's, and
    /// the one every process forked after [`prepare`] inherits.
    static MASTER: AtomicI32 = AtomicI32::new(-1);
    static CHILD: AtomicI32 = AtomicI32::new(-1);
    static STATE: OnceLock<(PathBuf, Arc<Mutex<Learned>>)> = OnceLock::new();

    /// Whether this server learns: [`prepare`] made the channel.
    pub fn learning() -> bool {
        CHILD.load(Ordering::SeqCst) >= 0
    }

    /// In the master, before anything forks: the channel.
    pub fn prepare() -> std::io::Result<()> {
        let yama = std::fs::read_to_string("/proc/sys/kernel/yama/ptrace_scope")
            .ok()
            .and_then(|s| s.trim().parse::<u8>().ok())
            .unwrap_or(0);
        if yama >= 2 {
            return Err(std::io::Error::other(format!(
                "kernel.yama.ptrace_scope is {yama}: the master may not read its workers' \
                 memory, which learning needs (0 or 1)"
            )));
        }
        let mut fds = [0; 2];
        // SAFETY: a socketpair into a two-int array.
        let r = unsafe {
            libc::socketpair(
                libc::AF_UNIX,
                libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC,
                0,
                fds.as_mut_ptr(),
            )
        };
        if r != 0 {
            return Err(std::io::Error::last_os_error());
        }
        MASTER.store(fds[0], Ordering::SeqCst);
        CHILD.store(fds[1], Ordering::SeqCst);
        Ok(())
    }

    /// In the master, after [`prepare`] and before anything forks: take the listeners the
    /// processes send, and keep `file` up to date.
    pub fn start(file: PathBuf, context: Context, apps: BTreeMap<String, AppLearned>) {
        let mut l = Learned::new(context, now());
        l.apps = apps;
        let learned = Arc::new(Mutex::new(l));
        let _ = STATE.set((file, learned.clone()));
        let master = MASTER.load(Ordering::SeqCst);
        let _ = std::thread::Builder::new()
            .name("askr-learn".into())
            .spawn(move || loop {
                match receive(master) {
                    Ok((pid, fd, app)) => {
                        let learned = learned.clone();
                        let _ = std::thread::Builder::new()
                            .name(format!("askr-learn-{pid}"))
                            .spawn(move || serve(fd, learned, app));
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                    Err(e) => {
                        tracing::error!(error = %e, "sandbox learning: the channel failed");
                        return;
                    }
                }
            });
        let _ = std::thread::Builder::new()
            .name("askr-learn-save".into())
            .spawn(|| loop {
                std::thread::sleep(Duration::from_secs(5));
                flush();
            });
    }

    /// Write what has been learned to the file: whole, or not at all.
    pub fn flush() {
        let Some((file, learned)) = STATE.get() else {
            return;
        };
        let snapshot = {
            let mut l = learned.lock().unwrap_or_else(|p| p.into_inner());
            l.updated = now();
            if let Some(m) = crate::metrics::Metrics::get() {
                l.requests = m.status.iter().map(|s| s.load(Ordering::Relaxed)).sum();
            }
            l.clone()
        };
        // Beside it, with `.tmp` added: a learn file of its own named `*.tmp` stays apart.
        let mut tmp = file.as_os_str().to_owned();
        tmp.push(".tmp");
        let tmp = PathBuf::from(tmp);
        let write = serde_json::to_vec_pretty(&snapshot)
            .map_err(std::io::Error::other)
            .and_then(|json| private_write(&tmp, &json))
            .and_then(|()| std::fs::rename(&tmp, file));
        if let Err(e) = write {
            tracing::warn!(error = %e, file = %file.display(), "sandbox learning: could not save");
        }
    }

    /// Write `bytes` to `path` for its owner alone: the file names the application's
    /// paths, ports and addresses. Not through a link someone put in its place, and
    /// owner-only even if a file was there already.
    fn private_write(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
        use std::io::Write;
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path)?;
        f.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        f.write_all(bytes)
    }

    fn now() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0)
    }

    /// The system calls watched: what writes, what opens, and `connect`.
    #[cfg(target_arch = "x86_64")]
    const WATCHED: &[libc::c_long] = &[
        libc::SYS_open,
        libc::SYS_creat,
        libc::SYS_openat,
        libc::SYS_openat2,
        libc::SYS_mkdir,
        libc::SYS_mkdirat,
        libc::SYS_rename,
        libc::SYS_renameat,
        libc::SYS_renameat2,
        libc::SYS_unlink,
        libc::SYS_unlinkat,
        libc::SYS_rmdir,
        libc::SYS_link,
        libc::SYS_linkat,
        libc::SYS_symlink,
        libc::SYS_symlinkat,
        libc::SYS_truncate,
        libc::SYS_connect,
    ];
    #[cfg(target_arch = "aarch64")]
    const WATCHED: &[libc::c_long] = &[
        libc::SYS_openat,
        libc::SYS_openat2,
        libc::SYS_mkdirat,
        libc::SYS_renameat,
        libc::SYS_renameat2,
        libc::SYS_unlinkat,
        libc::SYS_linkat,
        libc::SYS_symlinkat,
        libc::SYS_truncate,
        libc::SYS_connect,
    ];
    #[cfg(target_arch = "x86_64")]
    const ARCH: u32 = 0xc000_003e; // AUDIT_ARCH_X86_64
    #[cfg(target_arch = "aarch64")]
    const ARCH: u32 = 0xc000_00b7; // AUDIT_ARCH_AARCH64

    /// The filter: the watched calls go to the listener, everything else is allowed.
    fn program() -> Vec<libc::sock_filter> {
        const LD_W_ABS: u16 = 0x20;
        const JEQ_K: u16 = 0x15;
        const RET_K: u16 = 0x06;
        let ins = |code, jt, jf, k| libc::sock_filter { code, jt, jf, k };
        let n = WATCHED.len() as u8;
        let mut p = vec![
            ins(LD_W_ABS, 0, 0, 4), // seccomp_data.arch
            ins(JEQ_K, 0, n + 1, ARCH),
            ins(LD_W_ABS, 0, 0, 0), // seccomp_data.nr
        ];
        for (i, nr) in WATCHED.iter().enumerate() {
            p.push(ins(JEQ_K, n - i as u8, 0, *nr as u32));
        }
        p.push(ins(RET_K, 0, 0, libc::SECCOMP_RET_ALLOW));
        p.push(ins(RET_K, 0, 0, libc::SECCOMP_RET_USER_NOTIF));
        p
    }

    /// In a process that runs the application's code, before it starts a thread: hand
    /// the watched calls to the master. Without the channel (not learning), nothing.
    pub fn observe_here() {
        let child = CHILD.load(Ordering::SeqCst);
        if child < 0 {
            return;
        }
        let prog = program();
        let fprog = libc::sock_fprog {
            len: prog.len() as u16,
            filter: prog.as_ptr() as *mut libc::sock_filter,
        };
        // SAFETY: a filter program that outlives the call; the kernel copies it.
        let fd = unsafe {
            libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0);
            libc::syscall(
                libc::SYS_seccomp,
                libc::SECCOMP_SET_MODE_FILTER,
                libc::SECCOMP_FILTER_FLAG_NEW_LISTENER,
                &fprog as *const libc::sock_fprog,
            )
        };
        if fd < 0 {
            tracing::error!(error = %std::io::Error::last_os_error(),
                "sandbox learning: this process can't be watched");
            return;
        }
        // SAFETY: the descriptor the call just returned, ours alone.
        let listener = unsafe { OwnedFd::from_raw_fd(fd as RawFd) };
        if let Err(e) = send(child, listener.as_raw_fd(), b"") {
            tracing::error!(error = %e, "sandbox learning: could not hand this process over");
        }
        // Dropped here: the master holds it now. A process that held its own listener
        // would wait for ever on a master that is gone.
    }

    /// Watching for a program Askr starts — an application's processes. Built in the
    /// parent, entered by the child between fork and exec, where nothing may allocate:
    /// the filter and the label are made here.
    pub struct Exec {
        prog: Vec<libc::sock_filter>,
        /// `name NUL build-directory`: whose calls these are, and what a path inside the
        /// application is relative to.
        label: Vec<u8>,
    }

    /// The watching for one of application `app`'s processes in `dir`; `None` when this
    /// server doesn't learn.
    pub fn exec_watch(app: &str, dir: &Path) -> Option<Exec> {
        if !learning() {
            return None;
        }
        let mut label = app.as_bytes().to_vec();
        label.push(0);
        label.extend_from_slice(dir.as_os_str().as_bytes());
        Some(Exec {
            prog: program(),
            label,
        })
    }

    impl Exec {
        /// In the child, after its sandbox and before exec: system calls and nothing else.
        /// The filter outlives the exec, and covers every process the program starts.
        pub fn enter(&self) -> std::io::Result<()> {
            self.enter_on(CHILD.load(Ordering::SeqCst))
        }

        fn enter_on(&self, sock: RawFd) -> std::io::Result<()> {
            let fprog = libc::sock_fprog {
                len: self.prog.len() as u16,
                filter: self.prog.as_ptr() as *mut libc::sock_filter,
            };
            // SAFETY: plain system calls on values this process owns; the program and the
            // label were built before the fork and are only read.
            unsafe {
                if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                let fd = libc::syscall(
                    libc::SYS_seccomp,
                    libc::SECCOMP_SET_MODE_FILTER,
                    libc::SECCOMP_FILTER_FLAG_NEW_LISTENER,
                    &fprog as *const libc::sock_fprog,
                );
                if fd < 0 {
                    return Err(std::io::Error::last_os_error());
                }
                let sent = send(sock, fd as RawFd, &self.label);
                // The master holds it now; the program must not.
                libc::close(fd as RawFd);
                sent
            }
        }
    }

    /// Room for one descriptor's control message, aligned as `cmsghdr` needs.
    #[repr(C, align(8))]
    struct Control([u8; 64]);

    /// The longest label: a name and a path.
    const LABEL_MAX: usize = 8192;

    /// Send the listener `fd`, with this process's pid and `label`, to the master. No
    /// allocation: it runs between fork and exec too.
    fn send(sock: RawFd, fd: RawFd, label: &[u8]) -> std::io::Result<()> {
        // SAFETY: getpid can't fail; the control buffer holds CMSG_SPACE for one
        // descriptor, which is far less than its size.
        unsafe {
            let pid = (libc::getpid() as u32).to_ne_bytes();
            let mut iov = [
                libc::iovec {
                    iov_base: pid.as_ptr() as *mut libc::c_void,
                    iov_len: pid.len(),
                },
                libc::iovec {
                    iov_base: label.as_ptr() as *mut libc::c_void,
                    iov_len: label.len().min(LABEL_MAX),
                },
            ];
            let space = libc::CMSG_SPACE(std::mem::size_of::<RawFd>() as u32) as usize;
            let mut control = Control([0; 64]);
            let mut msg: libc::msghdr = std::mem::zeroed();
            msg.msg_iov = iov.as_mut_ptr();
            msg.msg_iovlen = 2;
            msg.msg_control = control.0.as_mut_ptr() as *mut libc::c_void;
            msg.msg_controllen = space.min(control.0.len()) as _;
            let c = libc::CMSG_FIRSTHDR(&msg);
            (*c).cmsg_level = libc::SOL_SOCKET;
            (*c).cmsg_type = libc::SCM_RIGHTS;
            (*c).cmsg_len = libc::CMSG_LEN(std::mem::size_of::<RawFd>() as u32) as _;
            std::ptr::write_unaligned(libc::CMSG_DATA(c) as *mut RawFd, fd);
            if libc::sendmsg(sock, &msg, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
        }
        Ok(())
    }

    /// An application's process: its name and the build directory it runs in.
    type App = Option<(String, String)>;

    fn receive(sock: RawFd) -> std::io::Result<(u32, OwnedFd, App)> {
        let mut buf = vec![0u8; 4 + LABEL_MAX];
        let mut iov = libc::iovec {
            iov_base: buf.as_mut_ptr() as *mut libc::c_void,
            iov_len: buf.len(),
        };
        // SAFETY: as in `send`, receiving.
        let (n, fd) = unsafe {
            let mut control = Control([0; 64]);
            let mut msg: libc::msghdr = std::mem::zeroed();
            msg.msg_iov = &mut iov;
            msg.msg_iovlen = 1;
            msg.msg_control = control.0.as_mut_ptr() as *mut libc::c_void;
            msg.msg_controllen = control.0.len() as _;
            let n = libc::recvmsg(sock, &mut msg, libc::MSG_CMSG_CLOEXEC);
            if n < 0 {
                return Err(std::io::Error::last_os_error());
            }
            let c = libc::CMSG_FIRSTHDR(&msg);
            if c.is_null() || (*c).cmsg_type != libc::SCM_RIGHTS {
                return Err(std::io::Error::other("a message without a descriptor"));
            }
            let fd = std::ptr::read_unaligned(libc::CMSG_DATA(c) as *const RawFd);
            (n as usize, OwnedFd::from_raw_fd(fd))
        };
        if n < 4 {
            return Err(std::io::Error::other("a message without a pid"));
        }
        let pid = u32::from_ne_bytes([buf[0], buf[1], buf[2], buf[3]]);
        let label = &buf[4..n];
        let app = (!label.is_empty()).then(|| {
            let (name, dir) =
                label.split_at(label.iter().position(|&b| b == 0).unwrap_or(label.len()));
            (
                String::from_utf8_lossy(name).into_owned(),
                String::from_utf8_lossy(dir.get(1..).unwrap_or_default()).into_owned(),
            )
        });
        Ok((pid, fd, app))
    }

    /// Answer one process's notifications until it, and every process it started, is gone.
    fn serve(listener: OwnedFd, learned: Arc<Mutex<Learned>>, app: App) {
        if let Some((name, dir)) = &app {
            let mut l = learned.lock().unwrap_or_else(|p| p.into_inner());
            l.apps
                .entry(name.clone())
                .or_default()
                .dirs
                .insert(dir.clone());
        }
        let fd = listener.as_raw_fd();
        let mut warned = false;
        loop {
            let mut pfd = libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: one pollfd.
            let r = unsafe { libc::poll(&mut pfd, 1, 1000) };
            if r < 0 {
                if std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                    continue;
                }
                return;
            }
            if pfd.revents & libc::POLLIN == 0 {
                if pfd.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0 {
                    return;
                }
                continue;
            }
            // SAFETY: zeroed, as the kernel requires, and the size this libc and the
            // kernel agree on (stable since 5.0).
            let mut req: libc::seccomp_notif = unsafe { std::mem::zeroed() };
            if unsafe { libc::ioctl(fd, libc::SECCOMP_IOCTL_NOTIF_RECV, &mut req) } < 0 {
                // ENOENT: the process left between the poll and here.
                continue;
            }
            let seen = describe(&req);
            if matches!(seen, Seen::Unreadable) && !warned {
                warned = true;
                tracing::warn!(pid = req.pid, app = ?app.as_ref().map(|(name, _)| name),
                    "sandbox learning: this process made itself non-dumpable, so the master \
                     may not read its memory: what it opens and connects to is not seen \
                     (counted as unreadable in the report)");
            }
            // The memory read above belongs to this call only if it is still waiting.
            let valid =
                unsafe { libc::ioctl(fd, libc::SECCOMP_IOCTL_NOTIF_ID_VALID, &req.id) } == 0;
            let resp = libc::seccomp_notif_resp {
                id: req.id,
                val: 0,
                error: 0,
                flags: libc::SECCOMP_USER_NOTIF_FLAG_CONTINUE as u32,
            };
            // SAFETY: a response to the notification just received.
            unsafe { libc::ioctl(fd, libc::SECCOMP_IOCTL_NOTIF_SEND, &resp) };
            if valid {
                let mut l = learned.lock().unwrap_or_else(|p| p.into_inner());
                note(&mut l, app.as_ref().map(|(name, _)| name.as_str()), seen);
            }
        }
    }

    /// One call, noted for the workers or for application `app`.
    fn note(l: &mut Learned, app: Option<&str>, seen: Seen) {
        let Some(name) = app else {
            let o = &mut l.workers;
            o.events += 1;
            match seen {
                Seen::Write(p) => o.write(&p),
                Seen::WriteIn(d) => o.write_in(&d),
                Seen::Writes(a, b) => {
                    o.write(&a);
                    o.write(&b);
                }
                Seen::Read(p) => o.read(&p),
                Seen::Connect(port, kind, addr) => o.connect(port, kind, addr),
                Seen::Unreadable => o.unreadable += 1,
                Seen::Nothing => {}
            }
            return;
        };
        let a = l.apps.entry(name.to_string()).or_default();
        a.seen.events += 1;
        match seen {
            Seen::Write(p) => a.write(&p),
            Seen::WriteIn(d) => a.write_in(&d),
            Seen::Writes(x, y) => {
                a.write(&x);
                a.write(&y);
            }
            Seen::Read(p) => a.seen.read(&p),
            Seen::Connect(port, kind, addr) => a.seen.connect(port, kind, addr),
            Seen::Unreadable => a.seen.unreadable += 1,
            Seen::Nothing => {}
        }
    }

    enum Seen {
        Write(PathBuf),
        /// A file with no name yet made in this directory (`O_TMPFILE`).
        WriteIn(PathBuf),
        Writes(PathBuf, PathBuf),
        Read(PathBuf),
        /// Port, `tcp`/`udp`/`unknown`, address.
        Connect(u16, &'static str, String),
        /// The process's memory can't be read, so neither can what it asked for.
        Unreadable,
        Nothing,
    }

    /// What a call asked for; [`Seen::Unreadable`] when it could not be read because
    /// the process's memory is closed to the master.
    fn describe(req: &libc::seccomp_notif) -> Seen {
        match what(req) {
            Seen::Nothing if unreadable(req.pid as i32) => Seen::Unreadable,
            seen => seen,
        }
    }

    /// A process that made itself non-dumpable: its memory is closed to the master.
    fn unreadable(pid: i32) -> bool {
        matches!(mem(pid), Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied)
    }

    fn what(req: &libc::seccomp_notif) -> Seen {
        let pid = req.pid as i32;
        let a = req.data.args;
        let nr = req.data.nr as libc::c_long;
        let path = |dirfd: u64, ptr: u64| -> Option<PathBuf> {
            let p = read_cstr(pid, ptr)?;
            Some(resolve(&base(pid, dirfd as i32), Path::new(&p)))
        };
        let cwd = libc::AT_FDCWD as u32 as u64;
        // `O_TMPFILE` names the directory the file is made in, not the file.
        let tmpfile = libc::O_TMPFILE as u64;
        let opened = |p: Option<PathBuf>, flags: u64| match p {
            Some(p) if flags & tmpfile == tmpfile => Seen::WriteIn(p),
            Some(p) if writes(flags) => Seen::Write(p),
            Some(p) => Seen::Read(p),
            None => Seen::Nothing,
        };
        let one = |p: Option<PathBuf>| p.map_or(Seen::Nothing, Seen::Write);
        let two = |p: Option<PathBuf>, q: Option<PathBuf>| match (p, q) {
            (Some(p), Some(q)) => Seen::Writes(p, q),
            (Some(p), None) | (None, Some(p)) => Seen::Write(p),
            (None, None) => Seen::Nothing,
        };
        #[cfg(target_arch = "x86_64")]
        {
            match nr {
                libc::SYS_open => return opened(path(cwd, a[0]), a[1]),
                libc::SYS_creat => return one(path(cwd, a[0])),
                libc::SYS_mkdir | libc::SYS_unlink | libc::SYS_rmdir | libc::SYS_truncate => {
                    return one(path(cwd, a[0]))
                }
                libc::SYS_rename => return two(path(cwd, a[0]), path(cwd, a[1])),
                libc::SYS_link | libc::SYS_symlink => return one(path(cwd, a[1])),
                _ => {}
            }
        }
        match nr {
            libc::SYS_openat => opened(path(a[0], a[1]), a[2]),
            libc::SYS_openat2 => {
                // `struct open_how` starts with its flags.
                let flags = read(pid, a[2], 8)
                    .and_then(|b| b.try_into().ok())
                    .map(u64::from_ne_bytes)
                    .unwrap_or(0);
                opened(path(a[0], a[1]), flags)
            }
            libc::SYS_mkdirat | libc::SYS_unlinkat => one(path(a[0], a[1])),
            libc::SYS_truncate => one(path(cwd, a[0])),
            libc::SYS_renameat | libc::SYS_renameat2 => two(path(a[0], a[1]), path(a[2], a[3])),
            libc::SYS_linkat => one(path(a[2], a[3])),
            libc::SYS_symlinkat => one(path(a[1], a[2])),
            libc::SYS_connect => {
                let len = (a[2] as usize).min(128);
                match read(pid, a[1], len).as_deref().and_then(sockaddr) {
                    Some((port, ip)) => Seen::Connect(port, kind(pid, a[0] as i32), ip.to_string()),
                    None => Seen::Nothing,
                }
            }
            _ => Seen::Nothing,
        }
    }

    /// The directory a relative path is taken from: the working directory, or the one
    /// `dirfd` names.
    fn base(pid: i32, dirfd: i32) -> PathBuf {
        let link = if dirfd == libc::AT_FDCWD {
            format!("/proc/{pid}/cwd")
        } else {
            format!("/proc/{pid}/fd/{dirfd}")
        };
        std::fs::read_link(link).unwrap_or_else(|_| PathBuf::from("/"))
    }

    /// TCP or UDP: the protocol the socket's inode names in `system.sockprotoname`,
    /// read through its link in `/proc` before the call goes on. No copy of the
    /// descriptor (`pidfd_getfd`, which Docker's default seccomp profile refuses), and
    /// no race with a socket closed right after `connect`.
    fn kind(tid: i32, sock: i32) -> &'static str {
        let Ok(path) = std::ffi::CString::new(format!("/proc/{tid}/fd/{sock}")) else {
            return "unknown";
        };
        let mut buf = [0u8; 32];
        // SAFETY: a NUL-terminated path and name, and a buffer of the length given.
        let n = unsafe {
            libc::getxattr(
                path.as_ptr(),
                c"system.sockprotoname".as_ptr(),
                buf.as_mut_ptr().cast(),
                buf.len(),
            )
        };
        let name = match usize::try_from(n) {
            Ok(n) if n > 0 => buf[..n].strip_suffix(b"\0").unwrap_or(&buf[..n]),
            _ => return "unknown",
        };
        match name {
            b"TCP" | b"TCPv6" | b"MPTCP" | b"MPTCPv6" => "tcp",
            b"UDP" | b"UDPv6" | b"UDP-Lite" | b"UDPLITEv6" => "udp",
            _ => "unknown",
        }
    }

    fn mem(pid: i32) -> std::io::Result<std::fs::File> {
        std::fs::File::open(format!("/proc/{pid}/mem"))
    }

    fn read(pid: i32, addr: u64, len: usize) -> Option<Vec<u8>> {
        let mut buf = vec![0u8; len];
        let n = mem(pid).ok()?.read_at(&mut buf, addr).ok()?;
        buf.truncate(n);
        Some(buf)
    }

    /// A NUL-terminated string, read a page at most at a time so the end of a mapping
    /// doesn't fail the read.
    fn read_cstr(pid: i32, addr: u64) -> Option<String> {
        let f = mem(pid).ok()?;
        let mut out = Vec::new();
        let mut at = addr;
        while out.len() < 4096 {
            let chunk = (4096 - (at % 4096) as usize).min(256);
            let mut buf = vec![0u8; chunk];
            let n = f.read_at(&mut buf, at).ok()?;
            if n == 0 {
                return None;
            }
            if let Some(end) = buf[..n].iter().position(|b| *b == 0) {
                out.extend_from_slice(&buf[..end]);
                return Some(String::from_utf8_lossy(&out).into_owned());
            }
            out.extend_from_slice(&buf[..n]);
            at += n as u64;
        }
        None
    }

    #[cfg(test)]
    mod tests {
        /// A socket's type is known before it connects, whatever the family.
        #[test]
        fn a_socket_s_type_is_read_from_its_inode() {
            let tid = unsafe { libc::gettid() };
            let open = |family, ty| unsafe { libc::socket(family, ty, 0) };
            for (family, ty, kind) in [
                (libc::AF_INET, libc::SOCK_STREAM, "tcp"),
                (libc::AF_INET6, libc::SOCK_STREAM, "tcp"),
                (libc::AF_INET, libc::SOCK_DGRAM, "udp"),
                (libc::AF_INET6, libc::SOCK_DGRAM, "udp"),
                (libc::AF_UNIX, libc::SOCK_STREAM, "unknown"),
            ] {
                let fd = open(family, ty);
                assert!(fd >= 0);
                assert_eq!(super::kind(tid, fd), kind, "{family}/{ty}");
                unsafe { libc::close(fd) };
            }
            assert_eq!(super::kind(tid, -1), "unknown");
        }

        /// A process that makes itself non-dumpable can't have its memory read: its calls
        /// are counted as unreadable, not dropped without a word. Skipped where the test
        /// may read any process's memory anyway (CAP_SYS_PTRACE).
        #[test]
        fn a_process_closed_to_the_master_is_counted_not_lost() {
            let caps = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
            let eff = caps
                .lines()
                .find_map(|l| l.strip_prefix("CapEff:"))
                .and_then(|v| u64::from_str_radix(v.trim(), 16).ok())
                .unwrap_or(0);
            // CAP_SYS_PTRACE, from linux/capability.h; libc doesn't name it.
            const CAP_SYS_PTRACE: u32 = 19;
            if eff & (1 << CAP_SYS_PTRACE) != 0 {
                eprintln!("skipped: CAP_SYS_PTRACE reads a non-dumpable process anyway");
                return;
            }
            let mut fds = [0; 2];
            assert_eq!(
                unsafe {
                    libc::socketpair(libc::AF_UNIX, libc::SOCK_SEQPACKET, 0, fds.as_mut_ptr())
                },
                0
            );
            let exec = super::Exec {
                prog: super::program(),
                label: Vec::new(),
            };
            let path = c"/dev/null";
            // SAFETY: the child makes raw syscalls only and leaves with _exit.
            let pid = unsafe { libc::fork() };
            assert!(pid >= 0);
            if pid == 0 {
                unsafe {
                    if exec.enter_on(fds[1]).is_err() {
                        libc::_exit(10);
                    }
                    libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0);
                    libc::open(path.as_ptr(), libc::O_RDONLY);
                    libc::_exit(0);
                }
            }
            let (_, listener, app) = super::receive(fds[0]).unwrap();
            let learned = std::sync::Arc::new(std::sync::Mutex::new(super::Learned::default()));
            let l = learned.clone();
            let t = std::thread::spawn(move || super::serve(listener, l, app));
            let mut status = 0;
            unsafe { libc::waitpid(pid, &mut status, 0) };
            t.join().unwrap();
            assert_eq!(libc::WEXITSTATUS(status), 0, "10: not installed");
            let l = learned.lock().unwrap();
            assert!(l.workers.unreadable >= 1, "{:?}", l.workers);
            assert!(super::super::render(&l).contains("could not be read"));
        }

        /// The filter hands a watched call to the listener and lets the rest through, and
        /// what the master sees is what the process asked for — here for an application's
        /// process, entered as between fork and exec, so a write inside it is noted
        /// relative to it. In a forked child, so the test process keeps its own syscalls.
        #[test]
        fn a_watched_call_reaches_the_master_and_goes_on() {
            let mut fds = [0; 2];
            assert_eq!(
                unsafe {
                    libc::socketpair(libc::AF_UNIX, libc::SOCK_SEQPACKET, 0, fds.as_mut_ptr())
                },
                0
            );
            let dir = std::env::temp_dir().join(format!("askr-learn-{}", std::process::id()));
            std::fs::create_dir_all(dir.join("storage/tmp")).unwrap();
            let file = std::ffi::CString::new(dir.join("storage/w").to_str().unwrap()).unwrap();
            let tmp = std::ffi::CString::new(dir.join("storage/tmp").to_str().unwrap()).unwrap();
            let mut label = b"shop".to_vec();
            label.push(0);
            label.extend_from_slice(dir.to_str().unwrap().as_bytes());
            let exec = super::Exec {
                prog: super::program(),
                label,
            };
            // SAFETY: the child makes raw syscalls only and leaves with _exit.
            let pid = unsafe { libc::fork() };
            assert!(pid >= 0);
            if pid == 0 {
                unsafe {
                    if exec.enter_on(fds[1]).is_err() {
                        libc::_exit(10);
                    }
                    let w = libc::open(file.as_ptr(), libc::O_WRONLY | libc::O_CREAT, 0o600);
                    // Whether this filesystem has O_TMPFILE or not, the call is seen.
                    libc::open(tmp.as_ptr(), libc::O_TMPFILE | libc::O_RDWR, 0o600);
                    libc::_exit(if w >= 0 { 0 } else { 11 });
                }
            }
            let (got, listener, app) = super::receive(fds[0]).unwrap();
            assert_eq!(got, pid as u32);
            assert_eq!(
                app,
                Some(("shop".to_string(), dir.to_str().unwrap().to_string()))
            );
            let learned = std::sync::Arc::new(std::sync::Mutex::new(super::Learned::default()));
            let l = learned.clone();
            let t = std::thread::spawn(move || super::serve(listener, l, app));
            let mut status = 0;
            unsafe { libc::waitpid(pid, &mut status, 0) };
            t.join().unwrap();
            assert_eq!(
                libc::WEXITSTATUS(status),
                0,
                "10: not installed, 11: open failed"
            );
            assert!(dir.join("storage/w").exists(), "the call went on");
            let l = learned.lock().unwrap();
            let shop = &l.apps["shop"];
            assert!(shop.seen.writes.contains_key("storage"), "{shop:?}");
            // O_TMPFILE names the directory itself, not a file in it.
            assert!(shop.seen.writes.contains_key("storage/tmp"), "{shop:?}");
            assert!(l.workers.writes.is_empty(), "{:?}", l.workers);
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn learned() -> Learned {
        Learned::new(
            Context {
                apps: vec!["/srv/shop/releases/7".into(), "/srv/blog".into()],
                askr_ports: vec![9180, 19200],
                app_askr_ports: vec![9180],
                top_level: [
                    "/bin", "/etc", "/home", "/root", "/srv", "/opt", "/tmp", "/usr",
                ]
                .iter()
                .map(|s| s.to_string())
                .collect(),
            },
            0,
        )
    }

    /// Writes widen to what a deploy keeps writing to; ports to what Askr doesn't add and
    /// TCP restricts; hiding to the top-level directories nothing read and no application
    /// lives in.
    #[test]
    fn suggestions_come_from_what_was_seen() {
        let mut l = learned();
        for p in [
            "/srv/shop/releases/7/storage/framework/views/a.php",
            "/srv/shop/releases/7/storage/logs/laravel.log",
            "/srv/shop/releases/7/bootstrap/cache/config.php",
            "/srv/blog/storage/app/x",
            "/tmp/php123",
            "/tmp/a/b",
            "/dev/null",
            "/var/lib/thing/f",
        ] {
            l.workers.write(Path::new(p));
        }
        for p in [
            "/etc/hosts",
            "/usr/lib/x.so",
            "/opt/tool/lib.so",
            "/srv/blog/.env",
        ] {
            l.workers.read(Path::new(p));
        }
        l.workers.connect(5432, "tcp", "10.0.0.5".into());
        l.workers.connect(53, "udp", "10.0.0.2".into());
        l.workers.connect(9180, "tcp", "127.0.0.1".into());
        l.workers.connect(6379, "unknown", "127.0.0.1".into());
        let s = l.suggest();
        assert_eq!(
            s.write,
            [
                "/srv/blog/storage",
                "/srv/shop/releases/7/bootstrap",
                "/srv/shop/releases/7/storage",
                "/tmp",
                "/var/lib/thing",
            ]
        );
        assert_eq!(s.connect, [5432, 6379]);
        assert_eq!(s.hide, ["/home", "/root"]);
        let text = render(&l);
        assert!(text.contains("sandbox_connect = [5432, 6379]"), "{text}");
        assert!(text.contains("UDP"), "{text}");
        assert!(text.contains("Askr adds this itself"), "{text}");
        assert!(text.contains("A starting point"), "{text}");
        // Only Askr's ports: kept, since an empty sandbox_connect would restrict nothing.
        let mut only = learned();
        only.workers.connect(9180, "tcp", "127.0.0.1".into());
        only.workers.connect(53, "udp", "10.0.0.2".into());
        assert_eq!(only.suggest().connect, [9180]);
        let back: Learned = serde_json::from_str(&serde_json::to_string(&l).unwrap()).unwrap();
        assert_eq!(back, l);
    }

    #[test]
    fn paths_and_addresses_are_read_as_the_process_meant_them() {
        assert_eq!(
            resolve(Path::new("/srv/app"), Path::new("storage/../storage/./x")),
            PathBuf::from("/srv/app/storage/x")
        );
        assert_eq!(
            resolve(Path::new("/x"), Path::new("/../tmp/y")),
            PathBuf::from("/tmp/y")
        );
        assert!(writes(0o1) && writes(0o2) && writes(0o100) && writes(0o1000));
        assert!(!writes(0o0) && !writes(0o2000000));
        let v4 = [2, 0, 0x15, 0x38, 10, 0, 0, 5, 0, 0, 0, 0, 0, 0, 0, 0];
        assert_eq!(sockaddr(&v4), Some((5432, "10.0.0.5".parse().unwrap())));
        let mut v6 = vec![10, 0, 0x18, 0xeb, 0, 0, 0, 0];
        v6.extend(std::net::Ipv6Addr::LOCALHOST.octets());
        assert_eq!(sockaddr(&v6), Some((6379, "::1".parse().unwrap())));
        assert_eq!(sockaddr(&[1, 0, b'/', b'x']), None);
        let mut l = Observed::default();
        for i in 0..10 {
            l.connect(443, "tcp", format!("10.0.0.{i}"));
        }
        assert_eq!(l.connects[&443].addrs.len(), ADDRS);
        assert_eq!(l.connects[&443].count, 10);
    }

    /// An application's writes inside it are relative — through `current` or in the
    /// build it resolved to, the same `storage` — so the suggestion holds for every
    /// build. The egress proxy's port is Askr's to add, as for the workers.
    #[test]
    fn an_application_s_suggestions_hold_for_every_build() {
        let mut l = learned();
        let mut app = AppLearned {
            dirs: [
                "/srv/api/current",
                "/srv/api/releases/3",
                "/srv/api/releases/4",
            ]
            .iter()
            .map(|s| s.to_string())
            .collect(),
            ..AppLearned::default()
        };
        for p in [
            "/srv/api/current/storage/logs/laravel.log",
            "/srv/api/releases/4/storage/framework/cache/x",
            "/srv/api/releases/3/bootstrap/cache/routes.php",
            "/srv/api/releases/4/.env.tmp",
            "/tmp/upload-1/part",
            "/proc/self/attr/current",
        ] {
            app.write(Path::new(p));
        }
        app.seen.read(Path::new("/etc/ssl/certs/ca.pem"));
        app.seen.connect(5432, "tcp", "10.0.0.5".into());
        app.seen.connect(9180, "tcp", "127.0.0.1".into());
        app.seen.connect(53, "udp", "10.0.0.2".into());
        let s = l.suggest_app(&app);
        assert_eq!(s.write, ["/tmp", "."], "{:?}", app.seen.writes);
        assert!(app.seen.writes.contains_key("storage/logs"));
        assert!(app.seen.writes.contains_key("storage/framework/cache"));
        assert_eq!(s.connect, [5432]);
        assert_eq!(s.hide, ["/home", "/root", "/opt"]);

        // Without the write in the directory itself, only what is inside it.
        app.seen.writes.remove(".");
        assert_eq!(l.suggest_app(&app).write, ["/tmp", "bootstrap", "storage"]);

        l.apps.insert("server".into(), app.clone());
        l.apps.insert("shop.example".into(), app);
        let text = render(&l);
        assert!(
            text.contains(
                "\n[server.app]\nsandbox_write   = [\"/tmp\", \"bootstrap\", \"storage\"]"
            ),
            "{text}"
        );
        assert!(
            text.contains("first host is \"shop.example\":\n[site.app]"),
            "{text}"
        );
        let app_part = text.split_once("\n[server.app]\n").unwrap().1;
        assert!(app_part.contains("sandbox_connect = [5432]\n"), "{text}");
        assert!(
            app_part
                .lines()
                .any(|x| x.contains(" 9180 ") && x.ends_with("(Askr adds this itself)")),
            "{text}"
        );
        let back: Learned = serde_json::from_str(&serde_json::to_string(&l).unwrap()).unwrap();
        assert_eq!(back, l);
    }

    /// The report says when calls could not be read, and points calls to 443 at the
    /// egress proxy.
    #[test]
    fn the_report_says_what_it_could_not_see_and_where_443_could_go() {
        let mut l = learned();
        l.workers.connect(443, "tcp", "1.2.3.4".into());
        l.workers.unreadable = 7;
        l.workers.write_in(Path::new("/srv/blog/storage/tmp"));
        l.workers.write_in(Path::new("/proc/self"));
        assert_eq!(
            l.workers.writes.keys().collect::<Vec<_>>(),
            ["/srv/blog/storage/tmp"]
        );
        let text = render(&l);
        assert!(text.contains("7 system calls could not be read"), "{text}");
        assert!(text.contains("[[egress.route]]"), "{text}");
        let quiet = render(&learned());
        assert!(!quiet.contains("could not be read") && !quiet.contains("egress"));
    }

    /// A file 1.12.0 wrote, before applications were watched, still reads.
    #[test]
    fn a_file_from_before_applications_reads() {
        let old = r#"{"version":1,"started":1,"updated":61,"requests":3,"events":2,
            "writes":{"/srv/a/storage":1},"reads":{"/etc":1},"connects":{},
            "context":{"apps":["/srv/a"],"askr_ports":[],"top_level":["/etc","/home"]}}"#;
        let l: Learned = serde_json::from_str(old).unwrap();
        assert_eq!(l.workers.events, 2);
        assert!(l.apps.is_empty());
        assert_eq!(l.suggest().write, ["/srv/a/storage"]);
    }
}
