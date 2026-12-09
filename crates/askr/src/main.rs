//! Askr — a standalone, memory-safe PHP application server.
//!
//! A1: serve a single PHP application over HTTP through the embedded interpreter.
//! A3: scale across cores with SO_REUSEPORT + one forked worker process per core
//!     (non-ZTS means one interpreter per process, so we scale by processes).

mod acme;
mod admin;
mod bleed;
mod broadcast;
#[cfg(feature = "sql-backend")]
mod broadcast_sql;
mod cache;
#[cfg(feature = "sql-backend")]
mod cache_sql;
mod cgi;
mod compress;
mod config;
mod doctor;
mod egress;
mod esi;
mod explain;
mod ffi;
mod guard;
#[cfg(feature = "http3")]
mod http3;
mod learn;
mod managed;
mod metrics;
mod ns;
#[cfg(feature = "observ")]
mod observ_sql;
mod oracle;
#[cfg(feature = "otel")]
mod otel;
mod php;
mod presence;
mod pusher;
mod queue;
mod ratelimit;
mod rcache;
mod record;
mod routes;
mod sandbox;
mod server;
mod shadow;
mod shmlock;
mod squeue;
#[cfg(feature = "sql-backend")]
mod squeue_sql;
mod supervisor;
mod term;
mod tls;
mod top;
mod tune;
mod upgrade;
mod upload;
mod verify;
mod worker;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::Ordering;

use clap::{Parser, Subcommand};

use crate::supervisor::*;
use crate::worker::{bind_listener, run_worker};

#[derive(Parser)]
#[command(
    name = "askr",
    version,
    about = "The smartest, most efficient PHP web server."
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
#[allow(clippy::large_enum_variant)] // clap owns these once at startup
enum Command {
    /// Serve a PHP application over HTTP.
    Serve {
        /// Load all settings from a config file (askr.toml). When set, the
        /// other flags are ignored — the file is the source of truth.
        #[arg(long)]
        config: Option<PathBuf>,

        /// Admin dashboard/API listen address (e.g. 127.0.0.1:9000). Off if unset.
        #[arg(long)]
        admin: Option<SocketAddr>,

        /// Document root (the app's public/ directory). Defaults to ./public
        /// if present, otherwise the current directory.
        #[arg(long)]
        root: Option<PathBuf>,

        /// A name for this application (`shop`), used instead of its docroot to keep its
        /// data apart — the same name is the same application on every host.
        #[arg(long)]
        app_id: Option<String>,

        /// Front controller, relative to the document root.
        #[arg(long, default_value = "index.php")]
        front: PathBuf,

        /// Address to listen on.
        #[arg(long, default_value = "127.0.0.1:8000")]
        listen: SocketAddr,

        /// Worker processes. Defaults to the number of CPU cores. Each worker
        /// is an independent process with its own PHP interpreter.
        #[arg(long)]
        workers: Option<usize>,

        /// CoW autoscaling floor: minimum web workers to keep alive.
        /// Defaults to --workers.
        #[arg(long)]
        workers_min: Option<usize>,

        /// CoW autoscaling ceiling: maximum web workers to scale up to under
        /// load. When greater than --workers-min, the CoW template adds and
        /// harvests workers based on live queue depth — the ~ms warm respawn
        /// makes process autoscaling practical (impossible with ~300ms cold boot).
        #[arg(long)]
        workers_max: Option<usize>,

        /// Mark requests as HTTPS in $_SERVER (when behind a TLS terminator).
        #[arg(long)]
        https: bool,

        /// Extra php.ini lines, e.g. to load opcache. Overrides $ASKR_PHP_INI.
        #[arg(long)]
        ini: Option<String>,

        /// Worker script: boot the app once and serve many requests against it
        /// (the Octane model, in-process). When omitted, each request runs the
        /// front controller from scratch.
        #[arg(long)]
        worker_script: Option<PathBuf>,

        /// Recycle each worker after handling this many requests (0 = never).
        /// Guards against memory leaks / state drift; the supervisor respawns a
        /// fresh worker to replace it. Requires the multi-process supervisor.
        #[arg(long, default_value = "0")]
        max_requests: usize,

        /// Recycle a worker gracefully once its resident memory (RSS) exceeds
        /// this many MB (0 = never). Leak-aware, predictive recycling: the
        /// supervisor drains and respawns a worker *before* it hits PHP's
        /// `memory_limit` and OOMs — no 502s, unlike a crash. Linux only (reads
        /// /proc). Set it comfortably below `memory_limit` × workers.
        #[arg(long, default_value = "0")]
        max_rss: usize,

        /// Traffic shadowing: mirror a sampled fraction of *safe* (GET/HEAD,
        /// cookie-less) requests to this upstream URL — e.g. a staging deploy of
        /// the next version — after serving the real response, and report where
        /// the shadow's response diverges (on /metrics). The client is never
        /// affected. Only idempotent, non-user-specific requests are mirrored.
        #[arg(long)]
        shadow_to: Option<String>,

        /// Percent (1..=100) of eligible requests to mirror to `--shadow-to`.
        #[arg(long, default_value = "100")]
        shadow_sample: u8,

        /// Serve HTTP/3 (QUIC) on the TLS port alongside HTTP/1.1+2, advertised
        /// via Alt-Svc. Requires `--tls-cert`/`--tls-key`. (Build with
        /// `--features http3`.)
        #[arg(long)]
        http3: bool,

        /// Redirect plain HTTP requests to HTTPS (308). (Host redirects like
        /// www→apex are configured via `[[redirect]]` in askr.toml.)
        #[arg(long)]
        force_https: bool,

        /// Answer plain HTTP on this address and redirect it to HTTPS (308).
        ///
        /// A TLS listener never sees a plain-HTTP request, so `--force-https` alone
        /// cannot redirect someone who typed `http://`. This binds the plain port (use
        /// `0.0.0.0:80`) so they can be. With `--acme` it's automatic on `--acme-http`,
        /// since ACME already owns that port. Requires `--force-https`.
        #[arg(long)]
        http_redirect: Option<SocketAddr>,

        /// Seconds a client may take to finish the TLS handshake (slowloris guard).
        #[arg(long, default_value = "10")]
        tls_handshake_timeout: u64,

        /// Seconds a client may take to send request headers (slowloris guard).
        #[arg(long, default_value = "15")]
        header_read_timeout: u64,

        /// TLS certificate chain (PEM). Enables HTTPS (ALPN: h2, http/1.1).
        #[arg(long, requires = "tls_key")]
        tls_cert: Option<PathBuf>,

        /// TLS private key (PEM).
        #[arg(long, requires = "tls_cert")]
        tls_key: Option<PathBuf>,

        /// Generate a self-signed cert on startup (dev/testing; browsers warn).
        #[arg(long, conflicts_with = "tls_cert")]
        tls_self_signed: bool,

        /// Maximum request body size (e.g. 16M, 512K, 2G). Larger requests get
        /// a 413. Protects against memory exhaustion.
        #[arg(long, default_value = "16M")]
        max_body_size: String,

        /// Dev only: detect state bleed between requests in worker mode
        /// (reports app state that keeps growing). Expensive — not for prod.
        #[arg(long)]
        paranoid: bool,

        /// Production state-bleed detection: check one request in N per worker, and
        /// report a key only once it has grown in three checks running. Findings go to
        /// the log and to `/api/status` (`state_bleed`). Worker mode.
        #[arg(long)]
        paranoid_sample: Option<u64>,

        /// Run N queue-worker processes alongside the web workers (requires
        /// --queue-script). Supervised and respawned like web workers. With
        /// --queue-max, N is the floor of an autoscaling range.
        #[arg(long, default_value = "0")]
        queue: usize,

        /// Autoscaling ceiling for queue workers. When greater than --queue, the
        /// supervisor scales the queue-worker pool between --queue and this value
        /// based on the shared-memory backlog (Horizon `balance=auto`, no extra
        /// daemon). Defaults to --queue (fixed count).
        #[arg(long)]
        queue_max: Option<usize>,

        /// Queue runner script (e.g. examples/askr-queue.php).
        #[arg(long)]
        queue_script: Option<PathBuf>,

        /// Enable the shared-memory job queue with this many slots (0 = off;
        /// 32 KB each). Exposes askr_queue_* — Redis-free queues via AskrQueue.
        #[arg(long, default_value = "0")]
        queue_slots: usize,

        /// Run the scheduler with this runner script (e.g. examples/askr-scheduler.php).
        #[arg(long)]
        scheduler_script: Option<PathBuf>,

        /// Supervise an arbitrary external command alongside the workers
        /// (repeatable). Run via `sh -c` in the app base; respawned if it dies.
        /// E.g. `--sidecar "node bootstrap/ssr/ssr.mjs"` for Inertia SSR.
        #[arg(long)]
        sidecar: Vec<String>,

        /// Enable the shared cache with this many slots (0 = off; ~4.3 KB each).
        /// Exposes askr_cache_* to PHP (cache, counters, locks — no Redis).
        #[arg(long, default_value = "0")]
        cache_slots: usize,

        /// Large-value cache region slots (64 KB each; 0 = off). Enables cache
        /// values over 4 KB — Laravel sessions, cached fragments/collections.
        #[arg(long, default_value = "0")]
        cache_large_slots: usize,

        /// Enable the response cache with this many slots (0 = off; ~140 KB each).
        /// PHP marks responses cacheable via `header('Askr-Cache: 60, tags=posts')`;
        /// matching anonymous GETs are served from Rust without touching PHP, and
        /// `askr_cache_forget_tag('posts')` invalidates across all workers at once.
        #[arg(long, default_value = "0")]
        response_cache: usize,

        /// Enable broadcasting: askr_broadcast() from PHP + the SSE endpoint
        /// GET /askr/events?channel=NAME (live updates without Reverb/Pusher).
        #[arg(long)]
        broadcast: bool,

        /// Canary reload: on SIGHUP, roll one worker and health-check it (a
        /// short window with no error spike) before rolling the rest. A bad
        /// deploy takes down one worker instead of all.
        #[arg(long)]
        canary: bool,

        /// Experimental: CoW template. Boot the app once and fork workers from
        /// it (copy-on-write) — ~ms warm respawn and shared memory. Requires
        /// --worker-script; the admin plane is unavailable in this mode.
        #[arg(long)]
        cow: bool,

        /// Record failing (5xx) requests into this directory so they can be
        /// replayed with `askr replay <id.json>`. Captures request bodies —
        /// treat the directory as sensitive.
        #[arg(long)]
        record_errors: Option<PathBuf>,

        /// Auto-TLS via ACME (Let's Encrypt): obtain + renew a certificate over
        /// HTTP-01. The master answers challenges on --acme-http (default
        /// 0.0.0.0:80) before forking; workers serve HTTPS from the cache. Set
        /// --listen to the HTTPS port (e.g. 0.0.0.0:443).
        #[arg(long)]
        acme: bool,

        /// Domain(s) to obtain a certificate for (repeatable). Required with --acme.
        #[arg(long)]
        acme_domain: Vec<String>,

        /// Contact email for the ACME account.
        #[arg(long)]
        acme_email: Option<String>,

        /// Directory to cache the ACME account + cert (cert.pem/key.pem).
        #[arg(long, default_value = "/var/lib/askr/acme")]
        acme_dir: PathBuf,

        /// Use the Let's Encrypt staging environment (higher rate limits, untrusted).
        #[arg(long)]
        acme_staging: bool,

        /// Custom ACME directory URL (e.g. a Pebble test server). Distinct from
        /// `--acme-dir`, which is the local cert-cache directory.
        #[arg(long = "acme-directory-url", alias = "acme-directory")]
        acme_directory: Option<String>,

        /// Address to answer HTTP-01 challenges on.
        #[arg(long, default_value = "0.0.0.0:80")]
        acme_http: SocketAddr,

        /// Trust this CA root PEM for the ACME directory (for Pebble/testing).
        #[arg(long)]
        acme_ca_root: Option<PathBuf>,

        /// Harden workers on Linux: a seccomp filter blocks process creation
        /// (execve/ptrace → EPERM), so a PHP exploit can't spawn a shell. No-op
        /// off Linux; PHP's own exec()/Process calls will fail.
        #[arg(long)]
        sandbox: bool,

        /// Also restrict the filesystem with Landlock: writes allowed only under
        /// these paths (repeatable, e.g. the app's storage/ and /tmp). Reads stay
        /// open so PHP/templates keep working. Implies stronger --sandbox.
        #[arg(long)]
        sandbox_write: Vec<PathBuf>,

        /// Refuse to serve if the sandbox does not fully apply, instead of warning and
        /// serving unhardened. Needs --sandbox-write: seccomp alone does not stop PHP
        /// writing a webshell, because Askr interprets PHP in-process and no process
        /// creation is involved.
        #[arg(long)]
        sandbox_required: bool,

        /// Landlock: the workers may not read under this path (repeatable, e.g. /home,
        /// /root). Other processes' /proc entries are hidden too; the application, its
        /// write paths and Askr's own files stay readable. Implies --sandbox.
        #[arg(long)]
        sandbox_hide: Vec<PathBuf>,

        /// Landlock: the workers may connect only to this TCP port (repeatable, e.g.
        /// 5432 for the database). Askr adds the ports it needs itself. By port only:
        /// any host on an allowed port is reachable, and UDP (DNS) is not restricted.
        /// Needs Linux 6.7. Implies --sandbox.
        #[arg(long)]
        sandbox_connect: Vec<u16>,

        /// Learn what the application does (files it writes, ports it connects to, what
        /// it reads) and keep it in this file for `askr sandbox-report`. Linux, staging
        /// only: every watched system call waits for the master, and the Landlock rules
        /// are off while it learns.
        #[arg(long, value_name = "FILE")]
        sandbox_learn: Option<PathBuf>,

        /// Withhold any response that contains one of the application's secrets
        /// (APP_KEY, *_PASSWORD, *_SECRET, … from the environment and .env) or the
        /// canary Askr plants in the environment. See docs/OUTPUT-GUARD.md.
        #[arg(long)]
        output_guard: bool,

        /// Enable a Pusher-compatible WebSocket endpoint (/app/{key}) and HTTP
        /// trigger (/apps/{id}/events) — a drop-in Reverb for Laravel Echo.
        /// Auto-enables broadcasting.
        #[arg(long)]
        pusher: bool,

        /// Pusher app secret: when set, private/presence channel subscriptions
        /// must carry a valid HMAC auth signature. Also read from
        /// $ASKR_PUSHER_SECRET. Without it, such subscriptions are accepted (dev).
        #[arg(long)]
        pusher_secret: Option<String>,

        /// Write a structured (JSON) access log line per request to this file,
        /// or `-` for stdout. Off if unset.
        #[arg(long)]
        access_log: Option<PathBuf>,

        /// Record one line per PHP-served request here, for `askr cache-report` to
        /// analyse. A diagnostic: run it for an hour, then turn it off.
        #[arg(long)]
        traffic_log: Option<PathBuf>,
    },

    /// Run tests by forking a fresh, warm process per test file (#5-style CoW).
    /// Boots the interpreter once (opcache warm, shared); each file runs in its
    /// own process for perfect isolation, in parallel. Point --runner at
    /// examples/askr-test.php for PHPUnit/Pest, or omit it to run files directly.
    Test {
        /// Test files or directories (directories are scanned for *Test.php).
        /// Defaults to ./tests.
        paths: Vec<PathBuf>,
        /// Application base (exported as $ASKR_APP_BASE). Defaults to cwd.
        #[arg(long)]
        root: Option<PathBuf>,
        /// Runner script invoked per file with $ASKR_TEST_FILE set (e.g.
        /// examples/askr-test.php). Omit to execute each file directly.
        #[arg(long)]
        runner: Option<PathBuf>,
        /// Max test files to run concurrently. Defaults to CPU cores.
        #[arg(long)]
        parallel: Option<usize>,
        /// Extra php.ini lines (e.g. to load opcache — recommended).
        #[arg(long)]
        ini: Option<String>,
    },

    /// Replay a recorded failing request against a fresh interpreter (#5).
    Replay {
        /// Path to a recorded `<id>.json` (see `serve --record-errors`).
        file: PathBuf,
        /// Extra php.ini lines (e.g. to load opcache).
        #[arg(long)]
        ini: Option<String>,
    },

    /// Pre-flight checks: PHP build, extensions, and platform support.
    Doctor {
        /// Extra php.ini lines (e.g. to load opcache).
        #[arg(long)]
        ini: Option<String>,

        /// Also check an application against the environment it will run in: the
        /// shared-memory drivers it needs slots for, the queue names it dispatches to
        /// versus the ones this worker would poll, whether its mailer can actually send,
        /// and whether scheduled `->command()` tasks have a `php` binary. Point it at the
        /// app root (the directory with composer.json).
        #[arg(long)]
        app: Option<PathBuf>,
    },

    /// Analyse a traffic log and report what caching would buy — and whether it
    /// would be safe.
    CacheReport {
        /// Traffic log written by `serve --traffic-log`.
        file: PathBuf,
        /// TTLs to try, in seconds.
        #[arg(long, value_delimiter = ',', default_value = "60,300,3600")]
        ttl: Vec<u64>,
        /// How many URL patterns to list.
        #[arg(long, default_value_t = 15)]
        top: usize,
    },

    /// Read a file `serve --sandbox-learn` wrote and suggest `sandbox_write`,
    /// `sandbox_connect` and `sandbox_hide` from what the application did.
    SandboxReport {
        /// The file `serve --sandbox-learn` (or `sandbox_learn`) wrote.
        file: PathBuf,
    },

    /// Measure the app and suggest workers, memory caps and cache sizes.
    Tune {
        /// Document root (defaults to ./public).
        #[arg(long)]
        root: Option<PathBuf>,
        /// Front controller, relative to the root.
        #[arg(long, default_value = "index.php")]
        front: String,
        /// How many requests to sample.
        #[arg(long, default_value_t = 30)]
        requests: usize,
        /// Extra php.ini lines (e.g. to load opcache).
        #[arg(long)]
        ini: Option<String>,
    },

    /// Explain what Askr decides about one request: client address, site, static or
    /// PHP, rate limit, whether it may be cached and under which key, hit or miss, and
    /// why the response was or was not stored. Asks a running server's admin plane,
    /// which sends a real GET through the server — it runs PHP and can fill the cache.
    Why {
        /// The URL (`https://shop.test/products?page=2`) or a path (`/products`).
        url: String,
        /// The admin plane of the running server (`[admin] listen`).
        #[arg(long, default_value = "127.0.0.1:9000")]
        admin: String,
        /// A request header to send, `Name: value`; repeatable. A `Cookie` here shows
        /// what a returning visitor gets.
        #[arg(short = 'H', long = "header")]
        headers: Vec<String>,
        /// Explain the request as if it came from this address — your load balancer's,
        /// so `trusted_proxies` is applied the way production sees it.
        #[arg(long)]
        peer: Option<std::net::IpAddr>,
        /// Print the report as JSON.
        #[arg(long)]
        json: bool,
    },

    /// What each route costs, live: requests per second, share of the PHP time, p95,
    /// errors and cache hit rate per route shape (`GET /products/*`), across every
    /// worker. Asks a running server's admin plane.
    Top {
        /// The admin plane of the running server (`[admin] listen`).
        #[arg(long, default_value = "127.0.0.1:9000")]
        admin: String,
        /// Seconds between refreshes.
        #[arg(long, default_value_t = 2.0)]
        interval: f64,
        /// Print the totals since the server started, once, and exit.
        #[arg(long)]
        once: bool,
        /// JSON instead of a table: the totals with `--once`, else each refresh's change.
        #[arg(long)]
        json: bool,
        /// What to sort by.
        #[arg(long, value_enum, default_value = "cpu")]
        sort: top::Sort,
        /// Routes to show.
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },

    /// Validate a config file and print the resolved settings (no server start).
    ConfigCheck {
        /// Path to askr.toml.
        file: PathBuf,
    },

    /// Update Askr to the latest release in place (self-upgrade).
    Upgrade {
        /// Only report whether a newer release is available; don't install.
        #[arg(long)]
        check: bool,
        /// Install a specific version instead of the latest (e.g. 0.8.0) — also for rollback.
        #[arg(long)]
        version: Option<String>,
        /// Restart the service afterwards (`systemctl restart askr`).
        #[arg(long)]
        restart: bool,
    },
}

fn main() -> anyhow::Result<()> {
    // instant-acme pulls in aws-lc-rs while our TLS uses ring, so rustls can no
    // longer auto-select a provider — pin ring process-wide (matches our stack).
    let _ = rustls::crypto::ring::default_provider().install_default();

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "askr=info".into()),
        )
        .init();

    let cli = Cli::parse();
    match cli.command {
        Command::Serve {
            config: config_file,
            admin,
            root,
            app_id,
            front,
            listen,
            workers,
            workers_min,
            workers_max,
            https,
            ini,
            worker_script,
            max_requests,
            max_rss,
            shadow_to,
            shadow_sample,
            http3,
            force_https,
            http_redirect,
            tls_handshake_timeout,
            header_read_timeout,
            tls_cert,
            tls_key,
            tls_self_signed,
            max_body_size,
            paranoid,
            paranoid_sample,
            queue,
            queue_max,
            queue_script,
            queue_slots,
            scheduler_script,
            sidecar,
            cache_slots,
            cache_large_slots,
            response_cache,
            broadcast,
            canary,
            cow,
            record_errors,
            acme,
            acme_domain,
            acme_email,
            acme_dir,
            acme_staging,
            acme_directory,
            acme_http,
            acme_ca_root,
            sandbox,
            sandbox_write,
            sandbox_required,
            sandbox_hide,
            sandbox_connect,
            sandbox_learn,
            output_guard,
            pusher,
            pusher_secret,
            access_log,
            traffic_log,
        } => {
            // The config file, when given, is the single source of truth.
            let r = if let Some(path) = config_file {
                // A config file is the WHOLE configuration: every other serve flag is
                // ignored below, because this is an either/or rather than a merge.
                // Silently. That cost an afternoon on a real deployment, where
                // `--config` alongside `--workers=4 --worker-script=…` produced 20
                // per-request workers and no hint as to why. Refuse instead: the flags
                // belong in the file, and saying so beats guessing later.
                let ignored = ignored_with_config();
                anyhow::ensure!(
                    ignored.is_empty(),
                    "--config is the whole configuration, so these flags would be \
                     ignored: {}\n\nMove them into {} (see docs/CONFIGURATION.md), or \
                     drop --config and pass everything on the command line.",
                    ignored.join(" "),
                    path.display(),
                );
                let file = config::FileConfig::load(&path)?;
                for w in &file.unknown_keys {
                    tracing::warn!("{}: {w}", path.display());
                }
                file.resolve(default_workers())?
            } else {
                let max_body_size_n = parse_size(&max_body_size)?;
                let docroot = resolve_root(root)?;
                if !docroot.join(&front).is_file() {
                    anyhow::bail!(
                        "front controller not found: {} (use --root / --front)",
                        docroot.join(&front).display()
                    );
                }
                if let Some(ws) = &worker_script {
                    anyhow::ensure!(ws.is_file(), "worker script not found: {}", ws.display());
                }
                if let Some(c) = &tls_cert {
                    anyhow::ensure!(c.is_file(), "TLS cert not found: {}", c.display());
                }
                if let Some(qs) = &queue_script {
                    anyhow::ensure!(qs.is_file(), "queue script not found: {}", qs.display());
                    // See config.rs: workers without slots means the ring is never mapped
                    // and every queued job is discarded in silence.
                    anyhow::ensure!(
                        queue_slots > 0,
                        "--queue-script needs --queue-slots — without it the shared-memory \
                         ring is never mapped and every queued job is silently discarded \
                         (8192 is a reasonable start)"
                    );
                }
                if let Some(ss) = &scheduler_script {
                    anyhow::ensure!(ss.is_file(), "scheduler script not found: {}", ss.display());
                }
                if let Some(id) = &app_id {
                    anyhow::ensure!(
                        ns::valid_app_id(id),
                        "--app-id {id:?} is not a valid name: lowercase letters, digits, `.`, \
                         `_` and `-`, starting with a letter or digit, at most 64 characters"
                    );
                }
                config::check_paranoid_sample(paranoid, paranoid_sample, "--paranoid-sample")?;
                let workers = workers.unwrap_or_else(default_workers).max(1);
                // The command line, said as a config file, so that it is assembled by the
                // same code as one (`FileConfig::assemble`). Every section is spelled out
                // rather than defaulted, so a key added to the file format has to be
                // decided here too: a flag, or config-file only.
                let file = config::FileConfig {
                    server: config::ServerSection {
                        // Checked above; `assemble` takes the checked values, not these.
                        listen: listen.to_string(),
                        root: docroot.clone(),
                        workers: workers.to_string(),
                        max_body_size,
                        front: front.to_string_lossy().into_owned(),
                        workers_min,
                        workers_max,
                        max_requests,
                        max_rss,
                        shadow_to,
                        shadow_sample,
                        https,
                        force_https,
                        http_redirect,
                        traffic_log,
                        access_log,
                        http3,
                        tls_handshake_timeout,
                        header_read_timeout,
                        sandbox,
                        sandbox_required,
                        sandbox_write,
                        sandbox_hide,
                        sandbox_connect,
                        // Config-file only: the CLI runs no application of its own.
                        app_ports: None,
                        sandbox_learn,
                        output_guard,
                        // Config-file only.
                        output_guard_env: Vec::new(),
                        output_guard_patterns: false,
                        output_guard_canary: None,
                        trusted_proxies: Vec::new(),
                        upstream: None,
                        upstream_timeout: None,
                        upstream_retry: None,
                        app: None,
                        app_id,
                    },
                    worker: config::WorkerSection {
                        script: worker_script,
                        app_base: None,
                        ini: ini.or_else(|| std::env::var("ASKR_PHP_INI").ok()),
                        paranoid,
                        paranoid_sample,
                        cow,
                    },
                    tls: config::TlsSection {
                        cert: tls_cert,
                        key: tls_key,
                        self_signed: tls_self_signed,
                    },
                    acme: config::AcmeSection {
                        enabled: acme,
                        domains: acme_domain,
                        email: acme_email,
                        dir: Some(acme_dir),
                        staging: acme_staging,
                        directory_url: acme_directory,
                        http: Some(acme_http.to_string()),
                        ca_root: acme_ca_root,
                    },
                    admin: config::AdminSection {
                        listen: admin.map(|a| a.to_string()),
                    },
                    queue: config::QueueSection {
                        workers: queue,
                        workers_max: queue_max,
                        script: queue_script,
                        slots: queue_slots,
                        // Config-file only.
                        persist: None,
                        stall_secs: 0,
                        root: None,
                    },
                    scheduler: config::SchedulerSection {
                        script: scheduler_script,
                        root: None,
                    },
                    cache: config::CacheSection {
                        slots: cache_slots,
                        large_slots: cache_large_slots,
                        response_slots: response_cache,
                        // Config-file only: list- and table-valued, and persistence.
                        strip_query_params: Vec::new(),
                        ignore_cookies: Vec::new(),
                        vary_user_agent: false,
                        saint_seconds: 0,
                        rule: Vec::new(),
                        persist: None,
                        persist_key: None,
                    },
                    broadcast: config::BroadcastSection { enabled: broadcast },
                    // Only the switch is a flag; the thresholds keep their defaults.
                    reload: config::ReloadSection {
                        canary,
                        ..Default::default()
                    },
                    record: config::RecordSection { dir: record_errors },
                    pusher: config::PusherSection {
                        enabled: pusher,
                        secret: pusher_secret.or_else(|| std::env::var("ASKR_PUSHER_SECRET").ok()),
                        // Config-file only (table-valued).
                        app: Vec::new(),
                    },
                    sidecar: sidecar
                        .into_iter()
                        .map(|command| config::SidecarSpec { command })
                        .collect(),
                    // Config-file only (table-valued).
                    redirect: Vec::new(),
                    ratelimit: Vec::new(),
                    egress: Default::default(),
                    // The CLI has no `[[site]]` — virtual hosts are config-file only — so
                    // there is exactly one application and the sidecars share its docroot.
                    site: Vec::new(),
                    unknown_keys: Vec::new(),
                };
                anyhow::ensure!(
                    !file.server.sandbox_connect.contains(&0),
                    "--sandbox-connect: 0 is not a port"
                );
                anyhow::ensure!(
                    file.server.sandbox_learn.is_none() || !file.server.sandbox_required,
                    "--sandbox-learn turns the Landlock rules off while it learns, and \
                     --sandbox-required asks for them: learn on staging without it"
                );
                let askr_ports = {
                    let mut needed = config::telemetry_ports();
                    needed.extend(file.server.shadow_to.as_deref().and_then(config::url_port));
                    config::worker_connect(&[], needed)
                };
                let sandbox_connect = if file.server.sandbox_connect.is_empty() {
                    Vec::new()
                } else {
                    config::worker_connect(&file.server.sandbox_connect, askr_ports.iter().copied())
                };
                file.assemble(config::Checked {
                    listen,
                    sidecar_docroot: docroot.clone(),
                    scheduler_docroot: docroot.clone(),
                    docroot,
                    front,
                    upstream: None,
                    apps: Vec::new(),
                    pusher_apps: Vec::new(),
                    egress: None,
                    sites: Vec::new(),
                    workers,
                    max_body_size: max_body_size_n,
                    admin_listen: admin,
                    acme_http: Some(acme_http),
                    sandbox_connect,
                    app_ports: None,
                    askr_ports,
                })
            };
            if let Some(w) = config::l2_sharing_warning(&r.config, &config::l2_backends()) {
                tracing::warn!("{w}");
            }
            if let Some(base) = &r.app_base {
                // Exported for the worker script; children inherit it across fork.
                std::env::set_var("ASKR_APP_BASE", base);
            }
            // Before anything forks or starts: every worker and every application Askr
            // runs inherits the canary from here.
            guard::plant_canary(&r.config.output_guard);
            guard::describe(&r.config.output_guard, &guard::sources(&r.config));
            if !r.config.sandbox_hide.is_empty() {
                let list = |v: &[PathBuf]| {
                    v.iter()
                        .map(|p| p.display().to_string())
                        .collect::<Vec<_>>()
                        .join(", ")
                };
                tracing::info!(
                    hidden = %list(&r.config.sandbox_hide),
                    still_readable = %list(&sandbox::worker_reallow(&r.config)),
                    "sandbox: the workers can't read the hidden paths or other processes' \
                     /proc entries; what they need stays readable"
                );
            }
            if !r.config.sandbox_connect.is_empty() {
                let ports = r
                    .config
                    .sandbox_connect
                    .iter()
                    .map(u16::to_string)
                    .collect::<Vec<_>>()
                    .join(", ");
                tracing::info!(
                    ports = %ports,
                    app_ports = ?r.config.app_ports,
                    "sandbox: the workers, queue workers, scheduler and sidecars may connect \
                     only to these TCP ports (sandbox_connect, and what Askr needs itself). By \
                     port, not address; UDP and DNS are not restricted"
                );
            }
            // What the workers hide: `sandbox_hide` and the egress key directories.
            let mut hidden = r.config.sandbox_hide.clone();
            hidden.extend(egress::hidden(r.config.egress.as_deref()));
            if !hidden.is_empty() {
                let list = |v: &[PathBuf]| {
                    v.iter()
                        .map(|p| p.display().to_string())
                        .collect::<Vec<_>>()
                        .join(", ")
                };
                let holding =
                    sandbox::reallow_holding_hidden(&hidden, &sandbox::worker_reallow(&r.config));
                if !holding.is_empty() {
                    tracing::warn!(
                        readable = %list(&holding),
                        "sandbox: these must stay readable for the workers and hold a hidden \
                         path, so they are granted entry by entry as they are when a worker \
                         starts: an entry added or replaced there later is not readable \
                         until the workers restart"
                    );
                }
                let etc = sandbox::hidden_under_etc(&hidden);
                if !etc.is_empty() {
                    tracing::warn!(
                        hidden = %list(&etc),
                        "sandbox: a hidden path under /etc: the files beside it, and in /etc \
                         itself, are granted as they are when a worker starts, so one \
                         replaced later (/etc/resolv.conf by NetworkManager, /etc/hosts) is \
                         unreadable until the workers restart. Prefer a directory outside \
                         /etc, e.g. /var/lib/askr/keys"
                    );
                }
            }
            CANARY_ENABLED.store(r.canary_reload, Ordering::SeqCst);
            CANARY_WINDOW.store(r.canary_window, Ordering::SeqCst);
            CANARY_MIN_REQUESTS.store(r.canary_min_requests, Ordering::SeqCst);
            CANARY_MAX_ERR_RATE.store((r.canary_max_error_rate * 100.0) as u64, Ordering::SeqCst);
            CANARY_MAX_LAT_FACTOR.store(
                (r.canary_max_latency_factor * 100.0) as u64,
                Ordering::SeqCst,
            );
            WORKERS_MIN.store(r.workers_min, Ordering::SeqCst);
            WORKERS_MAX.store(r.workers_max, Ordering::SeqCst);
            QUEUE_CAP.store(r.queue_slots, Ordering::SeqCst);
            squeue::set_persist_name(r.queue_persist.clone());
            queue::set_stall_secs(r.queue_stall_secs);
            let sidecars = Sidecars {
                queue: r.queue_workers,
                queue_max: r.queue_workers_max.max(r.queue_workers),
                queue_script: r.queue_script,
                scheduler_script: r.scheduler_script,
                commands: r.sidecars,
            };
            let acme_set = AcmeSettings {
                on: r.acme,
                domains: r.acme_domains,
                email: r.acme_email,
                // The CLI's default lives on the clap attribute and arrives filled in;
                // only a config file can leave these unset.
                dir: r
                    .acme_dir
                    .unwrap_or_else(|| PathBuf::from("/var/lib/askr/acme")),
                staging: r.acme_staging,
                directory: r.acme_directory,
                http: r
                    .acme_http
                    .unwrap_or_else(|| "0.0.0.0:80".parse().expect("literal addr")),
                ca_root: r.acme_ca_root,
            };
            let config = r.config;
            // Before anything derives an application from a docroot: a named one must be
            // known by its name from the first key it touches.
            config.name_apps();
            let workers = r.workers;
            let ini = r.ini;
            let admin_listen = r.admin_listen;
            let paranoid = r.paranoid;
            let paranoid_sample = r.paranoid_sample;
            // `--cow`, or `[worker] cow` in a config file.
            let cow = r.cow;
            let verify_cfg = (r.verify, r.verify_requests, r.verify_timeout);
            let cache_slots = r.cache_slots;
            let cache_large_slots = r.cache_large_slots;
            let response_cache = r.response_cache_slots;
            let cache_persist = r.cache_persist;
            let cache_persist_key = r.cache_persist_key;
            let broadcast = r.broadcast;

            // Map shared regions before any fork so all workers share them.
            if cache_slots > 0 || cache_large_slots > 0 {
                cache::init(cache_slots.max(1), cache_large_slots);
            }
            if response_cache > 0 {
                rcache::init(response_cache);
                // Warm start: reload the cache we saved on the last graceful stop,
                // so a restart doesn't pay a cold-cache stampede.
                if let Some(path) = cache_persist.clone() {
                    let stamp = app_stamp(&config, cache_persist_key.as_deref());
                    let n = rcache::restore(&path, stamp);
                    if n > 0 {
                        tracing::info!(entries = n, "response cache restored from disk");
                    }
                    let _ = supervisor::CACHE_PERSIST.set((path, stamp));
                }
            }
            if broadcast || config.pusher {
                broadcast::init(); // the Pusher endpoints ride the broadcast ring
            }
            if config.pusher {
                presence::init(); // who is in each presence channel, for every worker
            }
            if let Some(e) = &config.egress {
                egress::preflight(e)?;
                egress::init(); // its counters, for the admin plane
            }
            if !config.ratelimits.is_empty() {
                // One shared bucket table: a limit must hold across the whole fleet,
                // not per worker process. ~32 bytes per bucket.
                ratelimit::init(4096);
            }
            queue::warn_if_unavailable();
            let queue_slots = QUEUE_CAP.load(Ordering::SeqCst);
            // The L2 (SQL Anywhere) queue needs no shared-memory ring; it opens a
            // per-process database connection when the bridge is registered.
            if queue_slots > 0 && !queue::l2_enabled() {
                squeue::init_configured(queue_slots);
            }

            if paranoid {
                std::env::set_var("ASKR_PARANOID", "1");
                tracing::warn!(
                    "paranoid mode ON — state-bleed detection (dev only). \
                     Use --workers 1 for readable output."
                );
            } else if let Some(n) = paranoid_sample {
                // Read by the detector in the worker script (examples/askr-paranoid.php).
                std::env::set_var("ASKR_PARANOID_SAMPLE", n.to_string());
                tracing::info!(
                    every = n,
                    "state-bleed sampling on: one request in {n} per worker is checked; \
                     findings go to GET /api/status `state_bleed`"
                );
            }

            // Map shared metrics before any fork so all workers share them.
            metrics::Metrics::init();
            routes::init();
            bleed::init();
            if let (true, budget, timeout) = verify_cfg {
                verify::init(budget, timeout);
                tracing::info!(
                    budget,
                    "verified reloads on: the canary replays up to {budget} recent requests \
                     and aborts the rollout on a page that worked before and fails now"
                );
            }

            // Auto-TLS via ACME: obtain the cert in the master (HTTP-01 on
            // --acme-http) before forking; workers serve HTTPS from the cache.
            let mut config = config;
            if acme_set.on {
                anyhow::ensure!(
                    !acme_set.domains.is_empty(),
                    "--acme requires --acme-domain (or acme.domains in a config file)"
                );
                let email = acme_set
                    .email
                    .clone()
                    .unwrap_or_else(|| format!("admin@{}", acme_set.domains[0]));
                let directory_url = acme_set.directory.clone().unwrap_or_else(|| {
                    if acme_set.staging {
                        instant_acme::LetsEncrypt::Staging.url().to_string()
                    } else {
                        instant_acme::LetsEncrypt::Production.url().to_string()
                    }
                });
                let acfg = acme::AcmeConfig {
                    domains: acme_set.domains.clone(),
                    email,
                    cache_dir: acme_set.dir.clone(),
                    directory_url,
                    challenge_addr: acme_set.http,
                    ca_root: acme_set.ca_root.clone(),
                    renew_after_days: 60,
                };
                // Start the plain-HTTP front *before* the first issuance, so one
                // listener owns the challenge port for the whole process instead of
                // being bound and torn down per renewal. That's what makes an
                // http→https redirect possible while ACME is in use — previously the
                // two would have fought over port 80.
                // config.force_https, not the CLI flag: with `[acme]` now expressible in
                // a config file, the flag is empty on that path and the redirect would
                // have silently switched itself off.
                acme::spawn_front(acme_set.http, config.force_https);
                if acme::needs_renewal(&acme_set.dir) {
                    acme::obtain_blocking(&acfg)?;
                } else {
                    tracing::info!("acme: cached certificate still valid");
                }
                config.tls_cert = Some(acme::cert_path(&acme_set.dir));
                config.tls_key = Some(acme::key_path(&acme_set.dir));
                config.tls_self_signed = false;
                config.https = true;
                // Renew before expiry in a background thread, then roll workers.
                let renew = acfg.clone();
                std::thread::spawn(move || loop {
                    std::thread::sleep(std::time::Duration::from_secs(6 * 3600));
                    if acme::needs_renewal(&renew.cache_dir) {
                        match acme::obtain_blocking(&renew) {
                            Ok(()) => {
                                tracing::info!("acme: renewed; rolling workers");
                                trigger_reload();
                            }
                            Err(e) => {
                                tracing::error!(error = %format!("{e:#}"), "acme: renewal failed")
                            }
                        }
                    }
                });
            }

            // Own certificate (or self-signed) plus an explicit plain port: same front,
            // no challenges to serve. Refused without --force-https, because a listener
            // that answers every request with a 404 is not what anyone asked for.
            // Refuse here rather than at worker boot. `apply_or_refuse` would catch it,
            // but as a crash-loop across the whole fleet — one clear error before
            // anything forks is a better way to learn you asked for a sandbox that
            // cannot be one.
            // The admin plane may run open on loopback — that is the documented model,
            // and every deployment relying on it keeps working. It may not run open on
            // a network. Bound off-box with no token, /api/reload is a public reload
            // trigger and /api/status a public dump of PIDs and memory; this used to be
            // a startup warning, which is to say it used to be allowed. Refused before
            // anything binds, with the two ways out named.
            if let Some(addr) = admin_listen {
                let token = std::env::var("ASKR_ADMIN_TOKEN")
                    .ok()
                    .filter(|s| !s.is_empty());
                if !addr.ip().is_loopback() && token.is_none() {
                    anyhow::bail!(
                        "--admin {addr} is not a loopback address and ASKR_ADMIN_TOKEN is not \
                         set. An open admin plane on a network is a public reload trigger. \
                         Set ASKR_ADMIN_TOKEN, or bind the admin plane to 127.0.0.1 and reach \
                         it over SSH."
                    );
                }
            }

            if config.sandbox_required && config.sandbox_write.is_empty() {
                anyhow::bail!(
                    "--sandbox-required needs at least one --sandbox-write path (or \
                     [server] sandbox_write): seccomp alone blocks execve, and Askr \
                     interprets PHP in-process, so nothing stops a written webshell \
                     without the Landlock filesystem restriction"
                );
            }

            if let Some(addr) = http_redirect.or(config.http_redirect) {
                // config.force_https, not the CLI flag — the same distinction the ACME
                // front a few lines up already makes. The redirect address is taken
                // from either source, so checking only the flag rejected a perfectly
                // good TOML that set both `http_redirect` and `force_https`, and the
                // error message it printed even named the key it was ignoring.
                if !force_https && !config.force_https {
                    anyhow::bail!(
                        "--http-redirect needs --force-https (or [server] force_https), \
                         otherwise the plain-HTTP listener has nothing to redirect to"
                    );
                }
                acme::spawn_front(addr, true);
            }

            let listener = bind_listener(config.listen)?;
            // The supervisor is needed for recycling, the admin plane, sidecars,
            // ACME renewal (rolling reload), or >1 worker.
            let has_sidecars = sidecars.queue > 0
                || sidecars.scheduler_script.is_some()
                || !sidecars.commands.is_empty();
            let need_supervisor = workers > 1
                || config.max_requests > 0
                || config.max_rss_mb > 0
                || admin_listen.is_some()
                || has_sidecars
                || !config.apps.is_empty()
                || config.egress.is_some()
                || config.sandbox_learn.is_some()
                || acme;
            if cow {
                anyhow::ensure!(
                    config.worker_script.is_some(),
                    "--cow requires --worker-script ([worker] script)"
                );
                anyhow::ensure!(
                    config.sandbox_learn.is_none(),
                    "--cow cannot learn the sandbox (--sandbox-learn): run without --cow \
                     while learning; what it learns holds for --cow too"
                );
                anyhow::ensure!(
                    config.apps.is_empty(),
                    "--cow cannot run [server.app] / [site.app]: the CoW template has no \
                     supervisor for them. Run without --cow."
                );
                anyhow::ensure!(
                    config.egress.is_none(),
                    "--cow cannot run the [egress] proxy: the CoW template has no supervisor \
                     for it. Run without --cow."
                );
                if admin_listen.is_some() || has_sidecars {
                    tracing::warn!("--cow: admin plane and sidecars are unavailable in CoW mode");
                }
                let wmin = WORKERS_MIN.load(Ordering::SeqCst).clamp(1, MAX_WORKERS);
                let wmax = WORKERS_MAX.load(Ordering::SeqCst).clamp(wmin, MAX_WORKERS);
                tracing::info!(listen = %config.listen, workers_min = wmin, workers_max = wmax, "askr serving (CoW template)");
                run_cow(listener, config, ini, wmin, wmax)
            } else if !need_supervisor {
                tracing::info!(listen = %config.listen, workers = 1, "askr serving (single process)");
                let r = run_worker(listener, config, ini);
                // Single-process mode has no supervisor, so the cache dump that
                // normally happens there has to happen here — otherwise `[cache]
                // persist` would silently do nothing with one worker. This process
                // is the only user of the region and has stopped serving, so it's
                // quiescent.
                if let Some((path, stamp)) = supervisor::CACHE_PERSIST.get() {
                    match rcache::dump(path, *stamp) {
                        Ok(0) => {}
                        Ok(n) => {
                            tracing::info!(entries = n, path = %path.display(),
                                "response cache saved")
                        }
                        Err(e) => tracing::warn!(error = %e, path = %path.display(),
                            "could not save the response cache"),
                    }
                }
                r
            } else {
                if let Some(file) = config.sandbox_learn.clone() {
                    start_learning(file, &config)?;
                }
                let r = supervise(listener, config, ini, workers, admin_listen, sidecars);
                learn::flush();
                r
            }
        }
        Command::SandboxReport { file } => learn::report(&file),
        Command::CacheReport { file, ttl, top } => {
            let ttls: Vec<u64> = ttl.into_iter().filter(|t| *t > 0).collect();
            anyhow::ensure!(!ttls.is_empty(), "--ttl needs at least one positive value");
            oracle::report(&file, &ttls, top.clamp(1, 200))
        }
        Command::Tune {
            root,
            front,
            requests,
            ini,
        } => {
            let ini = ini.or_else(|| std::env::var("ASKR_PHP_INI").ok());
            tune::run(root, front, requests.clamp(1, 10_000), ini)
        }
        Command::Doctor { ini, app } => {
            let ini = ini.or_else(|| std::env::var("ASKR_PHP_INI").ok());
            if doctor::run(ini, app) {
                Ok(())
            } else {
                std::process::exit(1);
            }
        }
        Command::Test {
            paths,
            root,
            runner,
            parallel,
            ini,
        } => run_test(paths, root, runner, parallel, ini),
        Command::Replay { file, ini } => {
            if let Some(ini) = ini.or_else(|| std::env::var("ASKR_PHP_INI").ok()) {
                std::env::set_var("ASKR_PHP_INI", ini);
            }
            let req = record::load(&file)?;
            eprintln!("↻ replaying {} → {}", file.display(), req.method);
            let mut php =
                askr_php::Interpreter::new().map_err(|e| anyhow::anyhow!("php init: {e}"))?;
            let resp = php
                .handle(&req)
                .map_err(|e| anyhow::anyhow!("replay failed: {e}"))?;
            println!("HTTP {}", resp.status);
            for (k, v) in &resp.headers {
                println!("{k}: {v}");
            }
            println!();
            print!("{}", String::from_utf8_lossy(&resp.body));
            Ok(())
        }
        Command::Why {
            url,
            admin,
            headers,
            peer,
            json,
        } => {
            let mut parsed = Vec::new();
            for h in headers {
                let (n, v) = h
                    .split_once(':')
                    .ok_or_else(|| anyhow::anyhow!("-H {h:?} is not `Name: value`"))?;
                parsed.push((n.trim().to_string(), v.trim().to_string()));
            }
            explain::run(
                &admin,
                explain::Question {
                    url,
                    headers: parsed,
                    peer,
                },
                json,
            )
        }
        Command::Top {
            admin,
            interval,
            once,
            json,
            sort,
            limit,
        } => {
            anyhow::ensure!(
                interval.is_finite() && interval >= 0.2,
                "--interval must be at least 0.2 seconds"
            );
            top::run(
                &admin,
                std::time::Duration::from_secs_f64(interval),
                once,
                json,
                sort,
                limit,
            )
        }
        Command::ConfigCheck { file } => {
            let raw = config::FileConfig::load(&file)?;
            // Before resolving, so a typo is reported even when it is also why resolving
            // fails (`lisen = …` leaves `listen` missing).
            for w in &raw.unknown_keys {
                println!("⚠ {w}");
            }
            let resolved = raw.resolve(default_workers())?;
            println!("✓ config OK: {}", file.display());
            let c = &resolved.config;
            println!("  listen:        {}", c.listen);
            println!("  root:          {}", c.docroot.display());
            println!(
                "  application:   {}",
                match &c.app_id {
                    Some(id) => format!("{id} (app_id)"),
                    None => "named by its docroot".to_string(),
                }
            );
            println!("  front:         {}", c.front_controller.display());
            println!("  workers:       {}", resolved.workers);
            println!(
                "  mode:          {}",
                if c.worker_script.is_some() {
                    "worker (boot once)"
                } else {
                    "per-request"
                }
            );
            if let Some(ws) = &c.worker_script {
                println!("  worker script: {}", ws.display());
            }
            println!("  max_requests:  {}", c.max_requests);
            println!("  max_rss_mb:    {}", c.max_rss_mb);
            println!("  max_body_size: {} bytes", c.max_body_size);
            println!(
                "  tls:           {}",
                if c.tls_self_signed {
                    "self-signed".into()
                } else if c.tls_cert.is_some() {
                    "cert + key".into()
                } else {
                    "off".to_string()
                }
            );
            println!(
                "  admin:         {}",
                resolved
                    .admin_listen
                    .map(|a| a.to_string())
                    .unwrap_or_else(|| "off".into())
            );
            // Read from this shell's environment, which may not be the service's.
            if let Some(w) = config::l2_sharing_warning(c, &config::l2_backends()) {
                println!("\n⚠ {w}");
            }
            Ok(())
        }
        Command::Upgrade {
            check,
            version,
            restart,
        } => upgrade::run(upgrade::Options {
            check,
            version,
            restart,
        }),
    }
}

/// Auto-TLS settings, from either the command line or `[acme]`, in the shape the ACME
/// step wants. A config file may leave `dir` and `http` unset; their defaults are filled
/// in where this is built, so `--acme-dir`'s default and `acme.dir`'s absence mean the
/// same thing.
struct AcmeSettings {
    on: bool,
    domains: Vec<String>,
    email: Option<String>,
    dir: PathBuf,
    staging: bool,
    directory: Option<String>,
    http: SocketAddr,
    ca_root: Option<PathBuf>,
}

/// Serve flags that a config file would silently override.
///
/// Read from argv rather than from the parsed values, so an explicitly-passed flag that
/// happens to equal its default is still reported. Only `--config` itself is allowed.
fn ignored_with_config() -> Vec<String> {
    let mut out = Vec::new();
    let mut in_serve = false;
    let mut skip_next = false;
    for a in std::env::args().skip(1) {
        if !in_serve {
            in_serve = a == "serve";
            continue;
        }
        if skip_next {
            skip_next = false;
            continue;
        }
        if a == "--config" || a == "-c" {
            skip_next = true; // its value
            continue;
        }
        if a.starts_with("--config=") {
            continue;
        }
        if a.starts_with("--") {
            // Keep the flag name only; a value like a password has no business in an
            // error message.
            out.push(a.split('=').next().unwrap_or(&a).to_string());
        }
    }
    out
}

/// Default worker count: the container's CPU limit (cgroup) when running in one,
/// else the host's core count. Without this a `cpus: 2` container on a 64-core
/// host would fork 64 workers (nproc reads the host, not the cgroup limit).
fn default_workers() -> usize {
    #[cfg(target_os = "linux")]
    if let Some(n) = cgroup_cpu_limit() {
        return n.max(1);
    }
    std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
}

/// Read the effective CPU limit from cgroup v2 (`cpu.max`), falling back to
/// cgroup v1 (`cpu.cfs_quota_us`/`cpu.cfs_period_us`). None if unlimited/absent.
#[cfg(target_os = "linux")]
fn cgroup_cpu_limit() -> Option<usize> {
    if let Ok(s) = std::fs::read_to_string("/sys/fs/cgroup/cpu.max") {
        if let Some(n) = cpu_limit_from_cgroup_v2(&s) {
            return Some(n);
        }
    }
    // cgroup v1.
    let quota: f64 = std::fs::read_to_string("/sys/fs/cgroup/cpu/cpu.cfs_quota_us")
        .ok()?
        .trim()
        .parse()
        .ok()?;
    let period: f64 = std::fs::read_to_string("/sys/fs/cgroup/cpu/cpu.cfs_period_us")
        .ok()?
        .trim()
        .parse()
        .ok()?;
    if quota > 0.0 && period > 0.0 {
        Some((quota / period).ceil() as usize)
    } else {
        None
    }
}

/// Parse a cgroup v2 `cpu.max` value (`"<quota> <period>"` or `"max <period>"`)
/// into a whole-core limit (rounded up). None when unlimited.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn cpu_limit_from_cgroup_v2(cpu_max: &str) -> Option<usize> {
    let mut it = cpu_max.split_whitespace();
    let quota = it.next()?;
    if quota == "max" {
        return None;
    }
    let q: f64 = quota.parse().ok()?;
    let p: f64 = it.next().and_then(|s| s.parse().ok()).unwrap_or(100_000.0);
    if q > 0.0 && p > 0.0 {
        Some((q / p).ceil() as usize)
    } else {
        None
    }
}

/// Parse a size like `16M`, `512K`, `2G`, or a plain byte count.
fn parse_size(s: &str) -> anyhow::Result<usize> {
    let s = s.trim();
    let (num, mult) = match s.chars().last() {
        Some('K') | Some('k') => (&s[..s.len() - 1], 1024),
        Some('M') | Some('m') => (&s[..s.len() - 1], 1024 * 1024),
        Some('G') | Some('g') => (&s[..s.len() - 1], 1024 * 1024 * 1024),
        _ => (s, 1),
    };
    let n: usize = num
        .trim()
        .parse()
        .map_err(|_| anyhow::anyhow!("invalid size: {s:?} (use e.g. 16M, 512K, 2G)"))?;
    Ok(n * mult)
}

/// Fork-based test runner (#7). Boots the interpreter once (opcache warm and
/// shared across children via CoW), then forks a fresh process per test file —
/// perfect isolation (no state bleed between files) with parallelism, and no
/// cold boot per file. Reuses the single-threaded-fork discipline from CoW.
/// `--sandbox-learn`: the channel the processes send their system calls down, opened in
/// the master before anything forks, and what the report needs to know about this server.
fn start_learning(file: PathBuf, config: &server::Config) -> anyhow::Result<()> {
    learn::prepare().map_err(|e| anyhow::anyhow!("--sandbox-learn: {e}"))?;
    let mut apps: Vec<String> = Vec::new();
    let mut add = |p: &std::path::Path| {
        let p = p.display().to_string();
        if !p.is_empty() && !apps.contains(&p) {
            apps.push(p);
        }
    };
    for root in std::iter::once(&config.docroot).chain(config.sites.iter().map(|s| &s.docroot)) {
        // A release's `current` link, resolved: the paths the processes use.
        let root = std::fs::canonicalize(root).unwrap_or_else(|_| root.clone());
        if let Some(parent) = root.parent() {
            add(parent);
        }
    }
    // Each application Askr runs, with its directory as configured (`current`) and as
    // it resolves now; the builds it runs in are added as they start.
    let mut learned_apps = std::collections::BTreeMap::new();
    for a in &config.apps {
        let resolved = std::fs::canonicalize(&a.dir).unwrap_or_else(|_| a.dir.clone());
        add(&resolved);
        let configured = std::path::absolute(&a.dir).unwrap_or_else(|_| a.dir.clone());
        let dirs = [configured, resolved]
            .iter()
            .map(|d| d.display().to_string())
            .collect();
        learned_apps.insert(
            a.name.clone(),
            learn::AppLearned {
                dirs,
                ..learn::AppLearned::default()
            },
        );
    }
    let top_level = std::fs::read_dir("/")
        .map(|d| {
            d.filter_map(Result::ok)
                .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
                .map(|e| format!("/{}", e.file_name().to_string_lossy()))
                .collect()
        })
        .unwrap_or_default();
    tracing::warn!(
        file = %file.display(),
        "sandbox learning: every file the workers, sidecars and applications open and every \
         connection they make is noted, and waits for the master while it is. For staging, \
         not production. The Landlock rules are off meanwhile; see `askr sandbox-report`"
    );
    learn::start(
        file,
        learn::Context {
            apps,
            askr_ports: config.askr_ports.clone(),
            app_askr_ports: config
                .egress
                .as_ref()
                .and_then(|e| e.port())
                .into_iter()
                .collect(),
            top_level,
        },
        learned_apps,
    );
    Ok(())
}

fn run_test(
    paths: Vec<PathBuf>,
    root: Option<PathBuf>,
    runner: Option<PathBuf>,
    parallel: Option<usize>,
    ini: Option<String>,
) -> anyhow::Result<()> {
    let base = match root {
        Some(r) => std::fs::canonicalize(&r)?,
        None => std::env::current_dir()?,
    };
    std::env::set_var("ASKR_APP_BASE", &base);
    if let Some(ini) = ini.or_else(|| std::env::var("ASKR_PHP_INI").ok()) {
        std::env::set_var("ASKR_PHP_INI", ini);
    }

    // Collect test files: expand directories to their *Test.php.
    let roots = if paths.is_empty() {
        vec![base.join("tests")]
    } else {
        paths
    };
    let mut files = Vec::new();
    for p in roots {
        if p.is_dir() {
            collect_tests(&p, &mut files);
        } else if p.is_file() {
            files.push(p);
        }
    }
    files.sort();
    anyhow::ensure!(!files.is_empty(), "no test files found");
    if let Some(r) = &runner {
        anyhow::ensure!(r.is_file(), "runner not found: {}", r.display());
    }

    let jobs = parallel.unwrap_or_else(default_workers).max(1);
    tracing::info!(
        files = files.len(),
        parallel = jobs,
        "askr test: booting interpreter once, forking a warm process per file"
    );

    // Boot the interpreter (template) and warm opcache with the autoloader so
    // forked children inherit compiled bytecode via shared memory.
    let mut php = askr_php::Interpreter::new().map_err(|e| anyhow::anyhow!("php init: {e}"))?;
    let autoload = base.join("vendor/autoload.php");
    if autoload.is_file() {
        let _ = php.eval(&format!("require '{}';", autoload.display()));
    }

    let started = std::time::Instant::now();
    let mut running: Vec<(i32, PathBuf)> = Vec::new();
    let mut passed = 0usize;
    let mut failed = 0usize;

    // Reap one child, printing its outcome.
    let reap_one = |running: &mut Vec<(i32, PathBuf)>, passed: &mut usize, failed: &mut usize| {
        let mut status: libc::c_int = 0;
        let pid = unsafe { libc::waitpid(-1, &mut status, 0) };
        if pid > 0 {
            let code = if libc::WIFEXITED(status) {
                libc::WEXITSTATUS(status)
            } else {
                1
            };
            if let Some(idx) = running.iter().position(|(p, _)| *p == pid) {
                let (_, file) = running.remove(idx);
                let name = file.file_name().unwrap_or_default().to_string_lossy();
                if code == 0 {
                    *passed += 1;
                    println!("  ✓ {name}");
                } else {
                    *failed += 1;
                    println!("  ✗ {name} (exit {code})");
                }
            }
        }
    };

    for file in &files {
        if running.len() >= jobs {
            reap_one(&mut running, &mut passed, &mut failed);
        }
        let script = runner.clone().unwrap_or_else(|| file.clone());
        // SAFETY: single-threaded fork (no tokio here); the child runs one script
        // against the inherited warm interpreter and exits.
        match unsafe { libc::fork() } {
            0 => {
                std::env::set_var("ASKR_TEST_FILE", file);
                let code = php.run_script(&script.to_string_lossy()).unwrap_or(1);
                std::process::exit(code);
            }
            -1 => anyhow::bail!("fork failed: {}", std::io::Error::last_os_error()),
            pid => running.push((pid, file.clone())),
        }
    }
    while !running.is_empty() {
        reap_one(&mut running, &mut passed, &mut failed);
    }

    let elapsed = started.elapsed();
    println!(
        "\n{} file(s): {passed} passed, {failed} failed in {:.2}s",
        files.len(),
        elapsed.as_secs_f64()
    );
    if failed > 0 {
        std::process::exit(1);
    }
    Ok(())
}

/// Recursively collect `*Test.php` files under `dir`.
fn collect_tests(dir: &std::path::Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        let p = e.path();
        if p.is_dir() {
            collect_tests(&p, out);
        } else if p
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.ends_with("Test.php"))
        {
            out.push(p);
        }
    }
}

fn resolve_root(root: Option<PathBuf>) -> anyhow::Result<PathBuf> {
    let root = match root {
        Some(r) => r,
        None => {
            let public = PathBuf::from("public");
            if public.is_dir() {
                public
            } else {
                PathBuf::from(".")
            }
        }
    };
    // Checked, made absolute, and otherwise kept as given — see `config::app_root` for
    // why a symlink in it must stay one.
    std::fs::metadata(&root).map_err(|e| anyhow::anyhow!("bad --root {}: {e}", root.display()))?;
    Ok(ns::app_path(&root))
}

/// Identify the deployed application, so a saved response cache can't be restored
/// on top of different code.
///
/// Mixes an explicit release key (when the operator sets one — the reliable
/// signal) with the front controller's mtime and size, which changes on the common
/// deploy shapes: a symlink swap points at a different file, and composer/build
/// steps rewrite it. An rsync-in-place deploy that only touches views won't change
/// it, which is exactly why `persist_key` exists.
fn app_stamp(config: &server::Config, key: Option<&str>) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    if let Some(k) = key {
        k.hash(&mut h);
    }
    let front = config.docroot.join(&config.front_controller);
    if let Ok(md) = std::fs::metadata(&front) {
        md.len().hash(&mut h);
        if let Ok(m) = md.modified() {
            if let Ok(d) = m.duration_since(std::time::UNIX_EPOCH) {
                d.as_secs().hash(&mut h);
            }
        }
    }
    h.finish()
}

#[cfg(test)]
mod tests {
    use super::{cpu_limit_from_cgroup_v2, parse_size};

    #[cfg(target_os = "linux")]
    #[test]
    fn worker_rss_reads_proc() {
        // Our own RSS must be readable and non-trivial.
        let rss = super::worker_rss_bytes(std::process::id() as i32);
        assert!(rss.is_some(), "should read /proc/self RSS on Linux");
        assert!(rss.unwrap() > 512 * 1024, "RSS should be > 512 KB");
        // A pid that cannot exist yields None (not a panic).
        assert!(super::worker_rss_bytes(-1).is_none());
    }

    #[test]
    fn cgroup_cpu_parsing() {
        assert_eq!(cpu_limit_from_cgroup_v2("200000 100000"), Some(2));
        assert_eq!(cpu_limit_from_cgroup_v2("150000 100000"), Some(2)); // 1.5 → ceil 2
        assert_eq!(cpu_limit_from_cgroup_v2("50000 100000"), Some(1)); // 0.5 → ceil 1
        assert_eq!(cpu_limit_from_cgroup_v2("max 100000"), None); // unlimited
        assert_eq!(cpu_limit_from_cgroup_v2("100000"), Some(1)); // default period
        assert_eq!(cpu_limit_from_cgroup_v2("garbage"), None);
    }

    #[test]
    fn parses_sizes() {
        assert_eq!(parse_size("1024").unwrap(), 1024);
        assert_eq!(parse_size("512K").unwrap(), 512 * 1024);
        assert_eq!(parse_size("16M").unwrap(), 16 * 1024 * 1024);
        assert_eq!(parse_size("2G").unwrap(), 2 * 1024 * 1024 * 1024);
        assert_eq!(parse_size("8m").unwrap(), 8 * 1024 * 1024);
        assert!(parse_size("").is_err());
        assert!(parse_size("abc").is_err());
        assert!(parse_size("10X").is_err());
    }
}
