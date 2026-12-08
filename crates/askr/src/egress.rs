//! The egress proxy: API keys that never exist in PHP.
//!
//! `[[egress.route]]` names an outside API (`target`), the file its key is in
//! (`secret_file`) and the header the key goes in. The application calls
//! `http://127.0.0.1:9180/{name}/…` instead of the API; Askr adds the header and sends the
//! request on to `target`, and to nothing else. The key is in no environment, no `.env`,
//! no `config()` and no PHP process's memory, so a hole in the application — a `dd()`
//! left in, an exposed debug page, code that reads files it should not — can use the API
//! through the proxy while it lasts, but cannot carry the key away.
//!
//! Where the key lives is the whole point, so:
//!
//! * The proxy is a process of its own, forked by the master before the workers and
//!   embedding no PHP. It reads the key files itself, after the fork: the master never
//!   reads them, so no worker inherits them, not even one respawned later.
//! * It is not dumpable: `/proc/<pid>/mem` and core dumps are closed to the user it runs
//!   as (Linux).
//! * It runs no program: the sandbox's seccomp filter (Linux).
//! * An API's answer that carries the route's key back is withheld: PHP would otherwise
//!   get the key from an endpoint that echoes the request.
//! * The workers, and every application Askr runs, cannot read the key files: they are
//!   hidden with Landlock, as `sandbox_hide` hides paths (Linux 5.13+). Without
//!   Landlock the files are readable by PHP and the guarantee does not hold; Askr says so
//!   at startup, and `required = true` refuses to start instead.
//!
//! SIGHUP (a reload) makes the proxy read the key files again, so a rotated key is
//! picked up without a restart.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicI32, AtomicPtr, AtomicU64, AtomicU8, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::Bytes;
use http_body_util::{combinators::BoxBody, BodyExt, Full};
use hyper::body::Incoming;
use hyper::header::{HeaderName, HeaderValue};
use hyper::{Method, Request, Response, StatusCode, Uri};

pub mod defaults {
    pub const LISTEN: &str = "127.0.0.1:9180";
    pub const HEADER: &str = "Authorization";
    pub const VALUE: &str = "Bearer {secret}";
    /// Seconds to wait for the API's response headers. Long: a model answering without
    /// streaming sends nothing until it is done.
    pub const TIMEOUT: u64 = 300;
}

/// Routes one Askr proxies.
pub const MAX_ROUTES: usize = 32;

/// Where the proxy listens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Listen {
    Tcp(SocketAddr),
    Unix(PathBuf),
}

impl std::fmt::Display for Listen {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Listen::Tcp(a) => write!(f, "http://{a}"),
            Listen::Unix(p) => write!(f, "unix:{}", p.display()),
        }
    }
}

/// One `[[egress.route]]`, checked.
#[derive(Debug, Clone)]
pub struct Route {
    pub name: String,
    /// `scheme://authority`, nothing else.
    pub target: Uri,
    pub header: HeaderName,
    /// The header's value, with `{secret}` where the key goes.
    pub value: String,
    pub secret_file: PathBuf,
    pub timeout: Duration,
    /// Path prefixes on `target` the route allows; empty: any path.
    pub paths: Vec<String>,
    /// Methods the route allows; empty: any method.
    pub methods: Vec<Method>,
    /// Requests per minute, with bursts up to as many; `None`: no limit.
    pub rate: Option<u32>,
}

/// `[egress]`, checked.
#[derive(Debug, Clone)]
pub struct Settings {
    pub listen: Listen,
    pub routes: Vec<Route>,
    /// Refuse to start unless the key files can be hidden from PHP.
    pub required: bool,
    /// Extra roots to trust for `https` targets, besides the system's.
    pub ca_file: Option<PathBuf>,
}

impl Settings {
    pub fn secret_files(&self) -> Vec<PathBuf> {
        self.routes.iter().map(|r| r.secret_file.clone()).collect()
    }

    /// What is hidden: the directories that hold the key files, whole — the one each
    /// `secret_file` names and, if it is a link, the one it leads to.
    ///
    /// Not the files alone. Landlock grants files, not names: hiding a key file grants
    /// each file beside it as it is when a worker starts, so an `openai.key.tmp` written
    /// to be renamed over the key was granted, and once renamed it *was* the key, readable
    /// by that worker. A directory hidden whole hides whatever is renamed into it.
    pub fn secret_dirs(&self) -> Vec<PathBuf> {
        let mut out: Vec<PathBuf> = Vec::new();
        for f in self.secret_files() {
            let real = f.canonicalize().ok();
            for d in [f.parent(), real.as_deref().and_then(|r| r.parent())]
                .into_iter()
                .flatten()
            {
                if !out.iter().any(|o| o == d) {
                    out.push(d.to_path_buf());
                }
            }
        }
        out
    }

    /// The TCP port, for `sandbox_connect`.
    pub fn port(&self) -> Option<u16> {
        match &self.listen {
            Listen::Tcp(a) => Some(a.port()),
            Listen::Unix(_) => None,
        }
    }
}

// --- counters, in shared memory so the admin plane (in the master) can read them ------

#[repr(C)]
struct Stat {
    forwarded: AtomicU64,
    failed: AtomicU64,
    refused: AtomicU64,
    limited: AtomicU64,
    /// 0: not read yet, 1: read, 2: could not be read.
    secret: AtomicU8,
}

static STATS: AtomicPtr<[Stat; MAX_ROUTES]> = AtomicPtr::new(std::ptr::null_mut());

/// Map the counters. In the master, before the proxy is forked.
pub fn init() {
    if !STATS.load(Ordering::SeqCst).is_null() {
        return;
    }
    let size = std::mem::size_of::<[Stat; MAX_ROUTES]>();
    // SAFETY: anonymous shared mapping; zeroed is every counter at 0.
    let p = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            size,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED | libc::MAP_ANON,
            -1,
            0,
        )
    };
    if p != libc::MAP_FAILED {
        STATS.store(p as *mut [Stat; MAX_ROUTES], Ordering::SeqCst);
    }
}

fn stat(i: usize) -> Option<&'static Stat> {
    let p = STATS.load(Ordering::SeqCst);
    // SAFETY: mapped for the life of the process; only atomics inside.
    (!p.is_null()).then(|| unsafe { &(*p)[i.min(MAX_ROUTES - 1)] })
}

/// One route, as `/api/status` shows it.
#[derive(Debug, Clone, serde::Serialize)]
pub struct RouteStatus {
    pub name: String,
    pub target: String,
    /// Requests sent to `target` that it answered, whatever the status.
    pub forwarded: u64,
    /// Requests `target` did not answer: connection failures and timeouts.
    pub failed: u64,
    /// Requests the proxy turned away: a method or path the route does not allow, or no
    /// key to send.
    pub refused: u64,
    /// Requests over the route's `rate`, answered 429.
    pub limited: u64,
    /// `loaded`, `missing` (the file could not be read) or `pending`.
    pub secret: &'static str,
}

pub fn status(s: &Settings) -> Vec<RouteStatus> {
    s.routes
        .iter()
        .enumerate()
        .map(|(i, r)| {
            let st = stat(i);
            let n = |f: fn(&Stat) -> &AtomicU64| st.map_or(0, |s| f(s).load(Ordering::Relaxed));
            RouteStatus {
                name: r.name.clone(),
                target: r.target.to_string().trim_end_matches('/').to_string(),
                forwarded: n(|s| &s.forwarded),
                failed: n(|s| &s.failed),
                refused: n(|s| &s.refused),
                limited: n(|s| &s.limited),
                secret: match st.map_or(0, |s| s.secret.load(Ordering::Relaxed)) {
                    1 => "loaded",
                    2 => "missing",
                    _ => "pending",
                },
            }
        })
        .collect()
}

// --- the master's side ------------------------------------------------------------------

/// The proxy's pid, for signals from a signal handler.
static PID: AtomicI32 = AtomicI32::new(0);

/// Signal the proxy. Async-signal-safe: the reload handler calls it.
pub fn signal(sig: libc::c_int) {
    let pid = PID.load(Ordering::SeqCst);
    if pid > 0 {
        unsafe { libc::kill(pid, sig) };
    }
}

/// Keeps the proxy running: started with the workers, restarted after 1, 2, 4… up to 30
/// seconds if it dies, and stopped last, once nothing that could call it is left.
pub struct Supervisor {
    settings: Option<Arc<Settings>>,
    since: Instant,
    retry_at: Option<Instant>,
    delay: Duration,
    stopped: bool,
}

impl Supervisor {
    pub fn new(settings: Option<Arc<Settings>>) -> Supervisor {
        Supervisor {
            settings,
            since: Instant::now(),
            retry_at: None,
            delay: Duration::from_secs(1),
            stopped: false,
        }
    }

    pub fn start(&mut self) {
        let Some(s) = self.settings.clone() else {
            return;
        };
        match spawn(&s) {
            Ok(pid) => {
                PID.store(pid, Ordering::SeqCst);
                self.since = Instant::now();
                tracing::info!(pid, listen = %s.listen, routes = s.routes.len(), "egress proxy started");
            }
            Err(e) => {
                tracing::error!(error = %e, retry_in = ?self.delay, "egress proxy: could not start");
                self.retry_at = Some(Instant::now() + self.delay);
                self.delay = (self.delay * 2).min(Duration::from_secs(30));
            }
        }
    }

    /// A child the master reaped. Returns whether it was the proxy.
    pub fn reaped(&mut self, pid: i32, status: libc::c_int) -> bool {
        if pid <= 0 || PID.load(Ordering::SeqCst) != pid {
            return false;
        }
        PID.store(0, Ordering::SeqCst);
        if self.stopped {
            return true;
        }
        if self.since.elapsed() >= Duration::from_secs(30) {
            self.delay = Duration::from_secs(1);
        }
        let how = if libc::WIFSIGNALED(status) {
            format!("signal {}", libc::WTERMSIG(status))
        } else {
            format!("exit {}", libc::WEXITSTATUS(status))
        };
        tracing::error!(pid, status = %how, retry_in = ?self.delay, "egress proxy exited; restarting");
        self.retry_at = Some(Instant::now() + self.delay);
        self.delay = (self.delay * 2).min(Duration::from_secs(30));
        true
    }

    pub fn tick(&mut self) {
        if self.stopped {
            return;
        }
        if self.retry_at.is_some_and(|t| Instant::now() >= t) {
            self.retry_at = None;
            self.start();
        }
    }

    /// Stop it: SIGTERM, once. Called when the workers and applications are gone.
    pub fn stop(&mut self) {
        if !self.stopped {
            self.stopped = true;
            signal(libc::SIGTERM);
        }
    }

    /// No proxy process is running.
    pub fn idle(&self) -> bool {
        PID.load(Ordering::SeqCst) == 0
    }
}

/// Fork the proxy. In the child this never returns.
fn spawn(settings: &Arc<Settings>) -> std::io::Result<i32> {
    // The master's handlers are installed by now: blocked across the fork, so the child
    // has its own before one could run in it.
    let mask = crate::supervisor::block_lifecycle_signals();
    let master = unsafe { libc::getpid() };
    // SAFETY: the child resets what it inherited and builds its own runtime; the master
    // forks its workers the same way.
    let pid = unsafe { libc::fork() };
    if pid != 0 {
        crate::supervisor::restore_signals(&mask);
    }
    match pid {
        -1 => Err(std::io::Error::last_os_error()),
        0 => {
            child_setup();
            crate::supervisor::die_with_parent(master);
            crate::supervisor::restore_signals(&mask);
            let code = match run(settings.clone()) {
                Ok(()) => 0,
                Err(e) => {
                    tracing::error!(error = %format!("{e:#}"), "egress proxy failed");
                    1
                }
            };
            std::process::exit(code)
        }
        pid => Ok(pid),
    }
}

/// The master's signal handlers are no business of this process's — its SIGHUP handler
/// would roll the workers from here — nobody should read its memory, and it runs no
/// program. SIGHUP is
/// ignored until `serve` takes it over: the default would end the proxy, and a reload
/// right after a start used to.
fn child_setup() {
    unsafe {
        libc::signal(libc::SIGINT, libc::SIG_IGN);
        libc::signal(libc::SIGHUP, libc::SIG_IGN);
        libc::signal(libc::SIGTERM, libc::SIG_DFL);
        #[cfg(target_os = "linux")]
        libc::prctl(libc::PR_SET_DUMPABLE, 0);
        // Files it creates are its own: the Unix socket it listens on is never, for an
        // instant, one another user could connect to before it is chmod 600.
        libc::umask(0o077);
    }
    // It holds the keys and talks to the internet: a flaw in parsing an answer must not
    // become a program run with them, or a way into another process.
    #[cfg(target_os = "linux")]
    if let Err(e) = crate::sandbox::seccomp_no_exec() {
        tracing::warn!(error = %e, "egress: seccomp not applied");
    }
}

/// Before anything forks: say what the proxy does and what this host makes of it, and
/// refuse what cannot work.
pub fn preflight(s: &Settings) -> anyhow::Result<()> {
    if let Listen::Tcp(addr) = &s.listen {
        std::net::TcpListener::bind(addr)
            .map_err(|e| anyhow::anyhow!("[egress] listen {addr}: {e}"))?;
    }
    for r in &s.routes {
        use std::os::unix::fs::PermissionsExt;
        // Metadata only: the master never reads a key.
        let meta = std::fs::metadata(&r.secret_file).map_err(|e| {
            anyhow::anyhow!(
                "[[egress.route]] {}: secret_file {}: {e}",
                r.name,
                r.secret_file.display()
            )
        })?;
        anyhow::ensure!(
            meta.is_file(),
            "[[egress.route]] {}: secret_file {} is not a file",
            r.name,
            r.secret_file.display()
        );
        if meta.permissions().mode() & 0o077 != 0 {
            tracing::warn!(route = %r.name, file = %r.secret_file.display(),
                "egress: the key file is readable by other users on this host; chmod 600 it");
        }
    }
    let abi = crate::sandbox::kernel_abi();
    if abi == 0 {
        anyhow::ensure!(
            !s.required,
            "[egress] required = true, and this system cannot hide the key files from PHP \
             (it needs Landlock: Linux 5.13 or newer). Without that, the application could \
             read the key straight from its file. Drop `required` to run anyway."
        );
        tracing::warn!(
            "egress: this system has no Landlock, so the key files are NOT hidden from PHP \
             — the application could read them directly. The proxy still keeps the keys out \
             of the environment and the application's configuration. Set [egress] required \
             = true to refuse to run like this."
        );
    }
    for r in &s.routes {
        tracing::info!(route = %r.name, target = %r.target, url = %format!("{}/{}", s.listen, r.name),
            "egress route");
    }
    let _ = ROOTS.set(roots(s)?);
    Ok(())
}

/// The roots the proxy trusts for `https` targets, read here in the master before the
/// first fork. Not in the proxy: on macOS the system's roots come from the Security
/// framework, which aborts a process forked from a multi-threaded one, and the master
/// is that by the time it restarts a proxy that died. The roots are public; no key is
/// read here.
static ROOTS: std::sync::OnceLock<rustls::RootCertStore> = std::sync::OnceLock::new();

fn roots(s: &Settings) -> anyhow::Result<rustls::RootCertStore> {
    let mut roots = rustls::RootCertStore::empty();
    let native = rustls_native_certs::load_native_certs();
    for e in &native.errors {
        tracing::warn!(error = %e, "egress: a system root certificate could not be loaded");
    }
    roots.add_parsable_certificates(native.certs);
    if let Some(f) = &s.ca_file {
        use rustls::pki_types::{pem::PemObject, CertificateDer};
        let pem = std::fs::read(f)
            .map_err(|e| anyhow::anyhow!("[egress] ca_file {}: {e}", f.display()))?;
        for c in CertificateDer::pem_slice_iter(&pem) {
            roots
                .add(c.map_err(|e| anyhow::anyhow!("[egress] ca_file {}: {e}", f.display()))?)
                .map_err(|e| anyhow::anyhow!("[egress] ca_file {}: {e}", f.display()))?;
        }
    }
    Ok(roots)
}

/// The paths a worker must not read: the directories of the key files.
pub fn hidden(settings: Option<&Settings>) -> Vec<PathBuf> {
    settings.map(Settings::secret_dirs).unwrap_or_default()
}

/// Hide the key files from this process, which runs the application's code without the
/// worker sandbox: a worker with `sandbox` off, a queue worker, the scheduler, a
/// `[[sidecar]]` command. With `required`, a process that can't have them hidden exits
/// rather than run.
pub fn hide_here(config: &crate::server::Config) {
    let Some(e) = &config.egress else {
        return;
    };
    let hidden = crate::sandbox::hide_only(e.secret_dirs(), crate::sandbox::worker_reallow(config));
    if !hidden && e.required {
        tracing::error!(
            "[egress] required = true, and the key files could not be hidden from this \
             process — refusing to run"
        );
        std::process::exit(78);
    }
}

/// Where a key file must not be, refused at startup with where to put it instead:
///
/// * inside something PHP or an application must read (`readable`), or that an
///   application may write (`writable`) — what a process may write it may read, and the
///   hiding cannot take back a directory granted whole;
/// * in a directory that holds any of those, or in `/`: the key's directory is hidden
///   whole, so it must be a directory of its own.
pub fn check_outside(
    s: &Settings,
    readable: &[PathBuf],
    writable: &[PathBuf],
) -> anyhow::Result<()> {
    const WHERE: &str = "Keep key files in a directory of their own, outside the \
                         applications and Askr's own directory: e.g. /var/lib/askr/keys, \
                         or /run/credentials with systemd's LoadCredential.";
    let real = |p: &std::path::Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
    for r in &s.routes {
        let file = real(&r.secret_file);
        let inside = |paths: &[PathBuf]| paths.iter().find(|d| file.starts_with(d)).cloned();
        // `/` (the directory above a docroot of `/app`) is never granted whole when
        // something is hidden: everything but the hidden paths is, as without it.
        let readable_dirs: Vec<PathBuf> = readable
            .iter()
            .filter(|d| d.parent().is_some())
            .cloned()
            .collect();
        if let Some(dir) = inside(&readable_dirs) {
            anyhow::bail!(
                "[[egress.route]] {}: secret_file {} is inside {}, which the application \
                 must be able to read — so it could read the key too. {WHERE}",
                r.name,
                r.secret_file.display(),
                dir.display()
            );
        }
        if let Some(dir) = inside(writable) {
            anyhow::bail!(
                "[[egress.route]] {}: secret_file {} is inside {}, which an application may \
                 write — so it could read the key too. {WHERE}",
                r.name,
                r.secret_file.display(),
                dir.display()
            );
        }
        for dir in [
            r.secret_file.parent().map(real),
            file.parent().map(PathBuf::from),
        ]
        .into_iter()
        .flatten()
        {
            if dir.parent().is_none() {
                anyhow::bail!(
                    "[[egress.route]] {}: secret_file {} is in /, and the directory of a key \
                     file is hidden whole. {WHERE}",
                    r.name,
                    r.secret_file.display()
                );
            }
            if let Some(p) = readable
                .iter()
                .chain(writable)
                .find(|p| p.starts_with(&dir))
            {
                anyhow::bail!(
                    "[[egress.route]] {}: secret_file {} is in {}, which also holds {} — and \
                     the directory of a key file is hidden whole. {WHERE}",
                    r.name,
                    r.secret_file.display(),
                    dir.display(),
                    p.display()
                );
            }
        }
    }
    Ok(())
}

// --- the proxy process ------------------------------------------------------------------

fn run(settings: Arc<Settings>) -> anyhow::Result<()> {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("askr-egress")
        .enable_all()
        .build()?;
    rt.block_on(serve(settings))
}

/// A route's key: the header value to send, and a guard that finds the key in what the
/// API answers (`None` for a key under [`crate::guard::MIN_LEN`] bytes).
#[derive(Clone)]
struct Key {
    header: HeaderValue,
    guard: Option<Arc<crate::guard::Guard>>,
}

/// Never the key itself.
impl std::fmt::Debug for Key {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Key(..)")
    }
}

/// The keys, ready to send. `None`: the file could not be read.
struct Keys(std::sync::RwLock<Vec<Option<Key>>>);

impl Keys {
    fn load(s: &Settings) -> Keys {
        let k = Keys(std::sync::RwLock::new(Vec::new()));
        k.reload(s);
        k
    }

    fn reload(&self, s: &Settings) {
        let values: Vec<Option<Key>> = s
            .routes
            .iter()
            .enumerate()
            .map(|(i, r)| {
                let v = read_key(r);
                if let Some(st) = stat(i) {
                    st.secret
                        .store(if v.is_ok() { 1 } else { 2 }, Ordering::Relaxed);
                }
                match v {
                    Ok(v) => Some(v),
                    Err(e) => {
                        tracing::error!(route = %r.name, file = %r.secret_file.display(),
                            error = %e, "egress: no key for this route; its requests get 503");
                        None
                    }
                }
            })
            .collect();
        if let Ok(mut k) = self.0.write() {
            *k = values;
        }
    }

    fn get(&self, i: usize) -> Option<Key> {
        self.0.read().ok()?.get(i).cloned().flatten()
    }
}

/// The most a key file may hold. API keys are a few hundred bytes; a JWT a few KB.
const MAX_KEY: u64 = 16 * 1024;

/// The header value for `r`: its file's contents, without the trailing newline an editor
/// leaves, put into `value`. Never logged.
///
/// Every copy of the key made here is wiped when it is let go: the file's contents and
/// the header text at once, and the header value's own bytes when the last request
/// that carries it is done with it — after a rotation, the old key does not linger in
/// freed memory. Copies outside Askr's hands are not: hyper's and rustls's write buffers,
/// and the guard, which holds the key to look for it in answers.
fn read_key(r: &Route) -> Result<Key, String> {
    use std::io::Read;
    use std::os::unix::fs::OpenOptionsExt;
    use zeroize::Zeroizing;
    // Non-blocking, so a FIFO put where the key should be can't hang the proxy in
    // `open`; then only a regular file, and only as much of it as a key can be.
    let f = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK)
        .open(&r.secret_file)
        .map_err(|e| e.kind().to_string())?;
    if !f.metadata().map_err(|e| e.kind().to_string())?.is_file() {
        return Err("not a regular file".into());
    }
    // Room for all of it up front: a buffer that grew would leave the key's start in
    // the smaller one it left behind, unwiped.
    let mut raw = Zeroizing::new(String::with_capacity(MAX_KEY as usize + 64));
    f.take(MAX_KEY + 1)
        .read_to_string(&mut raw)
        .map_err(|e| e.kind().to_string())?;
    if raw.len() as u64 > MAX_KEY {
        return Err(format!("over {MAX_KEY} bytes, too long for a key"));
    }
    let key = raw.trim();
    if key.is_empty() {
        return Err("the file is empty".into());
    }
    let text = Zeroizing::new(r.value.replace("{secret}", key).into_bytes());
    let mut v = HeaderValue::from_maybe_shared(Bytes::from_owner(Wiped(text)))
        .map_err(|_| "the key is not a valid header value".to_string())?;
    v.set_sensitive(true);
    let mut secret = [(r.name.clone(), key.to_string())];
    let guard = crate::guard::Guard::new(&secret, None, false);
    zeroize::Zeroize::zeroize(&mut secret[0].1);
    Ok(Key {
        header: v,
        guard: guard.map(Arc::new),
    })
}

/// A key's bytes, wiped when the last header value that shares them is dropped.
struct Wiped(zeroize::Zeroizing<Vec<u8>>);

impl AsRef<[u8]> for Wiped {
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}

#[cfg(test)]
thread_local! {
    static WIPED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
impl Drop for Wiped {
    fn drop(&mut self) {
        WIPED.with(|w| w.set(w.get() + 1));
    }
}

type Client = hyper_util::client::legacy::Client<
    hyper_rustls::HttpsConnector<hyper_util::client::legacy::connect::HttpConnector>,
    Incoming,
>;

fn client() -> anyhow::Result<Client> {
    let roots = ROOTS
        .get()
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("the root certificates were not loaded before the fork"))?;
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let tls = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()?
        .with_root_certificates(roots)
        .with_no_client_auth();
    let mut http = hyper_util::client::legacy::connect::HttpConnector::new();
    http.enforce_http(false);
    http.set_connect_timeout(Some(Duration::from_secs(10)));
    http.set_nodelay(true);
    let https = hyper_rustls::HttpsConnectorBuilder::new()
        .with_tls_config(tls)
        .https_or_http()
        .enable_http1()
        .wrap_connector(http);
    Ok(
        hyper_util::client::legacy::Client::builder(hyper_util::rt::TokioExecutor::new())
            .build(https),
    )
}

struct State {
    settings: Arc<Settings>,
    keys: Keys,
    client: Client,
    /// One per route with a `rate`.
    buckets: Vec<Option<std::sync::Mutex<Bucket>>>,
}

/// A token bucket: `per_minute` requests a minute, and bursts up to as many.
struct Bucket {
    per_minute: f64,
    tokens: f64,
    last: Instant,
}

impl Bucket {
    fn new(per_minute: u32, now: Instant) -> Bucket {
        let per_minute = f64::from(per_minute.max(1));
        Bucket {
            per_minute,
            tokens: per_minute,
            last: now,
        }
    }

    /// Let one request through, or say how many seconds until one may go.
    fn take(&mut self, now: Instant) -> Result<(), u64> {
        let per_sec = self.per_minute / 60.0;
        let elapsed = now.saturating_duration_since(self.last).as_secs_f64();
        self.tokens = (self.tokens + elapsed * per_sec).min(self.per_minute);
        self.last = now;
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            Ok(())
        } else {
            Err(((1.0 - self.tokens) / per_sec).ceil().max(1.0) as u64)
        }
    }
}

async fn serve(settings: Arc<Settings>) -> anyhow::Result<()> {
    // SIGHUP through a pipe made here, not tokio's: tokio's is one per process, made the
    // first time the master builds a runtime, and a proxy forked after that shares it
    // with the master, which can take the wake-up (see `crate::term`); a rotated key was
    // then not read. Before the keys, so a SIGHUP ignored until now (`child_setup`)
    // cannot have missed a key that changed: the load below reads it.
    let mut hup = crate::term::Term::hangup()?;
    let state = Arc::new(State {
        keys: Keys::load(&settings),
        client: client()?,
        buckets: settings
            .routes
            .iter()
            .map(|r| {
                r.rate
                    .map(|n| std::sync::Mutex::new(Bucket::new(n, Instant::now())))
            })
            .collect(),
        settings: settings.clone(),
    });
    // Where the master's death sends no SIGTERM (everywhere but Linux), look for it.
    tokio::spawn(async {
        loop {
            tokio::time::sleep(Duration::from_secs(1)).await;
            if crate::supervisor::parent_gone() {
                tracing::warn!("egress: the master is gone; stopping");
                std::process::exit(0);
            }
        }
    });
    {
        let state = state.clone();
        tokio::spawn(async move {
            loop {
                hup.recv().await;
                // Off the runtime's threads: a key file on a slow mount must not hold up
                // the requests in flight.
                let st = state.clone();
                if tokio::task::spawn_blocking(move || st.keys.reload(&st.settings))
                    .await
                    .is_ok()
                {
                    tracing::info!("egress: key files read again");
                }
            }
        });
    }
    // At most this many connections at once; the next waits to be accepted. The proxy
    // is loopback only, but a runaway client in the application must not use up its
    // file descriptors and leave every other route without one.
    let slots = Arc::new(tokio::sync::Semaphore::new(MAX_CONNECTIONS));
    match &settings.listen {
        Listen::Tcp(addr) => {
            let l = tokio::net::TcpListener::bind(addr).await?;
            loop {
                let slot = slots.clone().acquire_owned().await?;
                match l.accept().await {
                    Ok((stream, _)) => {
                        // A streamed completion is many small writes: no Nagle delay.
                        let _ = stream.set_nodelay(true);
                        connection(stream, state.clone(), slot)
                    }
                    Err(e) => accept_failed(e).await,
                }
            }
        }
        Listen::Unix(path) => {
            use std::os::unix::fs::{FileTypeExt, PermissionsExt};
            if std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_socket()) {
                std::fs::remove_file(path)?;
            }
            let l = tokio::net::UnixListener::bind(path)?;
            // Only the user Askr runs as may connect.
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
            loop {
                let slot = slots.clone().acquire_owned().await?;
                match l.accept().await {
                    Ok((stream, _)) => connection(stream, state.clone(), slot),
                    Err(e) => accept_failed(e).await,
                }
            }
        }
    }
}

/// Connections served at once. Each request holds one while it waits on the API, and
/// a model may take minutes to answer.
const MAX_CONNECTIONS: usize = 1024;

/// How long a client has to send a request's headers, and how long an idle
/// keep-alive connection is kept: hyper's timer covers both.
const HEADER_TIMEOUT: Duration = Duration::from_secs(30);

/// An accept that fails — out of file descriptors, a connection reset before it was
/// taken — ends that connection, never the proxy. A pause, so a lasting `EMFILE` is
/// neither a busy loop nor a flood of log lines.
async fn accept_failed(e: std::io::Error) {
    tracing::warn!(error = %e, "egress: could not accept a connection");
    tokio::time::sleep(Duration::from_millis(100)).await;
}

fn connection<S>(stream: S, state: Arc<State>, slot: tokio::sync::OwnedSemaphorePermit)
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    tokio::spawn(async move {
        let svc = hyper::service::service_fn(move |req| {
            let state = state.clone();
            async move { Ok::<_, std::convert::Infallible>(handle(req, &state).await) }
        });
        let _ = hyper::server::conn::http1::Builder::new()
            .timer(hyper_util::rt::TokioTimer::new())
            .header_read_timeout(HEADER_TIMEOUT)
            .serve_connection(hyper_util::rt::TokioIo::new(stream), svc)
            .await;
        drop(slot);
    });
}

type Body = BoxBody<Bytes, std::io::Error>;

fn plain(status: StatusCode, msg: String) -> Response<Body> {
    Response::builder()
        .status(status)
        .header("Content-Type", "text/plain; charset=utf-8")
        .body(
            Full::new(Bytes::from(msg + "\n"))
                .map_err(|never| match never {})
                .boxed(),
        )
        .expect("a static response is valid")
}

/// The key in the body of an API's answer: the rest is withheld, and PHP sees a
/// response cut short.
fn key_in_answer(_hit: &crate::guard::Hit, route: &str, path: &str, _streamed: bool) {
    tracing::error!(
        route,
        path,
        "egress: the API's answer carried the route's key. The rest of it was withheld"
    );
}

/// Headers never passed on: the connection's own, a client's credentials, and where the
/// request came from.
fn dropped(name: &HeaderName) -> bool {
    matches!(
        name.as_str(),
        "host"
            | "authorization"
            | "proxy-authorization"
            | "cookie"
            | "connection"
            | "keep-alive"
            | "proxy-connection"
            | "te"
            | "trailer"
            | "transfer-encoding"
            | "upgrade"
            | "forwarded"
            | "x-real-ip"
            // The method is the one the request was sent with, and the one `methods`
            // checked: an API that honours an override would otherwise run a DELETE
            // that arrived as a POST.
            | "x-http-method-override"
            | "x-http-method"
            | "x-method-override"
    ) || name.as_str().starts_with("x-forwarded-")
}

/// `/{name}/{rest}` → the route and what to ask of its target. `None` for a path that
/// tries to leave the API's root: `..` and `.` segments, plain or percent-encoded, and
/// the `..;` some servers read as `..`.
fn split(path: &str) -> Option<(&str, &str)> {
    let rest = path.strip_prefix('/')?;
    let (name, rest) = rest.split_once('/').unwrap_or((rest, ""));
    let climbs = rest.split('/').any(|seg| {
        let s = seg.to_ascii_lowercase().replace("%2e", ".");
        let s = s.split(';').next().unwrap_or("");
        s == "." || s == ".."
    });
    (!name.is_empty() && !climbs).then_some((name, rest))
}

/// Does the route's `paths` allow `rest` (the path on the target, without its leading
/// `/`)? A prefix matches itself and what lies below it: `/v1/chat` allows
/// `/v1/chat/completions` but not `/v1/chatter`. With `paths` set, a path with an encoded
/// `/` or `\`, or an encoded `%` (`%252F`, for a server that decodes twice), is refused,
/// so a server that decodes them cannot be led out of the prefix.
fn path_allowed(paths: &[String], rest: &str) -> bool {
    if paths.is_empty() {
        return true;
    }
    let lower = rest.to_ascii_lowercase();
    if lower.contains("%2f")
        || lower.contains("%5c")
        || lower.contains("%25")
        || rest.contains('\\')
    {
        return false;
    }
    let path = format!("/{rest}");
    paths.iter().any(|p| {
        path == *p
            || (path.starts_with(p.as_str())
                && (p.ends_with('/') || path[p.len()..].starts_with('/')))
    })
}

async fn handle(req: Request<Incoming>, st: &State) -> Response<Body> {
    let path = req.uri().path().to_string();
    let method = req.method().clone();
    let started = Instant::now();
    // TRACE echoes the request back, key included; CONNECT asks for a tunnel past the
    // route. Never forwarded, whatever `methods` says.
    if method == Method::TRACE || method == Method::CONNECT {
        tracing::warn!(method = %method, path = %path, "egress: a method never forwarded");
        return plain(
            StatusCode::METHOD_NOT_ALLOWED,
            format!("askr egress: {method} is never forwarded"),
        );
    }
    let Some((name, rest)) = split(&path) else {
        tracing::warn!(method = %method, path = %path, "egress: not a path it forwards");
        return plain(
            StatusCode::BAD_REQUEST,
            "askr egress: not a path this proxy forwards".into(),
        );
    };
    let Some(i) = st.settings.routes.iter().position(|r| r.name == name) else {
        tracing::warn!(method = %method, path = %path, "egress: no route by that name");
        return plain(
            StatusCode::NOT_FOUND,
            format!("askr egress: no route named {name:?}"),
        );
    };
    let route = &st.settings.routes[i];
    let count = |f: fn(&Stat) -> &AtomicU64| {
        if let Some(s) = stat(i) {
            f(s).fetch_add(1, Ordering::Relaxed);
        }
    };
    if !route.methods.is_empty() && !route.methods.contains(&method) {
        count(|s| &s.refused);
        tracing::warn!(route = %name, method = %method, path = %path,
            "egress: a method the route does not allow");
        let allow = route
            .methods
            .iter()
            .map(Method::as_str)
            .collect::<Vec<_>>()
            .join(", ");
        let mut r = plain(
            StatusCode::METHOD_NOT_ALLOWED,
            format!("askr egress: {name}: {} is not allowed", method),
        );
        if let Ok(v) = HeaderValue::from_str(&allow) {
            r.headers_mut().insert(hyper::header::ALLOW, v);
        }
        return r;
    }
    if !path_allowed(&route.paths, rest) {
        count(|s| &s.refused);
        tracing::warn!(route = %name, method = %method, path = %path,
            "egress: a path the route does not allow");
        return plain(
            StatusCode::FORBIDDEN,
            format!("askr egress: {name}: not a path this route allows"),
        );
    }
    if let Some(Some(bucket)) = st.buckets.get(i) {
        let taken = bucket
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take(Instant::now());
        if let Err(wait) = taken {
            count(|s| &s.limited);
            tracing::warn!(route = %name, retry_after_secs = wait,
                "egress: over the route's rate");
            let mut r = plain(
                StatusCode::TOO_MANY_REQUESTS,
                format!("askr egress: {name}: over the route's rate"),
            );
            r.headers_mut()
                .insert(hyper::header::RETRY_AFTER, HeaderValue::from(wait));
            return r;
        }
    }
    let Some(key) = st.keys.get(i) else {
        count(|s| &s.refused);
        tracing::warn!(route = %name, method = %method, path = %path,
            "egress: no key for this route; not sent");
        return plain(
            StatusCode::SERVICE_UNAVAILABLE,
            format!("askr egress: {name}: no key (see Askr's log)"),
        );
    };
    let query = req
        .uri()
        .query()
        .map(|q| format!("?{q}"))
        .unwrap_or_default();
    let uri: Uri = match format!(
        "{}/{rest}{query}",
        route.target.to_string().trim_end_matches('/')
    )
    .parse()
    {
        Ok(u) => u,
        Err(_) => {
            count(|s| &s.refused);
            tracing::warn!(route = %name, method = %method, path = %path,
                "egress: not a valid path on the target");
            return plain(
                StatusCode::BAD_REQUEST,
                "askr egress: not a valid path".into(),
            );
        }
    };

    let (parts, body) = req.into_parts();
    // Headers the client named in Connection are hop-by-hop too.
    let named: Vec<String> = parts
        .headers
        .get_all(hyper::header::CONNECTION)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .map(|h| h.trim().to_ascii_lowercase())
        .collect();
    let mut out = Request::builder().method(parts.method).uri(uri);
    if let Some(h) = out.headers_mut() {
        for (k, v) in &parts.headers {
            if !dropped(k) && *k != route.header && !named.iter().any(|n| n == k.as_str()) {
                h.append(k, v.clone());
            }
        }
        if let Some(a) = route.target.authority() {
            if let Ok(v) = HeaderValue::from_str(a.as_str()) {
                h.insert(hyper::header::HOST, v);
            }
        }
        h.insert(route.header.clone(), key.header.clone());
        // An answer Askr can read, to look for the key in it. PHP's HTTP client asks for
        // gzip and decodes it; it decodes nothing it did not get compressed.
        h.insert(
            hyper::header::ACCEPT_ENCODING,
            HeaderValue::from_static("identity"),
        );
    }
    let Ok(out) = out.body(body) else {
        count(|s| &s.refused);
        return plain(
            StatusCode::BAD_REQUEST,
            "askr egress: not a request it can send".into(),
        );
    };

    match tokio::time::timeout(route.timeout, st.client.request(out)).await {
        Ok(Ok(resp)) => {
            count(|s| &s.forwarded);
            // Every call, so a misuse can be traced after the fact. The path only: a
            // query string may carry what the application put in it.
            tracing::info!(route = %name, method = %method, path = %path,
                status = resp.status().as_u16(), ms = started.elapsed().as_millis() as u64,
                "egress: forwarded");
            let (mut parts, body) = resp.into_parts();
            let hop: Vec<HeaderName> = parts
                .headers
                .keys()
                .filter(|k| {
                    matches!(
                        k.as_str(),
                        "connection"
                            | "keep-alive"
                            | "proxy-connection"
                            | "te"
                            | "trailer"
                            | "transfer-encoding"
                            | "upgrade"
                    )
                })
                .cloned()
                .collect();
            for k in hop {
                parts.headers.remove(k);
            }
            let body = body.map_err(std::io::Error::other);
            let Some(guard) = key.guard else {
                return Response::from_parts(parts, body.boxed());
            };
            // An API that answers with the key it was sent — an endpoint that echoes the
            // request, an error message that quotes it — must not hand it to PHP.
            if guard.scan_header_map(&parts.headers).is_some() {
                count(|s| &s.failed);
                tracing::error!(route = %name, path = %path,
                    "egress: the API's answer carried the route's key in a header. Withheld");
                return plain(
                    StatusCode::BAD_GATEWAY,
                    format!("askr egress: {name}: the answer carried the key; withheld"),
                );
            }
            if parts
                .headers
                .get(hyper::header::CONTENT_ENCODING)
                .is_some_and(|v| !v.as_bytes().eq_ignore_ascii_case(b"identity"))
            {
                count(|s| &s.failed);
                tracing::error!(route = %name, path = %path,
                    "egress: the API compressed its answer though asked not to; it cannot be \
                     searched for the key. Withheld");
                return plain(
                    StatusCode::BAD_GATEWAY,
                    format!("askr egress: {name}: a compressed answer; withheld"),
                );
            }
            Response::from_parts(
                parts,
                crate::guard::GuardBody::new(body, guard, name.to_string(), path.clone())
                    .reporting(key_in_answer)
                    .boxed(),
            )
        }
        Ok(Err(e)) => {
            count(|s| &s.failed);
            tracing::warn!(route = %name, error = %e, "egress: the target did not answer");
            plain(
                StatusCode::BAD_GATEWAY,
                format!("askr egress: {name}: the target did not answer"),
            )
        }
        Err(_) => {
            count(|s| &s.failed);
            tracing::warn!(route = %name, timeout_secs = route.timeout.as_secs(),
                "egress: the target did not answer in time");
            plain(
                StatusCode::GATEWAY_TIMEOUT,
                format!("askr egress: {name}: the target did not answer in time"),
            )
        }
    }
}

/// One of a route's `paths`: a path on the target, from `/`, that the route allows and
/// everything below it. Nothing that could mean something else to the target: no query,
/// no percent-encoding, no `.` or `..` segments.
pub fn parse_path_prefix(s: &str) -> Result<String, String> {
    if !s.starts_with('/') {
        return Err(format!("path {s:?} must start with /"));
    }
    if s.chars()
        .any(|c| c.is_whitespace() || c.is_control() || matches!(c, '?' | '#' | '%' | '\\' | ';'))
    {
        return Err(format!(
            "path {s:?}: a plain path only (no query, %-encoding, ; or \\)"
        ));
    }
    if s.split('/').any(|seg| seg == "." || seg == "..") {
        return Err(format!("path {s:?}: no . or .. segments"));
    }
    Ok(s.to_string())
}

/// One of a route's `methods`: `GET`, `POST`… in capitals.
pub fn parse_method(s: &str) -> Result<Method, String> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_uppercase()) {
        return Err(format!(
            "method {s:?}: a method name in capitals, like POST"
        ));
    }
    if s == "TRACE" || s == "CONNECT" {
        return Err(format!(
            "method {s}: never forwarded — TRACE would echo the key back, CONNECT would \
             tunnel past the route"
        ));
    }
    Method::from_bytes(s.as_bytes()).map_err(|_| format!("method {s:?} is not a method"))
}

/// `[egress] listen`: `host:port` on loopback, or `unix:/path`.
pub fn parse_listen(s: &str) -> Result<Listen, String> {
    if let Some(p) = s.strip_prefix("unix:") {
        let p = PathBuf::from(p);
        if !p.is_absolute() {
            return Err(format!("listen {s:?}: a socket path must be absolute"));
        }
        return Ok(Listen::Unix(p));
    }
    let addr: SocketAddr = s
        .parse()
        .map_err(|_| format!("listen {s:?} is neither host:port nor unix:/path"))?;
    if !addr.ip().is_loopback() {
        return Err(format!(
            "listen {s:?}: the proxy sends requests with your keys for whoever reaches it, \
             so it listens on loopback (127.0.0.1) or a Unix socket only"
        ));
    }
    Ok(Listen::Tcp(addr))
}

/// `target`: `https://host[:port]`, or `http://` to a loopback address. A key sent in the
/// clear to another host could be read on the way.
pub fn parse_target(s: &str) -> Result<Uri, String> {
    let uri: Uri = s
        .parse()
        .map_err(|_| format!("target {s:?} is not a URL"))?;
    let (Some(scheme), Some(auth)) = (uri.scheme_str(), uri.authority()) else {
        return Err(format!(
            "target {s:?} needs a scheme and a host: https://api.example.com"
        ));
    };
    if !matches!(uri.path(), "" | "/") || uri.query().is_some() {
        return Err(format!(
            "target {s:?}: the host only, no path — the path comes from the request"
        ));
    }
    let loopback = matches!(auth.host(), "localhost" | "127.0.0.1" | "[::1]" | "::1");
    match scheme {
        "https" => {}
        "http" if loopback => {}
        "http" => {
            return Err(format!(
                "target {s:?}: plain http would send the key in the clear; use https"
            ))
        }
        _ => return Err(format!("target {s:?}: https only")),
    }
    format!("{scheme}://{auth}")
        .parse()
        .map_err(|_| format!("target {s:?} is not a URL"))
}

/// `name`: the first path segment. Letters, digits, `-` and `_`.
pub fn valid_name(n: &str) -> bool {
    !n.is_empty()
        && n.len() <= 64
        && n.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_path_names_its_route_and_cannot_climb_out_of_the_api() {
        assert_eq!(
            split("/openai/v1/responses"),
            Some(("openai", "v1/responses"))
        );
        assert_eq!(split("/openai"), Some(("openai", "")));
        assert_eq!(split("/openai/"), Some(("openai", "")));
        for bad in [
            "/",
            "//v1",
            "/openai/../admin",
            "/openai/v1/%2e%2e/x",
            "/openai/v1/%2E%2E",
            "/openai/./v1",
            "openai/v1",
        ] {
            assert_eq!(split(bad), None, "{bad}");
        }
        assert_eq!(split("/openai/v1/..x"), Some(("openai", "v1/..x")));
    }

    #[test]
    fn targets_are_hosts_over_https_or_loopback() {
        assert_eq!(
            parse_target("https://api.openai.com").unwrap().to_string(),
            "https://api.openai.com/"
        );
        assert!(parse_target("https://api.openai.com/").is_ok());
        assert!(parse_target("http://127.0.0.1:9000").is_ok());
        assert!(parse_target("http://localhost:9000").is_ok());
        for bad in [
            "http://api.openai.com",
            "https://api.openai.com/v1",
            "https://api.openai.com?x=1",
            "ftp://x",
            "api.openai.com",
        ] {
            assert!(parse_target(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_proxy_listens_on_loopback_or_a_socket_only() {
        assert_eq!(
            parse_listen("127.0.0.1:9180"),
            Ok(Listen::Tcp("127.0.0.1:9180".parse().unwrap()))
        );
        assert_eq!(
            parse_listen("unix:/run/askr/egress.sock"),
            Ok(Listen::Unix("/run/askr/egress.sock".into()))
        );
        assert!(parse_listen("0.0.0.0:9180").is_err());
        assert!(parse_listen("unix:relative.sock").is_err());
        assert!(parse_listen("nonsense").is_err());
    }

    #[test]
    fn a_client_cannot_send_its_own_credentials_or_origin() {
        for h in [
            "authorization",
            "cookie",
            "host",
            "x-forwarded-for",
            "forwarded",
            "connection",
            // The method `methods` checked is the one the API runs.
            "x-http-method-override",
            "x-http-method",
            "x-method-override",
        ] {
            assert!(dropped(&HeaderName::from_static(h)), "{h}");
        }
        for h in ["content-type", "openai-beta", "anthropic-version", "accept"] {
            assert!(!dropped(&HeaderName::from_static(h)), "{h}");
        }
    }

    #[test]
    fn a_key_file_is_read_without_its_newline_and_never_as_an_invalid_header() {
        let dir = std::env::temp_dir().join(format!("askr-egress-key-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("k");
        let route = |value: &str| Route {
            name: "x".into(),
            target: "https://example.com".parse().unwrap(),
            header: HeaderName::from_static("authorization"),
            value: value.into(),
            secret_file: file.clone(),
            timeout: Duration::from_secs(1),
            paths: Vec::new(),
            methods: Vec::new(),
            rate: None,
        };
        std::fs::write(&file, "sk-test-123\n").unwrap();
        let v = read_key(&route("Bearer {secret}")).unwrap().header;
        assert_eq!(v, "Bearer sk-test-123");
        assert!(v.is_sensitive());
        std::fs::write(&file, "\n").unwrap();
        assert!(read_key(&route("Bearer {secret}")).is_err());
        std::fs::write(&file, "a\r\nb").unwrap();
        assert!(read_key(&route("{secret}")).is_err());
        // Bounded: a file far longer than a key is refused, not read whole.
        std::fs::write(&file, "k".repeat(MAX_KEY as usize + 1)).unwrap();
        let e = read_key(&route("{secret}")).unwrap_err();
        assert!(e.contains("too long"), "{e}");
        std::fs::remove_file(&file).unwrap();
        let e = read_key(&route("{secret}")).unwrap_err();
        assert!(!e.contains("sk-"), "{e}");
        // Only a regular file: a directory, or a FIFO nobody writes to — which a plain
        // open would wait on for ever, and the proxy with it.
        std::fs::create_dir(&file).unwrap();
        assert!(read_key(&route("{secret}"))
            .unwrap_err()
            .contains("regular"));
        std::fs::remove_dir(&file).unwrap();
        let c = std::ffi::CString::new(file.to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        assert!(read_key(&route("{secret}"))
            .unwrap_err()
            .contains("regular"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The key's bytes are wiped when the last request that carries them is done with
    /// them, not before (a request in flight still sends it) and not never.
    #[test]
    fn a_key_is_wiped_when_the_last_copy_goes() {
        let dir = std::env::temp_dir().join(format!("askr-egress-wipe-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("k");
        std::fs::write(&file, "sk-wipe-test-0123456789\n").unwrap();
        let route = Route {
            name: "x".into(),
            target: "https://example.com".parse().unwrap(),
            header: HeaderName::from_static("authorization"),
            value: "Bearer {secret}".into(),
            secret_file: file.clone(),
            timeout: Duration::from_secs(1),
            paths: Vec::new(),
            methods: Vec::new(),
            rate: None,
        };
        let wiped = || WIPED.with(|w| w.get());
        let key = read_key(&route).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        let in_flight = key.header.clone();
        let before = wiped();
        drop(key); // a rotation lets the old key go
        assert_eq!(wiped(), before, "wiped while a request still held it");
        assert_eq!(in_flight, "Bearer sk-wipe-test-0123456789");
        drop(in_flight);
        assert_eq!(wiped(), before + 1, "never wiped");
    }

    #[test]
    fn paths_allow_a_prefix_and_what_lies_below_it_and_nothing_beside_it() {
        let p = vec![
            "/v1/chat/completions".to_string(),
            "/v1/models/".to_string(),
        ];
        assert!(path_allowed(&[], "anything/at/all"));
        assert!(path_allowed(&p, "v1/chat/completions"));
        assert!(path_allowed(&p, "v1/chat/completions/abc"));
        assert!(path_allowed(&p, "v1/models/gpt"));
        assert!(!path_allowed(&p, "v1/models"));
        assert!(!path_allowed(&p, "v1/chat/completionsX"));
        assert!(!path_allowed(&p, "v1/files"));
        assert!(!path_allowed(&p, "v1/chat/completions/x%2F..%2F..%2Ffiles"));
        assert!(!path_allowed(&p, "v1/chat/completions/x%5c..%5cfiles"));
        assert!(!path_allowed(&p, "v1/chat/completions/x\\..\\files"));
        // Encoded twice, for an API that decodes twice.
        assert!(!path_allowed(&p, "v1/chat/completions/x%252F..%252Ffiles"));
        // `..` is turned away before this, by `split`, wherever it is.
        assert_eq!(split("/openai/v1/chat/..;/files"), None);
        assert_eq!(split("/openai/v1/chat/.%2E;x/files"), None);
        assert_eq!(split("/openai/v1/a;b"), Some(("openai", "v1/a;b")));
    }

    #[test]
    fn route_paths_and_methods_are_checked() {
        assert!(parse_path_prefix("/v1/chat").is_ok());
        for bad in [
            "v1",
            "/v1?x=1",
            "/v1/%2e%2e",
            "/v1/../x",
            "/v1/ x",
            "/v1;x",
            "/a\\b",
        ] {
            assert!(parse_path_prefix(bad).is_err(), "{bad}");
        }
        assert_eq!(parse_method("POST").unwrap(), Method::POST);
        for bad in ["post", "", "PO ST", "P0ST", "TRACE", "CONNECT"] {
            assert!(parse_method(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_rate_lets_a_burst_through_then_one_request_per_share_of_the_minute() {
        let t0 = Instant::now();
        let mut b = Bucket::new(60, t0);
        for _ in 0..60 {
            assert!(b.take(t0).is_ok());
        }
        assert_eq!(b.take(t0), Err(1));
        assert!(b.take(t0 + Duration::from_millis(1000)).is_ok());
        assert!(b.take(t0 + Duration::from_millis(1000)).is_err());
        let mut slow = Bucket::new(2, t0);
        assert!(slow.take(t0).is_ok() && slow.take(t0).is_ok());
        assert_eq!(slow.take(t0), Err(30));
        // Idle time refills it to its burst, not beyond.
        assert!((0..2).all(|_| slow.take(t0 + Duration::from_secs(3600)).is_ok()));
        assert!(slow.take(t0 + Duration::from_secs(3600)).is_err());
    }

    #[test]
    fn a_key_file_inside_what_php_reads_is_refused() {
        let s = Settings {
            listen: Listen::Tcp("127.0.0.1:9180".parse().unwrap()),
            routes: vec![Route {
                name: "openai".into(),
                target: "https://api.openai.com".parse().unwrap(),
                header: HeaderName::from_static("authorization"),
                value: "Bearer {secret}".into(),
                secret_file: "/var/www/app/shared/openai.key".into(),
                timeout: Duration::from_secs(1),
                paths: Vec::new(),
                methods: Vec::new(),
                rate: None,
            }],
            required: false,
            ca_file: None,
        };
        let ok = |readable: &[&str], writable: &[&str]| {
            let v = |p: &[&str]| p.iter().map(PathBuf::from).collect::<Vec<_>>();
            check_outside(&s, &v(readable), &v(writable))
        };
        let e = ok(&["/var/www/app/shared"], &[]).unwrap_err();
        assert!(e.to_string().contains("could read the key"), "{e}");
        // Where an application may write, it may read.
        let e = ok(&[], &["/var/www/app"]).unwrap_err();
        assert!(e.to_string().contains("may write"), "{e}");
        // The key's directory is hidden whole, so it may hold nothing else that is needed.
        let e = ok(&["/var/www/app/shared/public"], &[]).unwrap_err();
        assert!(e.to_string().contains("hidden whole"), "{e}");
        assert!(ok(&["/var/www/app/current"], &["/var/www/app/storage"]).is_ok());
        // `/`, above a docroot of `/app`, holds everything and grants nothing hidden.
        assert!(ok(&["/", "/app"], &[]).is_ok());
    }
}
