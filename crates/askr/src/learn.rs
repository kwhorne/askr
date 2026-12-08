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
    /// System calls seen.
    pub events: u64,
    /// Directories something was created, written, renamed or removed in, with how often.
    pub writes: BTreeMap<String, u64>,
    /// Files opened for reading, counted by their top-level directory (`/home`).
    pub reads: BTreeMap<String, u64>,
    /// Connections, by port.
    pub connects: BTreeMap<u16, Port>,
    /// What the report needs to know about the server that learned it.
    pub context: Context,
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
    /// The applications' directories: the parent of each docroot, each `[*.app] dir`.
    pub apps: Vec<String>,
    /// The ports Askr adds to `sandbox_connect` itself.
    pub askr_ports: Vec<u16>,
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

    /// Something was written at `path` (absolute): the directory it is in is noted.
    pub fn write(&mut self, path: &Path) {
        if under(path, "/dev") || under(path, "/proc") || under(path, "/sys") {
            return;
        }
        let dir = path.parent().unwrap_or(Path::new("/"));
        *self
            .writes
            .entry(dir.to_string_lossy().into_owned())
            .or_default() += 1;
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

    /// The configuration this run suggests.
    pub fn suggest(&self) -> Suggestion {
        let apps: Vec<PathBuf> = self.context.apps.iter().map(PathBuf::from).collect();
        // Each directory written in, widened to what a deploy keeps writing to: the
        // first directory inside an application (`storage`), or `/tmp`.
        let mut write: BTreeSet<PathBuf> = BTreeSet::new();
        for dir in self.writes.keys() {
            let dir = PathBuf::from(dir);
            let wide = apps
                .iter()
                .filter(|a| dir.starts_with(a) && dir != **a)
                .max_by_key(|a| a.components().count())
                .and_then(|a| {
                    let first = dir.strip_prefix(a).ok()?.components().next()?;
                    Some(a.join(first))
                })
                .or_else(|| {
                    ["/tmp", "/var/tmp"]
                        .iter()
                        .find(|t| dir.starts_with(t))
                        .map(PathBuf::from)
                })
                .unwrap_or(dir);
            write.insert(wide);
        }
        let write: Vec<String> = write
            .iter()
            .filter(|d| !write.iter().any(|o| o != *d && d.starts_with(o)))
            .map(|d| d.to_string_lossy().into_owned())
            .collect();

        let connect: Vec<u16> = self
            .connects
            .iter()
            .filter(|(port, p)| p.kind != "udp" && !self.context.askr_ports.contains(port))
            .map(|(port, _)| *port)
            .collect();

        let hide: Vec<String> = self
            .context
            .top_level
            .iter()
            .filter(|t| {
                let name = t.trim_start_matches('/');
                !ESSENTIAL.contains(&name)
                    && !self.reads.contains_key(*t)
                    && !apps.iter().any(|a| a.starts_with(t))
                    && !self.writes.keys().any(|w| Path::new(w).starts_with(t))
            })
            .cloned()
            .collect();
        Suggestion {
            write,
            connect,
            hide,
        }
    }
}

#[derive(Debug, PartialEq)]
pub struct Suggestion {
    pub write: Vec<String>,
    pub connect: Vec<u16>,
    pub hide: Vec<String>,
}

fn under(path: &Path, dir: &str) -> bool {
    path.starts_with(dir)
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

/// The report: the suggested configuration, then what it rests on.
pub fn render(l: &Learned) -> String {
    use std::fmt::Write;
    let s = l.suggest();
    let mut o = String::new();
    let minutes = l.updated.saturating_sub(l.started) / 60;
    let _ = writeln!(
        o,
        "# Learned from {} requests over {} min ({} system calls seen).",
        l.requests, minutes, l.events
    );
    let _ = writeln!(
        o,
        "# A starting point, not a verdict: a code path this traffic never took (a password\n\
         # reset e-mail, an export, a webhook) is not in it, and would fail under it. Run the\n\
         # test suite and a staging day through it, and read the lists below.\n"
    );
    let quote = |v: &[String]| {
        v.iter()
            .map(|p| format!("{p:?}"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let _ = writeln!(o, "[server]");
    let _ = writeln!(o, "sandbox_write   = [{}]", quote(&s.write));
    let _ = writeln!(
        o,
        "sandbox_connect = [{}]",
        s.connect
            .iter()
            .map(u16::to_string)
            .collect::<Vec<_>>()
            .join(", ")
    );
    let _ = writeln!(o, "sandbox_hide    = [{}]", quote(&s.hide));

    let _ = writeln!(
        o,
        "\n# Connections, by port. sandbox_connect goes by port, not address."
    );
    if l.connects.is_empty() {
        let _ = writeln!(o, "#   none");
    }
    for (port, p) in &l.connects {
        let note = if p.kind == "udp" {
            "  (UDP: sandbox_connect doesn't restrict it)"
        } else if l.context.askr_ports.contains(port) {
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
    let _ = writeln!(o, "\n# Directories written in.");
    if l.writes.is_empty() {
        let _ = writeln!(o, "#   none");
    }
    for (dir, n) in &l.writes {
        let _ = writeln!(o, "#   {n:>8}×  {dir}");
    }
    let _ = writeln!(o, "\n# Files read, by top-level directory.");
    for (dir, n) in &l.reads {
        let _ = writeln!(o, "#   {n:>8}×  {dir}");
    }
    o
}

// --- the watching (Linux) ------------------------------------------------------------------

#[cfg(target_os = "linux")]
pub use watch::{flush, observe_here, prepare, start};

#[cfg(not(target_os = "linux"))]
pub fn prepare() -> std::io::Result<()> {
    Err(std::io::Error::other("sandbox learning needs Linux"))
}
#[cfg(not(target_os = "linux"))]
pub fn start(_file: PathBuf, _context: Context) {}
#[cfg(not(target_os = "linux"))]
pub fn observe_here() {}
#[cfg(not(target_os = "linux"))]
pub fn flush() {}

#[cfg(target_os = "linux")]
mod watch {
    use super::{resolve, sockaddr, writes, Context, Learned};
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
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
    pub fn start(file: PathBuf, context: Context) {
        let learned = Arc::new(Mutex::new(Learned::new(context, now())));
        let _ = STATE.set((file, learned.clone()));
        let master = MASTER.load(Ordering::SeqCst);
        let _ = std::thread::Builder::new()
            .name("askr-learn".into())
            .spawn(move || loop {
                match receive(master) {
                    Ok((pid, fd)) => {
                        let learned = learned.clone();
                        let _ = std::thread::Builder::new()
                            .name(format!("askr-learn-{pid}"))
                            .spawn(move || serve(fd, learned));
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
        let tmp = file.with_extension("tmp");
        let write = serde_json::to_vec_pretty(&snapshot)
            .map_err(std::io::Error::other)
            .and_then(|json| std::fs::write(&tmp, json))
            .and_then(|()| std::fs::rename(&tmp, file));
        if let Err(e) = write {
            tracing::warn!(error = %e, file = %file.display(), "sandbox learning: could not save");
        }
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
        if let Err(e) = send(child, listener.as_raw_fd()) {
            tracing::error!(error = %e, "sandbox learning: could not hand this process over");
        }
        // Dropped here: the master holds it now. A process that held its own listener
        // would wait for ever on a master that is gone.
    }

    fn send(sock: RawFd, fd: RawFd) -> std::io::Result<()> {
        let pid = std::process::id().to_ne_bytes();
        let mut iov = libc::iovec {
            iov_base: pid.as_ptr() as *mut libc::c_void,
            iov_len: pid.len(),
        };
        // SAFETY: a control buffer sized by CMSG_SPACE for one descriptor.
        unsafe {
            let space = libc::CMSG_SPACE(std::mem::size_of::<RawFd>() as u32) as usize;
            let mut control = vec![0u8; space];
            let mut msg: libc::msghdr = std::mem::zeroed();
            msg.msg_iov = &mut iov;
            msg.msg_iovlen = 1;
            msg.msg_control = control.as_mut_ptr() as *mut libc::c_void;
            msg.msg_controllen = space as _;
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

    fn receive(sock: RawFd) -> std::io::Result<(u32, OwnedFd)> {
        let mut pid = [0u8; 4];
        let mut iov = libc::iovec {
            iov_base: pid.as_mut_ptr() as *mut libc::c_void,
            iov_len: pid.len(),
        };
        // SAFETY: as in `send`, receiving.
        unsafe {
            let space = libc::CMSG_SPACE(std::mem::size_of::<RawFd>() as u32) as usize;
            let mut control = vec![0u8; space];
            let mut msg: libc::msghdr = std::mem::zeroed();
            msg.msg_iov = &mut iov;
            msg.msg_iovlen = 1;
            msg.msg_control = control.as_mut_ptr() as *mut libc::c_void;
            msg.msg_controllen = space as _;
            if libc::recvmsg(sock, &mut msg, libc::MSG_CMSG_CLOEXEC) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            let c = libc::CMSG_FIRSTHDR(&msg);
            if c.is_null() || (*c).cmsg_type != libc::SCM_RIGHTS {
                return Err(std::io::Error::other("a message without a descriptor"));
            }
            let fd = std::ptr::read_unaligned(libc::CMSG_DATA(c) as *const RawFd);
            Ok((u32::from_ne_bytes(pid), OwnedFd::from_raw_fd(fd)))
        }
    }

    /// Answer one process's notifications until it, and every process it started, is gone.
    fn serve(listener: OwnedFd, learned: Arc<Mutex<Learned>>) {
        let fd = listener.as_raw_fd();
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
                l.events += 1;
                match seen {
                    Seen::Write(p) => l.write(&p),
                    Seen::Writes(a, b) => {
                        l.write(&a);
                        l.write(&b);
                    }
                    Seen::Read(p) => l.read(&p),
                    Seen::Connect(port, kind, addr) => l.connect(port, kind, addr),
                    Seen::Nothing => {}
                }
            }
        }
    }

    enum Seen {
        Write(PathBuf),
        Writes(PathBuf, PathBuf),
        Read(PathBuf),
        /// Port, `tcp`/`udp`/`unknown`, address.
        Connect(u16, &'static str, String),
        Nothing,
    }

    fn describe(req: &libc::seccomp_notif) -> Seen {
        let pid = req.pid as i32;
        let a = req.data.args;
        let nr = req.data.nr as libc::c_long;
        let path = |dirfd: u64, ptr: u64| -> Option<PathBuf> {
            let p = read_cstr(pid, ptr)?;
            Some(resolve(&base(pid, dirfd as i32), Path::new(&p)))
        };
        let cwd = libc::AT_FDCWD as u32 as u64;
        let opened = |p: Option<PathBuf>, flags: u64| match p {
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

    fn mem(pid: i32) -> Option<std::fs::File> {
        std::fs::File::open(format!("/proc/{pid}/mem")).ok()
    }

    fn read(pid: i32, addr: u64, len: usize) -> Option<Vec<u8>> {
        let mut buf = vec![0u8; len];
        let n = mem(pid)?.read_at(&mut buf, addr).ok()?;
        buf.truncate(n);
        Some(buf)
    }

    /// A NUL-terminated string, read a page at most at a time so the end of a mapping
    /// doesn't fail the read.
    fn read_cstr(pid: i32, addr: u64) -> Option<String> {
        let f = mem(pid)?;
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

        /// The filter hands a watched call to the listener and lets the rest through, and
        /// what the master sees is what the process asked for. In a forked child, so the
        /// test process keeps its own syscalls.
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
            std::fs::create_dir_all(&dir).unwrap();
            let file = std::ffi::CString::new(dir.join("w").to_str().unwrap()).unwrap();
            let prog = super::program();
            // SAFETY: the child makes raw syscalls only and leaves with _exit.
            let pid = unsafe { libc::fork() };
            assert!(pid >= 0);
            if pid == 0 {
                unsafe {
                    let fprog = libc::sock_fprog {
                        len: prog.len() as u16,
                        filter: prog.as_ptr() as *mut libc::sock_filter,
                    };
                    libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0);
                    let fd = libc::syscall(
                        libc::SYS_seccomp,
                        libc::SECCOMP_SET_MODE_FILTER,
                        libc::SECCOMP_FILTER_FLAG_NEW_LISTENER,
                        &fprog as *const libc::sock_fprog,
                    );
                    if fd < 0 || super::send(fds[1], fd as i32).is_err() {
                        libc::_exit(10);
                    }
                    libc::close(fd as i32);
                    let w = libc::open(file.as_ptr(), libc::O_WRONLY | libc::O_CREAT, 0o600);
                    libc::_exit(if w >= 0 { 0 } else { 11 });
                }
            }
            let (_, listener) = super::receive(fds[0]).unwrap();
            let learned = std::sync::Arc::new(std::sync::Mutex::new(super::Learned::default()));
            let l = learned.clone();
            let t = std::thread::spawn(move || super::serve(listener, l));
            let mut status = 0;
            unsafe { libc::waitpid(pid, &mut status, 0) };
            t.join().unwrap();
            assert_eq!(
                libc::WEXITSTATUS(status),
                0,
                "10: not installed, 11: open failed"
            );
            assert!(dir.join("w").exists(), "the call went on");
            let l = learned.lock().unwrap();
            assert!(
                l.writes.contains_key(dir.to_str().unwrap()),
                "{:?}",
                l.writes
            );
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
            l.write(Path::new(p));
        }
        for p in [
            "/etc/hosts",
            "/usr/lib/x.so",
            "/opt/tool/lib.so",
            "/srv/blog/.env",
        ] {
            l.read(Path::new(p));
        }
        l.connect(5432, "tcp", "10.0.0.5".into());
        l.connect(53, "udp", "10.0.0.2".into());
        l.connect(9180, "tcp", "127.0.0.1".into());
        l.connect(6379, "unknown", "127.0.0.1".into());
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
        let mut l = Learned::default();
        for i in 0..10 {
            l.connect(443, "tcp", format!("10.0.0.{i}"));
        }
        assert_eq!(l.connects[&443].addrs.len(), ADDRS);
        assert_eq!(l.connects[&443].count, 10);
    }
}
