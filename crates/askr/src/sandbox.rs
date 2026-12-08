//! Optional process hardening (Linux): a seccomp syscall filter and a Landlock
//! filesystem sandbox, applied in each serving worker.
//!
//! The point: shrink the blast radius of a PHP-level exploit. Even if an attacker
//! achieves code execution inside PHP, `--sandbox` means the worker **cannot spawn
//! a process** (no shell — `execve`/`execveat` return EPERM) and, with Landlock,
//! **cannot write outside a small allowlist** (no dropping a webshell into the
//! docroot). No effect off Linux (and Landlock degrades gracefully on kernels
//! without it).

use std::path::PathBuf;

/// What the sandbox allows the worker to write to (the app still reads freely so
/// PHP/templates/config keep working).
#[derive(Clone, Default)]
pub struct SandboxConfig {
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub write_paths: Vec<PathBuf>,
    /// `sandbox_hide`: paths the worker may not read (see [`readable_except`]). Other
    /// processes' `/proc` entries are hidden with them.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub hide: Vec<PathBuf>,
    /// Readable even under a hidden path: what the worker itself needs (see
    /// [`worker_reallow`]).
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub reallow: Vec<PathBuf>,
    /// `sandbox_connect` with the ports Askr adds: the only TCP ports the process may
    /// connect to. Empty: connections are not restricted.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub connect: Vec<u16>,
    /// Refuse to serve unless the sandbox actually applied.
    ///
    /// Without this the sandbox is advisory: a kernel without Landlock, a container
    /// without the seccomp capability, or a missing feature logs a warning and the
    /// worker serves traffic looking exactly like one that hardened successfully.
    /// That is the wrong default to *change* — an upgrade that started refusing to
    /// boot would be worse than the warning — so it is opt-in, and when it is on the
    /// worker exits rather than serve unprotected.
    pub required: bool,
}

/// What the sandbox actually achieved, as opposed to what was asked for.
///
/// Deliberately not Linux-gated: the policy below is the part worth testing, and it
/// should compile and be tested on every platform even though only Linux can apply
/// anything.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Report {
    /// The seccomp filter is installed on every thread.
    pub seccomp: bool,
    /// The Landlock ABI the restriction was built for, if the filesystem is
    /// restricted at all. `None` when the kernel enforced nothing — which, under
    /// best-effort compatibility, `restrict_self` reports as success.
    pub landlock_abi: Option<u8>,
    /// The kernel enforced some but not all of the requested access rights: an
    /// older Landlock than [`LANDLOCK_ABI`] asks for. Still a restriction, just a
    /// narrower one, and worth knowing about.
    pub landlock_partial: bool,
    /// The kernel's own Landlock ABI, 0 when it has none or nothing was asked of it.
    pub kernel_abi: u8,
    /// TCP connections are restricted to `connect` (Landlock ABI 4, Linux 6.7).
    pub connect: bool,
}

/// What `report` fails to deliver against `cfg` — `None` when the sandbox is whole.
///
/// `required` means both halves, and that is the point. Seccomp alone blocks
/// `execve`, which is not how a webshell runs here: Askr *interprets* PHP in-process,
/// so a `.php` file written into the docroot needs no process creation at all.
/// Landlock write rules are the control for that, so a "required" sandbox without
/// them would be a promise the sandbox cannot keep.
pub fn shortfall(cfg: &SandboxConfig, report: &Report) -> Option<String> {
    let mut missing: Vec<&str> = Vec::new();
    if !report.seccomp {
        missing.push("seccomp (process creation is not blocked)");
    }
    if cfg.write_paths.is_empty() {
        missing.push(
            "sandbox_write (no filesystem restriction was requested, so PHP can \
                      still write a file into the docroot)",
        );
    }
    if (!cfg.write_paths.is_empty() || !cfg.hide.is_empty()) && report.landlock_abi.is_none() {
        missing.push("landlock (the filesystem is not restricted)");
    }
    if !cfg.connect.is_empty() && !report.connect {
        missing.push(CONNECT_NEEDS);
    }
    if missing.is_empty() {
        None
    } else {
        Some(missing.join("; "))
    }
}

/// What a kernel without Landlock's network rules leaves out.
const CONNECT_NEEDS: &str =
    "sandbox_connect (restricting TCP connections needs Landlock ABI 4, Linux 6.7)";

/// Write rules enforced on a kernel that can't refuse truncating (Landlock before ABI 3):
/// a file outside the write paths can still be emptied, though not written. Warned
/// about, not refused, even when `required`: what `required` promises the workers is
/// that no file can be written into the docroot, and that holds. Refusing would also
/// stop workers that start today on Linux 6.1 (Debian 12) after an upgrade.
pub fn truncate_unguarded(cfg: &SandboxConfig, report: &Report) -> bool {
    !cfg.write_paths.is_empty() && report.landlock_abi.is_some() && report.kernel_abi < 3
}

/// Apply the sandbox and, when `required`, refuse to serve if it did not take.
///
/// Exits rather than returns: this runs in a freshly forked worker before it accepts
/// anything, so there is nothing to unwind and nobody to report to. The supervisor's
/// crash-loop guard turns a fleet-wide failure into one clear "giving up" rather than
/// an endless respawn.
pub fn apply_or_refuse(cfg: &SandboxConfig) -> Report {
    let report = apply(cfg);
    attest(&report);
    if truncate_unguarded(cfg, &report) {
        tracing::warn!(
            kernel_abi = report.kernel_abi,
            "landlock: this kernel can't refuse truncating a file outside sandbox_write \
             (needs Landlock ABI 3, Linux 6.2): PHP can still empty a file it may not write"
        );
    }
    if cfg.required {
        if let Some(missing) = shortfall(cfg, &report) {
            tracing::error!(
                missing = %missing,
                "sandbox is REQUIRED and did not fully apply — refusing to serve. \
                 Fix the kernel/container capability or drop sandbox_required."
            );
            // EX_CONFIG: the environment cannot satisfy the configuration.
            std::process::exit(78);
        }
        tracing::info!(
            landlock_abi = report.landlock_abi,
            "sandbox is required and fully applied"
        );
    }
    report
}

/// Record what this worker achieved in the shared metrics region, for `/api/status`.
fn attest(report: &Report) {
    use std::sync::atomic::Ordering;
    if let Some(m) = crate::metrics::Metrics::get() {
        m.sandbox_workers.fetch_add(1, Ordering::Relaxed);
        if report.seccomp {
            m.sandbox_seccomp.fetch_add(1, Ordering::Relaxed);
        }
        if let Some(abi) = report.landlock_abi {
            m.sandbox_landlock.fetch_add(1, Ordering::Relaxed);
            m.sandbox_landlock_abi.store(abi as u64, Ordering::Relaxed);
        }
        if report.connect {
            m.sandbox_connect.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// Apply the sandbox to the current process (all threads). Best-effort: failures
/// are logged, not fatal, so a missing kernel feature can't take the server down.
#[cfg(target_os = "linux")]
pub fn apply(cfg: &SandboxConfig) -> Report {
    let mut report = Report::default();
    // Landlock is opt-in via write paths or hidden paths — a wrong allowlist would
    // break the app, so we only restrict the filesystem when the operator asks.
    if !cfg.write_paths.is_empty() || !cfg.hide.is_empty() || !cfg.connect.is_empty() {
        report.kernel_abi = kernel_abi();
        let fs = !cfg.write_paths.is_empty() || !cfg.hide.is_empty();
        let enforced = landlock_restrict(cfg);
        if let Ok(Enforced::Fully | Enforced::Partially) = enforced {
            report.connect = !cfg.connect.is_empty() && report.kernel_abi >= 4;
            if report.connect {
                tracing::info!(
                    ports = ?cfg.connect,
                    "landlock: TCP connections restricted to these ports"
                );
            } else if !cfg.connect.is_empty() {
                tracing::warn!(
                    kernel_abi = report.kernel_abi,
                    "landlock: {CONNECT_NEEDS}; not applied"
                );
            }
        }
        match enforced {
            // The network part alone says nothing about the filesystem.
            Ok(_) if !fs => {}
            Ok(Enforced::Fully) => {
                report.landlock_abi = Some(LANDLOCK_ABI);
                tracing::info!(
                    abi = LANDLOCK_ABI,
                    writable = cfg.write_paths.len(),
                    hidden = cfg.hide.len(),
                    "landlock: filesystem restricted"
                )
            }
            Ok(Enforced::Partially) => {
                report.landlock_abi = Some(LANDLOCK_ABI);
                report.landlock_partial = true;
                tracing::warn!(
                    requested_abi = LANDLOCK_ABI,
                    writable = cfg.write_paths.len(),
                    "landlock: filesystem restricted, but the kernel is older than the \
                     requested ABI and enforced only part of it"
                )
            }
            // Best-effort compatibility turns "this kernel has no Landlock" into a
            // successful call that restricts nothing. That is not applied.
            Ok(Enforced::Not) => tracing::warn!("landlock: kernel has no Landlock; not applied"),
            Err(e) => tracing::warn!(error = %e, "landlock: not applied"),
        }
    }
    match seccomp_no_exec() {
        Ok(()) => {
            report.seccomp = true;
            tracing::info!("seccomp: process creation blocked (no execve/ptrace)")
        }
        Err(e) => tracing::warn!(error = %e, "seccomp: not applied"),
    }
    report
}

/// Landlock alone, for a process that runs the application's code without the worker
/// sandbox: a worker with `sandbox` off, a queue worker, the scheduler, a `[[sidecar]]`
/// command. It keeps the process from reading the egress proxy's key files (and other
/// processes' `/proc` entries) and, with `sandbox_connect`, from connecting anywhere
/// else; nothing else is restricted. A process that can't have what `required` asks for
/// exits rather than run.
pub fn restrict_outside(config: &crate::server::Config) {
    let keys = crate::egress::hidden(config.egress.as_deref());
    if keys.is_empty() && config.sandbox_connect.is_empty() {
        return;
    }
    let cfg = SandboxConfig {
        write_paths: Vec::new(),
        hide: keys,
        reallow: worker_reallow(config),
        // Learning must see where it connects, not refuse it.
        connect: if config.sandbox_learn.is_some() {
            Vec::new()
        } else {
            config.sandbox_connect.clone()
        },
        required: false,
    };
    if cfg.hide.is_empty() && cfg.connect.is_empty() {
        return;
    }
    let (hidden, connect) = landlock_outside(&cfg);
    if !cfg.connect.is_empty() && connect {
        if let Some(m) = crate::metrics::Metrics::get() {
            m.sandbox_connect
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }
    if !cfg.hide.is_empty() && !hidden && config.egress.as_ref().is_some_and(|e| e.required) {
        tracing::error!(
            "[egress] required = true, and the key files could not be hidden from this \
             process — refusing to run"
        );
        std::process::exit(78);
    }
    if !cfg.connect.is_empty() && !connect {
        if config.sandbox_required {
            tracing::error!("{CONNECT_NEEDS}, and sandbox_required is set — refusing to run");
            std::process::exit(78);
        }
        tracing::warn!("landlock: {CONNECT_NEEDS}; not applied to this process");
    }
}

/// Whether the key files are hidden, and whether connections are restricted.
#[cfg(target_os = "linux")]
fn landlock_outside(cfg: &SandboxConfig) -> (bool, bool) {
    match landlock_restrict(cfg) {
        Ok(Enforced::Fully | Enforced::Partially) => (true, kernel_abi() >= 4),
        Ok(Enforced::Not) => (false, false),
        Err(e) => {
            tracing::warn!(error = %e, "landlock: not applied to this process");
            (false, false)
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn landlock_outside(_cfg: &SandboxConfig) -> (bool, bool) {
    (false, false)
}

#[cfg(not(target_os = "linux"))]
pub fn apply(_cfg: &SandboxConfig) -> Report {
    tracing::warn!("--sandbox is only enforced on Linux; ignored on this OS");
    Report::default()
}

/// The Landlock ABI this build asks for: the newest the crate knows.
///
/// Not probed from the kernel at runtime, and deliberately so — the crate keeps that
/// probe private, because asking for `from_all(<whatever this kernel has>)` would make
/// the restriction differ between machines. Asking for a fixed, newest ABI with
/// best-effort compatibility does the opposite: the same request everywhere, enforced
/// as fully as each kernel can, and the gap reported. V6 adds nothing to filesystem
/// rights over V5 (ioctl), V4 (network), V3 (truncate), V2 (re-parenting) — all of
/// which were missing while this was pinned to V1.
const LANDLOCK_ABI: u8 = 6;

/// How much of the requested ruleset the kernel took.
#[cfg(target_os = "linux")]
enum Enforced {
    Fully,
    Partially,
    Not,
}

/// Restrict the filesystem: read+execute everywhere but under `hide` (so PHP, its
/// extensions and the app keep working), and write only under `write_paths`.
#[cfg(target_os = "linux")]
fn landlock_restrict(cfg: &SandboxConfig) -> anyhow::Result<Enforced> {
    use landlock::{
        Access, AccessFs, AccessNet, CompatLevel, Compatible, NetPort, PathFd, Ruleset,
        RulesetAttr, RulesetCreatedAttr, RulesetStatus, ABI,
    };

    let abi = ABI::V6;
    let net = !cfg.connect.is_empty();
    let write = !cfg.write_paths.is_empty();
    let read = !cfg.hide.is_empty();
    let mut handled = landlock::BitFlags::<AccessFs>::empty();
    if write {
        handled |= AccessFs::from_all(abi);
    }
    if read {
        handled |= AccessFs::from_read(abi) | AccessFs::Refer;
    }
    // Explicit, not defaulted: the caller reads `RulesetStatus` to tell "enforced"
    // from "the kernel has no Landlock and the call succeeded anyway", and that only
    // means something if best-effort is what was asked for.
    let mut ruleset = Ruleset::default().set_compatibility(CompatLevel::BestEffort);
    if !handled.is_empty() {
        ruleset = ruleset.handle_access(handled)?;
    }
    if net {
        ruleset = ruleset.handle_access(AccessNet::ConnectTcp)?;
    }
    let mut ruleset = ruleset.create()?;

    let readable = AccessFs::from_read(abi) & handled;
    if read {
        // Moving or linking a file from one directory to another (Landlock's `Refer`) is
        // denied by every ruleset unless granted: with only the hiding asked for, a PHP
        // `link()` or a Rust `fs::rename` from /tmp into storage failed with EXDEV. Granted
        // where reading is, so nothing moves into or out of what is hidden. With write
        // rules too, the write paths carry it.
        let readable = if write {
            readable
        } else {
            readable | (handled & AccessFs::Refer)
        };
        for p in readable_paths(&cfg.hide, &cfg.reallow) {
            ruleset = add_path(ruleset, &p, readable, abi)?;
        }
        // This process's own /proc entry, resolved here, in the process it is for.
        if let Ok(fd) = PathFd::new("/proc/self") {
            ruleset = ruleset.add_rule(landlock::PathBeneath::new(fd, readable))?;
        }
    } else if !readable.is_empty() {
        // Read/execute the whole filesystem.
        ruleset = ruleset.add_rule(landlock::PathBeneath::new(PathFd::new("/")?, readable))?;
    }

    // Full access (incl. write) only under the allowlisted paths.
    for p in &cfg.write_paths {
        ruleset = add_path(ruleset, p, AccessFs::from_all(abi) & handled, abi)?;
    }

    for port in &cfg.connect {
        ruleset = ruleset.add_rule(NetPort::new(*port, AccessNet::ConnectTcp))?;
    }

    let status = ruleset.restrict_self()?;
    Ok(match status.ruleset {
        RulesetStatus::FullyEnforced => Enforced::Fully,
        RulesetStatus::PartiallyEnforced => Enforced::Partially,
        RulesetStatus::NotEnforced => Enforced::Not,
    })
}

/// Add `access` beneath `path`, narrowed to the rights a file can have when it is not a
/// directory. A path that does not exist is skipped: nothing can be read or written there.
#[cfg(target_os = "linux")]
fn add_path(
    ruleset: landlock::RulesetCreated,
    path: &std::path::Path,
    access: landlock::BitFlags<landlock::AccessFs>,
    abi: landlock::ABI,
) -> anyhow::Result<landlock::RulesetCreated> {
    use landlock::{AccessFs, PathBeneath, PathFd, RulesetCreatedAttr};
    let Ok(fd) = PathFd::new(path) else {
        return Ok(ruleset);
    };
    let access = if path.is_dir() {
        access
    } else {
        access & AccessFs::from_file(abi)
    };
    if access.is_empty() {
        return Ok(ruleset);
    }
    Ok(ruleset.add_rule(PathBeneath::new(fd, access))?)
}

/// Everything readable when `hide` is: the complement of `hide` (with `/proc`, so other
/// processes are hidden), `/proc`'s entries that are not processes, and `reallow`.
#[cfg(target_os = "linux")]
fn readable_paths(hide: &[PathBuf], reallow: &[PathBuf]) -> Vec<PathBuf> {
    let mut hidden: Vec<PathBuf> = hide.to_vec();
    hidden.push(PathBuf::from("/proc"));
    let mut out = readable_except(std::path::Path::new("/"), &hidden);
    if let Ok(rd) = std::fs::read_dir("/proc") {
        for e in rd.flatten() {
            let name = e.file_name();
            let numeric = name.to_string_lossy().bytes().all(|b| b.is_ascii_digit());
            // `self` and `thread-self` are links to a process; the caller adds its own.
            if !numeric && name != "self" && name != "thread-self" {
                out.push(e.path());
            }
        }
    }
    out.extend(reallowed(hide, reallow));
    out
}

/// The grants for `reallow`, the paths a process must read whatever is hidden. One that
/// holds a hidden path is not granted whole, which would grant what is hidden under it
/// — with a docroot of `/app`, the directory above it is `/`, and nothing was hidden at
/// all. It is granted like any directory above a hidden path: everything in it but that.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn reallowed(hide: &[PathBuf], reallow: &[PathBuf]) -> Vec<PathBuf> {
    let hidden: Vec<PathBuf> = hide.iter().filter_map(|p| hidden_at(p)).collect();
    let mut out = Vec::new();
    for r in reallow {
        let real = r.canonicalize().unwrap_or_else(|_| r.clone());
        if hidden.iter().any(|h| h.starts_with(&real)) {
            out.extend(readable_except(&real, hide));
        } else {
            out.push(r.clone());
        }
    }
    out
}

/// The reallowed paths that hold a hidden one, for the startup log: what is in them is
/// granted as it is when a process starts (see [`reallowed`]).
pub fn reallow_holding_hidden(hide: &[PathBuf], reallow: &[PathBuf]) -> Vec<PathBuf> {
    let hidden: Vec<PathBuf> = hide.iter().filter_map(|p| hidden_at(p)).collect();
    reallow
        .iter()
        .filter(|r| {
            let real = r.canonicalize().unwrap_or_else(|_| (*r).clone());
            // `/` is walked anyway: everything but the hidden paths.
            real.parent().is_some() && hidden.iter().any(|h| h.starts_with(&real))
        })
        .cloned()
        .collect()
}

/// Hidden paths under `/etc`. Landlock grants files, not names, so the files beside a
/// hidden path, and beside each directory above it, are granted as they are when a
/// process starts; one replaced later by a new file — `/etc/resolv.conf` written by
/// NetworkManager, `/etc/hosts` — is a file that process cannot read until it restarts.
pub fn hidden_under_etc(hide: &[PathBuf]) -> Vec<PathBuf> {
    hide.iter()
        .filter(|p| hidden_at(p).is_some_and(|h| h.starts_with("/etc")))
        .cloned()
        .collect()
}

/// The paths to grant so that everything under `root` is readable except `hide`.
///
/// Landlock only allows, so hiding a path means allowing its siblings, and its
/// ancestors' siblings, up to `root`. A symbolic link is followed to where it leads: a
/// link into a hidden directory is not granted, and one that leads to an ancestor of a
/// hidden path is left to the walk that reaches that directory itself — granting
/// `/lib` whole, when it is a link to `/usr/lib`, would grant what is hidden under it.
/// A hidden path that does not exist yet is hidden where it would appear: its directory
/// is walked like any ancestor, so a key file deleted and written again, or a directory
/// created later, is not readable either. (It used to hide nothing, and the directory
/// around it was granted whole — a worker started while a key file was missing could
/// read the key once it was back.)
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub fn readable_except(root: &std::path::Path, hide: &[PathBuf]) -> Vec<PathBuf> {
    let hide: Vec<PathBuf> = hide.iter().filter_map(|p| hidden_at(p)).collect();
    let mut out = Vec::new();
    if let Ok(root) = root.canonicalize() {
        if !hide.iter().any(|h| root.starts_with(h)) {
            walk_except(&root, &hide, &mut out);
        }
    }
    out
}

/// Where a hidden path is, for the walk: its real path, or, if it doesn't exist, the real
/// path of its nearest ancestor that does, with the rest of the path after it. `None`
/// only for a relative path, which `sandbox_hide` and `secret_file` never are.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn hidden_at(p: &std::path::Path) -> Option<PathBuf> {
    if let Ok(real) = p.canonicalize() {
        return Some(real);
    }
    if !p.is_absolute() {
        return None;
    }
    let mut rest: Vec<&std::ffi::OsStr> = Vec::new();
    let mut at = p;
    loop {
        rest.push(at.file_name()?);
        at = at.parent()?;
        if let Ok(real) = at.canonicalize() {
            return Some(rest.iter().rev().fold(real, |acc, n| acc.join(n)));
        }
    }
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn walk_except(dir: &std::path::Path, hide: &[PathBuf], out: &mut Vec<PathBuf>) {
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for e in rd.flatten() {
        let p = e.path();
        let Ok(real) = p.canonicalize() else {
            continue;
        };
        if hide.iter().any(|h| real.starts_with(h)) {
            continue; // hidden, or inside what is
        }
        if hide.iter().any(|h| h.starts_with(&real)) {
            let link = e.file_type().is_ok_and(|t| t.is_symlink());
            if !link {
                walk_except(&real, hide, out);
            }
            continue;
        }
        // The path just checked, not the name: a link swapped in between would
        // otherwise be followed to wherever it leads now.
        out.push(real);
    }
}

/// What a worker reads even under a hidden path: the applications it serves (each
/// docroot and the directory above it, `ASKR_APP_BASE`), the worker script's directory,
/// the TLS certificate's and key's directories (a renewal replaces the files), Askr's own
/// directory (a release keeps libphp beside it), the write paths, and where the
/// applications' top-level symbolic links lead — a deploy's `.env` and `storage` are
/// usually links into a shared directory.
pub fn worker_reallow(config: &crate::server::Config) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    let mut app = |p: &std::path::Path| {
        dirs.push(p.to_path_buf());
        if let Some(parent) = p.parent() {
            dirs.push(parent.to_path_buf());
        }
    };
    app(&config.docroot);
    for s in &config.sites {
        app(&s.docroot);
    }
    if let Some(base) = std::env::var_os("ASKR_APP_BASE") {
        dirs.push(PathBuf::from(base));
    }
    for f in [&config.worker_script, &config.tls_cert, &config.tls_key]
        .into_iter()
        .flatten()
    {
        if let Some(parent) = f.parent() {
            dirs.push(parent.to_path_buf());
        }
    }
    if let Some(dir) = std::env::current_exe()
        .ok()
        .and_then(|e| e.parent().map(|p| p.to_path_buf()))
    {
        dirs.push(dir);
    }
    dirs.extend(config.sandbox_write.iter().cloned());
    with_link_targets(dirs)
}

/// `dirs`, made absolute and deduplicated, with where each one's top-level symbolic
/// links lead.
pub fn with_link_targets(dirs: Vec<PathBuf>) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = Vec::new();
    let push = |p: PathBuf, out: &mut Vec<PathBuf>| {
        if let Ok(real) = p.canonicalize() {
            if !out.contains(&real) {
                out.push(real);
            }
        }
    };
    for d in dirs {
        if let Ok(rd) = std::fs::read_dir(&d) {
            for e in rd.flatten() {
                if e.file_type().is_ok_and(|t| t.is_symlink()) {
                    push(e.path(), &mut out);
                }
            }
        }
        push(d, &mut out);
    }
    out
}

/// Block process creation and debugging syscalls (return EPERM so PHP's exec()
/// fails gracefully rather than killing the worker). TSYNC covers all threads.
#[cfg(target_os = "linux")]
pub(crate) fn seccomp_no_exec() -> anyhow::Result<()> {
    let prog = no_exec_filter()?;
    seccompiler::apply_filter_all_threads(&prog)
        .map_err(|e| anyhow::anyhow!("seccomp apply: {e}"))?;
    Ok(())
}

/// The syscalls that start a program or reach into another process: `execve`, and the
/// ways to read a process's memory or take its file descriptors (`pidfd_getfd`, which
/// would hand over the egress proxy's connections and key file).
#[cfg(target_os = "linux")]
const NO_EXEC: [libc::c_long; 6] = [
    libc::SYS_execve,
    libc::SYS_execveat,
    libc::SYS_ptrace,
    libc::SYS_process_vm_readv,
    libc::SYS_process_vm_writev,
    libc::SYS_pidfd_getfd,
];

#[cfg(target_os = "linux")]
fn no_exec_filter() -> anyhow::Result<seccompiler::BpfProgram> {
    use seccompiler::{BpfProgram, SeccompAction, SeccompFilter};
    use std::collections::BTreeMap;

    let mut rules: BTreeMap<i64, Vec<seccompiler::SeccompRule>> = BTreeMap::new();
    for sc in NO_EXEC {
        rules.insert(sc, vec![]); // empty rule set = always match this syscall
    }

    #[cfg(target_arch = "x86_64")]
    let arch = seccompiler::TargetArch::x86_64;
    #[cfg(target_arch = "aarch64")]
    let arch = seccompiler::TargetArch::aarch64;

    let filter = SeccompFilter::new(
        rules,
        SeccompAction::Allow, // default: allow everything else
        SeccompAction::Errno(libc::EPERM as u32), // denied syscalls → EPERM
        arch,
    )
    .map_err(|e| anyhow::anyhow!("seccomp filter: {e}"))?;
    let prog: BpfProgram = filter
        .try_into()
        .map_err(|e| anyhow::anyhow!("seccomp compile: {e}"))?;
    Ok(prog)
}

// --- processes Askr starts --------------------------------------------------------------

/// A Landlock sandbox for a binary Askr starts itself (`[server.app]`, `[site.app]`; see
/// `crate::managed`). The parent builds the ruleset; the child enters it between fork and
/// exec, so the application runs restricted from its first instruction. Landlock is
/// inherited across `exec` and by every process the application starts, so the
/// `schedule:run` children of `schedule:work` are covered without asking them.
///
/// There is no seccomp half, unlike the workers' sandbox: the application starts
/// processes of its own by design.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ChildSandbox {
    /// Where it may write. A relative path is taken from the build's directory, so a
    /// deploy's `storage` symlink is followed to the shared directory it points at.
    pub write: Vec<PathBuf>,
    /// The TCP ports it may connect to. Empty: connections are not restricted.
    pub connect: Vec<u16>,
    /// Paths it may not read, with other processes' `/proc` entries (see
    /// [`readable_except`]). Its build directory, its binary's directory, the write paths
    /// and where the build's top-level links lead stay readable.
    pub hide: Vec<PathBuf>,
    /// Do not start it unless all of the above is enforced.
    pub required: bool,
}

/// How much of a [`ChildSandbox`] a kernel enforces.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct ChildEnforcement {
    /// `full`, `partial` (an older Landlock: enforced, but with fewer rights or without
    /// the network part) or `none`.
    pub level: &'static str,
    /// The kernel's Landlock ABI; 0 when it has none.
    pub kernel_abi: u8,
    /// What was asked for and is not enforced. With `required`, nothing is started.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub missing: Option<String>,
}

/// Truncating a file is a right of its own from Landlock ABI 3 on; before it, a process
/// that may write nowhere can still empty any file its user may write.
const TRUNCATE: &str = "sandbox_write is not whole: truncating files outside it needs \
                        Landlock ABI 3 (Linux 6.2) to be refused";

/// Judge `sb` against a kernel whose Landlock ABI is `kernel_abi` (0: none). Pure, so the
/// policy is tested everywhere, not only where Landlock exists.
pub fn child_enforcement(sb: &ChildSandbox, kernel_abi: u8) -> ChildEnforcement {
    let fs = !sb.write.is_empty() || !sb.hide.is_empty();
    let net = !sb.connect.is_empty();
    let net_ok = kernel_abi >= 4;
    let mut missing: Vec<&str> = Vec::new();
    if kernel_abi == 0 {
        missing.push("landlock (this kernel has none, so nothing is restricted)");
    } else {
        if !sb.write.is_empty() && kernel_abi < 3 {
            missing.push(TRUNCATE);
        }
        if net && !net_ok {
            missing.push(
                "sandbox_connect (restricting TCP connections needs Landlock ABI 4, Linux 6.7)",
            );
        }
    }
    let level = if kernel_abi == 0 || (!fs && !net_ok) {
        "none"
    } else if !missing.is_empty() || kernel_abi < LANDLOCK_ABI {
        "partial"
    } else {
        "full"
    };
    ChildEnforcement {
        level,
        kernel_abi,
        missing: (!missing.is_empty()).then(|| missing.join("; ")),
    }
}

/// The running kernel's Landlock ABI, 0 when it has none.
#[cfg(target_os = "linux")]
pub fn kernel_abi() -> u8 {
    const LANDLOCK_CREATE_RULESET_VERSION: libc::c_uint = 1;
    // SAFETY: the documented version query — no attribute, size 0 — allocates nothing and
    // returns the ABI or -1.
    let v = unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            std::ptr::null::<libc::c_void>(),
            0usize,
            LANDLOCK_CREATE_RULESET_VERSION,
        )
    };
    if v < 0 {
        0
    } else {
        v.min(255) as u8
    }
}

#[cfg(not(target_os = "linux"))]
pub fn kernel_abi() -> u8 {
    0
}

/// Build the ruleset for one process of an application in `dir`. `None` when this kernel
/// enforces none of it. The descriptor is close-on-exec: the child enters the ruleset
/// with [`enter_child`] and the application never sees it.
#[cfg(target_os = "linux")]
pub fn prepare_child(
    sb: &ChildSandbox,
    dir: &std::path::Path,
    command: &std::path::Path,
) -> anyhow::Result<Option<std::os::fd::OwnedFd>> {
    use landlock::{
        Access, AccessFs, AccessNet, CompatLevel, Compatible, NetPort, PathBeneath, PathFd,
        Ruleset, RulesetAttr, RulesetCreatedAttr, ABI,
    };

    let abi = ABI::V6;
    let (write, read) = (!sb.write.is_empty(), !sb.hide.is_empty());
    let mut ruleset = Ruleset::default().set_compatibility(CompatLevel::BestEffort);
    if write {
        ruleset = ruleset.handle_access(AccessFs::from_all(abi))?;
    } else if read {
        ruleset = ruleset.handle_access(AccessFs::from_read(abi) | AccessFs::Refer)?;
    }
    if !sb.connect.is_empty() {
        ruleset = ruleset.handle_access(AccessNet::ConnectTcp)?;
    }
    let mut created = ruleset.create()?;
    // As for the workers: moving a file between directories it may read (see
    // `landlock_restrict`), unless the write paths are what carry that.
    let readable = if write {
        AccessFs::from_read(abi)
    } else {
        AccessFs::from_read(abi) | AccessFs::Refer
    };
    if read {
        let mut keep = vec![dir.to_path_buf()];
        if let Some(bin_dir) = dir.join(command).parent() {
            keep.push(bin_dir.to_path_buf());
        }
        keep.extend(sb.write.iter().map(|p| dir.join(p)));
        // Its own /proc entry is added by the child, which is the only process that can
        // name it: see `enter_child`.
        for p in readable_paths(&sb.hide, &with_link_targets(keep)) {
            created = add_path(created, &p, readable, abi)?;
        }
    } else if write {
        created = created.add_rule(PathBeneath::new(PathFd::new("/")?, readable))?;
    }
    if write {
        // `/dev/null` always: it is where a process sends what it does not want, and a
        // child started with its output discarded opens it for writing.
        let paths = sb
            .write
            .iter()
            .map(|p| dir.join(p))
            .chain(std::iter::once(PathBuf::from("/dev/null")));
        for p in paths {
            if !p.exists() {
                tracing::warn!(
                    path = %p.display(),
                    "app sandbox: a sandbox_write path does not exist, so nothing can be \
                     written there"
                );
            }
            created = add_path(created, &p, AccessFs::from_all(abi), abi)?;
        }
    }
    for port in &sb.connect {
        created = created.add_rule(NetPort::new(*port, AccessNet::ConnectTcp))?;
    }
    Ok(created.into())
}

#[cfg(not(target_os = "linux"))]
pub fn prepare_child(
    _sb: &ChildSandbox,
    _dir: &std::path::Path,
    _command: &std::path::Path,
) -> anyhow::Result<Option<std::os::fd::OwnedFd>> {
    Ok(None)
}

/// Enter a ruleset from [`prepare_child`]. Runs in the child between fork and exec, so it
/// makes system calls and nothing else: no allocation, no lock.
///
/// With `own_proc`, it first lets the process read its own `/proc` entry: only the child
/// can name it, as `/proc/self`. The ruleset is this child's alone — the parent builds
/// one per process — so adding to it here changes no other process's.
#[cfg(target_os = "linux")]
pub fn enter_child(fd: std::os::fd::RawFd, own_proc: bool) -> std::io::Result<()> {
    // The kernel's `struct landlock_path_beneath_attr`, which is packed.
    #[repr(C, packed)]
    struct PathBeneathAttr {
        allowed_access: u64,
        parent_fd: i32,
    }
    const LANDLOCK_RULE_PATH_BENEATH: libc::c_int = 1;
    // Execute | ReadFile | ReadDir: the read rights, which every Landlock ABI has.
    const READ: u64 = 1 | 4 | 8;
    // SAFETY: plain system calls on values owned by this process; the path is a
    // NUL-terminated literal and the attribute lives on this stack frame.
    unsafe {
        if own_proc {
            let proc_fd = libc::open(
                c"/proc/self".as_ptr(),
                libc::O_PATH | libc::O_CLOEXEC | libc::O_DIRECTORY,
            );
            if proc_fd < 0 {
                return Err(std::io::Error::last_os_error());
            }
            let attr = PathBeneathAttr {
                allowed_access: READ,
                parent_fd: proc_fd,
            };
            let r = libc::syscall(
                libc::SYS_landlock_add_rule,
                fd,
                LANDLOCK_RULE_PATH_BENEATH,
                &attr as *const PathBeneathAttr,
                0u32,
            );
            libc::close(proc_fd);
            if r != 0 {
                return Err(std::io::Error::last_os_error());
            }
        }
        // Landlock requires it of an unprivileged process; it also keeps a setuid binary
        // from gaining what the sandbox takes away.
        if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
            return Err(std::io::Error::last_os_error());
        }
        if libc::syscall(libc::SYS_landlock_restrict_self, fd, 0u32) != 0 {
            return Err(std::io::Error::last_os_error());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {

    /// Every syscall in the filter fails with EPERM once it is installed — the one that
    /// takes another process's file descriptors as well as `execve`. Checked in a forked
    /// child, so the test process keeps its own syscalls.
    #[cfg(target_os = "linux")]
    #[test]
    fn the_filter_blocks_exec_and_taking_another_process_s_fds() {
        let prog = no_exec_filter().unwrap();
        let path = c"/bin/true";
        let argv = [path.as_ptr(), std::ptr::null()];
        let envp = [std::ptr::null::<libc::c_char>()];
        // SAFETY: the child makes raw syscalls only and leaves with _exit.
        let pid = unsafe { libc::fork() };
        assert!(pid >= 0);
        if pid == 0 {
            let code = unsafe {
                let eperm = |r: libc::c_long| r == -1 && *libc::__errno_location() == libc::EPERM;
                // A container's own filter (Docker's default) may already refuse it.
                if eperm(libc::syscall(libc::SYS_pidfd_getfd, -1, 0, 0)) {
                    libc::_exit(13);
                }
                if seccompiler::apply_filter(&prog).is_err() {
                    libc::_exit(10);
                }
                // A bad pidfd: EBADF if the call got through, EPERM if the filter stopped it.
                if !eperm(libc::syscall(libc::SYS_pidfd_getfd, -1, 0, 0)) {
                    libc::_exit(11);
                }
                if !eperm(libc::execve(path.as_ptr(), argv.as_ptr(), envp.as_ptr()) as libc::c_long)
                {
                    libc::_exit(12);
                }
                0
            };
            unsafe { libc::_exit(code) };
        }
        let mut status = 0;
        unsafe { libc::waitpid(pid, &mut status, 0) };
        assert!(libc::WIFEXITED(status), "status {status}");
        if libc::WEXITSTATUS(status) == 13 {
            eprintln!("pidfd_getfd is refused here already (a container's filter): not tested");
            return;
        }
        assert_eq!(
            libc::WEXITSTATUS(status),
            0,
            "10: not applied, 11: pidfd_getfd, 12: execve"
        );
    }

    use super::*;

    /// Restricted connections asked for and not enforced (a kernel before Landlock ABI 4)
    /// are a shortfall: `required` refuses to serve, and says why.
    #[test]
    fn a_required_sandbox_with_connect_needs_the_network_rules() {
        let cfg = SandboxConfig {
            write_paths: vec![PathBuf::from("/var/www/app/storage")],
            connect: vec![5432],
            required: true,
            ..Default::default()
        };
        let whole = Report {
            seccomp: true,
            landlock_abi: Some(6),
            landlock_partial: false,
            kernel_abi: 6,
            connect: true,
        };
        assert_eq!(shortfall(&cfg, &whole), None);
        let old = Report {
            landlock_partial: true,
            kernel_abi: 3,
            connect: false,
            ..whole.clone()
        };
        let missing = shortfall(&cfg, &old).expect("no network rules must be a shortfall");
        assert!(missing.contains("sandbox_connect"), "got {missing}");
        assert!(missing.contains("6.7"), "got {missing}");
        // Without `connect`, the same kernel is no shortfall.
        let fs_only = SandboxConfig {
            connect: Vec::new(),
            ..cfg
        };
        assert_eq!(shortfall(&fs_only, &old), None);
    }

    /// The policy, which is the part worth testing — and testable everywhere, unlike
    /// the syscalls it judges.
    #[test]
    fn a_required_sandbox_is_both_halves_or_nothing() {
        let full = SandboxConfig {
            write_paths: vec![PathBuf::from("/var/www/app/storage")],
            required: true,
            ..Default::default()
        };

        assert_eq!(
            shortfall(
                &full,
                &Report {
                    seccomp: true,
                    landlock_abi: Some(6),
                    landlock_partial: false,
                    kernel_abi: 6,
                    connect: false,
                }
            ),
            None,
            "both halves applied is the only whole sandbox"
        );
        // An older kernel enforcing part of the requested ruleset is still a
        // filesystem restriction — narrower, reported, not a shortfall.
        assert_eq!(
            shortfall(
                &full,
                &Report {
                    seccomp: true,
                    landlock_abi: Some(6),
                    landlock_partial: true,
                    kernel_abi: 5,
                    connect: false,
                }
            ),
            None
        );
        // Before Landlock ABI 3 a file outside the write paths can still be truncated:
        // warned about, but no file can be written into the docroot, so the workers
        // still start (Debian 12's 6.1 among them).
        let old = Report {
            seccomp: true,
            landlock_abi: Some(6),
            landlock_partial: true,
            kernel_abi: 2,
            connect: false,
        };
        assert_eq!(shortfall(&full, &old), None);
        assert!(truncate_unguarded(&full, &old));
        assert!(!truncate_unguarded(
            &full,
            &Report {
                kernel_abi: 3,
                ..old.clone()
            }
        ));

        // Seccomp alone is the case the old code reported as a success.
        let missing = shortfall(
            &full,
            &Report {
                seccomp: true,
                landlock_abi: None,
                landlock_partial: false,
                kernel_abi: 5,
                connect: false,
            },
        )
        .expect("landlock missing must be a shortfall");
        assert!(missing.contains("landlock"), "got {missing}");

        let missing = shortfall(
            &full,
            &Report {
                seccomp: false,
                landlock_abi: Some(1),
                landlock_partial: false,
                kernel_abi: 5,
                connect: false,
            },
        )
        .expect("seccomp missing must be a shortfall");
        assert!(missing.contains("seccomp"), "got {missing}");

        // No write paths at all: seccomp blocks execve, which is not how a webshell
        // runs in an in-process interpreter. "Required" cannot mean this.
        let no_paths = SandboxConfig {
            write_paths: vec![],
            required: true,
            ..Default::default()
        };
        let missing = shortfall(
            &no_paths,
            &Report {
                seccomp: true,
                landlock_abi: None,
                landlock_partial: false,
                kernel_abi: 5,
                connect: false,
            },
        )
        .expect("a required sandbox with no write paths is not a sandbox");
        assert!(missing.contains("sandbox_write"), "got {missing}");
    }

    fn child(write: &[&str], connect: &[u16]) -> ChildSandbox {
        ChildSandbox {
            write: write.iter().map(PathBuf::from).collect(),
            connect: connect.to_vec(),
            hide: Vec::new(),
            required: true,
        }
    }

    #[test]
    fn hiding_a_path_grants_everything_around_it() {
        let root = std::env::temp_dir().join(format!("askr-hide-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for d in [
            "usr/lib/secret",
            "usr/lib/ok",
            "usr/bin",
            "home/alice",
            "etc",
        ] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        std::fs::write(root.join("etc/hosts"), "").unwrap();
        // A link to an ancestor of a hidden path, as merged-/usr systems have `/lib`.
        std::os::unix::fs::symlink(root.join("usr/lib"), root.join("lib")).unwrap();
        // A link into a hidden directory.
        std::os::unix::fs::symlink(root.join("home/alice"), root.join("data")).unwrap();
        let real = root.canonicalize().unwrap();

        let got = readable_except(&root, &[root.join("usr/lib/secret"), root.join("home")]);
        let mut names: Vec<String> = got
            .iter()
            .map(|p| {
                p.strip_prefix(&real)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        names.sort();
        assert_eq!(names, ["etc", "usr/bin", "usr/lib/ok"], "{got:?}");

        // A hidden path that doesn't exist yet is hidden when it appears: what is around
        // it is granted, and it is not, nor is what is created there later.
        let got = readable_except(&root, &[root.join("nope")]);
        assert_eq!(got.len(), 5, "{got:?}");
        let got = readable_except(&root, &[root.join("usr/lib/new/key")]);
        let mut names: Vec<String> = got
            .iter()
            .map(|p| {
                p.strip_prefix(&real)
                    .unwrap()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        names.sort();
        assert_eq!(
            names,
            // `data` is granted as where it leads, the path that was checked.
            [
                "etc",
                "home",
                "home/alice",
                "usr/bin",
                "usr/lib/ok",
                "usr/lib/secret"
            ],
            "{got:?}"
        );
        std::fs::create_dir_all(root.join("usr/lib/new")).unwrap();
        std::fs::write(root.join("usr/lib/new/key"), "k").unwrap();
        let key = root.join("usr/lib/new/key").canonicalize().unwrap();
        assert!(
            !got.iter().any(|g| key.starts_with(g)),
            "the key, once written, is inside something granted: {got:?}"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A path the workers must read that holds a hidden one — `/` above a docroot of
    /// `/app` — is granted around what is hidden, not whole.
    #[test]
    fn a_reallowed_directory_does_not_grant_what_is_hidden_in_it() {
        let root = std::env::temp_dir().join(format!("askr-reallow-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for d in ["app/public", "keys", "other"] {
            std::fs::create_dir_all(root.join(d)).unwrap();
        }
        let real = root.canonicalize().unwrap();
        let hide = [root.join("keys")];
        let got = reallowed(&hide, &[root.clone(), root.join("app")]);
        assert!(
            !got.iter().any(|g| real.join("keys").starts_with(g)),
            "the hidden directory is inside a grant: {got:?}"
        );
        assert!(got.contains(&real.join("other")), "{got:?}");
        assert!(got.contains(&root.join("app")), "{got:?}");
        let holding = reallow_holding_hidden(&hide, std::slice::from_ref(&root));
        assert_eq!(holding, std::slice::from_ref(&root));
        assert!(reallow_holding_hidden(&hide, &[root.join("app")]).is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn an_app_sandbox_says_what_an_older_kernel_leaves_out() {
        let both = child(&["storage"], &[443, 5432]);
        let e = child_enforcement(&both, 6);
        assert_eq!((e.level, e.missing), ("full", None));

        // Linux 6.1: files restricted, connections not. Enforced, but not what was asked.
        let e = child_enforcement(&both, 3);
        assert_eq!(e.level, "partial");
        assert!(e.missing.unwrap().contains("sandbox_connect"));

        // Only connections asked for, on a kernel that cannot restrict them: nothing.
        let e = child_enforcement(&child(&[], &[443]), 3);
        assert_eq!(e.level, "none");
        assert!(e.missing.is_some());

        // Files only, on Linux 6.2 or later: narrower rights, nothing asked for missing.
        let e = child_enforcement(&child(&["storage"], &[]), 3);
        assert_eq!((e.level, e.missing), ("partial", None));
        // Before it, a file outside the write paths can still be truncated.
        let e = child_enforcement(&child(&["storage"], &[]), 2);
        assert_eq!(e.level, "partial");
        assert!(e.missing.unwrap().contains("truncat"));

        let e = child_enforcement(&both, 0);
        assert_eq!(e.level, "none");
        assert!(e.missing.unwrap().contains("landlock"));
    }
}
