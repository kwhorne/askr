//! Applications that are their own HTTP server — Laravel Rust, a Go binary — run by Askr.
//!
//! `[site.app]` (or `[server.app]`) names the application's binary. The master starts it
//! on a loopback port of its own choosing, tells it the port (`SERVER_HOST`/`SERVER_PORT`
//! by default; `host_env`, `port_env`, `addr_env` and `{host}`/`{port}` in `args` for another
//! convention), waits until `/up` (`health_path`) answers, and only then
//! publishes that port to the web workers through shared memory; the proxy reads it per
//! request. Nothing in a worker has to be restarted for traffic to move.
//!
//! A deploy (SIGHUP, `POST /api/reload`, or `POST /api/reload?app=NAME` for one application
//! alone) starts the new build *beside* the running one: the `release` commands run first
//! with the new binary, then the new server starts, and the port is swapped the moment it
//! answers. The old process gets SIGTERM a
//! second later — Laravel Rust stops accepting and finishes what it has — and SIGKILL only
//! after `drain`. A build that fails a release command or never answers is stopped, and the
//! running one keeps serving: a bad deploy never takes traffic.
//!
//! While a build serves, `/up` is asked every `health_interval`. A server that is still
//! running but has stopped answering — a deadlock, a stuck event loop, a process stopped
//! with SIGSTOP — is replaced the way a crash is: the same build starts beside it, takes
//! the port once it answers, and the hung one is drained and killed. Only silence counts:
//! a `500` from `/up` (Laravel's answer when the database is down) is the server speaking,
//! and a new process would not fix what it reports.
//!
//! `queue:work` and `schedule:work` (`queue_command`, `schedule_command`) are supervised
//! and replaced on a deploy the same way; both finish the work they hold on SIGTERM.
//!
//! Every process runs in the application's directory *as it resolved when that
//! generation started*. With a `current → releases/N` symlink, the old server keeps
//! reading its own release while the new one reads the next, instead of both following the
//! link the moment it moves.

use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{
    AtomicI32, AtomicPtr, AtomicU32, AtomicU64, AtomicU8, AtomicUsize, Ordering,
};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Applications one Askr can run: `[server.app]` plus one per `[[site]]`.
pub const MAX_APPS: usize = 64;
/// Processes tracked for signalling from a signal handler.
const MAX_PROCS: usize = 1024;

pub mod defaults {
    /// Seconds a new build gets to answer `/up`.
    pub const READY_TIMEOUT: u64 = 30;
    /// Seconds an old process gets to finish after SIGTERM. Laravel Rust's own
    /// `SERVER_SHUTDOWN_TIMEOUT` is 20.
    pub const DRAIN: u64 = 25;
    /// Seconds between `/up` checks of the server that is serving.
    pub const HEALTH_INTERVAL: u64 = 10;
    /// Seconds one check waits for an answer.
    pub const HEALTH_TIMEOUT: u64 = 5;
    /// Checks in a row without an answer before the server is replaced.
    pub const HEALTH_FAILURES: u32 = 3;
}

/// `health_*`: how the serving server is watched for hanging.
#[derive(Debug, Clone, Copy)]
pub struct Health {
    pub interval: Duration,
    pub timeout: Duration,
    pub failures: u32,
}

/// Seconds between a swap and the old server's SIGTERM, so a request that read the old
/// port just before the swap still reaches a server that accepts it.
const SWAP_GRACE: Duration = Duration::from_secs(1);
/// A process that ran this long before dying was healthy; its restart delay starts over.
const HEALTHY_AFTER: Duration = Duration::from_secs(30);
const DELAY_MAX: Duration = Duration::from_secs(30);
/// How long after SIGKILL what is left of a process group is waited for.
const KILLED_GRACE: Duration = Duration::from_secs(5);

/// One application Askr runs, resolved from the config.
#[derive(Debug, Clone)]
pub struct App {
    /// For logs and the status document: the site's first host, or `server`.
    pub name: String,
    /// Its port's index in the shared table.
    pub slot: usize,
    /// The binary, relative to `dir` unless absolute.
    pub command: PathBuf,
    /// The application's base path, as configured (not resolved: see the module docs).
    pub dir: PathBuf,
    /// Queue worker processes.
    pub queue: usize,
    /// Run one scheduler.
    pub schedule: bool,
    pub env: Vec<(String, String)>,
    /// The web server's arguments, with `{host}` and `{port}` still in them.
    pub args: Vec<String>,
    /// The variables the web server is told its address in; `None`: not told that way.
    pub host_env: Option<String>,
    pub port_env: Option<String>,
    /// The variable it is told `host:port` in.
    pub addr_env: Option<String>,
    /// What the probe and the health check ask, e.g. `/up`.
    pub health_path: String,
    /// A queue worker's and the scheduler's arguments, e.g. `["queue:work"]`.
    pub queue_command: Vec<String>,
    pub schedule_command: Vec<String>,
    /// Commands run with the new binary before it serves, e.g. `["migrate", "--force"]`.
    pub release: Vec<Vec<String>>,
    pub ready_timeout: Duration,
    pub drain: Duration,
    /// `Host` for the `/up` probe, so the application's trusted-host check is satisfied.
    pub probe_host: String,
    /// `None` with `health_interval = 0`.
    pub health: Option<Health>,
    /// `sandbox_write` / `sandbox_connect`: Landlock for every process of it.
    pub sandbox: Option<crate::sandbox::ChildSandbox>,
    /// Each line of its output starts with `{name} {role}[{pid}] | `; see [`relay`].
    pub log_prefix: bool,
}

// --- the port table, shared with the web workers --------------------------------------

/// The table the web workers read: each slot's port, and a count of the builds that
/// have started serving, so a worker knows when an application's `.env` may have changed.
struct Shared {
    ports: [AtomicU32; MAX_APPS],
    swaps: AtomicU64,
    /// Responses each application has given the workers: a server that answers them
    /// is busy, not hung, whatever its `/up` does.
    answers: [AtomicU64; MAX_APPS],
}
static SHARED: AtomicPtr<Shared> = AtomicPtr::new(std::ptr::null_mut());

/// Map the port table. In the master, before the first fork, so every worker shares it.
pub fn init() {
    if !SHARED.load(Ordering::SeqCst).is_null() {
        return;
    }
    // SAFETY: an anonymous shared mapping, zero-filled; all-zero is a valid table
    // (no application running, no swap yet).
    let p = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            std::mem::size_of::<Shared>(),
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED | libc::MAP_ANON,
            -1,
            0,
        )
    };
    if p == libc::MAP_FAILED {
        tracing::error!("managed apps: mmap failed; their sites will answer 503");
        return;
    }
    SHARED.store(p as *mut Shared, Ordering::SeqCst);
}

fn shared() -> Option<&'static Shared> {
    let p = SHARED.load(Ordering::Acquire);
    // SAFETY: mapped once and never unmapped.
    (!p.is_null()).then(|| unsafe { &*p })
}

/// The port the application in `slot` serves on now, or 0 while none does.
pub fn port(slot: usize) -> u16 {
    match shared() {
        Some(s) if slot < MAX_APPS => s.ports[slot].load(Ordering::Acquire) as u16,
        _ => 0,
    }
}

/// How many times a build of any application has started serving. A process that starts
/// reads its `.env` then, so what the output guard looks for may have changed with it.
pub fn swaps() -> u64 {
    shared().map_or(0, |s| s.swaps.load(Ordering::Acquire))
}

/// A worker had a response from the application in `slot`.
pub fn note_answer(slot: usize) {
    if let Some(s) = shared().filter(|_| slot < MAX_APPS) {
        s.answers[slot].fetch_add(1, Ordering::Relaxed);
    }
}

fn answers(slot: usize) -> u64 {
    match shared() {
        Some(s) if slot < MAX_APPS => s.answers[slot].load(Ordering::Relaxed),
        _ => 0,
    }
}

/// Signal a process Askr started and every process it started in turn: each runs in a
/// process group of its own (`spawn`), whose id is its pid. Async-signal-safe.
fn signal_group(pid: i32, sig: libc::c_int) {
    unsafe { libc::kill(-pid, sig) };
}

/// Is any process left in the group `pid` led? It outlives its leader while a process
/// the leader started still runs; its id is not reused until then.
fn group_alive(pid: i32) -> bool {
    unsafe { libc::kill(-pid, 0) == 0 }
}

fn publish(slot: usize, port: u16) {
    if let Some(s) = shared().filter(|_| slot < MAX_APPS) {
        s.ports[slot].store(u32::from(port), Ordering::Release);
        if port != 0 {
            s.swaps.fetch_add(1, Ordering::AcqRel);
        }
    }
}

// --- signal-safe bookkeeping ------------------------------------------------------------

static PIDS: [AtomicI32; MAX_PROCS] = [const { AtomicI32::new(0) }; MAX_PROCS];
/// Applications asked to deploy, one bit per slot (`MAX_APPS` is 64).
static DEPLOY: AtomicU64 = AtomicU64::new(0);

fn track(pid: i32) {
    for p in PIDS.iter() {
        if p.compare_exchange(0, pid, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            return;
        }
    }
}

fn untrack(pid: i32) {
    for p in PIDS.iter() {
        if p.compare_exchange(pid, 0, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            return;
        }
    }
}

/// Signal every process Askr started for an application, and the processes those
/// started. Async-signal-safe: the shutdown handler calls it.
pub fn signal_all(sig: libc::c_int) {
    for p in PIDS.iter() {
        let pid = p.load(Ordering::SeqCst);
        if pid > 0 {
            signal_group(pid, sig);
        }
    }
}

/// Ask for a deploy of every application. Async-signal-safe: the SIGHUP handler calls it.
pub fn request_deploy() {
    DEPLOY.fetch_or(u64::MAX, Ordering::SeqCst);
}

/// Ask for a deploy of the application in `slot` alone.
pub fn request_deploy_of(slot: usize) {
    if slot < MAX_APPS {
        DEPLOY.fetch_or(1 << slot, Ordering::SeqCst);
    }
}

// --- status, for the admin plane ----------------------------------------------------------

#[derive(Debug, Clone, serde::Serialize)]
pub struct Status {
    pub name: String,
    /// `serving`, `starting` (nothing serves yet) or `down` (waiting to retry).
    pub state: &'static str,
    pub pid: Option<i32>,
    pub port: Option<u16>,
    /// How many builds have served since Askr started; 1 is the first.
    pub generation: u64,
    pub uptime_secs: Option<u64>,
    /// Times the server died without being asked to.
    pub restarts: u64,
    /// Times the server stopped answering `/up` and was replaced.
    pub hangs: u64,
    /// A deploy in progress: `release` or `starting`.
    pub deploying: Option<&'static str>,
    pub queue_workers: usize,
    pub scheduler: bool,
    /// Why the last start or deploy failed. Cleared by the next one that serves.
    pub last_error: Option<String>,
    /// What of `sandbox_write` / `sandbox_connect` this kernel enforces. Absent when
    /// neither is set.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sandbox: Option<crate::sandbox::ChildEnforcement>,
}

static STATUS: Mutex<Vec<Status>> = Mutex::new(Vec::new());

/// What every application is doing, as of the master's last pass.
pub fn status() -> Vec<Status> {
    STATUS.lock().map(|s| s.clone()).unwrap_or_default()
}

// --- the supervisor's side --------------------------------------------------------------

/// What a rollout is for. A crash restart skips `release`: the code did not change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Why {
    Boot,
    Deploy,
    Crash,
}

const PROBING: u8 = 0;
const READY: u8 = 1;
const CANCELLED: u8 = 2;

enum Step {
    Release {
        pid: i32,
        idx: usize,
    },
    Starting {
        pid: i32,
        port: u16,
        probe: Arc<AtomicU8>,
        deadline: Instant,
    },
}

struct Rollout {
    why: Why,
    dir: PathBuf,
    step: Step,
}

struct Web {
    pid: i32,
    port: u16,
    since: Instant,
}

const ASKING: u8 = 0;
const ANSWERED: u8 = 1;
const SILENT: u8 = 2;

/// One `/up` check of the serving server, in flight.
struct Check {
    port: u16,
    result: Arc<AtomicU8>,
    deadline: Instant,
    /// The workers' count of the application's responses when the check began.
    answers: u64,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Role {
    Queue,
    Schedule,
}

impl Role {
    fn name(self) -> &'static str {
        match self {
            Role::Queue => "queue",
            Role::Schedule => "schedule",
        }
    }

    fn args(self, app: &App) -> &[String] {
        match self {
            Role::Queue => &app.queue_command,
            Role::Schedule => &app.schedule_command,
        }
    }
}

struct Worker {
    role: Role,
    pid: i32,
    since: Instant,
    retry_at: Option<Instant>,
    delay: Duration,
}

struct Draining {
    pid: i32,
    term_at: Option<Instant>,
    kill_at: Instant,
    /// The process Askr started has exited and been reaped; what it started has not.
    leader_gone: bool,
    /// When its group was sent SIGKILL.
    killed_at: Option<Instant>,
}

struct Running {
    app: App,
    live: Option<Web>,
    /// The directory the live generation runs in; its workers run there too.
    live_dir: Option<PathBuf>,
    rollout: Option<Rollout>,
    /// A deploy asked for while a rollout was running: start it when that one ends.
    again: bool,
    workers: Vec<Worker>,
    draining: Vec<Draining>,
    generation: u64,
    restarts: u64,
    retry: Option<(Instant, Why)>,
    delay: Duration,
    last_error: Option<String>,
    sandbox: Option<crate::sandbox::ChildEnforcement>,
    check: Option<Check>,
    next_check: Instant,
    /// Checks in a row the serving server did not answer.
    unanswered: u32,
    /// The rollout under way replaces a server that stopped answering.
    replacing: bool,
    /// The serving server stopped answering while a deploy was under way; if that
    /// deploy fails, the server is replaced with its own build at once.
    hung: bool,
    hangs: u64,
}

/// Runs the applications. Owned and driven by the master's supervision loop: `boot`
/// once, `tick` every pass, `reaped` for every exited child that is not a web worker.
pub struct Manager {
    apps: Vec<Running>,
    stopping: bool,
}

impl Manager {
    pub fn new(apps: Vec<App>) -> Manager {
        // A process an application's process started, left behind when that one exits,
        // becomes the master's child rather than init's (Linux): the master reaps it,
        // so it is gone from its group once it stops, whatever runs as pid 1.
        #[cfg(target_os = "linux")]
        if !apps.is_empty() {
            unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1) };
        }
        let kernel_abi = crate::sandbox::kernel_abi();
        let apps = apps
            .into_iter()
            .map(|app| {
                let mut workers: Vec<Worker> =
                    (0..app.queue).map(|_| Worker::new(Role::Queue)).collect();
                if app.schedule {
                    workers.push(Worker::new(Role::Schedule));
                }
                let enforced = |sb| crate::sandbox::child_enforcement(sb, kernel_abi);
                let sandbox = if crate::learn::learning() {
                    // What is enforced (the egress key files, hidden, if any), and why
                    // the application's own keys are not.
                    let level = app.sandbox.as_ref().map_or("none", |sb| enforced(sb).level);
                    Some(crate::sandbox::ChildEnforcement {
                        level,
                        kernel_abi,
                        missing: Some(
                            "its own sandbox_write, sandbox_connect and sandbox_hide: off \
                             while sandbox_learn watches"
                                .into(),
                        ),
                    })
                } else {
                    app.sandbox.as_ref().map(enforced)
                };
                Running {
                    sandbox,
                    app,
                    live: None,
                    live_dir: None,
                    rollout: None,
                    again: false,
                    workers,
                    draining: Vec::new(),
                    generation: 0,
                    restarts: 0,
                    retry: None,
                    delay: Duration::from_secs(1),
                    last_error: None,
                    check: None,
                    next_check: Instant::now(),
                    unanswered: 0,
                    replacing: false,
                    hung: false,
                    hangs: 0,
                }
            })
            .collect();
        Manager {
            apps,
            stopping: false,
        }
    }

    pub fn boot(&mut self) {
        // A reload asked for before the first start: that start takes the newest build
        // anyway, and must not be followed by a second one that runs `release` again.
        DEPLOY.store(0, Ordering::SeqCst);
        for r in &mut self.apps {
            if let Some(e) = &r.sandbox {
                match (
                    &e.missing,
                    r.app.sandbox.as_ref().is_some_and(|s| s.required),
                ) {
                    (None, _) => tracing::info!(app = %r.app.name, level = e.level,
                        kernel_abi = e.kernel_abi, "app sandbox: Landlock applies"),
                    (Some(m), false) => tracing::warn!(app = %r.app.name, level = e.level,
                        missing = %m, "app sandbox: not all of it applies on this kernel"),
                    (Some(m), true) => tracing::error!(app = %r.app.name, missing = %m,
                        "app sandbox is REQUIRED and cannot be enforced here — the \
                         application will not be started. Fix the kernel or drop \
                         sandbox_required."),
                }
            }
            r.begin(Why::Boot);
        }
        self.publish_status();
    }

    pub fn stopping(&self) -> bool {
        self.stopping
    }

    /// Every process Askr started for an application has exited, and every process
    /// those started.
    pub fn idle(&self) -> bool {
        PIDS.iter().all(|p| p.load(Ordering::SeqCst) == 0)
            && self.apps.iter().all(|r| r.draining.is_empty())
    }

    /// A child the master reaped that is not a web worker. Returns whether it was ours.
    pub fn reaped(&mut self, pid: i32, status: libc::c_int) -> bool {
        let stopping = self.stopping;
        let ours = self
            .apps
            .iter_mut()
            .any(|r| r.reaped(pid, status, stopping));
        if ours {
            untrack(pid);
            self.publish_status();
        }
        ours
    }

    pub fn tick(&mut self) {
        let wanted = DEPLOY.swap(0, Ordering::SeqCst);
        if !self.stopping && wanted != 0 {
            for r in &mut self.apps {
                if wanted & (1 << r.app.slot) != 0 {
                    r.begin(Why::Deploy);
                }
            }
        }
        let stopping = self.stopping;
        for r in &mut self.apps {
            r.tick(stopping);
        }
        self.publish_status();
    }

    /// SIGTERM everything, let it drain, SIGKILL what outlives `drain`.
    pub fn shutdown(&mut self) {
        self.stopping = true;
        for r in &mut self.apps {
            r.shutdown();
        }
    }

    fn publish_status(&self) {
        let now = Instant::now();
        let doc = self
            .apps
            .iter()
            .map(|r| Status {
                name: r.app.name.clone(),
                state: if r.live.is_some() {
                    "serving"
                } else if r.rollout.is_some() {
                    "starting"
                } else {
                    "down"
                },
                pid: r.live.as_ref().map(|w| w.pid),
                port: r.live.as_ref().map(|w| w.port),
                generation: r.generation,
                uptime_secs: r
                    .live
                    .as_ref()
                    .map(|w| now.duration_since(w.since).as_secs()),
                restarts: r.restarts,
                hangs: r.hangs,
                deploying: match &r.rollout {
                    Some(Rollout {
                        why: Why::Crash, ..
                    })
                    | None => None,
                    Some(Rollout {
                        step: Step::Release { .. },
                        ..
                    }) => Some("release"),
                    Some(Rollout {
                        step: Step::Starting { .. },
                        ..
                    }) => Some("starting"),
                },
                queue_workers: r
                    .workers
                    .iter()
                    .filter(|w| w.role == Role::Queue && w.pid > 0)
                    .count(),
                scheduler: r
                    .workers
                    .iter()
                    .any(|w| w.role == Role::Schedule && w.pid > 0),
                last_error: r.last_error.clone(),
                sandbox: r.sandbox.clone(),
            })
            .collect();
        if let Ok(mut s) = STATUS.lock() {
            *s = doc;
        }
    }
}

impl Worker {
    fn new(role: Role) -> Worker {
        Worker {
            role,
            pid: 0,
            since: Instant::now(),
            retry_at: None,
            delay: Duration::from_secs(1),
        }
    }
}

impl Running {
    /// Start a rollout: release commands (unless restarting after a crash), then a new
    /// server beside whatever serves now.
    fn begin(&mut self, why: Why) {
        if self.rollout.is_some() {
            // Never cut a release command short — a migration killed halfway is worse
            // than a deploy that waits. The newest code is picked up when this one ends.
            if why == Why::Deploy {
                self.again = true;
            }
            return;
        }
        self.retry = None;
        // A crash restart brings back the build that crashed. Following `current` here
        // would start a release nobody deployed — whose `release` commands never ran.
        let resolved = match (&self.live_dir, why) {
            (Some(d), Why::Crash) => Ok(d.clone()),
            _ => std::fs::canonicalize(&self.app.dir),
        };
        let dir = match resolved {
            Ok(d) => d,
            Err(e) => {
                let msg = format!("{}: {e}", self.app.dir.display());
                return self.fail(msg);
            }
        };
        if why != Why::Crash && !self.app.release.is_empty() {
            self.release(why, dir, 0);
        } else {
            self.start(why, dir);
        }
    }

    fn release(&mut self, why: Why, dir: PathBuf, idx: usize) {
        let args = self.app.release[idx].clone();
        tracing::info!(app = %self.app.name, dir = %dir.display(), command = %args.join(" "),
            "release command starting");
        match spawn(&self.app, &dir, &args, None, "release") {
            Ok(pid) => {
                self.rollout = Some(Rollout {
                    why,
                    dir,
                    step: Step::Release { pid, idx },
                })
            }
            Err(e) => {
                let msg = format!("release `{}` could not start: {e}", args.join(" "));
                self.fail(msg)
            }
        }
    }

    fn start(&mut self, why: Why, dir: PathBuf) {
        let port = match free_port() {
            Ok(p) => p,
            Err(e) => return self.fail(format!("no free loopback port: {e}")),
        };
        let args = web_args(&self.app.args, port);
        match spawn(&self.app, &dir, &args, Some(port), "web") {
            Ok(pid) => {
                tracing::info!(app = %self.app.name, pid, port, dir = %dir.display(),
                    path = %self.app.health_path, "starting; waiting for it to answer");
                let probe = Arc::new(AtomicU8::new(PROBING));
                let deadline = Instant::now() + self.app.ready_timeout;
                let at = Target::of(&self.app, port);
                spawn_probe(at, probe.clone(), deadline);
                self.rollout = Some(Rollout {
                    why,
                    dir,
                    step: Step::Starting {
                        pid,
                        port,
                        probe,
                        deadline,
                    },
                });
            }
            Err(e) => {
                let msg = format!("{} could not start: {e}", self.app.command.display());
                self.fail(msg)
            }
        }
    }

    /// A rollout failed. With a server still live, that is the end of it: the running
    /// build keeps serving. With none, try again after a growing delay.
    fn fail(&mut self, msg: String) {
        self.rollout = None;
        if self.live.is_some() && std::mem::take(&mut self.hung) {
            tracing::error!(app = %self.app.name, error = %msg,
                "deploy failed, and the serving server stopped answering /up while it ran; \
                 starting its own build beside it");
            self.last_error = Some(msg);
            self.replacing = true;
            self.begin(Why::Crash);
            return;
        }
        if self.live.is_some() && std::mem::take(&mut self.replacing) {
            tracing::error!(app = %self.app.name, error = %msg,
                "the replacement for a server that stopped answering did not come up — \
                 the old one keeps the port, and is checked again");
        } else if self.live.is_some() {
            tracing::error!(app = %self.app.name, error = %msg,
                "deploy failed — the running version keeps serving. Fix the build and \
                 reload again.");
        } else {
            tracing::error!(app = %self.app.name, error = %msg, retry_in = ?self.delay,
                "could not start the application; retrying");
            // With a build that served before — it crashed while this deploy ran — bring
            // that one back, not the build that just failed. Only at boot is there none.
            let again_why = if self.live_dir.is_some() {
                Why::Crash
            } else {
                Why::Boot
            };
            self.retry = Some((Instant::now() + self.delay, again_why));
            self.delay = (self.delay * 2).min(DELAY_MAX);
        }
        self.last_error = Some(msg);
        self.deploy_again();
    }

    fn deploy_again(&mut self) {
        if self.again && self.rollout.is_none() {
            self.again = false;
            self.begin(Why::Deploy);
        }
    }

    /// The new server answered `/up`: send traffic to it, and retire the old one.
    fn swap(&mut self, why: Why, dir: PathBuf, pid: i32, port: u16) {
        let now = Instant::now();
        publish(self.app.slot, port);
        self.generation += 1;
        tracing::info!(app = %self.app.name, pid, port, generation = self.generation,
            "serving");
        if let Some(old) = self.live.replace(Web {
            pid,
            port,
            since: now,
        }) {
            self.draining.push(Draining {
                pid: old.pid,
                term_at: Some(now + SWAP_GRACE),
                kill_at: now + SWAP_GRACE + self.app.drain,
                leader_gone: false,
                killed_at: None,
            });
        }
        self.live_dir = Some(dir);
        self.rollout = None;
        self.last_error = None;
        self.replacing = false;
        self.hung = false;
        self.cancel_check();
        self.unanswered = 0;
        self.next_check = now + self.app.health.map_or(Duration::ZERO, |h| h.interval);
        // A crash restart is the same code: the queue and the scheduler carry on, on
        // their own restart timers. Any other start brings them up — or replaces them —
        // on the new build.
        if why != Why::Crash {
            for w in &mut self.workers {
                if w.pid > 0 {
                    self.draining.push(Draining {
                        pid: w.pid,
                        term_at: Some(now),
                        kill_at: now + self.app.drain,
                        leader_gone: false,
                        killed_at: None,
                    });
                    w.pid = 0;
                }
                w.retry_at = Some(now);
                w.delay = Duration::from_secs(1);
            }
        }
        self.deploy_again();
    }

    /// One of this application's processes exited. What it started may still run — a
    /// worker it forked, a `schedule:run` — holding on to the old build and its port:
    /// it is told to stop, and killed after `drain` if it does not.
    fn reaped(&mut self, pid: i32, status: libc::c_int, stopping: bool) -> bool {
        let ours = self.reaped_leader(pid, status, stopping);
        if ours && !self.draining.iter().any(|d| d.pid == pid) && group_alive(pid) {
            signal_group(pid, libc::SIGTERM);
            self.draining.push(Draining {
                pid,
                term_at: None,
                kill_at: Instant::now() + self.app.drain,
                leader_gone: true,
                killed_at: None,
            });
        }
        ours
    }

    fn reaped_leader(&mut self, pid: i32, status: libc::c_int, stopping: bool) -> bool {
        let now = Instant::now();
        if let Some(i) = self.draining.iter().position(|d| d.pid == pid) {
            if group_alive(pid) {
                self.draining[i].leader_gone = true;
            } else {
                self.draining.swap_remove(i);
            }
            return true;
        }
        if let Some(r) = &self.rollout {
            match r.step {
                Step::Release { pid: p, idx } if p == pid => {
                    let (why, dir) = (r.why, r.dir.clone());
                    if stopping {
                        self.rollout = None;
                    } else if exited_ok(status) {
                        if idx + 1 < self.app.release.len() {
                            self.release(why, dir, idx + 1);
                        } else {
                            self.start(why, dir);
                        }
                    } else {
                        let msg = format!(
                            "release `{}` failed ({})",
                            self.app.release[idx].join(" "),
                            describe(status)
                        );
                        self.fail(msg);
                    }
                    return true;
                }
                Step::Starting {
                    pid: p, ref probe, ..
                } if p == pid => {
                    probe.store(CANCELLED, Ordering::SeqCst);
                    if stopping {
                        self.rollout = None;
                    } else {
                        let msg = format!(
                            "exited before {} answered ({})",
                            self.app.health_path,
                            describe(status)
                        );
                        self.fail(msg);
                    }
                    return true;
                }
                _ => {}
            }
        }
        if self.live.as_ref().is_some_and(|w| w.pid == pid) {
            let web = self.live.take().expect("checked");
            if stopping {
                return true;
            }
            publish(self.app.slot, 0);
            self.restarts += 1;
            let lived = now.duration_since(web.since);
            if lived >= HEALTHY_AFTER {
                self.delay = Duration::from_secs(1);
            }
            tracing::error!(app = %self.app.name, pid, status = %describe(status),
                lived_secs = lived.as_secs(), "application server died; restarting");
            self.last_error = Some(format!("server died ({})", describe(status)));
            // A deploy already starting a new server will serve soon enough.
            if self.rollout.is_none() {
                if lived >= HEALTHY_AFTER {
                    self.begin(Why::Crash);
                } else {
                    self.retry = Some((now + self.delay, Why::Crash));
                    self.delay = (self.delay * 2).min(DELAY_MAX);
                }
            }
            return true;
        }
        if let Some(w) = self.workers.iter_mut().find(|w| w.pid == pid) {
            w.pid = 0;
            if stopping {
                return true;
            }
            let lived = now.duration_since(w.since);
            if lived >= HEALTHY_AFTER {
                w.delay = Duration::from_secs(1);
            }
            tracing::warn!(app = %self.app.name, pid, role = w.role.name(),
                status = %describe(status), retry_in = ?w.delay, "exited; restarting");
            w.retry_at = Some(now + w.delay);
            w.delay = (w.delay * 2).min(DELAY_MAX);
            return true;
        }
        false
    }

    fn tick(&mut self, stopping: bool) {
        let now = Instant::now();
        // What the leader started, once nothing of it is left, is done with. So is what
        // is left seconds after SIGKILL: zombies whose parent does not reap them (a
        // container whose pid 1 doesn't), which a stop must not wait for forever.
        let name = &self.app.name;
        self.draining.retain(|d| {
            if !d.leader_gone || !group_alive(d.pid) {
                return !d.leader_gone;
            }
            let stuck = d
                .killed_at
                .is_some_and(|k| now.duration_since(k) >= KILLED_GRACE);
            if stuck {
                tracing::warn!(app = %name, group = d.pid,
                    "processes left in the group after SIGKILL (zombies nobody reaps?); \
                     no longer waiting for them");
            }
            !stuck
        });
        for d in &mut self.draining {
            if d.term_at.is_some_and(|t| now >= t) {
                d.term_at = None;
                signal_group(d.pid, libc::SIGTERM);
            }
            if now >= d.kill_at {
                tracing::warn!(app = %self.app.name, pid = d.pid,
                    "still running after drain; killing");
                signal_group(d.pid, libc::SIGKILL);
                d.killed_at = Some(now);
                // Reaped later; don't kill again every pass.
                d.kill_at = now + Duration::from_secs(3600);
            }
        }
        if stopping {
            return;
        }

        if let Some(Rollout {
            why,
            dir,
            step:
                Step::Starting {
                    pid,
                    port,
                    probe,
                    deadline,
                },
        }) = &self.rollout
        {
            let (why, dir, pid, port) = (*why, dir.clone(), *pid, *port);
            if probe.load(Ordering::SeqCst) == READY {
                self.swap(why, dir, pid, port);
            } else if now >= *deadline {
                probe.store(CANCELLED, Ordering::SeqCst);
                self.draining.push(Draining {
                    pid,
                    term_at: Some(now),
                    kill_at: now + Duration::from_secs(5),
                    leader_gone: false,
                    killed_at: None,
                });
                let msg = format!(
                    "did not answer {} within {}s",
                    self.app.health_path,
                    self.app.ready_timeout.as_secs()
                );
                self.fail(msg);
            }
        }

        self.watch(now);

        if let Some((at, why)) = self.retry {
            if now >= at && self.rollout.is_none() && self.live.is_none() {
                self.begin(why);
            }
        }

        if let (Some(_), Some(dir)) = (&self.live, &self.live_dir) {
            for w in &mut self.workers {
                if w.pid == 0 && w.retry_at.is_some_and(|t| now >= t) {
                    w.retry_at = None;
                    let args = w.role.args(&self.app);
                    match spawn(&self.app, dir, args, None, w.role.name()) {
                        Ok(pid) => {
                            w.pid = pid;
                            w.since = now;
                            tracing::info!(app = %self.app.name, pid, role = w.role.name(),
                                command = %args.join(" "), "started");
                        }
                        Err(e) => {
                            tracing::error!(app = %self.app.name, role = w.role.name(),
                                command = %args.join(" "), error = %e, "could not start");
                            w.retry_at = Some(now + w.delay);
                            w.delay = (w.delay * 2).min(DELAY_MAX);
                        }
                    }
                }
            }
        }
    }

    /// Ask the serving server's `/up` every `health_interval`; after `health_failures`
    /// checks in a row with no answer, start the same build beside it. `swap` retires the
    /// hung one once the new one answers; if it never does, the hung one keeps the port.
    fn watch(&mut self, now: Instant) {
        let Some(h) = self.app.health else { return };
        let Some(web) = &self.live else {
            self.cancel_check();
            self.unanswered = 0;
            return;
        };
        let (pid, port) = (web.pid, web.port);
        if let Some(c) = &self.check {
            let answered = match c.result.load(Ordering::SeqCst) {
                ANSWERED => true,
                SILENT => false,
                _ if now >= c.deadline || c.port != port => false,
                _ => return,
            };
            let stale = c.port != port;
            // Silent to `/up`, but it answered the workers meanwhile: busy, not hung.
            // Replacing it now would start a second server at the worst moment.
            let busy = !answered && answers(self.app.slot) != c.answers;
            self.cancel_check();
            if stale {
                // Asked of a server that no longer serves.
            } else if busy {
                tracing::warn!(app = %self.app.name, pid, port,
                    timeout_secs = h.timeout.as_secs(),
                    path = %self.app.health_path,
                    "no answer, but the server is answering requests: busy, not hung");
                self.unanswered = 0;
            } else if answered {
                if self.unanswered > 0 {
                    tracing::info!(app = %self.app.name, pid, port, path = %self.app.health_path,
                        "answers again");
                }
                self.unanswered = 0;
            } else {
                self.unanswered += 1;
                tracing::warn!(app = %self.app.name, pid, port, unanswered = self.unanswered,
                    of = h.failures, timeout_secs = h.timeout.as_secs(),
                    path = %self.app.health_path, "no answer");
                if self.unanswered >= h.failures && self.rollout.is_some() {
                    // A deploy is under way and will replace it; should the deploy fail,
                    // `fail` replaces it with its own build. Not a replacement's: that
                    // one failing leaves the old server to be checked again.
                    self.unanswered = 0;
                    if !self.replacing && !self.hung {
                        self.hung = true;
                        self.hangs += 1;
                        tracing::error!(app = %self.app.name, pid, port,
                            "application server stopped answering /up during a deploy; \
                             it is replaced when the deploy ends");
                    }
                } else if self.unanswered >= h.failures {
                    self.unanswered = 0;
                    self.hangs += 1;
                    let msg = format!(
                        "server stopped answering {} ({} checks in a row); replaced",
                        self.app.health_path, h.failures
                    );
                    tracing::error!(app = %self.app.name, pid, port,
                        "application server is running but stopped answering /up; \
                         starting the same build beside it");
                    self.last_error = Some(msg);
                    self.replacing = true;
                    self.begin(Why::Crash);
                    return;
                }
            }
        }
        if now >= self.next_check {
            self.next_check = now + h.interval;
            let result = Arc::new(AtomicU8::new(ASKING));
            let answers = answers(self.app.slot);
            if spawn_check(Target::of(&self.app, port), result.clone(), h.timeout) {
                self.check = Some(Check {
                    port,
                    result,
                    deadline: now + h.timeout,
                    answers,
                });
            }
        }
    }

    fn cancel_check(&mut self) {
        // The thread finishes on its own timeouts; nobody reads what it finds.
        self.check = None;
    }

    fn shutdown(&mut self) {
        let now = Instant::now();
        let kill_at = now + self.app.drain;
        let mut pids: Vec<i32> = Vec::new();
        if let Some(r) = self.rollout.take() {
            match r.step {
                Step::Release { pid, .. } => pids.push(pid),
                Step::Starting { pid, probe, .. } => {
                    probe.store(CANCELLED, Ordering::SeqCst);
                    pids.push(pid);
                }
            }
        }
        if let Some(w) = &self.live {
            pids.push(w.pid);
        }
        for w in &mut self.workers {
            if w.pid > 0 {
                pids.push(w.pid);
                w.pid = 0;
            }
        }
        publish(self.app.slot, 0);
        self.live = None;
        for pid in pids {
            signal_group(pid, libc::SIGTERM);
            self.draining.push(Draining {
                pid,
                term_at: None,
                kill_at,
                leader_gone: false,
                killed_at: None,
            });
        }
        for d in &mut self.draining {
            d.kill_at = d.kill_at.min(kill_at);
        }
    }
}

/// `app_ports`: the range the applications' ports come from, when it is not the kernel's
/// (see [`free_port`]). Set once, in the master, before any application starts.
static PORT_RANGE: std::sync::OnceLock<(u16, u16)> = std::sync::OnceLock::new();
/// Where the next search of `PORT_RANGE` starts: past the port taken last, so a build
/// that just let a port go does not get it straight back.
static NEXT_PORT: AtomicUsize = AtomicUsize::new(0);

/// Take the applications' ports from `lo..=hi` instead of the kernel's ephemeral range.
pub fn set_port_range(range: (u16, u16)) {
    let _ = PORT_RANGE.set(range);
}

/// A loopback port nothing holds right now. The application binds it itself — Laravel
/// Rust takes an address, not a socket — so another process could take it in between;
/// then `/up` never answers from *this* application, the start fails, and the next try
/// picks another port.
///
/// From `app_ports` when it is set: workers whose connections are restricted may reach
/// those ports and no others, and an application moves to a new port with every start,
/// deploy and restart, while the workers' rules are fixed when they start.
fn free_port() -> std::io::Result<u16> {
    match PORT_RANGE.get() {
        Some(&(lo, hi)) => free_port_in(lo, hi, &NEXT_PORT),
        None => Ok(TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?
            .local_addr()?
            .port()),
    }
}

/// The first port in `lo..=hi` nothing holds, searching from `next` round the range.
fn free_port_in(lo: u16, hi: u16, next: &AtomicUsize) -> std::io::Result<u16> {
    let n = usize::from(hi - lo) + 1;
    let start = next.load(Ordering::Relaxed) % n;
    for i in 0..n {
        let k = (start + i) % n;
        let port = lo + k as u16;
        if TcpListener::bind((Ipv4Addr::LOCALHOST, port)).is_ok() {
            next.store(k + 1, Ordering::Relaxed);
            return Ok(port);
        }
    }
    Err(std::io::Error::new(
        std::io::ErrorKind::AddrInUse,
        format!("no free port in app_ports {lo}-{hi}"),
    ))
}

/// The web server's arguments for `port`: `{host}` and `{port}` filled in.
fn web_args(args: &[String], port: u16) -> Vec<String> {
    let port = port.to_string();
    args.iter()
        .map(|a| a.replace("{host}", "127.0.0.1").replace("{port}", &port))
        .collect()
}

/// Start one of the application's processes in `dir`. `port` makes it the HTTP server;
/// `role` names it in its log lines.
fn spawn(
    app: &App,
    dir: &Path,
    args: &[String],
    port: Option<u16>,
    role: &str,
) -> std::io::Result<i32> {
    use std::os::unix::process::CommandExt;
    let mut c = std::process::Command::new(dir.join(&app.command));
    c.args(args)
        .current_dir(dir)
        .env("APP_BASE_PATH", dir)
        .stdin(std::process::Stdio::null())
        // Its own process group: Ctrl+C in a terminal reaches Askr, which then drains
        // the application in order, rather than every process at once.
        .process_group(0);
    for (k, v) in &app.env {
        c.env(k, v);
    }
    if let Some(p) = port {
        if let Some(k) = &app.host_env {
            c.env(k, "127.0.0.1");
        }
        if let Some(k) = &app.port_env {
            c.env(k, p.to_string());
        }
        if let Some(k) = &app.addr_env {
            c.env(k, format!("127.0.0.1:{p}"));
        }
    }
    // Built here, entered by the child: kept open until the child has exec'd.
    let ruleset = child_ruleset(app, dir)?;
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        let fd = ruleset.as_ref().map_or(-1, |f| f.as_raw_fd());
        let own_proc = app.sandbox.as_ref().is_some_and(|s| !s.hide.is_empty());
        // `sandbox_learn`: watched from its first instruction. Its own rules are off then
        // (see `config`); only the egress key files stay hidden.
        let watch = crate::learn::exec_watch(&app.name, dir);
        // SAFETY: prctl, the calls in `enter_child` and `Exec::enter` are async-signal-safe
        // system calls on what was built before the fork. If the
        // master dies without its shutdown path (SIGKILL, OOM), the application is told to
        // stop instead of holding its port forever.
        let master = unsafe { libc::getpid() };
        unsafe {
            c.pre_exec(move || {
                // The master's handlers, copied by the fork, would run here until exec
                // if the death signal came first: back to the defaults before it can.
                for sig in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
                    libc::signal(sig, libc::SIG_DFL);
                }
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
                // The master died before that took hold: nothing would ever stop it.
                if libc::getppid() != master {
                    libc::_exit(0);
                }
                if fd >= 0 {
                    crate::sandbox::enter_child(fd, own_proc)?;
                }
                if let Some(w) = &watch {
                    w.enter()?;
                }
                Ok(())
            });
        }
    }
    if app.log_prefix {
        c.stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
    }
    let mut child = c.spawn()?;
    drop(ruleset);
    let pid = child.id() as i32;
    if let (Some(out), Some(err)) = (child.stdout.take(), child.stderr.take()) {
        let prefix = format!("{} {role}[{pid}] | ", app.name);
        let relayed = relay(out, prefix.clone(), false).and_then(|_| relay(err, prefix, true));
        if let Err(e) = relayed {
            // Nobody would read what it writes: it would block on a full pipe, or die of
            // SIGPIPE at its first line. Gone now, and the caller retries as for any
            // process that could not start.
            signal_group(pid, libc::SIGKILL);
            return Err(e);
        }
    }
    track(pid);
    // The master's waitpid loop reaps it; the handle owns nothing else that needs closing.
    drop(child);
    Ok(pid)
}

/// The longest line passed on whole: a longer one is split, each piece with the prefix.
const LINE_MAX: usize = 64 * 1024;

/// Copies `src` — one of a process's stdout or stderr — to the master's, `prefix` before
/// each line, on a thread of its own until the last process holding it has closed it.
/// A line is one write, so lines of different processes never interleave. What cannot be
/// written (Askr's own stdout gone) is dropped, and reading goes on, so the application
/// never blocks on its output.
fn relay(
    src: impl std::io::Read + Send + 'static,
    prefix: String,
    err: bool,
) -> std::io::Result<()> {
    use std::io::{BufRead, Read, Write};
    std::thread::Builder::new()
        .name("askr-app-log".into())
        .stack_size(64 * 1024)
        .spawn(move || {
            let mut src = std::io::BufReader::new(src);
            let mut line = Vec::with_capacity(256);
            loop {
                line.clear();
                line.extend_from_slice(prefix.as_bytes());
                match (&mut src)
                    .take(LINE_MAX as u64)
                    .read_until(b'\n', &mut line)
                {
                    Ok(0) | Err(_) => return,
                    Ok(_) => {}
                }
                if line.last() != Some(&b'\n') {
                    line.push(b'\n');
                }
                let _ = if err {
                    std::io::stderr().lock().write_all(&line)
                } else {
                    let mut out = std::io::stdout().lock();
                    out.write_all(&line).and_then(|_| out.flush())
                };
            }
        })
        .map(drop)
}

/// The Landlock ruleset for one of `app`'s processes in `dir`: `None` when it has no
/// sandbox or this kernel enforces none of it, an error when it must have one and cannot.
fn child_ruleset(app: &App, dir: &Path) -> std::io::Result<Option<std::os::fd::OwnedFd>> {
    let Some(sb) = &app.sandbox else {
        return Ok(None);
    };
    let e = crate::sandbox::child_enforcement(sb, crate::sandbox::kernel_abi());
    if sb.required {
        if let Some(m) = &e.missing {
            return Err(std::io::Error::other(format!(
                "sandbox_required, and this kernel cannot enforce {m}"
            )));
        }
    }
    if e.level == "none" {
        return Ok(None);
    }
    crate::sandbox::prepare_child(sb, dir, &app.command)
        .map_err(|e| std::io::Error::other(format!("app sandbox: {e}")))
}

/// Ask `/up` until it answers below 500, the deadline passes, or the master cancels.
/// Any answer below 500 means the server is up and routing: a 404 (no `/up` route) or a
/// 400 from a trusted-host check is the application speaking, not a failure to start.
fn spawn_probe(at: Target, flag: Arc<AtomicU8>, deadline: Instant) {
    let spawned = std::thread::Builder::new()
        .name("askr-app-probe".into())
        .spawn(move || {
            while flag.load(Ordering::SeqCst) == PROBING && Instant::now() < deadline {
                if let Some(status) =
                    probe_once(&at, Duration::from_millis(500), Duration::from_secs(2))
                {
                    if status < 500 {
                        if status != 200 {
                            tracing::info!(
                                port = at.port,
                                status,
                                "{} answered {status}; taking it as up",
                                at.path
                            );
                        }
                        let _ = flag.compare_exchange(
                            PROBING,
                            READY,
                            Ordering::SeqCst,
                            Ordering::SeqCst,
                        );
                        return;
                    }
                }
                std::thread::sleep(Duration::from_millis(100));
            }
        });
    if let Err(e) = spawned {
        tracing::error!(error = %e, "could not start the probe");
    }
}

/// One check of the serving server: any status line is an answer — a `500` included,
/// since a server that says the database is down is not hung — and silence is not.
fn spawn_check(at: Target, result: Arc<AtomicU8>, timeout: Duration) -> bool {
    let spawned = std::thread::Builder::new()
        .name("askr-app-health".into())
        .spawn(move || {
            let answer = probe_once(&at, timeout, timeout);
            let _ = result.compare_exchange(
                ASKING,
                if answer.is_some() { ANSWERED } else { SILENT },
                Ordering::SeqCst,
                Ordering::SeqCst,
            );
        });
    match spawned {
        Ok(_) => true,
        Err(e) => {
            // Not the application's fault: no check, rather than one that counts against it.
            tracing::warn!(error = %e, "could not start the health check");
            false
        }
    }
}

/// Where a probe or a check asks: the server's port, the `Host` that satisfies its
/// trusted-host check, and `health_path`.
struct Target {
    port: u16,
    host: String,
    path: String,
}

impl Target {
    fn of(app: &App, port: u16) -> Target {
        Target {
            port,
            host: app.probe_host.clone(),
            path: app.health_path.clone(),
        }
    }
}

fn probe_once(at: &Target, connect: Duration, read: Duration) -> Option<u16> {
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, at.port));
    let mut s = TcpStream::connect_timeout(&addr, connect).ok()?;
    s.set_read_timeout(Some(read)).ok()?;
    s.set_write_timeout(Some(read)).ok()?;
    write!(
        s,
        "GET {} HTTP/1.1\r\nHost: {}\r\nUser-Agent: askr\r\nConnection: close\r\n\r\n",
        at.path, at.host
    )
    .ok()?;
    let mut buf = [0u8; 32];
    let mut n = 0;
    while n < 12 {
        match s.read(&mut buf[n..]) {
            Ok(0) | Err(_) => break,
            Ok(k) => n += k,
        }
    }
    parse_status(&buf[..n])
}

fn parse_status(head: &[u8]) -> Option<u16> {
    let line = std::str::from_utf8(head).ok()?;
    let rest = line.strip_prefix("HTTP/1.")?;
    rest.get(2..5)?.parse().ok()
}

fn exited_ok(status: libc::c_int) -> bool {
    libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0
}

fn describe(status: libc::c_int) -> String {
    if libc::WIFEXITED(status) {
        format!("exit {}", libc::WEXITSTATUS(status))
    } else if libc::WIFSIGNALED(status) {
        format!("signal {}", libc::WTERMSIG(status))
    } else {
        format!("status {status}")
    }
}

#[cfg(test)]
mod tests {

    /// `app_ports`: a port nothing holds, from the range only, the next search starting
    /// past the port taken last; and a clear error when the range is full.
    #[test]
    fn an_app_port_comes_from_the_range() {
        let (lo, hi) = (41730, 41733);
        let next = AtomicUsize::new(0);
        let held = TcpListener::bind((Ipv4Addr::LOCALHOST, lo)).unwrap();
        let a = free_port_in(lo, hi, &next).unwrap();
        assert_eq!(a, lo + 1, "the held port is skipped");
        let b = free_port_in(lo, hi, &next).unwrap();
        assert_eq!(b, lo + 2, "a port just given out is not given again first");
        let _rest: Vec<TcpListener> = (lo + 1..=hi)
            .map(|p| TcpListener::bind((Ipv4Addr::LOCALHOST, p)).unwrap())
            .collect();
        let e = free_port_in(lo, hi, &next).unwrap_err();
        assert!(e.to_string().contains("41730-41733"), "{e}");
        drop(held);
        assert_eq!(free_port_in(lo, hi, &next).unwrap(), lo);
    }

    use super::*;

    #[test]
    fn the_web_server_s_arguments_carry_its_address() {
        let args: Vec<String> = ["serve", "-addr", "{host}:{port}", "--port={port}"]
            .map(String::from)
            .to_vec();
        assert_eq!(
            web_args(&args, 41234),
            ["serve", "-addr", "127.0.0.1:41234", "--port=41234"]
        );
        assert!(web_args(&[], 1).is_empty());
    }

    #[test]
    fn the_status_line_is_read_from_the_first_bytes() {
        assert_eq!(parse_status(b"HTTP/1.1 200 OK\r\n"), Some(200));
        assert_eq!(parse_status(b"HTTP/1.0 503 Service"), Some(503));
        assert_eq!(parse_status(b"HTTP/1.1 4"), None);
        assert_eq!(parse_status(b"SSH-2.0-OpenSSH"), None);
    }

    #[test]
    fn exit_statuses_are_described_as_a_person_reads_them() {
        // Encoded as waitpid reports them.
        assert_eq!(describe(1 << 8), "exit 1");
        assert!(exited_ok(0));
        assert!(!exited_ok(1 << 8));
        assert_eq!(describe(libc::SIGKILL), "signal 9");
    }

    #[test]
    fn a_tracked_pid_is_signalled_until_it_is_reaped() {
        track(-12345);
        assert!(PIDS.iter().any(|p| p.load(Ordering::SeqCst) == -12345));
        untrack(-12345);
        assert!(!PIDS.iter().any(|p| p.load(Ordering::SeqCst) == -12345));
    }
}
