//! End-to-end tests: start the real binary, serve real PHP, assert over real HTTP.
//!
//! Every unit test in this repo passed while five genuine bugs shipped into commits
//! during one afternoon — a shutdown hang, a canary that aborted but kept serving a
//! broken build, a rate-limit counter that always read zero from the master, a
//! `PURGE` that could never match, and a suggested metric that didn't exist. None of
//! them were reachable without starting the server and sending a request.
//!
//! So this file is the regression net for exactly those behaviours. It has no
//! dependencies: the HTTP client below is deliberately small and raw, which also
//! makes it easy to send `PURGE`/`BAN` and to lie about `Host`.
//!
//! These tests need the embedded `libphp` the binary links against, which CI builds
//! before `cargo test`.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command};
use std::time::{Duration, Instant};

// --- tiny HTTP client ----------------------------------------------------

struct Resp {
    status: u16,
    headers: Vec<(String, String)>,
    body: String,
}

impl Resp {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
    fn cache_state(&self) -> &str {
        self.header("x-askr-cache").unwrap_or("")
    }
}

/// One request/response over a fresh connection. `Connection: close` keeps the
/// reply trivially parseable: everything after the blank line is the body.
fn request(port: u16, method: &str, path: &str, extra: &[(&str, &str)]) -> Resp {
    request_with_body(port, method, path, extra, "")
}

/// Same, with a request body. Sets Content-Length, since a PHP request that reads
/// `php://input` gets nothing without it.
fn request_with_body(
    port: u16,
    method: &str,
    path: &str,
    extra: &[(&str, &str)],
    body: &str,
) -> Resp {
    // 15 s is generous for a real response (cold PHP boot on a slow CI box); a
    // genuine hang still fails, just not quickly.
    request_timed(port, method, path, extra, body, Duration::from_secs(15))
}

/// A request that never panics: a connection refused, a read that times out, or a
/// reply that goes away mid-read all return `status: 0` rather than unwinding.
///
/// This is the fix for the flake behind Askr-53, and the fragility the Askr-51 note
/// named. Admin `/api/status` is polled *during* a rolling reload, when the master is
/// briefly busy rolling a worker; the old client set a 15 s read timeout and then
/// `unwrap()`ed the read, so a poll that caught the plane mid-stall cost 15 seconds
/// and printed a panic (caught upstream, but real wall-time and real noise). Six
/// polls in a row is the 90 s run the changelog measured. A caller that wants a stall
/// to mean "not now, retry" passes a short timeout; one that wants a real answer
/// passes a long one. Neither panics, so no exchange during a roll can be mistaken
/// for a product failure.
fn request_timed(
    port: u16,
    method: &str,
    path: &str,
    extra: &[(&str, &str)],
    body: &str,
    read_timeout: Duration,
) -> Resp {
    request_proto(port, "HTTP/1.1", method, path, extra, body, read_timeout)
}

/// [`request_timed`] with the request-line version chosen, so HTTP/1.0 is testable too.
fn request_proto(
    port: u16,
    version: &str,
    method: &str,
    path: &str,
    extra: &[(&str, &str)],
    body: &str,
    read_timeout: Duration,
) -> Resp {
    let dead = || Resp {
        status: 0,
        headers: Vec::new(),
        body: String::new(),
    };
    let addr: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();
    let Ok(sock) = TcpStream::connect_timeout(&addr, Duration::from_secs(5)) else {
        return dead();
    };
    if sock.set_read_timeout(Some(read_timeout)).is_err() {
        return dead();
    }
    let mut sock = sock;

    let host = extra
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("host"))
        .map(|(_, v)| v.to_string())
        .unwrap_or_else(|| format!("127.0.0.1:{port}"));
    let mut req = format!("{method} {path} {version}\r\nHost: {host}\r\nConnection: close\r\n");
    for (k, v) in extra {
        if !k.eq_ignore_ascii_case("host") {
            req.push_str(&format!("{k}: {v}\r\n"));
        }
    }
    let chunked = extra
        .iter()
        .any(|(k, _)| k.eq_ignore_ascii_case("transfer-encoding"));
    if !body.is_empty() && !chunked {
        req.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    req.push_str("\r\n");
    req.push_str(body);
    if sock.write_all(req.as_bytes()).is_err() {
        return dead();
    }

    let mut reader = BufReader::new(sock);
    let mut line = String::new();
    // A timeout or a closed connection here is the "went away mid-read" case: status 0.
    if reader.read_line(&mut line).unwrap_or(0) == 0 {
        return dead();
    }
    let Some(status) = line.split_whitespace().nth(1).and_then(|s| s.parse().ok()) else {
        return dead();
    };

    let mut headers = Vec::new();
    loop {
        let mut h = String::new();
        match reader.read_line(&mut h) {
            Ok(0) | Err(_) => break,
            Ok(_) if h == "\r\n" || h == "\n" => break,
            Ok(_) => {}
        }
        if let Some((k, v)) = h.split_once(':') {
            headers.push((k.trim().to_string(), v.trim().to_string()));
        }
    }
    let mut body = Vec::new();
    let _ = reader.read_to_end(&mut body);
    Resp {
        status,
        headers,
        body: String::from_utf8_lossy(&body).into_owned(),
    }
}

fn get(port: u16, path: &str) -> Resp {
    request(port, "GET", path, &[])
}

/// One HTTP/2 request over cleartext (h2c with prior knowledge), which Askr's plain
/// listener accepts.
///
/// The raw client above speaks HTTP/1.x, and for a long time that was every client this
/// suite had — which is exactly how three HTTP/2-only faults shipped: no Host header, so
/// HTTP_HOST fell back to `localhost` (1.4.7); one `cookie` field per cookie, of which PHP
/// got the first (1.5.1); and the authority living in the URI rather than in a header. The
/// server-side HTTP/2 path is the same code whether the bytes arrived over TLS or not, so
/// h2c exercises it without a certificate. Uses hyper, which Askr already depends on.
///
/// Headers are sent one field per entry — a repeated `cookie` goes as two fields, the way
/// browsers send it — and there is no `host`; the authority comes from the URI.
fn request_h2(port: u16, path: &str, headers: &[(&str, &str)]) -> Resp {
    let dead = || Resp {
        status: 0,
        headers: Vec::new(),
        body: String::new(),
    };
    let rt = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(_) => return dead(),
    };
    let exchange = async {
        let stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .ok()?;
        let (mut send, conn) =
            hyper::client::conn::http2::Builder::new(hyper_util::rt::TokioExecutor::new())
                .handshake(hyper_util::rt::TokioIo::new(stream))
                .await
                .ok()?;
        tokio::spawn(conn);
        let mut req = hyper::Request::builder()
            .method("GET")
            .uri(format!("http://127.0.0.1:{port}{path}"));
        for (k, v) in headers {
            req = req.header(*k, *v);
        }
        let req = req
            .body(http_body_util::Empty::<bytes::Bytes>::new())
            .ok()?;
        let resp = send.send_request(req).await.ok()?;
        let status = resp.status().as_u16();
        let hdrs = resp
            .headers()
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_str().unwrap_or("").to_string()))
            .collect();
        let body = http_body_util::BodyExt::collect(resp.into_body())
            .await
            .ok()?
            .to_bytes();
        Some(Resp {
            status,
            headers: hdrs,
            body: String::from_utf8_lossy(&body).into_owned(),
        })
    };
    rt.block_on(async { tokio::time::timeout(Duration::from_secs(15), exchange).await })
        .ok()
        .flatten()
        .unwrap_or_else(dead)
}

// --- server harness ------------------------------------------------------

/// A running `askr serve`, torn down on drop.
struct Server {
    child: Option<Child>,
    dir: PathBuf,
    port: u16,
    admin: u16,
    log: PathBuf,
    /// Leave `dir` on disk when this Server is dropped.
    ///
    /// `Drop` removes the whole directory, and `try_start_in` builds a Server *before*
    /// `wait_ready`, so a start that failed dropped one — deleting every file the test
    /// had written into `dir` before calling `start_in`, and the log with them. Two
    /// consequences, both seen: the retry in `start_in_with_env` rebuilt `dir/app` from
    /// `files` but could not restore anything else, so a config pointing at
    /// `dir/queue.php` then failed with "queue.script not found" — a completely
    /// misleading error; and the panic message quoted a log file that had just been
    /// deleted, so a real failure reported an empty log. A failed start now keeps its
    /// directory, which costs a few stale temp dirs and buys a diagnosable failure.
    keep_dir: bool,
}

/// An unused local port. Racy in principle, but each test gets its own and the
/// window between closing this listener and the server binding is tiny.
fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn unique_dir(name: &str) -> PathBuf {
    let n = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("askr-e2e-{name}-{n}"));
    std::fs::create_dir_all(dir.join("app")).unwrap();
    dir
}

impl Server {
    /// Write an app + config and start the server. `config` may use the
    /// placeholders `{PORT}`, `{ADMIN}` and `{ROOT}`.
    fn start(name: &str, files: &[(&str, &str)], config: &str) -> Server {
        let dir = unique_dir(name);
        Server::start_in(dir, files, config)
    }

    /// Same, but reusing a directory — for restart tests.
    ///
    /// Pass an empty `files` slice to restart without touching the app: rewriting
    /// the front controller changes its mtime, which Askr correctly reads as a
    /// deploy and refuses to restore a saved cache across.
    ///
    /// Retries on a lost port race. `free_port` has to release the port before the
    /// server can bind it, so with a dozen tests starting at once another one can
    /// take it in between — that's the harness being racy, not Askr, and it must not
    /// look like a product failure.
    fn start_in(dir: PathBuf, files: &[(&str, &str)], config: &str) -> Server {
        Server::start_in_with_env(dir, files, config, &[])
    }

    /// Same, with environment for the server process. Passed explicitly rather than set
    /// on the test process: tests share one process, so a global `set_var` would leak a
    /// token into whichever other test happened to start at the same moment.
    fn start_in_with_env(
        dir: PathBuf,
        files: &[(&str, &str)],
        config: &str,
        env: &[(&str, &str)],
    ) -> Server {
        for attempt in 1..=4 {
            match Server::try_start_in(dir.clone(), files, config, env) {
                Ok(s) => return s,
                Err(e) if e.contains("Address already in use") && attempt < 4 => {
                    std::thread::sleep(Duration::from_millis(200 * attempt));
                }
                Err(e) => panic!("could not start askr: {e}"),
            }
        }
        unreachable!()
    }

    fn try_start_in(
        dir: PathBuf,
        files: &[(&str, &str)],
        config: &str,
        env: &[(&str, &str)],
    ) -> Result<Server, String> {
        let app = dir.join("app");
        std::fs::create_dir_all(&app).unwrap();
        for (rel, contents) in files {
            let p = app.join(rel);
            if let Some(parent) = p.parent() {
                std::fs::create_dir_all(parent).unwrap();
            }
            std::fs::write(p, contents).unwrap();
        }
        let (port, admin) = (free_port(), free_port());
        let toml = config
            .replace("{PORT}", &port.to_string())
            .replace("{ADMIN}", &admin.to_string())
            .replace("{ROOT}", app.to_str().unwrap());
        let cfg = dir.join("askr.toml");
        std::fs::write(&cfg, toml).unwrap();

        let log = dir.join("askr.log");
        let out = std::fs::File::create(&log).unwrap();
        let err = out.try_clone().unwrap();
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_askr"));
        cmd.args(["serve", "--config", cfg.to_str().unwrap()])
            .stdout(out)
            .stderr(err);
        for (k, v) in env {
            cmd.env(k, v);
        }
        let child = cmd.spawn().expect("spawn askr");

        let mut s = Server {
            child: Some(child),
            dir,
            port,
            admin,
            log,
            keep_dir: false,
        };
        if let Err(e) = s.wait_ready() {
            // Keep the directory: the retry needs the files the test wrote, and whoever
            // reads the panic needs the log.
            s.keep_dir = true;
            return Err(e);
        }
        Ok(s)
    }

    /// Poll until the server answers, so tests never race the PHP boot.
    fn wait_ready(&mut self) -> Result<(), String> {
        let deadline = Instant::now() + Duration::from_secs(60);
        while Instant::now() < deadline {
            if let Some(c) = self.child.as_mut() {
                if let Ok(Some(status)) = c.try_wait() {
                    return Err(format!(
                        "askr exited early ({status}); log:\n{}",
                        self.log_contents()
                    ));
                }
            }
            let addr: SocketAddr = format!("127.0.0.1:{}", self.port).parse().unwrap();
            if let Ok(mut sock) = TcpStream::connect_timeout(&addr, Duration::from_millis(300)) {
                // Connected: make sure PHP is actually answering, not just listening.
                let _ = sock.write_all(
                    format!(
                        "GET / HTTP/1.1\r\nHost: 127.0.0.1:{}\r\nConnection: close\r\n\r\n",
                        self.port
                    )
                    .as_bytes(),
                );
                let mut buf = [0u8; 16];
                let _ = sock.set_read_timeout(Some(Duration::from_secs(5)));
                if let Ok(n) = sock.read(&mut buf) {
                    if n > 0 {
                        return Ok(());
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(150));
        }
        Err(format!(
            "askr did not become ready; log:\n{}",
            self.log_contents()
        ))
    }

    fn log_contents(&self) -> String {
        std::fs::read_to_string(&self.log).unwrap_or_default()
    }

    fn pid(&self) -> i32 {
        self.child.as_ref().map(|c| c.id() as i32).unwrap_or(0)
    }

    fn signal(&self, sig: i32) {
        let pid = self.pid();
        if pid > 0 {
            // SAFETY: sending a signal to our own child.
            unsafe { libc::kill(pid, sig) };
        }
    }

    /// Graceful stop, waiting for the master to actually exit. A hang here is a
    /// real failure: the shutdown deadlock this suite exists for looked exactly
    /// like this.
    fn stop_gracefully(&mut self) {
        self.signal(libc::SIGTERM);
        let Some(mut child) = self.child.take() else {
            return;
        };
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            match child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(100))
                }
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                    panic!(
                        "master did not exit within 30s of SIGTERM (shutdown hang); log:\n{}",
                        self.log_contents()
                    );
                }
            }
        }
    }

    fn admin_status(&self) -> String {
        // A short read timeout: the admin plane answers in milliseconds, and this is
        // called during a roll when a 15 s stall-then-retry is exactly the wrong thing.
        request_timed(
            self.admin,
            "GET",
            "/api/status",
            &[],
            "",
            Duration::from_secs(2),
        )
        .body
    }

    /// Block until the admin plane accepts connections.
    ///
    /// `wait_ready` waits for the *request* listener; the admin server binds on its own
    /// thread a moment later, so a test that goes straight at it races startup and fails
    /// with "Connection refused" perhaps one run in ten. A flaky test is worse than no
    /// test — it teaches you to re-run instead of read.
    /// Worker PIDs as the master reports them.
    ///
    /// Tolerant of a refused or truncated exchange: this is polled *during* a rolling
    /// reload, and the shared test client panics on a connection that goes away mid-read.
    /// A harness that panics under the conditions it exists to observe reports a product
    /// failure that isn't one — three runs in ten died here before this retried.
    fn worker_pids(&self) -> Vec<i32> {
        for _ in 0..5 {
            if let Some(v) = self.try_worker_pids() {
                return v;
            }
            std::thread::sleep(Duration::from_millis(150));
        }
        Vec::new()
    }

    fn try_worker_pids(&self) -> Option<Vec<i32>> {
        // Short timeout, and `status == 0` means the exchange didn't complete (refused
        // or stalled mid-roll) — retry, don't wait 15 s and don't panic. The client is
        // panic-free now, so the `catch_unwind` this used to need is gone.
        let resp = request_timed(
            self.admin,
            "GET",
            "/api/status",
            &[],
            "",
            Duration::from_secs(2),
        );
        if resp.status == 0 {
            return None;
        }
        let body = resp.body;
        let mut out = Vec::new();
        if let Some(rest) = body.split("\"pids\":[").nth(1) {
            if let Some(list) = rest.split(']').next() {
                for p in list.split(',') {
                    if let Ok(n) = p.trim().parse::<i32>() {
                        out.push(n);
                    }
                }
            }
        }
        Some(out)
    }

    /// Block until the admin plane answers, or say truthfully why it never did.
    ///
    /// Sixty seconds, matching `wait_ready`, not twenty. This is a readiness wait, not an
    /// assertion about how fast a cold PHP boot is: with a dozen servers starting at once
    /// the master can take longer than twenty seconds to get there, and the test then
    /// failed reporting the harness rather than the product. Seen once in six full-suite
    /// runs, on `a_reload_replaces_every_worker` — the same test Askr-53 was about.
    ///
    /// It also checks the process is still alive, because the old version could not tell
    /// "the admin plane is slow" from "the server exited on a port collision" and blamed
    /// the admin plane for both.
    fn wait_admin(&self) {
        let addr: SocketAddr = format!("127.0.0.1:{}", self.admin).parse().unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        while std::time::Instant::now() < deadline {
            // `kill(pid, 0)` rather than `try_wait`, which needs &mut Child.
            if unsafe { libc::kill(self.pid(), 0) } != 0 {
                panic!(
                    "askr exited before its admin plane came up on {addr}; log:\n{}",
                    self.log_contents()
                );
            }
            // A completed HTTP exchange, not just a TCP accept: the listener is bound a
            // moment before it answers, so a connect-only probe let the first real
            // request hit a closed connection and panic in the client.
            if let Ok(mut sock) = TcpStream::connect_timeout(&addr, Duration::from_millis(200)) {
                let _ = sock.set_read_timeout(Some(Duration::from_millis(500)));
                if sock
                    .write_all(b"GET /healthz HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
                    .is_ok()
                {
                    let mut buf = Vec::new();
                    if sock.read_to_end(&mut buf).is_ok() && buf.starts_with(b"HTTP/") {
                        return;
                    }
                }
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!(
            "admin plane never came up on {addr}; log:\n{}",
            self.log_contents()
        );
    }

    fn log_has(&self, needle: &str) -> bool {
        self.log_contents().contains(needle)
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            // SIGTERM first so workers drain; SIGKILL only if it won't go.
            unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
            let deadline = Instant::now() + Duration::from_secs(10);
            loop {
                match child.try_wait() {
                    Ok(Some(_)) => break,
                    Ok(None) if Instant::now() < deadline => {
                        std::thread::sleep(Duration::from_millis(50))
                    }
                    _ => {
                        let _ = child.kill();
                        let _ = child.wait();
                        break;
                    }
                }
            }
        }
        if !self.keep_dir {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }
}

/// How many running processes have `needle` in their command line.
fn processes_with(needle: &str) -> usize {
    #[cfg(target_os = "linux")]
    {
        std::fs::read_dir("/proc")
            .map(|d| {
                d.flatten()
                    .filter_map(|e| std::fs::read(e.path().join("cmdline")).ok())
                    .filter(|c| String::from_utf8_lossy(c).contains(needle))
                    .count()
            })
            .unwrap_or(0)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let out = Command::new("ps")
            .args(["-axo", "stat=,command="])
            .output()
            .expect("ps");
        String::from_utf8_lossy(&out.stdout)
            .lines()
            // A zombie waiting for its parent to reap it is not left running.
            .filter(|l| l.contains(needle) && !l.trim_start().starts_with('Z'))
            .count()
    }
}

/// A page that is cacheable and prints something different every render, so a
/// cache hit is provable by comparing bodies.
const TOKEN_APP: &str = r#"<?php
header('Content-Type: text/plain');
$uri = strtok($_SERVER['REQUEST_URI'] ?? '/', '?');
if ($uri === '/nocache') { echo "nocache " . bin2hex(random_bytes(4)); exit; }
header('Askr-Cache: 300, tags=posts');
echo $uri . " " . bin2hex(random_bytes(4));
"#;

// --- tests ---------------------------------------------------------------

/// A SIGTERM while the workers are still being forked stops all of them. The master
/// used to install its handlers only after the fork storm, so a signal then met the
/// default action: the master died at once and the workers forked so far ran on with
/// nobody to stop them (`systemctl stop` right after a start; a test that is done
/// quickly). The signal goes in as the master logs the k-th worker forked, for several
/// k, and no run may leave a process.
#[test]
fn a_sigterm_during_startup_leaves_no_worker_behind() {
    let dir = unique_dir("startup-sigterm");
    std::fs::create_dir_all(dir.join("app")).unwrap();
    std::fs::write(dir.join("app/index.php"), "<?php echo 'ok';").unwrap();
    let cfg = dir.join("askr.toml");
    let needle = cfg.to_str().unwrap().to_string();
    for after in [1usize, 1, 2, 4, 8, 12, 15, 16] {
        std::fs::write(
            &cfg,
            format!(
                "[server]\nlisten = \"127.0.0.1:{}\"\nroot = \"{}\"\nworkers = \"16\"\n",
                free_port(),
                dir.join("app").to_str().unwrap()
            ),
        )
        .unwrap();
        let mut child = Command::new(env!("CARGO_BIN_EXE_askr"))
            .args(["serve", "--config", &needle])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("run askr");
        // Read the log on a thread of its own, to the end, so the master never blocks
        // on a full pipe; count the forks as they are logged.
        let (tx, rx) = std::sync::mpsc::channel();
        let out = child.stdout.take().unwrap();
        let reader = std::thread::spawn(move || {
            for line in BufReader::new(out).lines().map_while(Result::ok) {
                if line.contains("spawned") {
                    let _ = tx.send(());
                }
            }
        });
        let mut seen = 0;
        while seen < after && rx.recv_timeout(Duration::from_secs(20)).is_ok() {
            seen += 1;
        }
        unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
        let deadline = Instant::now() + Duration::from_secs(10);
        let exited = loop {
            if let Ok(Some(_)) = child.try_wait() {
                break true;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                break false;
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        // Workers that were told finish within moments of the master; give them that.
        let mut left = processes_with(&needle);
        let settle = Instant::now() + Duration::from_secs(3);
        while left > 0 && Instant::now() < settle {
            std::thread::sleep(Duration::from_millis(50));
            left = processes_with(&needle);
        }
        if left > 0 {
            // Don't leave them running past this test.
            let _ = Command::new("pkill").args(["-f", &needle]).status();
        }
        drop(reader);
        assert_eq!(seen, after, "askr never logged {after} workers forked");
        assert!(
            exited,
            "SIGTERM after {after} forks: the master did not exit in 10 s"
        );
        assert_eq!(
            left, 0,
            "SIGTERM after {after} forks: processes left running"
        );
    }
    let _ = std::fs::remove_dir_all(&dir);
}

/// A master that dies without its shutdown path — SIGKILL, the OOM killer — takes its
/// workers and its egress proxy with it. They used to keep running: still accepting on
/// the listening socket with the release they had, and with nothing left to stop them.
#[test]
fn a_master_that_is_killed_takes_its_workers_with_it() {
    let dir = unique_dir("master-killed");
    std::fs::create_dir_all(dir.join("app")).unwrap();
    std::fs::write(dir.join("app/index.php"), "<?php echo 'ok';").unwrap();
    let keys = unique_dir("master-killed-keys");
    std::fs::create_dir_all(&keys).unwrap();
    let key = keys.join("api.key");
    std::fs::write(&key, "sk-test").unwrap();
    let cfg = dir.join("askr.toml");
    let needle = cfg.to_str().unwrap().to_string();
    let port = free_port();
    std::fs::write(
        &cfg,
        format!(
            "[server]\nlisten = \"127.0.0.1:{port}\"\nroot = \"{}\"\nworkers = \"4\"\n\n\
             [egress]\nlisten = \"127.0.0.1:{}\"\n\n\
             [[egress.route]]\nname = \"api\"\ntarget = \"http://127.0.0.1:9\"\n\
             secret_file = \"{}\"\n",
            dir.join("app").to_str().unwrap(),
            free_port(),
            key.to_str().unwrap()
        ),
    )
    .unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_askr"))
        .args(["serve", "--config", &needle])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .expect("run askr");
    // Drain the log so nobody blocks on a full pipe, the workers included once the
    // master is gone.
    let out = child.stdout.take().unwrap();
    let reader =
        std::thread::spawn(move || BufReader::new(out).lines().map_while(Result::ok).count());
    wait_for("askr to serve", Duration::from_secs(20), || {
        get(port, "/").body == "ok" && processes_with(&needle) >= 6
    });

    unsafe { libc::kill(child.id() as i32, libc::SIGKILL) };
    let _ = child.wait();
    // Idle workers drain at once; elsewhere than Linux they notice within a second.
    let mut left = processes_with(&needle);
    let deadline = Instant::now() + Duration::from_secs(15);
    while left > 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(100));
        left = processes_with(&needle);
    }
    if left > 0 {
        let _ = Command::new("pkill").args(["-f", &needle]).status();
    }
    drop(reader);
    assert_eq!(
        left, 0,
        "processes left running after the master was killed"
    );
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_dir_all(&keys);
}

/// A response that varies on a header the key does not cover used to be refused
/// outright — `Vary: Accept-Language` cost hit rate instead of correctness. It is now
/// stored as a variant per value, and a request gets its own language back, cached.
#[test]
fn a_response_varying_on_accept_language_is_cached_per_language() {
    let app = r#"<?php
header('Askr-Cache: 300');
header('Vary: Accept-Language');
echo 'lang=' . ($_SERVER['HTTP_ACCEPT_LANGUAGE'] ?? 'none') . ' ' . bin2hex(random_bytes(4));
"#;
    let s = Server::start(
        "vary",
        &[("index.php", app)],
        r#"
[server]
listen = "127.0.0.1:{PORT}"
root = "{ROOT}"
workers = "2"
[cache]
response_slots = 64
"#,
    );
    let in_lang = |lang: &str| request(s.port, "GET", "/", &[("Accept-Language", lang)]);

    let nb1 = in_lang("nb");
    assert_eq!(nb1.status, 200);
    assert_eq!(nb1.cache_state(), "MISS", "first Norwegian render runs PHP");
    assert!(nb1.body.starts_with("lang=nb "), "{}", nb1.body);
    assert!(
        nb1.header("vary")
            .is_some_and(|v| v.to_ascii_lowercase().contains("accept-language")),
        "the client is told what the response varies on: {:?}",
        nb1.header("vary")
    );

    let nb2 = in_lang("nb");
    assert_eq!(nb2.cache_state(), "HIT", "the same language is a hit");
    assert_eq!(nb2.body, nb1.body, "the stored Norwegian bytes, verbatim");

    let en1 = in_lang("en");
    assert_eq!(
        en1.cache_state(),
        "MISS",
        "a language nobody rendered is not the Norwegian page"
    );
    assert!(en1.body.starts_with("lang=en "), "{}", en1.body);
    assert_ne!(en1.body, nb1.body);

    let en2 = in_lang("en");
    assert_eq!(en2.cache_state(), "HIT");
    assert_eq!(en2.body, en1.body);

    // Storing English did not evict Norwegian: both variants live under one primary key.
    let nb3 = in_lang("nb");
    assert_eq!(nb3.cache_state(), "HIT");
    assert_eq!(nb3.body, nb1.body);

    // A request with no Accept-Language is its own variant, not a wildcard onto nb/en.
    // (The harness readiness probe already rendered `/` with no language, so this variant
    // is warm — which is itself the point: it is a *distinct* stored page.)
    let none = get(s.port, "/");
    assert!(
        none.body.starts_with("lang=none "),
        "its own page: {}",
        none.body
    );
    assert_ne!(none.body, nb1.body);
    assert_ne!(none.body, en1.body);
    let none2 = get(s.port, "/");
    assert_eq!(none2.cache_state(), "HIT");
    assert_eq!(none2.body, none.body, "and stable across requests");
}

#[test]
fn serves_php_and_caches_responses() {
    let s = Server::start(
        "cache",
        &[("index.php", TOKEN_APP)],
        r#"
[server]
listen = "127.0.0.1:{PORT}"
root = "{ROOT}"
workers = "2"
[cache]
response_slots = 64
"#,
    );

    let first = get(s.port, "/page");
    assert_eq!(first.status, 200);
    assert_eq!(first.cache_state(), "MISS");

    let second = get(s.port, "/page");
    assert_eq!(second.cache_state(), "HIT");
    assert_eq!(
        first.body, second.body,
        "a HIT must return the stored bytes verbatim"
    );

    // A page that never opts in is never cached.
    let a = get(s.port, "/nocache");
    let b = get(s.port, "/nocache");
    assert_ne!(a.body, b.body, "an un-opted-in page must not be cached");
}

/// The deploy DEPLOYMENT.md recommends — put the release in place, swap the `current`
/// symlink, reload — must serve the new release, PHP and static files alike, and keep
/// the application's shared memory: a deploy is not a new application.
///
/// It served the old release for ever. `root` was canonicalised once at startup, so
/// `/srv/app/current/public` became `/srv/app/releases/a/public`, and every reloaded
/// worker went on serving release a — while the reload reported success. In worker mode
/// the application boots from `ASKR_APP_BASE`, which was *not* canonicalised, so the PHP
/// was new and the static files old: new HTML pointing at assets that did not exist.
#[test]
fn a_symlink_swap_deploy_serves_the_new_release_after_a_reload() {
    let dir = unique_dir("symlink-deploy");
    let release = |name: &str| {
        let p = dir.join("app/releases").join(name).join("public");
        std::fs::create_dir_all(&p).unwrap();
        std::fs::write(
            p.join("index.php"),
            format!(
                r#"<?php
if (($_SERVER['REQUEST_URI'] ?? '') === '/remember') {{ askr_cache_set('k', 'from {name}'); }}
echo 'release {name}; cache=' . (askr_cache_get('k') ?? 'none');
"#
            ),
        )
        .unwrap();
        std::fs::write(p.join("asset.txt"), format!("asset {name}")).unwrap();
    };
    release("a");
    release("b");
    let current = dir.join("app/current");
    std::os::unix::fs::symlink(dir.join("app/releases/a"), &current).unwrap();

    let mut s = Server::start_in(
        dir.clone(),
        &[],
        r#"
[server]
listen = "127.0.0.1:{PORT}"
root = "{ROOT}/current/public"
workers = "2"
[cache]
slots = 64
"#,
    );
    assert_eq!(get(s.port, "/remember").body, "release a; cache=from a");
    assert_eq!(get(s.port, "/asset.txt").body, "asset a");

    // Swap atomically, the way deploy tools do: a new link renamed over the old one.
    let next = dir.join("app/current.next");
    std::os::unix::fs::symlink(dir.join("app/releases/b"), &next).unwrap();
    std::fs::rename(&next, &current).unwrap();
    s.signal(libc::SIGHUP);

    let deadline = Instant::now() + Duration::from_secs(30);
    let mut body = String::new();
    while Instant::now() < deadline {
        body = get(s.port, "/").body;
        if body.starts_with("release b") {
            break;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    assert_eq!(
        body,
        "release b; cache=from a",
        "after the reload: the new release, with the application's cache intact; log:\n{}",
        s.log_contents()
    );
    assert_eq!(
        get(s.port, "/asset.txt").body,
        "asset b",
        "static files too"
    );
    s.stop_gracefully();
}

/// The same deploy in worker mode, where it was not merely stale but mixed: the app
/// boots from a path that was never resolved (new release) while static files came from
/// the resolved root (old release) — new HTML, old assets. Askr-51, reproduced.
#[test]
fn a_symlink_swap_deploy_in_worker_mode_is_not_half_new() {
    let dir = unique_dir("symlink-worker");
    for name in ["a", "b"] {
        let r = dir.join("app/releases").join(name);
        std::fs::create_dir_all(r.join("public")).unwrap();
        std::fs::write(r.join("public/index.php"), "<?php\n").unwrap();
        std::fs::write(r.join("public/asset.txt"), format!("asset {name}")).unwrap();
        std::fs::write(
            r.join("worker.php"),
            format!(
                "<?php\nwhile (askr_handle_request(function (array $r): int {{ echo 'release {name}'; return 200; }})) {{}}\n"
            ),
        )
        .unwrap();
    }
    let current = dir.join("app/current");
    std::os::unix::fs::symlink(dir.join("app/releases/a"), &current).unwrap();
    let mut s = Server::start_in(
        dir.clone(),
        &[],
        r#"
[server]
listen = "127.0.0.1:{PORT}"
root = "{ROOT}/current/public"
workers = "2"
[worker]
script = "{ROOT}/current/worker.php"
[admin]
listen = "127.0.0.1:{ADMIN}"
"#,
    );
    s.wait_admin();
    assert_eq!(get(s.port, "/").body, "release a");
    let before = s.worker_pids();
    let next = dir.join("app/current.next");
    std::os::unix::fs::symlink(dir.join("app/releases/b"), &next).unwrap();
    std::fs::rename(&next, &current).unwrap();
    s.signal(libc::SIGHUP);
    // A reload rolls one worker at a time, with a pause between, so "release b" from one
    // request only means the first worker has rolled. Wait for the whole fleet: no worker
    // from before the reload left.
    let deadline = Instant::now() + Duration::from_secs(30);
    while Instant::now() < deadline && s.worker_pids().iter().any(|p| before.contains(p)) {
        std::thread::sleep(Duration::from_millis(100));
    }
    assert_eq!(
        (get(s.port, "/").body, get(s.port, "/asset.txt").body),
        ("release b".to_string(), "asset b".to_string()),
        "PHP and static files from the same release; log:\n{}",
        s.log_contents()
    );
    s.stop_gracefully();
}

/// A stop drains requests, not connections: an idle keep-alive connection — HTTP/1.1 or
/// HTTP/2 — is closed at once, an SSE stream is ended (its client reconnects), and a
/// request in flight still gets its whole answer.
///
/// Until 1.8.7 a draining worker waited for every open connection to end, and nothing
/// asked an idle one to. Behind nginx or a load balancer there always is one, so every
/// stop, reload and recycle sat out the full 10-second drain deadline, and a request
/// still running at the deadline was cut off with the rest. Measured with four workers
/// and 32 idle keep-alive connections: a reload took 15.8 s, and 2.2 s with the fix.
#[test]
fn a_stop_closes_idle_connections_at_once_and_finishes_requests_in_flight() {
    let dir = unique_dir("drain");
    let app = r#"<?php
if ($_SERVER['REQUEST_URI'] === '/slow') { usleep(1500000); echo 'slow done'; exit; }
echo 'ok';
"#;
    let config = r#"
[server]
listen = "127.0.0.1:{PORT}"
root = "{ROOT}"
workers = "1"
"#;
    let mut s = Server::start_in(dir, &[("index.php", app)], config);

    // An idle HTTP/1.1 keep-alive connection: one request answered, the socket kept.
    let mut h1 = TcpStream::connect(("127.0.0.1", s.port)).unwrap();
    h1.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    write!(h1, "GET / HTTP/1.1\r\nHost: localhost\r\n\r\n").unwrap();
    let mut buf = [0u8; 4096];
    let n = h1.read(&mut buf).unwrap();
    assert!(
        String::from_utf8_lossy(&buf[..n]).starts_with("HTTP/1.1 200"),
        "{}",
        String::from_utf8_lossy(&buf[..n])
    );
    // An idle HTTP/2 connection, from a client that does what every real one does:
    // acknowledges the server's SETTINGS and PINGs. (HTTP/2's graceful close sends a PING
    // and waits for its ACK before the final GOAWAY.) It reports the frame types it saw.
    let h2 = idle_h2_client(s.port);
    // An SSE stream, which never ends by itself.
    let mut sse = TcpStream::connect(("127.0.0.1", s.port)).unwrap();
    sse.set_read_timeout(Some(Duration::from_secs(15))).unwrap();
    write!(
        sse,
        "GET /askr/events?channel=news HTTP/1.1\r\nHost: localhost\r\n\r\n"
    )
    .unwrap();
    let n = sse.read(&mut buf).unwrap();
    assert!(
        String::from_utf8_lossy(&buf[..n]).contains("text/event-stream"),
        "{}",
        String::from_utf8_lossy(&buf[..n])
    );
    // A request in flight when the stop arrives.
    let port = s.port;
    let slow = std::thread::spawn(move || {
        request_timed(port, "GET", "/slow", &[], "", Duration::from_secs(15))
    });
    std::thread::sleep(Duration::from_millis(500));

    let t = Instant::now();
    s.stop_gracefully();
    let took = t.elapsed();
    let slow = slow.join().unwrap();
    assert_eq!(
        (slow.status, slow.body.trim()),
        (200, "slow done"),
        "the request in flight finishes"
    );
    assert!(
        took < Duration::from_secs(5),
        "open connections held the stop for {took:?} (the drain deadline is 10 s)"
    );
    // The idle connections were closed by the server, not left to time out.
    h1.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
    assert!(
        matches!(h1.read(&mut buf), Ok(0)),
        "HTTP/1.1 connection closed"
    );
    let mut rest = Vec::new();
    sse.set_read_timeout(Some(Duration::from_secs(1))).unwrap();
    assert!(sse.read_to_end(&mut rest).is_ok(), "the SSE stream ended");
    assert!(
        String::from_utf8_lossy(&rest).ends_with("0\r\n\r\n"),
        "it ended cleanly, with the last chunk, not cut off: {:?}",
        String::from_utf8_lossy(&rest)
    );
    let frames = h2.join().unwrap();
    assert!(
        frames.contains(&0x7),
        "HTTP/2 was told to go away (GOAWAY): frame types {frames:?}"
    );
}

/// An HTTP/2 (prior knowledge) client that opens a connection and sends nothing more,
/// acknowledging the server's SETTINGS and PINGs as any real client does. Returns, once
/// the server closes the connection, the type of every frame it received.
fn idle_h2_client(port: u16) -> std::thread::JoinHandle<Vec<u8>> {
    let mut c = TcpStream::connect(("127.0.0.1", port)).unwrap();
    c.write_all(b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n\x00\x00\x00\x04\x00\x00\x00\x00\x00")
        .unwrap();
    c.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
    std::thread::spawn(move || {
        let (mut seen, mut head) = (Vec::new(), [0u8; 9]);
        while c.read_exact(&mut head).is_ok() {
            let len = u32::from_be_bytes([0, head[0], head[1], head[2]]) as usize;
            let (kind, ack) = (head[3], head[4] & 1 == 1);
            let mut payload = vec![0u8; len];
            if c.read_exact(&mut payload).is_err() {
                break;
            }
            seen.push(kind);
            let reply: Option<Vec<u8>> = match (kind, ack) {
                (0x4, false) => Some(vec![0, 0, 0, 0x4, 1, 0, 0, 0, 0]),
                (0x6, false) => Some([&[0, 0, 8, 0x6, 1, 0, 0, 0, 0][..], &payload].concat()),
                _ => None,
            };
            if let Some(r) = reply {
                let _ = c.write_all(&r);
            }
        }
        seen
    })
}

/// Every worker still hears SIGTERM after reloads with a busy admin plane — so a reload
/// rolls the whole fleet and a stop stops.
///
/// Two things a worker forked from the busy master inherited broke this:
///
/// - the master's tokio signal pipe (the admin plane's runtime), so a SIGTERM's wake-up
///   could be read by another process and the worker never drained — the next reload
///   left it on the old code, and a stop hung (`stop_gracefully` panics after 30 s).
///   With workers on tokio's signal handling this test failed six runs in six. See
///   `term.rs`, whose own test shows the mechanism deterministically;
/// - the pipe of a `ps` the admin plane was running for `/api/status`, so the admin
///   plane waited for an end-of-file that the worker held: it stopped answering until
///   that worker restarted. With RSS read through `ps` this test failed five in five.
#[test]
fn every_worker_hears_sigterm_after_reloads_with_a_busy_admin_plane() {
    let s = Server::start(
        "sigterm",
        &[
            ("index.php", "<?php\n"),
            (
                "worker.php",
                "<?php\nwhile (askr_handle_request(function (array $r): int { echo 'ok'; return 200; })) {}\n",
            ),
        ],
        r#"
[server]
listen = "127.0.0.1:{PORT}"
root = "{ROOT}"
workers = "4"
[worker]
script = "{ROOT}/worker.php"
[admin]
listen = "127.0.0.1:{ADMIN}"
"#,
    );
    s.wait_admin();
    for round in 0..3 {
        let before = s.worker_pids();
        s.signal(libc::SIGHUP);
        // The whole fleet rolls — every pre-reload worker gone — while the admin plane is
        // asked for status throughout, as a dashboard would.
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let now = s.worker_pids();
            if now.len() == 4 && !now.iter().any(|p| before.contains(p)) {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "reload {round}: workers {before:?} never all rolled (now {now:?}); log:\n{}",
                s.log_contents()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(get(s.port, "/").body, "ok");
    }
    // And a stop stops: this panics if the master is still waiting after 30 s.
    let mut s = s;
    s.stop_gracefully();
}

/// An `app_id` names the application wherever it lives: two servers with different
/// docroots and the same id file their data under the same application, and a server
/// without one under its docroot's. Read off `/api/status`, which reports the
/// application each queued job belongs to — so this is the id reaching the request path,
/// not a unit of `ns` in isolation.
#[test]
fn an_app_id_names_the_application_wherever_it_lives() {
    let app_of = |name: &str, app_id: Option<&str>| -> String {
        let s = Server::start(
            name,
            &[("index.php", "<?php askr_queue_push('mail', 'job', 0); echo 'queued';")],
            &format!(
                "[server]\nlisten = \"127.0.0.1:{{PORT}}\"\nroot = \"{{ROOT}}\"\nworkers = \"1\"\n{}\
                 [admin]\nlisten = \"127.0.0.1:{{ADMIN}}\"\n[queue]\nslots = 16\n",
                app_id.map(|id| format!("app_id = \"{id}\"\n")).unwrap_or_default()
            ),
        );
        s.wait_admin();
        assert_eq!(get(s.port, "/").body, "queued");
        let status: serde_json::Value = serde_json::from_str(&s.admin_status()).unwrap();
        let q = status["queues"]
            .as_array()
            .unwrap()
            .iter()
            .find(|q| q["queue"] == "mail")
            .unwrap_or_else(|| panic!("no mail queue in {status:#}"))
            .clone();
        q["app"].as_str().expect("an application").to_string()
    };
    let one = app_of("appid-one", Some("shop"));
    let two = app_of("appid-two", Some("shop"));
    let other = app_of("appid-other", Some("blog"));
    let unnamed = app_of("appid-none", None);
    assert_eq!(one, two, "the same name in two places is one application");
    assert_ne!(one, other);
    assert_ne!(one, unnamed, "without a name, the docroot names it");
}

/// `askr why` through a real server: the CLI asks the admin plane, the admin plane sends
/// the request through the listener, and a worker reports its decisions — cacheable or
/// not and why, MISS then HIT, stored or not and why, and which address it believed.
#[test]
fn askr_why_explains_what_the_server_decided() {
    let app = r#"<?php
header('Content-Type: text/plain');
$uri = strtok($_SERVER['REQUEST_URI'] ?? '/', '?');
if ($uri === '/headers') {
    echo json_encode(array_keys(array_filter($_SERVER, fn($k) => str_starts_with($k, 'HTTP_'), ARRAY_FILTER_USE_KEY)));
    exit;
}
if ($uri === '/nocache') { echo "nocache"; exit; }
header('Askr-Cache: 300, tags=posts');
setcookie('laravel_session', 'abc');
echo $uri;
"#;
    let s = Server::start(
        "why",
        &[("index.php", app)],
        r#"
[server]
listen = "127.0.0.1:{PORT}"
root = "{ROOT}"
workers = "2"
trusted_proxies = ["10.0.0.0/8"]
[admin]
listen = "127.0.0.1:{ADMIN}"
[cache]
response_slots = 64
ignore_cookies = ["_ga"]
"#,
    );
    s.wait_admin();
    let why = |args: &[&str]| -> serde_json::Value {
        let out = Command::new(env!("CARGO_BIN_EXE_askr"))
            .arg("why")
            .args(args)
            .args(["--admin", &format!("127.0.0.1:{}", s.admin), "--json"])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "askr why {args:?}: {}\n{}",
            String::from_utf8_lossy(&out.stderr),
            s.log_contents()
        );
        serde_json::from_slice(&out.stdout).unwrap()
    };
    let step = |r: &serde_json::Value, stage: &str| -> (String, String) {
        let st = r["steps"]
            .as_array()
            .unwrap()
            .iter()
            .find(|x| x["stage"] == stage)
            .unwrap_or_else(|| panic!("no {stage} step in {r:#}"));
        (
            st["outcome"].as_str().unwrap().to_string(),
            st["why"].as_str().unwrap_or("").to_string(),
        )
    };

    let first = why(&["/page"]);
    assert_eq!(first["status"], 200);
    assert!(
        step(&first, "cache")
            .0
            .starts_with("cacheable as GET http://localhost/page"),
        "{first:#}"
    );
    assert_eq!(step(&first, "lookup").0, "MISS");
    let (stored, stored_why) = step(&first, "store");
    assert!(stored.starts_with("stored for 300s, 1 tag(s)"), "{first:#}");
    assert!(
        stored_why.contains("Askr-Cache header") && stored_why.contains("Set-Cookie"),
        "{first:#}"
    );
    assert_eq!(step(&first, "client").0, "127.0.0.1");

    let second = why(&["/page"]);
    assert_eq!(step(&second, "lookup").0, "HIT", "{second:#}");
    assert_eq!(second["cache"], "HIT");

    let refused = why(&["/nocache"]);
    assert!(
        step(&refused, "store").1.contains("no Askr-Cache header"),
        "{refused:#}"
    );

    // A returning visitor: the session cookie makes the request personal; `_ga` does not.
    let visitor = why(&["/page", "-H", "Cookie: _ga=1; laravel_session=abc"]);
    let (c, c_why) = step(&visitor, "cache");
    assert_eq!(c, "not cacheable", "{visitor:#}");
    assert!(
        c_why.contains("`laravel_session`") && !c_why.contains("`_ga`"),
        "{visitor:#}"
    );

    // Explained as the load balancer, X-Forwarded-For is believed; as itself, it is not.
    let via_lb = why(&[
        "/nocache",
        "--peer",
        "10.0.0.4",
        "-H",
        "X-Forwarded-For: 203.0.113.9",
    ]);
    assert_eq!(step(&via_lb, "client").0, "203.0.113.9", "{via_lb:#}");
    let direct = why(&["/nocache", "-H", "X-Forwarded-For: 203.0.113.9"]);
    let (ip, ip_why) = step(&direct, "client");
    assert_eq!(ip, "127.0.0.1");
    assert!(ip_why.contains("not in trusted_proxies"), "{direct:#}");

    // The trace is the prober's alone: a cached copy never carries it, and a guess at
    // the header from outside neither explains anything nor reaches PHP.
    // (`get` sends Host 127.0.0.1:port — another key than the probe's `localhost`.)
    let stored = get(s.port, "/page");
    let hit = get(s.port, "/page");
    assert_eq!((stored.cache_state(), hit.cache_state()), ("MISS", "HIT"));
    assert!(hit.header("askr-explain-trace").is_none());
    let guess = request(
        s.port,
        "GET",
        "/headers",
        &[
            ("Askr-Explain", "00112233"),
            ("Askr-Explain-Peer", "10.0.0.4"),
        ],
    );
    assert!(guess.header("askr-explain-trace").is_none());
    assert!(
        !guess.body.contains("ASKR_EXPLAIN"),
        "PHP saw {}",
        guess.body
    );

    // And the human form says the same thing in words.
    let out = Command::new(env!("CARGO_BIN_EXE_askr"))
        .args([
            "why",
            "/nocache",
            "--admin",
            &format!("127.0.0.1:{}", s.admin),
        ])
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        text.starts_with("GET http://localhost/nocache  →  200 (MISS)"),
        "{text}"
    );
    assert!(
        text.contains("store") && text.contains("not stored"),
        "{text}"
    );
}

/// `askr top` through a real server: requests to `/products/1`, `/products/2` and so on
/// are one route, its PHP time is attributed to it across both workers, a static file
/// costs no PHP, and a cached page's hits are counted as hits.
#[test]
fn askr_top_attributes_cost_to_route_shapes_across_the_fleet() {
    let app = r#"<?php
$uri = strtok($_SERVER['REQUEST_URI'] ?? '/', '?');
if (str_starts_with($uri, '/products/')) { usleep(30000); echo 'product'; exit; }
if ($uri === '/page') { header('Askr-Cache: 300'); echo 'page'; exit; }
echo 'cheap';
"#;
    let s = Server::start(
        "top",
        &[("index.php", app), ("style.css", "body{}")],
        r#"
[server]
listen = "127.0.0.1:{PORT}"
root = "{ROOT}"
workers = "2"
[admin]
listen = "127.0.0.1:{ADMIN}"
[cache]
response_slots = 64
"#,
    );
    s.wait_admin();
    for id in [1, 2, 3] {
        assert_eq!(get(s.port, &format!("/products/{id}")).body, "product");
    }
    for _ in 0..4 {
        get(s.port, "/cheap");
    }
    get(s.port, "/style.css");
    for _ in 0..3 {
        get(s.port, "/page");
    }

    let out = Command::new(env!("CARGO_BIN_EXE_askr"))
        .args([
            "top",
            "--once",
            "--json",
            "--admin",
            &format!("127.0.0.1:{}", s.admin),
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let doc: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let routes = doc["routes"].as_array().unwrap();
    let find = |name: &str| {
        routes
            .iter()
            .find(|r| r["route"] == name)
            .unwrap_or_else(|| panic!("no {name} in {doc:#}"))
    };
    let products = find("GET /products/*");
    assert_eq!(products["requests"], 3, "three ids, one route");
    assert!(products["php_us"].as_u64().unwrap() >= 90_000, "{products}");
    assert_eq!(
        routes[0]["route"], "GET /products/*",
        "the costliest PHP first"
    );
    assert_eq!(find("GET /cheap")["requests"], 4);
    let css = find("GET /style.css");
    assert_eq!(
        (css["requests"].as_u64(), css["php_us"].as_u64()),
        (Some(1), Some(0))
    );
    let page = find("GET /page");
    assert_eq!(
        (page["hits"].as_u64(), page["misses"].as_u64()),
        (Some(2), Some(1))
    );

    // And the table says the same in words.
    let out = Command::new(env!("CARGO_BIN_EXE_askr"))
        .args([
            "top",
            "--once",
            "--admin",
            &format!("127.0.0.1:{}", s.admin),
        ])
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    let first_row = text.lines().nth(3).unwrap_or("");
    assert!(first_row.starts_with("GET /products/*"), "{text}");
}

/// Production state-bleed detection: with `paranoid_sample`, the real detector
/// (`examples/askr-paranoid.php`) checks one request in N and reports what keeps growing
/// to `/api/status` — and not what grows for a while and stops, which is what lazily
/// resolved services and caches filled on first use look like.
#[test]
fn sampled_state_bleed_reaches_the_status_document() {
    let detector =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/askr-paranoid.php");
    let dir = unique_dir("bleed");
    std::fs::create_dir_all(dir.join("app/src")).unwrap();
    std::fs::write(
        dir.join("app/src/Classes.php"),
        "<?php
class Leaky { public static array $seen = []; }
class Lazy { public static array $cache = []; }
class Clean { public static int $booted = 0; }
",
    )
    .unwrap();
    std::fs::write(
        dir.join("app/worker.php"),
        format!(
            r#"<?php
require __DIR__ . '/src/Classes.php';
require '{}';
$p = new AskrParanoid(__DIR__, null, sample: (int) getenv('ASKR_PARANOID_SAMPLE'));
$p->baseline();
$n = 0;
while (askr_handle_request(function (array $r): int {{
    Leaky::$seen[] = 1;                                   // grows on every request
    if (count(Lazy::$cache) < 5) {{ Lazy::$cache[] = 1; }} // grows, then levels off
    Clean::$booted = 1;
    echo 'ok';
    return 200;
}})) {{
    $p->check(++$n);
}}
"#,
            detector.display()
        ),
    )
    .unwrap();
    let s = Server::start_in(
        dir,
        &[("index.php", "<?php\n")],
        r#"
[server]
listen = "127.0.0.1:{PORT}"
root = "{ROOT}"
workers = "1"
[worker]
script = "{ROOT}/worker.php"
paranoid_sample = 2
[admin]
listen = "127.0.0.1:{ADMIN}"
"#,
    );
    s.wait_admin();
    for _ in 0..24 {
        assert_eq!(get(s.port, "/").body, "ok");
    }
    let status: serde_json::Value = serde_json::from_str(&s.admin_status()).unwrap();
    let leaks = status["state_bleed"]
        .as_array()
        .expect("a state_bleed list");
    let keys: Vec<&str> = leaks.iter().filter_map(|l| l["key"].as_str()).collect();
    assert!(
        keys.contains(&"Leaky::$seen"),
        "the leak is reported: {status:#}\n{}",
        s.log_contents()
    );
    assert!(
        !keys.contains(&"Lazy::$cache"),
        "growth that levels off is not: {keys:?}"
    );
    assert!(!keys.iter().any(|k| k.starts_with("Clean")), "{keys:?}");
    let leak = leaks.iter().find(|l| l["key"] == "Leaky::$seen").unwrap();
    assert!(leak["to"].as_str().unwrap().starts_with("array:"), "{leak}");
    assert!(
        s.log_has("state bleed: this keeps growing"),
        "and it is in the log"
    );
}

/// A worker-mode app whose behaviour is fixed at boot: workers booted before `broken`
/// exists keep serving every page; a worker booted after it fails `/b`. That is a deploy
/// as worker mode sees it — the old fleet keeps the old code in memory.
fn verify_app(dir: &std::path::Path) {
    std::fs::create_dir_all(dir.join("app")).unwrap();
    std::fs::write(dir.join("app/index.php"), "<?php\n").unwrap();
    std::fs::write(
        dir.join("app/worker.php"),
        r#"<?php
$broken = file_exists(__DIR__ . '/broken');
while (askr_handle_request(function (array $r) use ($broken): int {
    $path = strtok($r['uri'], '?');
    if ($broken && $path === '/b') { http_response_code(500); echo 'fatal'; return 500; }
    echo 'page ' . $path;
    return 200;
})) {}
"#,
    )
    .unwrap();
}

const VERIFY_CONFIG: &str = r#"
[server]
listen = "127.0.0.1:{PORT}"
root = "{ROOT}"
workers = "2"
[worker]
script = "{ROOT}/worker.php"
[admin]
listen = "127.0.0.1:{ADMIN}"
[reload]
canary = true
canary_window = 1
canary_min_requests = 1000
verify = true
verify_timeout = 30
"#;

fn wait_rollout(s: &Server, want: &[&str]) -> serde_json::Value {
    let deadline = Instant::now() + Duration::from_secs(45);
    loop {
        let st: serde_json::Value = serde_json::from_str(&s.admin_status()).unwrap();
        let r = st["rollout"].as_str().unwrap_or("").to_string();
        if want.contains(&r.as_str()) || Instant::now() > deadline {
            return st;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
}

/// A verified reload aborts a deploy that breaks a page the old code served — a page the
/// canary's own live traffic never touched, because the window is quiet.
#[test]
fn a_verified_reload_stops_a_deploy_that_breaks_a_page() {
    let dir = unique_dir("verify-bad");
    verify_app(&dir);
    let s = Server::start_in(dir.clone(), &[], VERIFY_CONFIG);
    s.wait_admin();
    for p in ["/a", "/b", "/c?x=1"] {
        assert_eq!(
            get(s.port, p).body,
            format!("page {}", p.split('?').next().unwrap())
        );
    }
    std::fs::write(dir.join("app/broken"), "1").unwrap();
    s.signal(libc::SIGHUP);
    let st = wait_rollout(&s, &["aborted", "ok", "inconclusive"]);
    assert_eq!(st["rollout"], "aborted", "{st:#}\n{}", s.log_contents());
    let v = &st["verify"];
    assert_eq!(v["state"], "done", "{v:#}");
    assert_eq!(v["regressed"], 1, "{v:#}");
    let reg = &v["regressions"][0];
    assert!(reg["url"].as_str().unwrap().ends_with("/b"), "{reg}");
    assert_eq!(
        (reg["before"].as_u64(), reg["after"].as_u64()),
        (Some(200), Some(500))
    );
    assert!(
        s.log_has("answered 200 before the deploy and 500 now"),
        "{}",
        s.log_contents()
    );
    // The old worker still serves the working page.
    assert_eq!(get(s.port, "/b").body, "page /b");
}

/// And a healthy deploy rolls on the strength of the replay, where the quiet window alone
/// would have said "inconclusive".
#[test]
fn a_verified_reload_rolls_a_healthy_deploy_on_the_replay_s_evidence() {
    let dir = unique_dir("verify-ok");
    verify_app(&dir);
    let s = Server::start_in(dir, &[], VERIFY_CONFIG);
    s.wait_admin();
    for p in ["/a", "/b", "/c"] {
        get(s.port, p);
    }
    s.signal(libc::SIGHUP);
    let st = wait_rollout(&s, &["aborted", "ok", "inconclusive"]);
    assert_eq!(st["rollout"], "ok", "{st:#}\n{}", s.log_contents());
    // Three pages here, and `/` from the harness's readiness check.
    assert!(st["verify"]["replayed"].as_u64().unwrap() >= 3, "{st:#}");
    assert_eq!(st["verify"]["regressed"], 0);
    assert!(
        s.log_has("replayed requests without a regression"),
        "{}",
        s.log_contents()
    );
}

/// The bug: the cache key used the raw `Host` header (with port) while routing used
/// a normalised one, so `PURGE` could never match anything.
#[test]
fn purge_invalidates_one_url_and_ban_takes_a_glob() {
    let s = Server::start(
        "purge",
        &[("index.php", TOKEN_APP)],
        r#"
[server]
listen = "127.0.0.1:{PORT}"
root = "{ROOT}"
workers = "2"
[cache]
response_slots = 64
"#,
    );

    // Warm four URLs.
    for p in ["/posts/1", "/posts/12", "/cat/tech/rust", "/cat/food/pizza"] {
        get(s.port, p);
    }
    let keep = get(s.port, "/posts/12");
    assert_eq!(keep.cache_state(), "HIT");

    let purge = request(s.port, "PURGE", "/posts/1", &[]);
    assert_eq!(purge.status, 200, "PURGE from loopback is allowed");
    assert!(
        purge.body.contains("\"purged\":1"),
        "PURGE should report what it dropped, got {:?}",
        purge.body
    );
    assert_eq!(get(s.port, "/posts/1").cache_state(), "MISS");
    assert_eq!(
        get(s.port, "/posts/12").cache_state(),
        "HIT",
        "purging /posts/1 must not touch /posts/12"
    );

    let ban = request(s.port, "BAN", "/", &[("X-Ban-Url", "/cat/tech/*")]);
    assert_eq!(ban.status, 200);
    assert!(ban.body.contains("\"banned\":1"), "got {:?}", ban.body);
    assert_eq!(get(s.port, "/cat/tech/rust").cache_state(), "MISS");
    assert_eq!(
        get(s.port, "/cat/food/pizza").cache_state(),
        "HIT",
        "a glob must not reach outside itself"
    );

    // A regex-shaped pattern is refused loudly rather than matching nothing.
    let bad = request(s.port, "BAN", "/", &[("X-Ban-Url", "^/cat/.*")]);
    assert_eq!(bad.status, 400);
}

/// The bug class from 1.0.1/1.1.0: static serving handed out PHP sources and
/// dotfiles. This is the regression net for both.
#[test]
fn static_serving_never_leaks_sources_or_dotfiles() {
    let s = Server::start(
        "leak",
        &[
            ("index.php", "<?php echo \"app-ran\";"),
            (".env", "APP_KEY=base64:SECRET\nDB_PASSWORD=hunter2\n"),
            ("index.php.bak", "SECRET-BACKUP"),
            ("config.php~", "SECRET-TILDE"),
            (".git/config", "[core]\n"),
            (".well-known/security.txt", "contact: mailto:x@example.com"),
            ("build/app.js", "console.log(1)"),
        ],
        r#"
[server]
listen = "127.0.0.1:{PORT}"
root = "{ROOT}"
workers = "1"
"#,
    );

    for path in [
        "/.env",
        "/index.php",
        "/index.php.bak",
        "/config.php~",
        "/.git/config",
    ] {
        let r = get(s.port, path);
        assert!(
            !r.body.contains("SECRET") && !r.body.contains("APP_KEY") && !r.body.contains("[core]"),
            "{path} leaked: {:?}",
            r.body
        );
        assert!(
            r.body.contains("app-ran"),
            "{path} should fall through to the app, got {:?}",
            r.body
        );
    }

    // Legitimate files are still served.
    assert!(get(s.port, "/.well-known/security.txt")
        .body
        .contains("contact"));
    assert!(get(s.port, "/build/app.js").body.contains("console.log"));
}

/// The bug: the limit has to hold across the whole fleet. A per-process counter
/// would let 4 workers serve 4× the configured limit.
#[test]
fn rate_limit_holds_across_the_whole_fleet() {
    let s = Server::start(
        "ratelimit",
        &[("index.php", "<?php echo \"ok\";")],
        r#"
[server]
listen = "127.0.0.1:{PORT}"
root = "{ROOT}"
workers = "4"
[admin]
listen = "127.0.0.1:{ADMIN}"
[[ratelimit]]
path = "/login"
limit = 3
window = 60
"#,
    );

    let codes: Vec<u16> = (0..6).map(|_| get(s.port, "/login").status).collect();
    assert_eq!(
        codes,
        vec![200, 200, 200, 429, 429, 429],
        "3 per window means 3 in total, not 3 per worker"
    );

    let refused = get(s.port, "/login");
    assert!(
        refused.header("retry-after").is_some(),
        "a 429 must say when to come back"
    );
    assert_eq!(refused.header("x-ratelimit-limit"), Some("3"));

    // An unruled path is untouched.
    assert!((0..6).all(|_| get(s.port, "/").status == 200));

    // The counter lives in shared memory, so the master's /metrics must see it.
    // A process-local counter would report 0 here.
    let metrics = request(s.admin, "GET", "/metrics", &[]).body;
    let line = metrics
        .lines()
        .find(|l| l.starts_with("askr_ratelimit_blocked_total"))
        .unwrap_or("");
    let n: u64 = line
        .split_whitespace()
        .nth(1)
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    assert!(
        n >= 3,
        "master should see the fleet's refusals, got {line:?}"
    );
}

/// A rate limit must not be bypassable by inventing an `X-Forwarded-For`.
#[test]
fn forwarded_for_cannot_bypass_a_limit_without_trusted_proxies() {
    let s = Server::start(
        "xff",
        &[("index.php", "<?php echo \"ok\";")],
        r#"
[server]
listen = "127.0.0.1:{PORT}"
root = "{ROOT}"
workers = "2"
[[ratelimit]]
path = "/login"
limit = 3
window = 60
"#,
    );

    // Six requests, each claiming a different client address.
    let codes: Vec<u16> = (1..=6)
        .map(|i| {
            request(
                s.port,
                "GET",
                "/login",
                &[("X-Forwarded-For", &format!("9.9.9.{i}"))],
            )
            .status
        })
        .collect();
    assert_eq!(
        codes,
        vec![200, 200, 200, 429, 429, 429],
        "with no trusted_proxies the header must be ignored entirely"
    );
}

/// ESI: the shell is cached *with its tags*, so it can be a HIT while a fragment
/// is rendered per request.
#[test]
fn esi_assembles_fragments_per_request() {
    let app = r#"<?php
$uri = strtok($_SERVER['REQUEST_URI'] ?? '/', '?');
if ($uri === '/_esi/cart') { echo "[cart " . bin2hex(random_bytes(4)) . "]"; exit; }
if ($uri === '/_esi/broken') { http_response_code(500); echo "nope"; exit; }
header('Askr-Cache: 300');
header('Askr-ESI: on');
header('Content-Type: text/html');
echo "shell=" . bin2hex(random_bytes(4)) . ' ';
echo '<esi:include src="/_esi/cart"/>';
echo '<esi:remove><p>fallback</p></esi:remove>';
echo '<esi:include src="/_esi/broken"/>';
echo '<esi:include src="http://169.254.169.254/latest/meta-data/"/>';
"#;
    let s = Server::start(
        "esi",
        &[("index.php", app)],
        r#"
[server]
listen = "127.0.0.1:{PORT}"
root = "{ROOT}"
workers = "2"
[cache]
response_slots = 64
"#,
    );

    let a = get(s.port, "/");
    let b = get(s.port, "/");
    assert_eq!(b.cache_state(), "HIT", "the shell should be cached");

    let shell = |body: &str| body.split_whitespace().next().unwrap().to_string();
    assert_eq!(
        shell(&a.body),
        shell(&b.body),
        "the cached shell must be identical"
    );
    let cart = |body: &str| {
        let i = body.find("[cart ").expect("cart fragment missing");
        body[i..body[i..].find(']').unwrap() + i].to_string()
    };
    assert_ne!(
        cart(&a.body),
        cart(&b.body),
        "the uncached fragment must be re-rendered per request"
    );

    assert!(
        !b.body.contains("fallback"),
        "<esi:remove> must be stripped"
    );
    assert!(!b.body.contains("nope"), "a failing fragment leaves a hole");
    assert!(
        !b.body.contains("esi:include"),
        "no tag should survive into the response"
    );
    assert!(
        !b.body.contains("169.254"),
        "an off-origin src must be refused, not fetched"
    );
}

/// `[[cache.rule]]`: policy without touching the app. The app here sets no
/// `Askr-Cache` header at all.
#[test]
fn cache_rules_apply_without_app_support() {
    let s = Server::start(
        "rules",
        &[(
            "index.php",
            "<?php echo ($_SERVER['REQUEST_URI'] ?? '/') . ' ' . bin2hex(random_bytes(4));",
        )],
        r#"
[server]
listen = "127.0.0.1:{PORT}"
root = "{ROOT}"
workers = "2"
[cache]
response_slots = 64
[[cache.rule]]
path = "/admin/*"
action = "pass"
[[cache.rule]]
path = "/*"
ttl = 300
"#,
    );

    let a = get(s.port, "/page");
    let b = get(s.port, "/page");
    assert_eq!(b.cache_state(), "HIT", "a rule TTL should cache the page");
    assert_eq!(a.body, b.body);

    let x = get(s.port, "/admin/users");
    let y = get(s.port, "/admin/users");
    assert_eq!(y.cache_state(), "PASS", "a pass rule must be visible");
    assert_ne!(x.body, y.body, "a passed path must never be cached");
}

/// Two things at once: the cache is restored after a restart, and — because
/// `stop_gracefully` waits for the master — that a graceful shutdown actually
/// completes. The shutdown deadlock that hid this feature's own dump would fail
/// here.
#[test]
fn cache_survives_a_graceful_restart() {
    let dir = unique_dir("persist");
    let state = dir.join("rcache.bin");
    let config = format!(
        r#"
[server]
listen = "127.0.0.1:{{PORT}}"
root = "{{ROOT}}"
workers = "2"
[cache]
response_slots = 64
persist = "{}"
"#,
        state.to_str().unwrap()
    );

    let mut s = Server::start_in(dir.clone(), &[("index.php", TOKEN_APP)], &config);
    let warm = get(s.port, "/page");
    assert_eq!(get(s.port, "/page").cache_state(), "HIT");
    s.stop_gracefully();
    assert!(
        state.is_file(),
        "a graceful shutdown should have written the cache; log:\n{}",
        s.log_contents()
    );

    let s2 = Server::start_in(dir, &[], &config);
    let after = get(s2.port, "/page");
    assert_eq!(
        after.cache_state(),
        "HIT",
        "the first request after a restart should be served from the restored cache"
    );
    assert_eq!(
        warm.body, after.body,
        "restored bytes must be identical to what was saved"
    );
}

/// A dump must not be restored on top of different code.
#[test]
fn a_changed_app_invalidates_the_saved_cache() {
    let dir = unique_dir("persist-changed");
    let state = dir.join("rcache.bin");
    let config = format!(
        r#"
[server]
listen = "127.0.0.1:{{PORT}}"
root = "{{ROOT}}"
workers = "1"
[cache]
response_slots = 64
persist = "{}"
"#,
        state.to_str().unwrap()
    );

    let mut s = Server::start_in(dir.clone(), &[("index.php", TOKEN_APP)], &config);
    get(s.port, "/page");
    s.stop_gracefully();
    assert!(state.is_file());

    // "Deploy": change the front controller.
    let changed = format!("{TOKEN_APP}\n// deployed\n");
    let s2 = Server::start_in(dir, &[("index.php", &changed)], &config);
    assert_eq!(
        get(s2.port, "/page").cache_state(),
        "MISS",
        "a cache saved before a deploy must not be served after it"
    );
}

/// Canary reload on a healthy deploy: the rollout completes and the fleet stays up.
///
/// One worker on purpose. With several workers the kernel decides which one serves a
/// request, so the canary may legitimately not reach `canary_min_requests` and the
/// verdict becomes `inconclusive` — correct behaviour, but not something a test can
/// assert against. With a single worker every request is the canary's.
#[test]
fn canary_rollout_completes_on_a_healthy_deploy() {
    let s = Server::start(
        "canary-ok",
        &[("index.php", "<?php echo \"ok\";")],
        r#"
[server]
listen = "127.0.0.1:{PORT}"
root = "{ROOT}"
workers = "1"
[admin]
listen = "127.0.0.1:{ADMIN}"
[reload]
canary = true
canary_window = 2
canary_min_requests = 3
"#,
    );

    s.signal(libc::SIGHUP);
    // Serve enough traffic for the gate to have something to judge.
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut ok = 0;
    while Instant::now() < deadline {
        if get(s.port, "/").status == 200 {
            ok += 1;
        }
        if s.admin_status().contains("\"rollout\":\"ok\"") {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(ok > 3, "the site must keep serving during a rollout");
    assert!(
        s.admin_status().contains("\"rollout\":\"ok\""),
        "a healthy canary should roll the fleet; status: {}, log:\n{}",
        s.admin_status(),
        s.log_contents()
    );
}

/// Canary reload on a broken deploy: the rollout aborts instead of spreading.
///
/// One worker is used so the canary is the only thing serving the new code, which
/// makes the comparison against the (idle) fleet deterministic.
#[test]
fn canary_rollout_aborts_on_a_broken_deploy() {
    let app = r#"<?php
if (file_exists(__DIR__ . '/broken')) { http_response_code(500); echo "broken"; exit; }
echo "ok";
"#;
    let s = Server::start(
        "canary-bad",
        &[("index.php", app)],
        r#"
[server]
listen = "127.0.0.1:{PORT}"
root = "{ROOT}"
workers = "1"
[admin]
listen = "127.0.0.1:{ADMIN}"
[reload]
canary = true
canary_window = 2
canary_min_requests = 3
canary_max_error_rate = 2.0
"#,
    );

    // "Deploy" a build that fails, then reload into it.
    std::fs::write(s.dir.join("app/broken"), "1").unwrap();
    s.signal(libc::SIGHUP);

    let deadline = Instant::now() + Duration::from_secs(25);
    while Instant::now() < deadline {
        let _ = get(s.port, "/");
        if s.admin_status().contains("\"rollout\":\"aborted\"") {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    assert!(
        s.admin_status().contains("\"rollout\":\"aborted\""),
        "a canary serving 5xx must abort the rollout; status: {}, log:\n{}",
        s.admin_status(),
        s.log_contents()
    );
    assert!(
        s.log_has("canary UNHEALTHY"),
        "the abort should be loud in the log:\n{}",
        s.log_contents()
    );
}

/// A canary with no traffic must not be reported as healthy. The rollout continues
/// (a deploy shouldn't be blocked by an absence of evidence) but says `inconclusive`,
/// because a silent pass is indistinguishable from a real one.
#[test]
fn canary_with_no_traffic_is_inconclusive_not_healthy() {
    let s = Server::start(
        "canary-quiet",
        &[("index.php", "<?php echo \"ok\";")],
        r#"
[server]
listen = "127.0.0.1:{PORT}"
root = "{ROOT}"
workers = "1"
[admin]
listen = "127.0.0.1:{ADMIN}"
[reload]
canary = true
canary_window = 2
canary_min_requests = 25
"#,
    );

    // Reload, then send far less traffic than the gate needs to judge.
    // Wait for the admin plane first: under load it binds late, and an empty response
    // matches neither "rolling" nor "idle" — so the poll below broke out instantly and
    // asserted against a rollout that had barely started. (Seen exactly once, with four
    // Docker builds running on the same machine.)
    s.wait_admin();
    s.signal(libc::SIGHUP);
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        let st = s.admin_status();
        if !st.is_empty()
            && !st.contains("\"rollout\":\"rolling\"")
            && !st.contains("\"rollout\":\"idle\"")
        {
            break;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    let status = s.admin_status();
    assert!(
        status.contains("\"rollout\":\"inconclusive\""),
        "a canary with no traffic must be inconclusive, not ok; status: {status}, log:\n{}",
        s.log_contents()
    );
    // And the site is still up: an inconclusive verdict rolls on rather than stalling.
    assert_eq!(get(s.port, "/").status, 200);
}

/// The cache oracle records real traffic and tells you what caching would buy — and,
/// crucially, refuses to recommend a page that isn't identical for every visitor.
#[test]
fn the_cache_oracle_separates_safe_pages_from_personalised_ones() {
    let app = r#"<?php
$uri = strtok($_SERVER['REQUEST_URI'] ?? '/', '?');
// Identical for everyone.
if ($uri === '/about') { echo "<h1>About us</h1>"; exit; }
// Looks cacheable, renders per visitor — the trap.
if ($uri === '/dashboard') { echo "user " . bin2hex(random_bytes(4)); exit; }
echo "home";
"#;
    let dir = unique_dir("oracle");
    let log = dir.join("traffic.jsonl");
    let config = format!(
        r#"
[server]
listen = "127.0.0.1:{{PORT}}"
root = "{{ROOT}}"
workers = "1"
traffic_log = "{}"
"#,
        log.to_str().unwrap()
    );
    let mut s = Server::start_in(dir, &[("index.php", app)], &config);

    for _ in 0..6 {
        assert_eq!(get(s.port, "/about").status, 200);
        assert_eq!(get(s.port, "/dashboard").status, 200);
    }
    s.stop_gracefully();

    let recorded = std::fs::read_to_string(&log).expect("traffic log should exist");
    assert!(
        recorded.lines().count() >= 12,
        "expected a line per PHP-served request, got {}",
        recorded.lines().count()
    );

    // Now the analysis, through the real subcommand.
    let out = Command::new(env!("CARGO_BIN_EXE_askr"))
        .args(["cache-report", log.to_str().unwrap()])
        .output()
        .expect("run cache-report");
    assert!(out.status.success(), "cache-report failed");
    let report = String::from_utf8_lossy(&out.stdout);

    let line = |needle: &str| {
        report
            .lines()
            .find(|l| l.contains(needle))
            .unwrap_or_else(|| panic!("no line for {needle} in:\n{report}"))
            .to_string()
    };
    assert!(
        line("/about").contains("identical for every visitor"),
        "a shared page should be recommended: {}",
        line("/about")
    );
    assert!(
        line("/dashboard").contains("unsafe"),
        "a per-visitor page must be flagged, not recommended: {}",
        line("/dashboard")
    );
    // And it must not appear in the config the operator is invited to paste.
    let paste = report
        .split("Suggested askr.toml")
        .nth(1)
        .unwrap_or("")
        .to_string();
    assert!(
        !paste.contains("/dashboard"),
        "an unsafe page leaked into the suggested config:\n{paste}"
    );
}

/// Virtual hosts route by `Host`, and one host's cache can't be served to another.
#[test]
fn virtual_hosts_are_isolated() {
    let dir = unique_dir("vhost");
    for site in ["a", "b"] {
        let d = dir.join(format!("site-{site}"));
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(
            d.join("index.php"),
            format!("<?php echo \"site-{site} \" . bin2hex(random_bytes(4));"),
        )
        .unwrap();
    }
    let config = format!(
        r#"
[server]
listen = "127.0.0.1:{{PORT}}"
root = "{}"

[[site]]
hosts = ["a.test"]
root = "{}"

[[site]]
hosts = ["b.test"]
root = "{}"
"#,
        dir.join("site-a").to_str().unwrap(),
        dir.join("site-a").to_str().unwrap(),
        dir.join("site-b").to_str().unwrap(),
    );
    // `start_in` writes into <dir>/app, which this test doesn't use as a root.
    let s = Server::start_in(dir, &[("index.php", "<?php echo 'unused';")], &config);

    let a = request(s.port, "GET", "/", &[("Host", "a.test")]);
    let b = request(s.port, "GET", "/", &[("Host", "b.test")]);
    assert!(a.body.contains("site-a"), "got {:?}", a.body);
    assert!(b.body.contains("site-b"), "got {:?}", b.body);
}

/// `HTTP_HOST` must reach the worker exactly once, and exactly as the client sent it.
///
/// 1.5.1 taught `build_request` to join repeated header fields (the HTTP/2 cookie fix),
/// and `HTTP_HOST` — already set from the effective host — was then joined with the
/// `Host:` header it was derived from: `works.example, works.example:443`. Symfony
/// treats a comma in the host as a `SuspiciousOperationException`, so
/// `Request::create()` threw and **every HTTP/1.x request to a Laravel or Symfony app
/// answered 400**. HTTP/2 was unaffected: hyper carries the authority in the URI
/// pseudo-header, so there is no `Host:` field to duplicate — which is why the one
/// deployment that hit this could work around it with `['version' => 2.0]`.
///
/// The whole e2e suite speaks real HTTP/1.1 over a socket and every test still passed,
/// because the worker scripts here echo a string and never look at the host. So this
/// one does what a framework does: it refuses a host it doesn't recognise. That is the
/// assertion the suite was missing, not the transport.
#[test]
fn the_host_reaches_the_worker_once_and_unmangled() {
    let dir = unique_dir("hosthdr");
    // Stand-in for Symfony's host validation: anything but a single clean authority
    // is a 400, exactly as `Request::create()` would treat it.
    let worker = r#"<?php
while (askr_handle_request(function (array $r): int {
    $host = $r['headers']['HTTP_HOST'] ?? '(missing)';
    $name = $r['headers']['SERVER_NAME'] ?? '(missing)';
    if (!preg_match('/^[a-zA-Z0-9.\-]+(:\d+)?$/', $host)) {
        http_response_code(400);
        echo "suspicious host: $host";
        return 400;
    }
    echo "host=$host name=$name";
    return 200;
})) {}
"#;
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("worker.php"), worker).unwrap();
    let config = format!(
        r#"
[server]
listen = "127.0.0.1:{{PORT}}"
root = "{{ROOT}}"
workers = "1"

[worker]
script = "{}"
"#,
        dir.join("worker.php").to_str().unwrap()
    );
    let s = Server::start_in(dir, &[("index.php", "<?php echo 'unused';")], &config);

    // With a port and without one: a client may send either, and neither may become
    // two HTTP_HOST values or one containing a comma.
    for host in ["askr.test:8080", "askr.test"] {
        let r = request(s.port, "GET", "/up", &[("Host", host)]);
        assert_eq!(
            r.status,
            200,
            "Host: {host} answered {} — {:?}; log:\n{}",
            r.status,
            r.body,
            s.log_contents()
        );
        let name = host.split(':').next().unwrap();
        assert_eq!(
            r.body.trim(),
            format!("host={host} name={name}"),
            "HTTP_HOST must be the authority as sent, and SERVER_NAME the same without \
             the port"
        );
    }
}

/// PHP diagnostics must reach the operator's log, never the visitor's browser.
///
/// Askr's built-in defaults were `display_errors=1` + `log_errors=0`, so a notice was
/// written into the response body — absolute filesystem paths and all — and nowhere
/// else. The published 1.4.0 image demonstrably served
/// `Deprecated: … in /app/vendor/laravel/framework/config/database.php` to anyone who
/// asked for the homepage, in both worker and per-request mode, because a framework
/// masks this only once its own error handler is installed and config files are parsed
/// before that. In worker mode the output also preceded the headers and corrupted the
/// response entirely.
#[test]
fn php_diagnostics_are_logged_not_served() {
    let dir = unique_dir("diagnostics");
    let app = "<?php trigger_error('path /etc/askr/secret.php', E_USER_DEPRECATED); echo 'OK';";
    let config = r#"
[server]
listen = "127.0.0.1:{PORT}"
root = "{ROOT}"
"#;
    let s = Server::start_in(dir, &[("index.php", app)], config);

    let r = get(s.port, "/");
    assert_eq!(r.status, 200, "log:\n{}", s.log_contents());

    // The visitor sees the page and nothing about our filesystem.
    assert_eq!(r.body.trim(), "OK", "diagnostics leaked into the response");
    assert!(
        !r.body.contains("Deprecated") && !r.body.contains("secret.php"),
        "diagnostics leaked into the response: {:?}",
        r.body
    );

    // The operator sees the diagnostic. Suppressing it in the body is only correct if
    // it lands somewhere — silently dropping it would trade one failure for another.
    assert!(
        s.log_has("secret.php"),
        "diagnostic reached neither the body nor the log:\n{}",
        s.log_contents()
    );
}

/// A container healthcheck must not need a credential.
///
/// The image polled `/api/status`, which returns PIDs and memory figures and is therefore
/// gated by `ASKR_ADMIN_TOKEN` — so switching that token on made Docker report a healthy
/// container as unhealthy and restart it. `/healthz` is open by design; everything else on
/// the admin plane is now denied by default, so an endpoint added later is protected
/// without anyone remembering to protect it.
#[test]
fn healthz_needs_no_token_while_the_rest_of_the_admin_plane_does() {
    let dir = unique_dir("healthz");
    let config = r#"
[server]
listen = "127.0.0.1:{PORT}"
root = "{ROOT}"
[admin]
listen = "127.0.0.1:{ADMIN}"
"#;
    let s = Server::start_in_with_env(
        dir,
        &[("index.php", "<?php echo 'ok';")],
        config,
        &[("ASKR_ADMIN_TOKEN", "s3cret")],
    );

    s.wait_admin();

    let health = get(s.admin, "/healthz");
    assert_eq!(
        health.status,
        200,
        "healthz must answer without a token; log:\n{}",
        s.log_contents()
    );
    assert_eq!(health.body.trim(), "ok");

    let status = get(s.admin, "/api/status");
    assert_eq!(
        status.status, 401,
        "status must be gated, got {:?}",
        status.body
    );

    let metrics = get(s.admin, "/metrics");
    assert_eq!(metrics.status, 401, "metrics must be gated");

    // Deny by default: a path nobody has whitelisted is refused, not served.
    let future = get(s.admin, "/api/something-added-later");
    assert_eq!(
        future.status, 401,
        "unknown admin paths must be denied, not 404'd"
    );

    // With the token, the gated endpoints work — the gate isn't just breaking things.
    let authed = request(
        s.admin,
        "GET",
        "/api/status",
        &[("Authorization", "Bearer s3cret")],
    );
    assert_eq!(
        authed.status, 200,
        "token should open it: {:?}",
        authed.body
    );
}

/// Worker mode must hand the raw request body *and* its content type to the worker
/// script, because that's the only way a urlencoded form post can be reconstructed.
///
/// Askr parses multipart bodies itself (it has to, to stream files to disk) but passes
/// `application/x-www-form-urlencoded` through untouched — and Symfony's
/// `Request::create()` fills the POST bag from its `$parameters` argument only, never
/// from the body. `examples/laravel-worker.php` therefore has to parse it, and it didn't:
/// every classic HTML form post in a Laravel app lost its fields, which surfaced as a 419
/// on submit because `_token` was missing. Found against a real Laravel 13 app.
///
/// This pins the contract the fix depends on. It runs in per-request mode, where the same
/// data reaches PHP as `$_SERVER` + `php://input`, so it needs no Laravel.
#[test]
fn a_urlencoded_post_body_reaches_php_intact_with_its_content_type() {
    let dir = unique_dir("urlencoded");
    let app = r#"<?php
$raw = file_get_contents('php://input');
$type = $_SERVER['CONTENT_TYPE'] ?? '(none)';
parse_str($raw, $parsed);
echo "type=$type|raw=$raw|token=" . ($parsed['_token'] ?? '(missing)');
"#;
    let config = r#"
[server]
listen = "127.0.0.1:{PORT}"
root = "{ROOT}"
"#;
    let s = Server::start_in(dir, &[("index.php", app)], config);

    let r = request_with_body(
        s.port,
        "POST",
        "/",
        &[("Content-Type", "application/x-www-form-urlencoded")],
        "_token=abc123&email=a%40b.c",
    );
    assert_eq!(r.status, 200, "log:\n{}", s.log_contents());
    assert!(
        r.body.contains("type=application/x-www-form-urlencoded"),
        "content type must survive: {:?}",
        r.body
    );
    assert!(
        r.body.contains("raw=_token=abc123&email=a%40b.c"),
        "body must arrive byte-for-byte (a webhook signature depends on it): {:?}",
        r.body
    );
    assert!(
        r.body.contains("token=abc123"),
        "the body must be parseable into fields: {:?}",
        r.body
    );
}

/// In per-request mode a file upload must reach PHP as it does under PHP-FPM: `$_FILES`
/// and `$_POST` filled by PHP itself, and `move_uploaded_file()` accepting the file.
///
/// Until 1.8.5 Askr's own multipart parser ran in both modes, and consumed the body; in
/// per-request mode its result was never handed to PHP. Every upload since 0.4.0 arrived
/// as an empty `$_FILES`, an empty `$_POST` and an empty `php://input` — no error, no
/// log line. Now the body goes to PHP whole and PHP's own handler parses it, so what
/// happens to an upload is PHP's, by construction. `scripts/phpt-uploads.py` holds the
/// rest of that to PHP's own upload tests; this pins the request a browser makes.
#[test]
fn a_file_upload_reaches_php_in_per_request_mode() {
    let dir = unique_dir("upload-per-request");
    let app = r#"<?php
$f = $_FILES['doc'] ?? null;
$dest = sys_get_temp_dir() . '/askr-e2e-upload-' . getmypid();
$moved = $f && move_uploaded_file($f['tmp_name'], $dest);
echo 'note=' . ($_POST['note'] ?? '(missing)')
    . '|name=' . ($f['name'] ?? '(missing)')
    . '|size=' . ($f['size'] ?? '-')
    . '|error=' . ($f['error'] ?? '-')
    . '|moved=' . ($moved ? 'yes' : 'no')
    . '|content=' . ($moved ? file_get_contents($dest) : '-');
if ($moved) { unlink($dest); }
"#;
    let config = r#"
[server]
listen = "127.0.0.1:{PORT}"
root = "{ROOT}"
"#;
    let s = Server::start_in(dir, &[("index.php", app)], config);

    let b = "----askr-e2e-boundary";
    let body = format!(
        "--{b}\r\nContent-Disposition: form-data; name=\"note\"\r\n\r\nhello\r\n\
         --{b}\r\nContent-Disposition: form-data; name=\"doc\"; filename=\"a.txt\"\r\n\
         Content-Type: text/plain\r\n\r\nfile body\r\n--{b}--\r\n"
    );
    let r = request_with_body(
        s.port,
        "POST",
        "/",
        &[(
            "Content-Type",
            &format!("multipart/form-data; boundary={b}"),
        )],
        &body,
    );
    assert_eq!(r.status, 200, "log:\n{}", s.log_contents());
    assert_eq!(
        r.body.trim(),
        "note=hello|name=a.txt|size=9|error=0|moved=yes|content=file body",
        "the upload must arrive as PHP-FPM delivers it"
    );
}

/// In worker mode `is_uploaded_file()` and `move_uploaded_file()` accept the request's own
/// uploads, as under PHP-FPM — and only those: not a file from the request before, not an
/// arbitrary file on disk.
///
/// Until 1.9.2 both refused every file a worker was handed: PHP consults a table its own
/// multipart parser fills, and a worker's upload never goes through that parser. A worker
/// script written for PHP-FPM could not move an upload; Laravel's worker got around it only
/// by building its files in test mode. The table guards `move_uploaded_file()` against
/// moving anything else, so it must be filled with exactly this request's files.
#[test]
fn a_worker_can_move_its_own_uploads_and_nothing_else() {
    let dir = unique_dir("upload-move");
    let worker = r#"<?php
$prev = null;
while (askr_handle_request(function ($r) use (&$prev) {
    $out = [];
    foreach ($r['files'] as $f) {
        $line = $f['field'] . ' uploaded=' . (int) is_uploaded_file($f['tmp_name']);
        if (str_starts_with($f['field'], 'move')) {
            $dest = sys_get_temp_dir() . '/askr-e2e-moved-' . getmypid() . '-' . $f['field'];
            $line .= ' moved=' . (int) move_uploaded_file($f['tmp_name'], $dest)
                . ' content=' . file_get_contents($dest)
                . ' again=' . (int) is_uploaded_file($f['tmp_name']);
            unlink($dest);
        } else {
            $prev = $f['tmp_name'];
        }
        $out[] = $line;
    }
    if ($r['files'] === [] && $prev !== null) {
        $out[] = 'previous uploaded=' . (int) is_uploaded_file($prev);
    }
    $out[] = 'arbitrary uploaded=' . (int) is_uploaded_file(__FILE__)
        . ' moved=' . (int) @move_uploaded_file(__FILE__, __FILE__ . '.moved');
    echo implode("\n", $out);
    return 200;
})) {}
"#;
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("worker.php"), worker).unwrap();
    let config = format!(
        r#"
[server]
listen = "127.0.0.1:{{PORT}}"
root = "{{ROOT}}"
workers = "1"

[worker]
script = "{}"
"#,
        dir.join("worker.php").to_str().unwrap()
    );
    let s = Server::start_in(dir.clone(), &[("index.php", "<?php")], &config);

    let b = "----askr-e2e-boundary";
    let upload = |port: u16, parts: &[(&str, &str)]| {
        let mut body = String::new();
        for (field, content) in parts {
            body += &format!(
                "--{b}\r\nContent-Disposition: form-data; name=\"{field}\"; filename=\"{field}.txt\"\r\n\
                 Content-Type: text/plain\r\n\r\n{content}\r\n"
            );
        }
        body += &format!("--{b}--\r\n");
        let r = request_with_body(
            port,
            "POST",
            "/",
            &[(
                "Content-Type",
                &format!("multipart/form-data; boundary={b}"),
            )],
            &body,
        );
        assert_eq!(r.status, 200, "{}", r.body);
        r.body.trim().to_string()
    };
    assert_eq!(
        upload(s.port, &[("move", "moved body"), ("keep", "k")]),
        "move uploaded=1 moved=1 content=moved body again=0\n\
         keep uploaded=1\n\
         arbitrary uploaded=0 moved=0",
        "this request's files are uploads; a moved one is not any more; nothing else is"
    );
    assert_eq!(
        upload(s.port, &[]),
        "previous uploaded=0\narbitrary uploaded=0 moved=0",
        "the previous request's file is not an upload of this one"
    );
    assert!(
        dir.join("worker.php").exists(),
        "the arbitrary file was not moved"
    );
}

/// In worker mode `$r['post']` is what PHP's `$_POST` would be for the same multipart body:
/// `tags[]` appends, `user[name]` nests, a repeated name keeps its last value, `.` and ` `
/// in a top-level name become `_`.
///
/// Until 1.9.1 each name was a key as sent: `tags[]` a key of its own, the second `tags[]`
/// overwriting the first. Laravel then saw neither `tags` nor `user` in any form with a
/// file input — those are the forms that post multipart. The oracle here is PHP itself:
/// the same body, sent to a per-request server, where PHP's own parser builds `$_POST`.
/// A second request shows nothing carries over, and that the worker's own `$_POST` is
/// never written — ext/filter's input filter would write it, and keep every request's
/// fields there for the next.
#[test]
fn a_worker_s_post_fields_are_shaped_as_php_shapes_post() {
    let b = "----askr-e2e-boundary";
    let field = |name: &str, value: &str| {
        format!("--{b}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n")
    };
    let body = [
        field("tags[]", "a"),
        field("tags[]", "b"),
        field("note", "hi"),
        field("note", "again"),
        field("user[name]", "kh"),
        field("user[roles][]", "admin"),
        field("a.b", "1"),
        field("x y", "2"),
        field("arr[k.l]", "3"),
        format!(
            "--{b}\r\nContent-Disposition: form-data; name=\"doc\"; filename=\"a.txt\"\r\n\
             Content-Type: text/plain\r\n\r\nx\r\n--{b}--\r\n"
        ),
    ]
    .concat();
    let post = |port: u16, body: &str| {
        let r = request_with_body(
            port,
            "POST",
            "/",
            &[(
                "Content-Type",
                &format!("multipart/form-data; boundary={b}"),
            )],
            body,
        );
        assert_eq!(r.status, 200, "{}", r.body);
        r.body.trim().to_string()
    };

    // PHP's own answer.
    let config = r#"
[server]
listen = "127.0.0.1:{PORT}"
root = "{ROOT}"
"#;
    let php = Server::start_in(
        unique_dir("post-shape-php"),
        &[("index.php", "<?php echo json_encode($_POST);")],
        config,
    );
    let want = post(php.port, &body);
    assert!(want.contains(r#""tags":["a","b"]"#), "PHP's own: {want}");

    let dir = unique_dir("post-shape-worker");
    let worker = r#"<?php
while (askr_handle_request(function ($r) {
    echo json_encode($r['post']), '|', count($_POST);
    return 200;
})) {}
"#;
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("worker.php"), worker).unwrap();
    let config = format!(
        r#"
[server]
listen = "127.0.0.1:{{PORT}}"
root = "{{ROOT}}"
workers = "1"

[worker]
script = "{}"
"#,
        dir.join("worker.php").to_str().unwrap()
    );
    let w = Server::start_in(dir.clone(), &[("index.php", "<?php")], &config);
    assert_eq!(
        post(w.port, &body),
        format!("{want}|0"),
        "as PHP shapes $_POST"
    );
    let second = [field("only", "this"), format!("--{b}--\r\n")].concat();
    assert_eq!(
        post(w.port, &second),
        r#"{"only":"this"}|0"#,
        "nothing carries over to the next request"
    );
}

/// In worker mode the files are those PHP lists in `$_FILES`: a file part without a name is
/// listed under a number, counted from 0 in each request; a file part whose name PHP will
/// not repair (brackets that do not close as they open, or text after a `]`) is dropped, and
/// so is every file part after it, as PHP drops them.
///
/// Until 1.9.5 a nameless file reached the worker with an empty name, which no worker could
/// list, and `foo[]bar` reached it as sent, for the worker's own parser to repair into
/// `foo[]`. The oracle is PHP itself, per request; the worker nests `$r['files']` as
/// `examples/laravel-worker.php` does, by PHP's bracket rules.
#[test]
fn a_worker_s_files_are_those_php_lists() {
    let b = "----askr-e2e-boundary";
    let ct = format!("multipart/form-data; boundary={b}");
    let file = |name: Option<&str>, filename: &str| {
        let name = name.map(|n| format!("; name=\"{n}\"")).unwrap_or_default();
        format!(
            "--{b}\r\nContent-Disposition: form-data{name}; filename=\"{filename}\"\r\n\
             Content-Type: text/plain\r\n\r\nx\r\n"
        )
    };
    let field = |name: &str| {
        format!("--{b}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\nv\r\n")
    };
    let end = format!("--{b}--\r\n");
    let cases = [
        // Without names, among named ones.
        [
            file(None, "a.txt"),
            file(Some("doc"), "d.txt"),
            file(None, "b.txt"),
            end.clone(),
        ]
        .concat(),
        // Names PHP keeps.
        [
            file(Some("a[]"), "1.txt"),
            file(Some("a[]"), "2.txt"),
            file(Some("u[x][y]"), "3.txt"),
            file(Some("w[]"), ""),
            end.clone(),
        ]
        .concat(),
        // Names PHP will not repair, each followed by a file it would keep.
        [
            file(Some("foo[]bar"), "1.txt"),
            file(Some("ok"), "2.txt"),
            end.clone(),
        ]
        .concat(),
        [
            file(Some("a[b"), "1.txt"),
            field("note"),
            file(Some("ok"), "2.txt"),
            end.clone(),
        ]
        .concat(),
        [file(Some("a]b"), "1.txt"), file(None, "2.txt"), end.clone()].concat(),
        [
            file(Some("a[b]c[d]"), "1.txt"),
            file(Some("ok"), ""),
            end.clone(),
        ]
        .concat(),
        [file(Some("a[b]]"), "1.txt"), end.clone()].concat(),
        // A field is not a file: its name is PHP's to read as it reads any.
        [field("foo[]bar"), file(Some("ok"), "2.txt"), end.clone()].concat(),
    ];
    let post = |port: u16, body: &str| {
        let r = request_with_body(port, "POST", "/", &[("Content-Type", ct.as_str())], body);
        assert_eq!(r.status, 200, "{body:?}: {}", r.body);
        r.body.trim().to_string()
    };
    // The files, with each temp path as "tmp" (or "" where there is none), and the fields.
    let show = r#"$tmp = function ($v) use (&$tmp) { return is_array($v) ? array_map($tmp, $v) : ($v === '' ? '' : 'tmp'); };
    foreach ($files as $k => $f) { $files[$k]['tmp_name'] = $tmp($f['tmp_name']); }
    echo json_encode($files), "\n", json_encode($post);"#;

    let php = Server::start_in(
        unique_dir("files-listed-php"),
        &[(
            "index.php",
            &format!("<?php\n$files = $_FILES; $post = $_POST;\n{show}"),
        )],
        r#"
[server]
listen = "127.0.0.1:{PORT}"
root = "{ROOT}"
"#,
    );
    let want: Vec<String> = cases.iter().map(|body| post(php.port, body)).collect();
    assert!(
        want[0].starts_with(r#"{"0":{"name":"a.txt""#),
        "PHP's own: {want:#?}"
    );

    let dir = unique_dir("files-listed-worker");
    // $_FILES from $r['files'], nested by PHP's own bracket rules: one parse_str() per
    // attribute, as the php-src harness does it (scripts/phpt-uploads.py).
    let worker = format!(
        r#"<?php
while (askr_handle_request(function ($r) {{
    $files = [];
    foreach (['name', 'full_path', 'type', 'tmp_name', 'error', 'size'] as $k) {{
        $q = [];
        foreach ($r['files'] as $f) {{
            $at = strcspn($f['field'], '[');
            $key = substr($f['field'], 0, $at) . "[$k]" . substr($f['field'], $at);
            $q[] = rawurlencode($key) . '=' . rawurlencode((string) $f[$k]);
        }}
        parse_str(implode('&', $q), $one);
        if (in_array($k, ['error', 'size'], true)) {{
            array_walk_recursive($one, function (&$x) {{ $x = (int) $x; }});
        }}
        $files = array_replace_recursive($files, $one);
    }}
    $post = $r['post'];
    {show}
    return 200;
}})) {{}}
"#
    );
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("worker.php"), worker).unwrap();
    let config = format!(
        r#"
[server]
listen = "127.0.0.1:{{PORT}}"
root = "{{ROOT}}"
workers = "1"

[worker]
script = "{}"
"#,
        dir.join("worker.php").to_str().unwrap()
    );
    let w = Server::start_in(dir.clone(), &[("index.php", "<?php")], &config);
    for (body, want) in cases.iter().zip(&want) {
        assert_eq!(&post(w.port, body), want, "{body:?}");
    }
}

/// In worker mode PHP's warnings about a multipart body are raised as PHP raises them: at
/// request startup ("PHP Request Startup: …", in Unknown on line 0), in the order PHP
/// meets them, and past the app's error handler — here one that throws, as Laravel's does.
///
/// Until 1.9.4 none were raised: a body over post_max_size was a line in Askr's log, a
/// missing boundary or a part without a name nothing at all, and max_input_vars a line on
/// stderr. Raised inside the worker as ordinary warnings, the app's handler would have made
/// each an exception in the middle of the worker loop. The oracle is PHP itself, per
/// request, for each body: there the warnings come before any of the app's code runs.
#[test]
fn a_worker_raises_php_s_warnings_about_a_body_as_php_raises_them() {
    let b = "----askr-e2e-boundary";
    let ct = format!("multipart/form-data; boundary={b}");
    let field = |name: &str, value: &str| {
        format!("--{b}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}\r\n")
    };
    let file = |name: &str| {
        format!(
            "--{b}\r\nContent-Disposition: form-data; name=\"{name}\"; filename=\"{name}.txt\"\r\n\
             Content-Type: text/plain\r\n\r\nx\r\n"
        )
    };
    let end = format!("--{b}--\r\n");
    let nameless = format!("--{b}\r\nContent-Disposition: form-data\r\n\r\nx\r\n");
    let no_disposition = format!("--{b}\r\nContent-Type: text/plain\r\n\r\nx\r\n");
    // In chunks of 64 bytes, so the body is still arriving when it passes a limit.
    let chunked = |body: &str| {
        let chunks: String = body
            .as_bytes()
            .chunks(64)
            .map(|c| format!("{:x}\r\n{}\r\n", c.len(), String::from_utf8_lossy(c)))
            .collect();
        chunks + "0\r\n\r\n"
    };
    let big = [field("note", &"x".repeat(1100)), end.clone()].concat();
    let comma = "multipart/form-data; boundary=foo, bar".to_string();
    let cases: Vec<(String, String, bool)> = vec![
        // Over max_input_vars (3), then over max_file_uploads (2): the warnings in order.
        (
            ct.clone(),
            [
                field("a", "1"),
                field("b", "2"),
                file("f1"),
                field("c", "3"),
                field("d", "4"),
                file("f2"),
                file("f3"),
                end.clone(),
            ]
            .concat(),
            false,
        ),
        // A name nested past max_input_nesting_level (2), among the others.
        (
            ct.clone(),
            [
                field("a", "1"),
                field("n[a][b][c]", "2"),
                file("f1"),
                field("o", "3"),
                end.clone(),
            ]
            .concat(),
            false,
        ),
        // Past max_multipart_body_parts (8); a part with no Content-Disposition is not one.
        (
            ct.clone(),
            [
                field("a", "1"),
                no_disposition.clone(),
                field("b", "2"),
                file("f1"),
                field("c", "3"),
                file("f2"),
                field("d", "4"),
                field("e", "5"),
                field("f", "6"),
                field("g", "7"),
                end.clone(),
            ]
            .concat(),
            false,
        ),
        // A part with neither a name nor a filename ends the body there.
        (
            ct.clone(),
            [field("a", "1"), nameless, field("b", "2"), end.clone()].concat(),
            false,
        ),
        // Over post_max_size (1000), with a Content-Length and without one.
        (ct.clone(), big.clone(), false),
        (ct.clone(), chunked(&big), true),
        // No boundary, a broken one, and one PHP stops at the comma of.
        (
            "multipart/form-data".into(),
            [field("a", "1"), end.clone()].concat(),
            false,
        ),
        // PHP checks post_max_size first: a body without a Content-Length is measured first.
        ("multipart/form-data".into(), chunked(&big), true),
        (
            "multipart/form-data; boundary=\"foo".into(),
            [field("a", "1"), end.clone()].concat(),
            false,
        ),
        (
            comma,
            "--foo\r\nContent-Disposition: form-data; name=\"a\"\r\n\r\n1\r\n--foo--\r\n".into(),
            false,
        ),
    ];
    let post = |port: u16, (ct, body, chunked): &(String, String, bool)| {
        let mut headers = vec![("Content-Type", ct.as_str())];
        if *chunked {
            headers.push(("Transfer-Encoding", "chunked"));
        }
        let r = request_with_body(port, "POST", "/", &headers, body);
        assert_eq!(r.status, 200, "{body:?}: {}", r.body);
        r.body.trim().to_string()
    };
    let show = |files: &str, post: &str| {
        format!(
            r#"foreach ({files} as $k => $f) {{ echo $f['field'] ?? $k, ' ', $f['error'], "\n"; }}
    echo json_encode({post}), "\n";"#
        )
    };
    let ini = "display_errors=1\\nhtml_errors=0\\nerror_reporting=E_ALL\\nmax_input_vars=3\\n\
               max_file_uploads=2\\nmax_input_nesting_level=2\\nmax_multipart_body_parts=8\\n\
               post_max_size=1000";
    let throwing = "set_error_handler(function ($no, $str) { throw new ErrorException($str); });";

    // PHP's own answers.
    let php_config = format!(
        r#"
[server]
listen = "127.0.0.1:{{PORT}}"
root = "{{ROOT}}"

[worker]
ini = "{ini}"
"#
    );
    let php = Server::start_in(
        unique_dir("body-warnings-php"),
        &[(
            "index.php",
            &format!("<?php\n{throwing}\n{}", show("$_FILES", "$_POST")),
        )],
        &php_config,
    );
    let want: Vec<String> = cases.iter().map(|c| post(php.port, c)).collect();
    assert!(
        want[0].contains("Warning: PHP Request Startup: Input variables exceeded 3."),
        "PHP's own: {want:#?}"
    );

    let dir = unique_dir("body-warnings-worker");
    let worker = format!(
        "<?php\n{throwing}\nwhile (askr_handle_request(function ($r) {{\n    {}\n    return 200;\n}})) {{}}\n",
        show("$r['files']", "$r['post']")
    );
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("worker.php"), worker).unwrap();
    let worker_config = format!(
        r#"
[server]
listen = "127.0.0.1:{{PORT}}"
root = "{{ROOT}}"
workers = "1"

[worker]
script = "{}"
ini = "{ini}"
"#,
        dir.join("worker.php").to_str().unwrap()
    );
    let w = Server::start_in(dir.clone(), &[("index.php", "<?php")], &worker_config);
    for (case, want) in cases.iter().zip(&want) {
        assert_eq!(&post(w.port, case), want, "{case:?}");
    }

    // With display_errors off, as in production and as Laravel sets it: PHP warns of a name
    // nested too deep only then, and only to its log, while it registers that field — before
    // a warning about a later field. The same in the worker, past its throwing handler.
    let quiet = ini.replace("display_errors=1", "display_errors=0");
    let nested = (
        ct.clone(),
        [
            field("a", "1"),
            field("n[a][b][c]", "2"),
            field("c", "3"),
            field("d", "4"),
            end.clone(),
        ]
        .concat(),
        false,
    );
    let logged = |s: &Server| -> Vec<String> {
        s.log_contents()
            .lines()
            .filter_map(|l| {
                l.split_once("PHP Warning:")
                    .map(|(_, w)| w.trim().to_string())
            })
            .collect()
    };
    let php = Server::start_in(
        unique_dir("body-warnings-php-quiet"),
        &[(
            "index.php",
            &format!("<?php\n{throwing}\n{}", show("$_FILES", "$_POST")),
        )],
        &php_config.replace(ini, &quiet),
    );
    let want_body = post(php.port, &nested);
    let want_log = logged(&php);
    assert!(
        want_log
            .first()
            .is_some_and(|l| l.contains("nesting level exceeded 2"))
            && want_log
                .last()
                .is_some_and(|l| l.contains("Input variables exceeded 3")),
        "PHP's own: {want_log:?}\n{}",
        php.log_contents()
    );
    let w = Server::start_in(
        dir.clone(),
        &[("index.php", "<?php")],
        &worker_config.replace(ini, &quiet),
    );
    assert_eq!(post(w.port, &nested), want_body);
    assert_eq!(logged(&w), want_log, "{}", w.log_contents());
}

/// In worker mode a body that ends before its closing boundary is what PHP makes of it: a
/// file it ends in is UPLOAD_ERR_PARTIAL, a field it ends in keeps what arrived, the parts
/// before it are kept, and the app runs.
///
/// Until 1.9.3 Askr answered such a body with a 400 and the app never saw it, where PHP
/// hands the app what arrived — and a form that checks `UPLOAD_ERR_PARTIAL` to tell its
/// user to try again never got to. The oracle is PHP itself, per request, for each body.
#[test]
fn a_worker_sees_a_body_cut_short_as_php_sees_it() {
    let b = "----askr-e2e-boundary";
    let field = |name: &str, value: &str| {
        format!("--{b}\r\nContent-Disposition: form-data; name=\"{name}\"\r\n\r\n{value}")
    };
    let file = |name: &str, content: &str| {
        format!(
            "--{b}\r\nContent-Disposition: form-data; name=\"{name}\"; filename=\"{name}.txt\"\r\n\
             Content-Type: text/plain\r\n\r\n{content}"
        )
    };
    let bodies = [
        // Ends inside a file, after a field and a file that are whole.
        [
            field("note", "hi\r\n"),
            file("a", "123\r\n"),
            file("cut", "4567"),
        ]
        .concat(),
        // Ends inside a file, after its last line break (php-src's rfc1867_missing_boundary_2).
        file("cut", "1\r\n"),
        // Ends inside a field: PHP keeps what arrived, line break and all.
        [file("a", "123\r\n"), field("cut", "half\r\n")].concat(),
        [file("a", "123\r\n"), field("cut", "half")].concat(),
        // Ends inside a field, on what could have become the next boundary.
        field("cut", "half\r\n--"),
        field("cut", &format!("half\r\n--{}", &b[..6])),
        field("cut", "half\r\n-x"),
        // Ends inside a file that is already over upload_max_filesize: that error stands.
        file("big", "12345"),
        // Ends between parts, and in a part's headers.
        [field("note", "hi\r\n"), format!("--{b}")].concat(),
        [field("note", "hi\r\n"), format!("--{b}\r\n")].concat(),
        [field("note", "hi\r\n"), format!("--{b}\r\nContent-Disp")].concat(),
        [
            field("note", "hi\r\n"),
            format!("--{b}\r\nContent-Disposition: form-data; name=\"x\"\r\n"),
        ]
        .concat(),
        [
            field("note", "hi\r\n"),
            format!("--{b}\r\nContent-Disposition: form-data; name=\"x\"; filename=\"x.txt\"\r\n"),
        ]
        .concat(),
        // No part at all.
        String::new(),
        "a preamble and nothing else".to_string(),
    ];
    let post = |port: u16, body: &str| {
        let r = request_with_body(
            port,
            "POST",
            "/",
            &[(
                "Content-Type",
                &format!("multipart/form-data; boundary={b}"),
            )],
            body,
        );
        assert_eq!(r.status, 200, "{body:?}: {}", r.body);
        r.body.trim().to_string()
    };
    let show = |files: &str, post: &str| {
        format!(
            r#"foreach ({files} as $k => $f) {{
        echo $f['field'] ?? $k, ' ', $f['name'], ' ', $f['error'], ' ', $f['size'], ' [',
            $f['type'], '] ', $f['tmp_name'] === '' ? '-' : 'tmp', "\n";
    }}
    echo json_encode({post});"#
        )
    };
    let ini = "upload_max_filesize=4";

    // PHP's own answers.
    let config = format!(
        r#"
[server]
listen = "127.0.0.1:{{PORT}}"
root = "{{ROOT}}"

[worker]
ini = "{ini}"
"#
    );
    let php = Server::start_in(
        unique_dir("cut-short-php"),
        &[(
            "index.php",
            &format!("<?php\n{}", show("$_FILES", "$_POST")),
        )],
        &config,
    );
    let want: Vec<String> = bodies.iter().map(|body| post(php.port, body)).collect();
    assert!(
        want[0].contains("cut cut.txt 3 0 [] -"),
        "PHP's own: {want:?}"
    );

    let dir = unique_dir("cut-short-worker");
    let worker = format!(
        "<?php\nwhile (askr_handle_request(function ($r) {{\n    {}\n    return 200;\n}})) {{}}\n",
        show("$r['files']", "$r['post']")
    );
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("worker.php"), worker).unwrap();
    let config = format!(
        r#"
[server]
listen = "127.0.0.1:{{PORT}}"
root = "{{ROOT}}"
workers = "1"

[worker]
script = "{}"
ini = "{ini}"
"#,
        dir.join("worker.php").to_str().unwrap()
    );
    let w = Server::start_in(dir.clone(), &[("index.php", "<?php")], &config);
    for (body, want) in bodies.iter().zip(&want) {
        assert_eq!(&post(w.port, body), want, "{body:?}");
    }
}

/// In worker mode PHP's upload settings hold, as the app's php.ini sets them: a file over
/// `upload_max_filesize` is UPLOAD_ERR_INI_SIZE, and files past `max_file_uploads` are
/// dropped.
///
/// Until 1.9.0 Askr's parser ignored them: any file up to `max_body_size` was accepted,
/// whatever the ini said. Here the settings travel the whole way — `[worker] ini`, the
/// engine, the parser — which the parser's unit tests, given the limits directly, cannot
/// show.
#[test]
fn a_worker_applies_php_s_upload_limits_from_its_ini() {
    let dir = unique_dir("upload-limits");
    let worker = r#"<?php
while (askr_handle_request(function ($r) {
    foreach ($r['files'] as $f) {
        echo $f['field'], ' ', $f['error'], ' ', $f['size'], "\n";
    }
    return 200;
})) {}
"#;
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("worker.php"), worker).unwrap();
    let config = format!(
        r#"
[server]
listen = "127.0.0.1:{{PORT}}"
root = "{{ROOT}}"

[worker]
script = "{}"
ini = "upload_max_filesize=4\nmax_file_uploads=3"
"#,
        dir.join("worker.php").to_str().unwrap()
    );
    let s = Server::start_in(dir.clone(), &[("index.php", "<?php")], &config);

    let b = "----askr-e2e-boundary";
    let part = |field: &str, content: &str| {
        format!(
            "--{b}\r\nContent-Disposition: form-data; name=\"{field}\"; filename=\"{field}.txt\"\r\n\
             Content-Type: text/plain\r\n\r\n{content}\r\n"
        )
    };
    let body = [
        part("a", "123"),
        part("big", "12345"),
        part("c", "12"),
        part("d", "1"),
        format!("--{b}--\r\n"),
    ]
    .concat();
    let r = request_with_body(
        s.port,
        "POST",
        "/",
        &[(
            "Content-Type",
            &format!("multipart/form-data; boundary={b}"),
        )],
        &body,
    );
    assert_eq!(r.status, 200, "log:\n{}", s.log_contents());
    assert_eq!(
        r.body.trim(),
        "a 0 3\nbig 1 0\nc 0 2",
        "big is over upload_max_filesize; d is past max_file_uploads"
    );
    assert!(
        s.log_has("upload_max_filesize"),
        "the operator is told which setting refused it:\n{}",
        s.log_contents()
    );
}

/// In worker mode an uploaded file's `name` is its basename, as in PHP's `$_FILES`, and
/// the path the client sent is in `full_path`.
///
/// Until 1.8.6 `$r['files'][..]['name']` was the filename as sent. A worker script that
/// built a path from it — `move_uploaded_file()`-style code ported from `$_FILES`, where
/// PHP has already stripped the directory — could be sent `../../public/shell.php` and
/// write outside its upload directory. RFC 7578: don't use a path the client supplies.
#[test]
fn a_worker_gets_an_uploaded_file_s_basename_as_its_name() {
    let dir = unique_dir("upload-basename");
    let worker = r#"<?php
while (askr_handle_request(function ($r) {
    foreach ($r['files'] as $f) {
        echo $f['field'], ': name=', $f['name'], ' full_path=', $f['full_path'], "\n";
    }
    return 200;
})) {}
"#;
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("worker.php"), worker).unwrap();
    let config = format!(
        r#"
[server]
listen = "127.0.0.1:{{PORT}}"
root = "{{ROOT}}"

[worker]
script = "{}"
"#,
        dir.join("worker.php").to_str().unwrap()
    );
    let s = Server::start_in(dir.clone(), &[("index.php", "<?php")], &config);

    let b = "----askr-e2e-boundary";
    let part = |field: &str, file: &str| {
        format!(
            "--{b}\r\nContent-Disposition: form-data; name=\"{field}\"; filename=\"{file}\"\r\n\
             Content-Type: text/plain\r\n\r\nx\r\n"
        )
    };
    let body = [
        part("evil", "../../public/shell.php"),
        part("win", "C:\\Users\\kh\\cv.pdf"),
        part("folder[]", "photos/2024/a.jpg"),
        format!("--{b}--\r\n"),
    ]
    .concat();
    let r = request_with_body(
        s.port,
        "POST",
        "/",
        &[(
            "Content-Type",
            &format!("multipart/form-data; boundary={b}"),
        )],
        &body,
    );
    assert_eq!(r.status, 200, "log:\n{}", s.log_contents());
    assert_eq!(
        r.body.trim(),
        "evil: name=shell.php full_path=../../public/shell.php\n\
         win: name=cv.pdf full_path=C:\\Users\\kh\\cv.pdf\n\
         folder[]: name=a.jpg full_path=photos/2024/a.jpg",
        "the name is the basename, as PHP's $_FILES has it"
    );
}

/// `exit()` anywhere in the app must end the request, not the worker.
///
/// Since PHP 8.0, exit() is an internal "unwind exit", not a bailout: it unwinds
/// cleanly, so the worker script "completes normally" — rc=0, no error — and the
/// worker was replaced for every request that followed one. In a real Laravel + Flux
/// app that made roughly one request in three fail, because something in the asset
/// path calls exit() (perfectly legal under FPM, where a request *is* a process).
/// The shim now clears the unwind at the loop boundary, FPM-style: the request gets
/// whatever it produced before exiting, and the worker keeps serving.
#[test]
fn an_exit_in_the_app_ends_the_request_not_the_worker() {
    let dir = unique_dir("exitworker");
    let worker = r#"<?php
while (askr_handle_request(function ($r) {
    if (str_contains($r['uri'], 'bye')) { echo 'partial'; exit; }
    echo 'ok';
    return 200;
})) {}
"#;
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("worker.php"), worker).unwrap();
    let config = format!(
        r#"
[server]
listen = "127.0.0.1:{{PORT}}"
root = "{{ROOT}}"

[worker]
script = "{}"
"#,
        dir.join("worker.php").to_str().unwrap()
    );
    let s = Server::start_in(
        dir.clone(),
        &[("index.php", "<?php echo 'front';")],
        &config,
    );

    // The exiting request still answers with what it produced before exit().
    let bye = get(s.port, "/bye");
    assert_eq!(bye.status, 200, "log:\n{}", s.log_contents());
    assert_eq!(bye.body.trim(), "partial");

    // The worker survives it — repeatedly, so a single lucky respawn can't pass.
    for i in 0..5 {
        let r = get(s.port, "/normal");
        assert_eq!(
            r.status,
            200,
            "request {i} after exit(); log:\n{}",
            s.log_contents()
        );
        assert_eq!(r.body.trim(), "ok", "request {i} after exit()");
    }
    assert!(
        s.log_has("request ended via exit()"),
        "the exit should be visible to the operator:\n{}",
        s.log_contents()
    );
    assert!(
        !s.log_has("exiting for supervisor respawn"),
        "the worker must not be respawned by an exit():\n{}",
        s.log_contents()
    );
}

/// A queue nothing is draining has to be visible in the product, not only in the log.
///
/// This is the Félagi outage, as a test. Askr held every number needed to diagnose it,
/// computed the fault correctly every ten seconds for three days, and wrote the answer
/// only to its own stderr: no failed jobs, no admin warning, no health signal, `/up`
/// answering 200 the whole time. A log line a product never reads is not an alert.
///
/// So the assertion is deliberately on `/api/status` rather than on the log: the log was
/// already right. What was missing was a field a dashboard could render.
///
/// It also pins the classification, because that is the actionable half. `mail` here has
/// jobs and nothing polling it — a worker on the wrong queue name, where adding workers
/// changes nothing — and must report `queue_unattended`, not the generic "backlog" the
/// single old message asserted for both faults.
#[test]
fn a_queue_nothing_drains_is_reported_by_the_admin_api() {
    let dir = unique_dir("stalledlane");
    std::fs::create_dir_all(&dir).unwrap();
    // A queue worker that polls `default` only — while the app dispatches to `mail`.
    // The exact shape of the fault that went unnoticed for three days.
    let queue_script = dir.join("queue.php");
    // Polls in a loop rather than exiting after one attempt. A queue script that returns
    // is respawned immediately, and one that returns every 100 ms forks a few hundred
    // times a minute — enough extra load, with the whole suite running at once, to make
    // this test's own timings unreliable. It cost one flaky run before it was noticed.
    std::fs::write(
        &queue_script,
        "<?php
for ($i = 0; $i < 80; $i++) { askr_queue_pop('default', 60); usleep(100000); }
",
    )
    .unwrap();
    let app = r#"<?php
askr_queue_push('mail', json_encode(['uuid' => 'x', 'displayName' => 'SendInvite']), 0);
echo 'queued';
"#;
    let s = Server::start_in(
        dir,
        &[("index.php", app)],
        &format!(
            "[server]\nlisten = \"127.0.0.1:{{PORT}}\"\nroot = \"{{ROOT}}\"\nworkers = \"1\"\n\n\
             [admin]\nlisten = \"127.0.0.1:{{ADMIN}}\"\n\n\
             [queue]\nslots = 64\nworkers = 1\nstall_secs = 1\nscript = \"{}\"\n",
            queue_script.to_str().unwrap()
        ),
    );
    s.wait_admin();

    // Retried: a cold PHP boot on a loaded box can outlast the client's timeout, and a
    // test that fails there is reporting the harness, not the product.
    let mut queued = false;
    for _ in 0..5 {
        if get(s.port, "/").body.trim() == "queued" {
            queued = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    assert!(
        queued,
        "could not enqueue the job; log:\n{}",
        s.log_contents()
    );

    // `stall_secs = 1` is what keeps this test short; the default is thirty seconds.
    //
    // Wait for the *log* as well as the API, because the two are not simultaneous and
    // the difference is worth pinning: `/api/status` computes the fault on demand and
    // reported it within a second here, while the watchdog's tick is ten seconds and its
    // per-queue cooldown a minute. The API is the faster surface, which is the opposite
    // of how this was found in production.
    let deadline = std::time::Instant::now() + Duration::from_secs(45);
    let mut status = String::new();
    let mut api_first = None;
    let started = std::time::Instant::now();
    while std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(500));
        status = s.admin_status();
        if api_first.is_none() && status.contains("queue_unattended") {
            api_first = Some(started.elapsed());
        }
        if api_first.is_some() && s.log_has("no worker is asking this queue for jobs") {
            break;
        }
    }
    assert!(
        api_first.is_some(),
        "the admin API never reported the stalled lane. got:\n{status}\nlog:\n{}",
        s.log_contents()
    );

    assert!(
        status.contains(r#""kind":"queue_unattended""#),
        "the stalled lane must appear in /api/status warnings — this is the field the \
         outage needed and did not have. got:\n{status}\nlog:\n{}",
        s.log_contents()
    );
    assert!(
        status.contains(r#""queue":"mail""#),
        "and it must name the lane, since the aggregate is what made it invisible: \
         {status}"
    );
    // The worker polls `default`, so that lane is attached-and-empty: the evidence that
    // makes `mail` diagnosable rather than ambiguous.
    assert!(
        status.contains(r#""queues_idle""#) && status.contains(r#""queue":"default""#),
        "a polled, empty lane is reported too, which is what distinguishes \"nobody is \
         listening to mail\" from \"no workers at all\": {status}"
    );
    // And the log still says it, with the fault named.
    assert!(
        s.log_has("no worker is asking this queue for jobs"),
        "the operator-facing log keeps the diagnosis:\n{}",
        s.log_contents()
    );
}

/// A sidecar beside `[[site]]` must not silently consume the wrong application's queue.
///
/// Shared memory is namespaced per application, derived from the docroot, and
/// `askr_queue_pop` matches the namespaced key. A sidecar is one process with one
/// namespace for its whole life, so it serves exactly one application — and Askr cannot
/// infer which from a queue script that could belong to any of them. It used to default
/// to the top-level `root`, which meant that on any instance where a `[[site]]`
/// application dispatched the jobs, every job was accepted, stored, and never read: no
/// exception, no failed job, nothing the application could see. A real deployment ran
/// that way for six days and noticed only because a person could not reset a password.
///
/// Refusing costs one line of config. Guessing cost six days.
#[test]
fn a_sidecar_beside_virtual_hosts_must_say_which_application_it_serves() {
    let dir = unique_dir("sidecarns");
    std::fs::create_dir_all(dir.join("site")).unwrap();
    std::fs::write(dir.join("site/index.php"), "<?php echo 'site';").unwrap();
    let queue_script = dir.join("queue.php");
    std::fs::write(&queue_script, "<?php usleep(200000);\n").unwrap();

    let config = format!(
        "[server]\nlisten = \"127.0.0.1:{{PORT}}\"\nroot = \"{{ROOT}}\"\n\n\
         [[site]]\nhosts = [\"other.test\"]\nroot = \"{}\"\n\n\
         [queue]\nslots = 64\nworkers = 1\nscript = \"{}\"\n",
        dir.join("site").to_str().unwrap(),
        queue_script.to_str().unwrap()
    );
    let app = dir.join("app");
    std::fs::create_dir_all(&app).unwrap();
    std::fs::write(app.join("index.php"), "<?php echo 'top';").unwrap();
    let cfg = dir.join("askr.toml");
    std::fs::write(
        &cfg,
        config
            .replace("{PORT}", &free_port().to_string())
            .replace("{ROOT}", app.to_str().unwrap()),
    )
    .unwrap();

    let out = Command::new(env!("CARGO_BIN_EXE_askr"))
        .args(["serve", "--config", cfg.to_str().unwrap()])
        .output()
        .expect("spawn askr");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        !out.status.success(),
        "an ambiguous sidecar namespace must not start: {err}"
    );
    assert!(
        err.contains("cannot tell which application the sidecar serves"),
        "and the error has to name the fix, not just complain: {err}"
    );
    assert!(
        err.contains("[queue] root"),
        "the message must name the key that resolves it: {err}"
    );

    // And with the key set, it starts and serves.
    std::fs::write(
        &cfg,
        format!(
            "[server]\nlisten = \"127.0.0.1:{}\"\nroot = \"{}\"\n\n\
             [[site]]\nhosts = [\"other.test\"]\nroot = \"{}\"\n\n\
             [queue]\nroot = \"{}\"\nslots = 64\nworkers = 1\nscript = \"{}\"\n",
            free_port(),
            app.to_str().unwrap(),
            dir.join("site").to_str().unwrap(),
            dir.join("site").to_str().unwrap(),
            queue_script.to_str().unwrap()
        ),
    )
    .unwrap();
    let ok = Command::new(env!("CARGO_BIN_EXE_askr"))
        .args(["config-check", cfg.to_str().unwrap()])
        .output()
        .expect("spawn askr");
    assert!(
        ok.status.success(),
        "naming the application must be accepted: {}",
        String::from_utf8_lossy(&ok.stderr)
    );
}

/// Behind a trusted proxy, PHP must see the client in `REMOTE_ADDR`, not the proxy.
///
/// Found behind nginx in front of a container: the TCP peer was the Docker gateway,
/// which sat inside `trusted_proxies`, and `X-Forwarded-For` arrived with the right
/// client — yet PHP got the gateway. An IP allowlist that waived 2FA for known addresses
/// therefore asked everyone for a second factor, and started working again the moment
/// nginx was taken out of the path. Askr had resolved the client correctly for its own
/// rate limiter and never passed that answer to PHP.
///
/// Over a real socket, because the peer address is exactly the thing a unit test has to
/// fake. Here the peer is loopback, and loopback is the declared proxy.
#[test]
fn remote_addr_is_the_forwarded_client_behind_a_trusted_proxy() {
    let app = r#"<?php
header('Content-Type: text/plain');
echo ($_SERVER['REMOTE_ADDR'] ?? '-') . '|' . ($_SERVER['ASKR_PEER_ADDR'] ?? '-')
    . '|' . ($_SERVER['HTTP_X_FORWARDED_FOR'] ?? '-');
"#;
    let trusted = Server::start(
        "realip",
        &[("index.php", app)],
        r#"
[server]
listen = "127.0.0.1:{PORT}"
root = "{ROOT}"
trusted_proxies = ["127.0.0.1"]
"#,
    );
    let r = request(
        trusted.port,
        "GET",
        "/",
        &[("X-Forwarded-For", "92.220.212.22")],
    );
    assert_eq!(r.status, 200, "log:\n{}", trusted.log_contents());
    assert_eq!(
        r.body.trim(),
        "92.220.212.22|127.0.0.1|92.220.212.22",
        "the client in REMOTE_ADDR, the proxy kept in ASKR_PEER_ADDR"
    );
    // A forged hop to the left of the one the proxy itself observed is not believed.
    let r = request(
        trusted.port,
        "GET",
        "/",
        &[("X-Forwarded-For", "198.51.100.9, 92.220.212.22")],
    );
    assert_eq!(
        r.body.trim(),
        "92.220.212.22|127.0.0.1|92.220.212.22",
        "and the chain is collapsed, so an app that trusts every hop cannot pick the forged \
         leftmost entry"
    );

    // And without a trusted proxy the header proves nothing: REMOTE_ADDR stays the peer,
    // or any client could claim any address by sending one.
    let open = Server::start(
        "realip-untrusted",
        &[("index.php", app)],
        r#"
[server]
listen = "127.0.0.1:{PORT}"
root = "{ROOT}"
"#,
    );
    let r = request(
        open.port,
        "GET",
        "/",
        &[("X-Forwarded-For", "92.220.212.22")],
    );
    assert_eq!(
        r.body.trim(),
        "127.0.0.1|127.0.0.1|-",
        "an unvouched X-Forwarded-For must not become REMOTE_ADDR, nor reach PHP at all"
    );
    // Removing it can break a deployment that trusted its proxy in the application
    // instead of in Askr, so it has to be said rather than done silently.
    assert!(
        open.log_has("not in [server] trusted_proxies"),
        "the removal is logged:\n{}",
        open.log_contents()
    );
}

/// Every request Askr builds must be one a framework accepts — in both modes, over every
/// protocol.
///
/// The PHP behind most of this suite echoes a string and never looks at `$_SERVER`, and
/// that is how the request-shape faults got out: a `host, host:port` HTTP_HOST that made
/// every Laravel request a 400 while every test passed; a `localhost` HTTP_HOST over
/// HTTP/2; a cookie lost over HTTP/2. The fixture here applies the framework's own rules —
/// its host check is Symfony's `Request::getHost()` verbatim — and answers 400 with what it
/// found, exactly as a Laravel app would have failed in production.
///
/// Matrix: per-request and worker mode (one map-building function feeds both, and this is
/// how that stays true), times HTTP/1.0, HTTP/1.1 and HTTP/2. Over HTTP/2 the two cookies go
/// as two `cookie` fields and there is no Host header, which is what a browser sends.
#[test]
fn a_framework_accepts_every_request_askr_builds() {
    let fixtures = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    let check = fixtures.join("framework_check.php");
    let worker = fixtures.join("framework_worker.php");
    let front = format!("<?php require '{}';", check.display());

    for mode in ["per-request", "worker"] {
        let worker_section = if mode == "worker" {
            format!("\n[worker]\nscript = \"{}\"\n", worker.display())
        } else {
            String::new()
        };
        let s = Server::start(
            &format!("framework-{mode}"),
            &[("index.php", &front)],
            &format!(
                "[server]\nlisten = \"127.0.0.1:{{PORT}}\"\nroot = \"{{ROOT}}\"\n{worker_section}"
            ),
        );
        let port = s.port;
        let host = format!("askr.test:{port}");

        let h10 = request_proto(
            port,
            "HTTP/1.0",
            "GET",
            "/up?probe=1",
            &[
                ("Host", &host),
                ("Cookie", "laravel_session=a; XSRF-TOKEN=b"),
            ],
            "",
            Duration::from_secs(15),
        );
        let h11 = request_proto(
            port,
            "HTTP/1.1",
            "GET",
            "/up?probe=1",
            &[
                ("Host", &host),
                ("Cookie", "laravel_session=a; XSRF-TOKEN=b"),
            ],
            "",
            Duration::from_secs(15),
        );
        let h2 = request_h2(
            port,
            "/up?probe=1",
            &[("cookie", "laravel_session=a"), ("cookie", "XSRF-TOKEN=b")],
        );

        for (label, r, want_proto, want_host, want_name) in [
            (
                "HTTP/1.0",
                &h10,
                "HTTP/1.0",
                host.clone(),
                "askr.test".to_string(),
            ),
            (
                "HTTP/1.1",
                &h11,
                "HTTP/1.1",
                host.clone(),
                "askr.test".to_string(),
            ),
            (
                "HTTP/2",
                &h2,
                "HTTP/2.0",
                format!("127.0.0.1:{port}"),
                "127.0.0.1".to_string(),
            ),
        ] {
            assert_eq!(
                r.status,
                200,
                "{mode} over {label}: a framework would refuse this request — {}\nlog:\n{}",
                r.body,
                s.log_contents()
            );
            let v: serde_json::Value = serde_json::from_str(&r.body)
                .unwrap_or_else(|e| panic!("{mode} over {label}: not JSON ({e}): {}", r.body));
            assert_eq!(v["protocol"], want_proto, "{mode} over {label}");
            assert_eq!(
                v["host"], want_host,
                "{mode} over {label}: HTTP_HOST is the authority as the client sent it"
            );
            assert_eq!(
                v["server_name"], want_name,
                "{mode} over {label}: SERVER_NAME is that without the port"
            );
            assert_eq!(
                v["cookies"],
                serde_json::json!(["laravel_session", "XSRF-TOKEN"]),
                "{mode} over {label}: both cookies arrive, however many fields carried them"
            );
            assert_eq!(v["uri"], "/up?probe=1", "{mode} over {label}");
        }
    }
}

/// One site's `cache:clear` must not send another site's pages cold.
///
/// `askr_cache_flush()` — what Laravel's `Cache::flush()` and `artisan cache:clear` reach —
/// emptied the response cache for every application in the instance, beside a kv flush
/// that had been scoped since 1.5.1. Response-cache entries now record whose they are.
///
/// End to end over `[[site]]`, because the unit test stores entries with the application
/// given directly, and the thing that has actually gone wrong in this area is the wiring:
/// which application a request, a stored page or a sidecar ends up attributed to.
#[test]
fn one_sites_cache_flush_leaves_another_sites_pages_cached() {
    let dir = unique_dir("rcacheflush");
    std::fs::create_dir_all(dir.join("b")).unwrap();
    std::fs::write(
        dir.join("b/index.php"),
        "<?php header('Askr-Cache: 300'); echo 'b ' . bin2hex(random_bytes(4));",
    )
    .unwrap();
    let a_app = r#"<?php
if (isset($_GET['flush'])) { askr_cache_flush(); echo 'flushed'; exit; }
header('Askr-Cache: 300');
echo 'a ' . bin2hex(random_bytes(4));
"#;
    let s = Server::start_in(
        dir.clone(),
        &[("index.php", a_app)],
        &format!(
            "[server]\nlisten = \"127.0.0.1:{{PORT}}\"\nroot = \"{{ROOT}}\"\n\n\
             [[site]]\nhosts = [\"b.test\"]\nroot = \"{}\"\n\n\
             [cache]\nslots = 64\nresponse_slots = 64\n",
            dir.join("b").to_str().unwrap()
        ),
    );
    let at = |host: &str, path: &str| request(s.port, "GET", path, &[("Host", host)]);

    // Warm both sites' pages.
    let a1 = at("a.test", "/");
    let a2 = at("a.test", "/");
    let b1 = at("b.test", "/");
    let b2 = at("b.test", "/");
    assert_eq!(
        a2.cache_state(),
        "HIT",
        "site A cached; log:\n{}",
        s.log_contents()
    );
    assert_eq!(b2.cache_state(), "HIT", "site B cached");
    assert_eq!(a1.body, a2.body);
    assert_eq!(b1.body, b2.body);

    // Site A clears its cache.
    assert_eq!(at("a.test", "/?flush=1").body.trim(), "flushed");

    let a3 = at("a.test", "/");
    let b3 = at("b.test", "/");
    assert_eq!(
        a3.cache_state(),
        "MISS",
        "A's own pages are gone, as they should be"
    );
    assert_eq!(
        b3.cache_state(),
        "HIT",
        "site B's page must still be cached after site A's cache:clear"
    );
    assert_eq!(b3.body, b1.body, "and it is the same page");
}

/// `--config` is the whole configuration, and must say so rather than ignore flags.
///
/// The file/CLI split is an either/or, not a merge: with `--config` given, every other
/// serve flag was silently dropped. On a real deployment that turned
/// `--workers=4 --worker-script=…` into 20 per-request workers with nothing in the log
/// to explain it. Refusing costs one clear error; ignoring costs an afternoon.
/// A reload must replace **every** worker, or a deploy half-lands.
///
/// The rolling reload is a chain: each rolled worker's exit is what signals the next. If a
/// link is dropped, the roll stops partway and reports success — which on a live site meant
/// requests served by the previous release, including a Vite manifest from before the last
/// build, so the page referenced a stylesheet that 404'd on some requests and not others.
///
/// Sidecars are in the fleet here on purpose: a queue worker recycling on its own during the
/// roll is exactly the event that competes with the chain.
#[test]
fn a_reload_replaces_every_worker() {
    let dir = unique_dir("reloadall");
    let queue_script = dir.join("queue.php");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(&queue_script, "<?php\nusleep(200000);\n").unwrap();

    let s = Server::start_in(
        dir,
        &[("index.php", "<?php echo getmypid();")],
        &format!(
            "[server]\nlisten = \"127.0.0.1:{{PORT}}\"\nroot = \"{{ROOT}}\"\nworkers = \"4\"\n\n\
             [admin]\nlisten = \"127.0.0.1:{{ADMIN}}\"\n\n\
             [queue]\nslots = 64\nworkers = 2\nscript = \"{}\"\n\n\
             [scheduler]\nscript = \"{}\"\n\n\
             [reload]\ncanary = false\n",
            queue_script.to_str().unwrap(),
            queue_script.to_str().unwrap()
        ),
    );
    s.wait_admin();

    let pids_before = s.worker_pids();
    assert!(
        pids_before.len() >= 4,
        "expected the fleet to be up, got {pids_before:?}"
    );

    unsafe { libc::kill(s.pid(), libc::SIGHUP) };

    // Generous: rolling four workers one at a time with a 600 ms settle is a few seconds,
    // and a CI box is slower. The point is what is true once it is finished, not how fast.
    let deadline = std::time::Instant::now() + Duration::from_secs(45);
    let mut survivors: Vec<i32> = Vec::new();
    while std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(500));
        let now = s.worker_pids();
        survivors = pids_before
            .iter()
            .copied()
            .filter(|p| now.contains(p))
            .collect();
        if survivors.is_empty() {
            break;
        }
    }

    assert!(
        survivors.is_empty(),
        "these workers were never rolled: {survivors:?} — a reload that leaves a worker on \
         the old code serves the previous release from a fraction of requests, and says it \
         succeeded. before={pids_before:?}"
    );
}

/// Prints whether the JIT is on in the process that runs it.
const JIT_STATE: &str = "<?php echo 'jit=', \
    (opcache_get_status(false)['jit']['on'] ?? false) ? 'on' : 'off';";

/// Start a server whose scheduler runs `examples/askr-scheduler.php` every 2 seconds against
/// a stand-in for Laravel's kernel. `call` is the body of `Kernel::call()`: `$n` counts the
/// calls in this process from 1, and each call is written to `runs` before it.
fn scheduler_server(name: &str, call: &str) -> (Server, PathBuf) {
    let dir = unique_dir(name);
    let runs = dir.join("runs");
    let autoload = r#"<?php
namespace Illuminate\Contracts\Console { interface Kernel {} }
namespace Symfony\Component\Console\Output {
    class StreamOutput { public function __construct(public $stream) {} }
}
namespace Illuminate\Support\Facades {
    class Date { public static function now() { return time(); } }
}
namespace Illuminate\Console\Scheduling {
    class ScheduleRunCommand {
        protected $startedAt = 0;
        public function startedAt() { return $this->startedAt; }
    }
    class Schedule {
        public $events = [];
        public function events() { return $this->events; }
    }
}
"#;
    let bootstrap = r#"<?php
return new class {
    private array $made = [];
    // One object for each, as the container makes them.
    public function make($abstract) {
        return $this->made[$abstract] ??= interface_exists($abstract) ? $this->kernel() : new $abstract;
    }
    private function kernel() {
        return new class($this) implements Illuminate\Contracts\Console\Kernel {
            private int $n = 0;
            public function __construct(private $app) {}
            public function bootstrap() {}
            public function call($command, $parameters, $output) {
                $n = ++$this->n;
                file_put_contents('{RUNS}', intdiv(time(), 2) . "\n", FILE_APPEND);
                {CALL}
                return 0;
            }
        };
    }
};
"#
    .replace("{RUNS}", runs.to_str().unwrap())
    .replace("{CALL}", call);
    let script = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../examples/askr-scheduler.php"
    );
    let base = dir.join("app");
    let s = Server::start_in_with_env(
        dir,
        &[
            ("index.php", JIT_STATE),
            ("vendor/autoload.php", autoload),
            ("bootstrap/app.php", &bootstrap),
        ],
        &format!(
            "[server]\nlisten = \"127.0.0.1:{{PORT}}\"\nroot = \"{{ROOT}}\"\nworkers = \"1\"\n\n\
             [scheduler]\nscript = \"{script}\"\n"
        ),
        &[
            ("ASKR_APP_BASE", base.to_str().unwrap()),
            ("ASKR_SCHEDULER_INTERVAL", "2"),
            // As in production: `askr-run.sh` starts PHP with the tracing JIT.
            (
                "ASKR_PHP_INI",
                "opcache.enable=1\nopcache.enable_cli=1\nopcache.jit=tracing\n\
                 opcache.jit_buffer_size=16M",
            ),
        ],
    );
    (s, runs)
}

/// The intervals the scheduler ran in, once there are `n` of them.
fn scheduler_runs(runs: &std::path::Path, n: usize) -> Vec<i64> {
    let read = || -> Vec<i64> {
        fake_log(runs)
            .lines()
            .filter_map(|l| l.parse().ok())
            .collect()
    };
    wait_for("the scheduler's runs", Duration::from_secs(30), || {
        read().len() >= n
    });
    read()
}

/// `schedule:run` stays until the minute is over when the application has sub-minute tasks,
/// and returns just inside the next minute. The scheduler
/// slept past that one: one minute in 61, and a nightly backup due on it was never taken.
#[test]
fn the_scheduler_serves_the_interval_a_long_run_ended_in() {
    let (_s, runs) = scheduler_server(
        "schedlong",
        "if ($n === 1) { $end = (intdiv(time(), 2) + 1) * 2; while (microtime(true) < $end + 0.05) usleep(10000); }",
    );
    let got = scheduler_runs(&runs, 4);
    assert!(
        got.windows(2).all(|w| w[1] == w[0] + 1),
        "an interval was skipped or served twice: {got:?}"
    );
}

/// `schedule:run` repeats sub-minute tasks until the end of the minute its command object
/// was made in, and Artisan keeps that object. Unless the scheduler moves its clock, only a
/// process's first run repeats anything. `scripts/scheduler-smoke.sh` has the real Laravel.
#[test]
fn the_scheduler_tells_each_run_what_time_it_is() {
    let (s, runs) = scheduler_server(
        "schedclock",
        "$at = $this->app->make(Illuminate\\Console\\Scheduling\\ScheduleRunCommand::class)->startedAt(); \
         file_put_contents('php://stderr', 'run ' . $n . ' is ' . (time() - $at) . \"s old\\n\");",
    );
    scheduler_runs(&runs, 3);
    wait_for("the third run's clock", Duration::from_secs(5), || {
        s.log_contents().contains("run 3 is ")
    });
    let log = s.log_contents();
    for n in 1..=3 {
        assert!(
            (0..=1).any(|age| log.contains(&format!("run {n} is {age}s old"))),
            "run {n} was given an old time:\n{log}"
        );
    }
}

/// PHP 8.5.12's tracing JIT corrupts return values in the scheduler's process, which then
/// runs nothing and crashes, leaving `withoutOverlapping()` locks behind. The web workers
/// keep the JIT; the scheduler turns it off for itself.
#[test]
fn the_scheduler_runs_without_the_jit() {
    let (s, runs) = scheduler_server(
        "schedjit",
        "ob_start(); require getenv('ASKR_APP_BASE') . '/index.php'; \
         file_put_contents('php://stderr', 'scheduler ' . ob_get_clean() . \"\\n\");",
    );
    assert_eq!(
        get(s.port, "/").body,
        "jit=on",
        "the JIT is not on for the web workers, so this test proves nothing"
    );
    scheduler_runs(&runs, 1);
    wait_for("the scheduler's JIT state", Duration::from_secs(5), || {
        s.log_contents().contains("scheduler jit=")
    });
    let log = s.log_contents();
    assert!(log.contains("scheduler jit=off"), "{log}");
}

/// An exception out of `schedule:run` is reported and the scheduler goes on. The report used
/// a constant that only PHP's CLI has, so it ended the process it was there to save.
#[test]
fn the_scheduler_survives_an_exception_and_says_so() {
    let (s, runs) = scheduler_server(
        "schedthrow",
        "if ($n === 2) { throw new TypeError('from the test'); }",
    );
    let got = scheduler_runs(&runs, 4);
    let log = s.log_contents();
    assert!(
        log.contains("TypeError escaped schedule:run") && log.contains("from the test"),
        "the exception was not reported:\n{log}"
    );
    assert!(!log.contains("Undefined constant"), "{log}");
    assert!(
        got.windows(2).all(|w| w[1] == w[0] + 1),
        "the exception cost an interval: {got:?}"
    );
}

/// Auto-TLS has to be expressible in a config file.
///
/// It used to be CLI-only, and since `--config` is the whole configuration rather than a
/// set of defaults, that made auto-TLS and a config file mutually exclusive — so
/// "auto-TLS behind a proxy" was unreachable, because `trusted_proxies` is file-only.
///
/// Issuing a real certificate needs a CA, so this asserts the next best thing: the
/// section parses, validates, and the ACME step actually runs from the config path. A
/// bogus directory URL means it fails *there* rather than at "unknown field `acme`",
/// which is exactly the difference between wired up and not.
#[test]
fn acme_can_be_configured_from_a_config_file() {
    let dir = unique_dir("acmecfg");
    std::fs::create_dir_all(dir.join("app")).unwrap();
    std::fs::write(dir.join("app/index.php"), "<?php echo 'ok';").unwrap();
    let cfg = dir.join("askr.toml");
    // A directory URL nothing is listening on: the ACME client must be reached and fail.
    let dead = free_port();
    std::fs::write(
        &cfg,
        format!(
            "[server]\nlisten = \"127.0.0.1:{}\"\nroot = \"{}\"\n\
             force_https = true\ntrusted_proxies = [\"172.17.0.1\"]\n\n\
             [acme]\nenabled = true\ndomains = [\"askr-test.invalid\"]\n\
             email = \"admin@askr-test.invalid\"\ndir = \"{}\"\n\
             directory_url = \"http://127.0.0.1:{dead}/dir\"\nhttp = \"127.0.0.1:{}\"\n",
            free_port(),
            dir.join("app").to_str().unwrap(),
            dir.join("acme").to_str().unwrap(),
            free_port(),
        ),
    )
    .unwrap();

    let out = Command::new(env!("CARGO_BIN_EXE_askr"))
        .args(["serve", "--config", cfg.to_str().unwrap()])
        .output()
        .expect("run askr");
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );

    assert!(
        !text.contains("unknown field"),
        "the [acme] section must be understood, not rejected as unknown: {text}"
    );
    assert!(
        text.to_lowercase().contains("acme") || text.contains("directory"),
        "expected the failure to come from the ACME step, so we know the config path \
         reached it: {text}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn config_file_with_conflicting_flags_is_refused() {
    let dir = unique_dir("configflags");
    std::fs::create_dir_all(dir.join("app")).unwrap();
    std::fs::write(dir.join("app/index.php"), "<?php echo 'ok';").unwrap();
    let cfg = dir.join("askr.toml");
    std::fs::write(
        &cfg,
        format!(
            "[server]\nlisten = \"127.0.0.1:{}\"\nroot = \"{}\"\n",
            free_port(),
            dir.join("app").to_str().unwrap()
        ),
    )
    .unwrap();

    let out = Command::new(env!("CARGO_BIN_EXE_askr"))
        .args(["serve", "--config", cfg.to_str().unwrap(), "--workers", "4"])
        .output()
        .expect("run askr");
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success(), "should refuse; stderr: {err}");
    assert!(
        err.contains("--workers"),
        "the error must name the ignored flag: {err}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

// --- upstream sites -------------------------------------------------------

/// The egress proxy: a request to `/{route}/…` reaches the route's target and nothing
/// else, with the key from its file in place of whatever the client sent, and without the
/// client's cookies or origin. A rotated key is read again on reload; a missing one is a
/// 503. On Linux, PHP cannot read the key file. A proxy that dies is started again and
/// still hears reloads.
#[test]
fn the_egress_proxy_adds_a_key_php_cannot_read() {
    let echo = EchoUpstream::start(free_port());
    // The proxy withholds an answer that carries the key: the echo leaves it out.
    echo.auth.store(1, std::sync::atomic::Ordering::SeqCst);
    let last = || echo.last.lock().unwrap().clone();
    let keys = unique_dir("egress-keys");
    let key = keys.join("openai.key");
    std::fs::write(&key, "sk-egress-test-first\n").unwrap();
    let egress_port = free_port();
    let dir = unique_dir("egress");
    let s = Server::start_in(
        dir.clone(),
        &[(
            "index.php",
            "<?php if (isset($_GET['pid'])) { echo getmypid(); exit; } \
             if (isset($_GET['link'])) { @mkdir(__DIR__ . '/a'); @mkdir(__DIR__ . '/b'); \
             $t = __DIR__ . '/a/f' . getmypid(); touch($t); \
             $ok = @link($t, __DIR__ . '/b/f' . getmypid()); \
             echo $ok ? 'linked' : 'failed: ' . (error_get_last()['message'] ?? ''); exit; } \
             $f = $_GET['f'] ?? ''; $k = $f === '' ? false : @file_get_contents($f); \
             echo $k === false ? 'unreadable' : 'read';",
        )],
        &r#"
[server]
listen = "127.0.0.1:{PORT}"
root = "{ROOT}"
workers = "1"

[admin]
listen = "127.0.0.1:{ADMIN}"

[egress]
listen = "127.0.0.1:{EGRESS}"

[[egress.route]]
name = "openai"
target = "http://127.0.0.1:{ECHO}"
secret_file = "{KEY}"

[[egress.route]]
name = "narrow"
target = "http://127.0.0.1:{ECHO}"
secret_file = "{KEY}"
paths = ["/v1/chat"]
methods = ["POST"]
rate = 3
"#
        .replace("{EGRESS}", &egress_port.to_string())
        .replace("{ECHO}", &echo.port.to_string())
        .replace("{KEY}", key.to_str().unwrap()),
    );
    let via = |path: &str, headers: &[(&str, &str)]| {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let r = request_with_body(egress_port, "POST", path, headers, r#"{"model":"x"}"#);
            if r.status != 0 || Instant::now() >= deadline {
                return r;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    };

    let r = via(
        "/openai/v1/responses?stream=true",
        &[
            ("Authorization", "Bearer what-php-thinks"),
            ("Cookie", "laravel_session=abc"),
            ("X-Forwarded-For", "203.0.113.9"),
            ("Content-Type", "application/json"),
        ],
    );
    assert_eq!(r.status, 200, "{}\n{}", r.body, s.log_contents());
    assert!(r.body.contains("authorization: [redacted]"), "{}", r.body);
    let seen = last().to_ascii_lowercase();
    assert!(
        r.body.contains("POST /v1/responses?stream=true "),
        "{}",
        r.body
    );
    assert!(
        seen.contains("authorization: bearer sk-egress-test-first"),
        "{}",
        r.body
    );
    assert!(
        !seen.contains("what-php-thinks"),
        "the client's own credentials: {}",
        r.body
    );
    assert!(!seen.contains("laravel_session"), "cookies: {}", r.body);
    assert!(
        !seen.contains("203.0.113.9"),
        "the client's origin: {}",
        r.body
    );
    assert!(
        seen.contains(&format!("host: 127.0.0.1:{}", echo.port)),
        "{}",
        r.body
    );
    assert!(r.body.contains(r#"BODY:{"model":"x"}"#), "{}", r.body);

    // An answer that carries the key back is not PHP's to read: in a header it is a
    // 502, in the body the rest of the answer is withheld.
    let counts = || {
        let st: serde_json::Value = serde_json::from_str(&s.admin_status()).unwrap();
        let route = &st["egress"][0];
        (
            route["forwarded"].as_u64().unwrap(),
            route["failed"].as_u64().unwrap(),
        )
    };
    let before = counts();
    echo.auth.store(2, std::sync::atomic::Ordering::SeqCst);
    let r = via("/openai/v1/echo", &[]);
    assert_eq!(r.status, 502, "{}", r.body);
    // A failure, and not a forwarded call as well.
    let after = counts();
    assert_eq!(after, (before.0, before.1 + 1), "forwarded, failed");
    assert!(!r.body.contains("sk-egress"), "{}", r.body);
    assert!(
        r.header("x-echo-authorization").is_none(),
        "{:?}",
        r.headers
    );
    echo.auth.store(0, std::sync::atomic::Ordering::SeqCst);
    let r = request_with_body(egress_port, "POST", "/openai/v1/echo", &[], "{}");
    assert!(!r.body.contains("sk-egress"), "{}", r.body);
    assert!(
        last().contains("sk-egress-test-first"),
        "the key was sent: {}",
        last()
    );
    wait_for(
        "the withheld answer in the log",
        Duration::from_secs(5),
        || s.log_has("the API's answer carried the route's key"),
    );
    echo.auth.store(1, std::sync::atomic::Ordering::SeqCst);

    // Nowhere but the route's target.
    assert_eq!(via("/openai/v1/../../admin", &[]).status, 400);
    assert_eq!(via("/openai/v1/%2e%2e/x", &[]).status, 400);
    assert_eq!(via("/stripe/v1/charges", &[]).status, 404);
    // TRACE would echo the key back: never forwarded, on any route.
    let r = request_with_body(egress_port, "TRACE", "/openai/v1/x", &[], "");
    assert_eq!(r.status, 405, "{}", r.body);
    assert!(!r.body.contains("sk-egress"), "{}", r.body);
    // The method the API runs is the one sent, not one a header asks for.
    let r = via("/openai/v1/x", &[("X-HTTP-Method-Override", "DELETE")]);
    assert_eq!(r.status, 200, "{}", r.body);
    assert!(
        !r.body.to_ascii_lowercase().contains("method-override"),
        "{}",
        r.body
    );

    // A route with limits: one method, one path and what lies below it, a rate.
    let r = request_with_body(egress_port, "GET", "/narrow/v1/chat/x", &[], "");
    assert_eq!(r.status, 405, "{}", r.body);
    assert_eq!(r.header("allow"), Some("POST"));
    assert_eq!(via("/narrow/v1/files", &[]).status, 403);
    assert_eq!(via("/narrow/v1/chatter", &[]).status, 403);
    assert_eq!(via("/narrow/v1/chat/x%2F..%2F..%2Ffiles", &[]).status, 403);
    assert_eq!(via("/narrow/v1/chat/x%252F..%252Ffiles", &[]).status, 403);
    for _ in 0..3 {
        assert_eq!(via("/narrow/v1/chat/completions", &[]).status, 200);
    }
    let r = via("/narrow/v1/chat/completions", &[]);
    assert_eq!(r.status, 429, "{}", r.body);
    assert!(r.header("retry-after").is_some(), "{:?}", r.headers);

    // A rotated key is read again on reload.
    std::fs::write(&key, "sk-egress-test-second").unwrap();
    s.signal(libc::SIGHUP);
    wait_for("the rotated key", Duration::from_secs(5), || {
        via("/openai/v1/x", &[]).status == 200 && last().contains("sk-egress-test-second")
    });
    // And a key that is gone is a 503, not a request without one.
    std::fs::remove_file(&key).unwrap();
    s.signal(libc::SIGHUP);
    wait_for("the missing key", Duration::from_secs(5), || {
        via("/openai/v1/x", &[]).status == 503
    });

    let st: serde_json::Value = serde_json::from_str(&s.admin_status()).unwrap();
    let route = &st["egress"][0];
    assert_eq!(route["name"], "openai", "{st}");
    assert_eq!(route["secret"], "missing", "{st}");
    assert!(route["forwarded"].as_u64().unwrap() >= 2, "{st}");
    assert!(route["refused"].as_u64().unwrap() >= 1, "{st}");
    let narrow = &st["egress"][1];
    assert_eq!(narrow["name"], "narrow", "{st}");
    assert_eq!(narrow["forwarded"], 3, "{st}");
    assert_eq!(narrow["refused"], 5, "{st}");
    assert_eq!(narrow["limited"], 1, "{st}");

    // PHP can't read the key file where Landlock can hide it — even from a worker that
    // started while the file was gone, once the key is written back.
    let pid = || {
        get(s.port, "/?pid=1")
            .body
            .trim()
            .parse::<i32>()
            .unwrap_or(0)
    };
    let before = pid();
    assert!(before > 0, "{}", s.log_contents());
    unsafe { libc::kill(before, libc::SIGKILL) };
    wait_for(
        "a worker started without the key",
        Duration::from_secs(10),
        || {
            let now = pid();
            now > 0 && now != before
        },
    );
    std::fs::write(&key, "sk-egress-test-third").unwrap();
    let r = get(s.port, &format!("/?f={}", key.to_str().unwrap()));
    if cfg!(target_os = "linux") {
        assert_eq!(r.body, "unreadable", "{}", s.log_contents());
    }
    // Nor from a worker that started while a new key lay beside the old one, written to
    // be renamed over it: Landlock grants files, not names, and the file beside it used
    // to be granted — so once renamed, the key was readable.
    let next = keys.join("openai.key.new");
    std::fs::write(&next, "sk-egress-test-renamed").unwrap();
    let before = pid();
    unsafe { libc::kill(before, libc::SIGKILL) };
    wait_for(
        "a worker started beside the new key",
        Duration::from_secs(10),
        || {
            let now = pid();
            now > 0 && now != before
        },
    );
    std::fs::rename(&next, &key).unwrap();
    let r = get(s.port, &format!("/?f={}", key.to_str().unwrap()));
    if cfg!(target_os = "linux") {
        assert_eq!(r.body, "unreadable", "{}", s.log_contents());
        // Hiding takes nothing else away: a file still moves between directories PHP
        // may read (it failed with EXDEV).
        assert_eq!(get(s.port, "/?link=1").body, "linked");
    }
    std::fs::write(&key, "sk-egress-test-third").unwrap();

    // A proxy that dies is started again, and the new one reads a rotated key on reload.
    // It is forked from a master that has threads and runtimes by now: on macOS it used
    // to abort as it loaded the system's roots, every time; and it shared tokio's signal
    // pipe with the master, which could take its SIGHUP.
    let proxies = || {
        s.log_contents()
            .lines()
            .filter(|l| l.contains("egress proxy started"))
            .filter_map(|l| {
                // The log may be coloured: drop the escape sequences first.
                let mut plain = String::new();
                let mut chars = l.chars();
                while let Some(c) = chars.next() {
                    if c == '\x1b' {
                        chars.by_ref().find(|c| c.is_ascii_alphabetic());
                    } else {
                        plain.push(c);
                    }
                }
                plain
                    .split("pid=")
                    .nth(1)?
                    .split_whitespace()
                    .next()?
                    .parse()
                    .ok()
            })
            .collect::<Vec<i32>>()
    };
    let first = *proxies().last().unwrap();
    // The proxy holds the keys: it runs under the same seccomp filter as a sandboxed
    // worker, so a flaw in it cannot start a program.
    // One filter more than the master that forked it: a container may have put one on
    // every process already.
    if cfg!(target_os = "linux") {
        let field = |pid: &str, name: &str| -> Option<String> {
            let status = std::fs::read_to_string(format!("/proc/{pid}/status")).ok()?;
            status
                .lines()
                .find_map(|l| l.strip_prefix(name))
                .map(|v| v.trim().to_string())
        };
        let me = first.to_string();
        let parent = field(&me, "PPid:").unwrap();
        match (
            field(&me, "Seccomp_filters:"),
            field(&parent, "Seccomp_filters:"),
        ) {
            (Some(own), Some(master)) => assert!(
                own.parse::<u32>().unwrap() > master.parse::<u32>().unwrap(),
                "the proxy has {own} seccomp filters, the master {master}"
            ),
            // Before Linux 5.9: no count, only whether there is a filter.
            _ => assert_eq!(field(&me, "Seccomp:").as_deref(), Some("2")),
        }
    }
    unsafe { libc::kill(first, libc::SIGKILL) };
    wait_for("a new proxy", Duration::from_secs(10), || {
        proxies().len() >= 2
            && via("/openai/v1/x", &[]).status == 200
            && last().contains("sk-egress-test-third")
    });
    std::fs::write(&key, "sk-egress-test-fourth").unwrap();
    s.signal(libc::SIGHUP);
    wait_for(
        "the new proxy to read the key again",
        Duration::from_secs(5),
        || via("/openai/v1/x", &[]).status == 200 && last().contains("sk-egress-test-fourth"),
    );
    let _ = std::fs::remove_dir_all(&keys);
}

/// A stand-in for an application that is its own HTTP server (Laravel Rust): it answers
/// every request with what it received — request line, headers, body — so a test can see
/// exactly what Askr forwarded. `Connection: close` on every reply, so Askr never holds a
/// pooled connection to a listener the test stops.
struct EchoUpstream {
    port: u16,
    /// The last request, as received.
    last: std::sync::Arc<std::sync::Mutex<String>>,
    /// What it does with an `Authorization` it receives: 0 echoes it, 1 echoes it as
    /// `[redacted]` (the egress proxy withholds an answer that carries its key), 2 echoes
    /// it and sends it back in an `X-Echo-Authorization` header as well.
    auth: std::sync::Arc<std::sync::atomic::AtomicU8>,
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl EchoUpstream {
    fn start(port: u16) -> EchoUpstream {
        // The port may still be held for a moment by the listener a restart just dropped.
        let deadline = Instant::now() + Duration::from_secs(5);
        let listener = loop {
            match TcpListener::bind(("127.0.0.1", port)) {
                Ok(l) => break l,
                Err(e) if Instant::now() < deadline => {
                    let _ = e;
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(e) => panic!("echo upstream could not bind {port}: {e}"),
            }
        };
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = stop.clone();
        let last = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let auth = std::sync::Arc::new(std::sync::atomic::AtomicU8::new(0));
        let (last_w, auth_r) = (last.clone(), auth.clone());
        let thread = std::thread::spawn(move || {
            for conn in listener.incoming() {
                if flag.load(std::sync::atomic::Ordering::SeqCst) {
                    break;
                }
                let Ok(mut conn) = conn else { continue };
                let _ = conn.set_read_timeout(Some(Duration::from_secs(5)));
                let mut reader = BufReader::new(conn.try_clone().unwrap());
                let mut head = String::new();
                let mut len = 0usize;
                let mut chunked = false;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                    let lower = line.to_ascii_lowercase();
                    if let Some(v) = lower.strip_prefix("content-length:") {
                        len = v.trim().parse().unwrap_or(0);
                    }
                    chunked |= lower.starts_with("transfer-encoding:") && lower.contains("chunked");
                    head.push_str(&line);
                }
                let mut body = vec![0u8; len];
                let _ = reader.read_exact(&mut body);
                // A chunked body is read as an application would; one cut off midway
                // (the proxy gave up on it) gets no answer.
                if chunked {
                    let mut whole = true;
                    loop {
                        let mut size = String::new();
                        if reader.read_line(&mut size).unwrap_or(0) == 0 {
                            whole = false;
                            break;
                        }
                        let n = usize::from_str_radix(size.trim(), 16).unwrap_or(0);
                        let mut chunk = vec![0u8; n + 2];
                        if reader.read_exact(&mut chunk).is_err() {
                            whole = false;
                            break;
                        }
                        if n == 0 {
                            break;
                        }
                        body.extend_from_slice(&chunk[..n]);
                    }
                    if !whole {
                        continue;
                    }
                }
                let reply = format!("UPSTREAM\n{head}\nBODY:{}", String::from_utf8_lossy(&body));
                *last_w.lock().unwrap() = reply.clone();
                let mode = auth_r.load(std::sync::atomic::Ordering::SeqCst);
                let sent = head
                    .lines()
                    .find(|l| l.to_ascii_lowercase().starts_with("authorization:"))
                    .map(|l| l["authorization:".len()..].trim().to_string());
                let reply = match (&sent, mode) {
                    (Some(a), 1) => reply.replace(a.as_str(), "[redacted]"),
                    _ => reply,
                };
                let extra = match (&sent, mode) {
                    (Some(a), 2) => format!("X-Echo-Authorization: {a}\r\n"),
                    _ => String::new(),
                };
                let _ = write!(
                    conn,
                    "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\n\
                     {extra}Connection: close\r\n\r\n{reply}",
                    reply.len()
                );
            }
        });
        EchoUpstream {
            port,
            last,
            auth,
            stop,
            thread: Some(thread),
        }
    }

    /// Stop listening: from here on, connections to the port are refused.
    fn stop(mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::SeqCst);
        let _ = TcpStream::connect(("127.0.0.1", self.port)); // wake the accept
        if let Some(t) = self.thread.take() {
            let _ = t.join();
        }
    }
}

#[test]
fn an_upstream_site_gets_forwarding_headers_it_can_trust() {
    let up = EchoUpstream::start(free_port());
    // No index.php: an upstream application needs no PHP entry point.
    let s = Server::start(
        "upstream",
        &[("build/app.js", "console.log(1)")],
        &r#"
[server]
listen = "127.0.0.1:{PORT}"
root = "{ROOT}"
workers = "1"
upstream = "127.0.0.1:{UP}"
"#
        .replace("{UP}", &up.port.to_string()),
    );

    // A client lying about who it is: none of it may reach the application.
    let r = request(
        s.port,
        "GET",
        "/hello?x=1",
        &[
            ("Host", "app.test"),
            ("X-Forwarded-For", "6.6.6.6"),
            ("X-Forwarded-Proto", "https"),
            ("X-Forwarded-Host", "evil.test"),
            ("Forwarded", "for=6.6.6.6"),
        ],
    );
    assert_eq!(r.status, 200, "{}", s.log_contents());
    let seen = r.body.to_ascii_lowercase();
    assert!(
        seen.starts_with("upstream\nget /hello?x=1 http/1.1"),
        "{seen}"
    );
    assert!(
        seen.contains("host: app.test\r\n"),
        "Host must pass through: {seen}"
    );
    assert!(seen.contains("x-forwarded-for: 127.0.0.1\r\n"), "{seen}");
    assert!(seen.contains("x-forwarded-proto: http\r\n"), "{seen}");
    assert!(seen.contains("x-forwarded-host: app.test\r\n"), "{seen}");
    assert!(
        !seen.contains("6.6.6.6") && !seen.contains("evil.test"),
        "{seen}"
    );
    assert!(!seen.contains("\r\nforwarded:"), "{seen}");

    // A file in the docroot is Askr's to serve; the application never sees it.
    let r = get(s.port, "/build/app.js");
    assert_eq!(r.body, "console.log(1)");
    assert!(r
        .header("cache-control")
        .unwrap_or("")
        .contains("immutable"));

    // The body goes through.
    let r = request_with_body(
        s.port,
        "POST",
        "/form",
        &[("Content-Type", "text/plain")],
        "a=1&b=2",
    );
    assert!(r.body.ends_with("BODY:a=1&b=2"), "{}", r.body);

    up.stop();
}

/// The gap nginx answers with 502s: an application that stops accepting on SIGTERM and
/// is started again by its supervisor. Askr holds the request and retries until it is
/// back; only an upstream that stays down past `upstream_retry` gets a 502.
#[test]
fn a_restarting_upstream_is_a_pause_not_a_502() {
    let port = free_port();
    let up = EchoUpstream::start(port);
    let s = Server::start(
        "upstream-restart",
        &[],
        &r#"
[server]
listen = "127.0.0.1:{PORT}"
root = "{ROOT}"
workers = "1"
upstream = "127.0.0.1:{UP}"
upstream_retry = 3
"#
        .replace("{UP}", &port.to_string()),
    );
    assert_eq!(get(s.port, "/").status, 200);

    up.stop();
    let back = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(1000));
        EchoUpstream::start(port)
    });
    let t0 = Instant::now();
    let r = request(s.port, "POST", "/during-restart", &[]);
    assert_eq!(r.status, 200, "{}\n{}", r.body, s.log_contents());
    assert!(r.body.starts_with("UPSTREAM"), "{}", r.body);
    assert!(
        t0.elapsed() >= Duration::from_millis(800),
        "it waited for the restart"
    );

    back.join().unwrap().stop();
    let t0 = Instant::now();
    let r = request(s.port, "GET", "/gone", &[]);
    assert_eq!(r.status, 502, "{}", r.body);
    assert!(r.body.contains("unreachable"), "{}", r.body);
    assert!(
        t0.elapsed() < Duration::from_secs(10),
        "gave up after upstream_retry"
    );
}

/// A request body too large to hold streams to the upstream instead of being read whole
/// first — and still waits out a restart, since it is only sent once a connection is
/// open. Past `max_body_size` without a declared length, it is a 413 while it streams.
#[test]
fn a_large_upload_streams_to_the_upstream_and_waits_out_a_restart() {
    let port = free_port();
    let s = Server::start(
        "upstream-upload",
        &[],
        &r#"
[server]
listen = "127.0.0.1:{PORT}"
root = "{ROOT}"
workers = "1"
upstream = "127.0.0.1:{UP}"
upstream_retry = 5
max_body_size = "256K"
"#
        .replace("{UP}", &port.to_string()),
    );
    // Not listening yet: the upload waits for it, as a restart would make it.
    let back = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(800));
        EchoUpstream::start(port)
    });
    let big = "u".repeat(200_000);
    let t0 = Instant::now();
    let r = request_with_body(s.port, "POST", "/upload", &[], &big);
    assert_eq!(
        r.status,
        200,
        "{}\n{}",
        &r.body[..r.body.len().min(500)],
        s.log_contents()
    );
    assert!(
        r.body.ends_with(&format!("BODY:{big}")),
        "the whole body arrived"
    );
    assert!(
        r.body.contains("content-length: 200000"),
        "its length was passed on"
    );
    assert!(
        t0.elapsed() >= Duration::from_millis(600),
        "it waited for the upstream"
    );
    let up = back.join().unwrap();

    // Only a little over the limit, so what is left unread when Askr answers fits in the
    // socket's buffers and the client can read the answer.
    let chunk = "u".repeat(100_000);
    let chunked: String = (0..3)
        .map(|_| format!("{:x}\r\n{chunk}\r\n", chunk.len()))
        .collect::<String>()
        + "0\r\n\r\n";
    let t0 = Instant::now();
    let r = request_with_body(
        s.port,
        "POST",
        "/upload",
        &[("Transfer-Encoding", "chunked")],
        &chunked,
    );
    assert_eq!(r.status, 413, "{}", r.body);
    assert!(
        t0.elapsed() < Duration::from_secs(2),
        "answered at once, not after the upstream gives up on the body"
    );
    up.stop();
}

#[test]
fn upstream_config_mistakes_are_refused_at_startup() {
    for (bad, says) in [
        (
            r#"upstream = "https://127.0.0.1:9""#,
            "https upstreams are not supported",
        ),
        (r#"upstream = "127.0.0.1""#, "has no port"),
        (r#"upstream_retry = 5"#, "but no upstream"),
    ] {
        let dir = unique_dir("upstream-bad");
        let cfg = dir.join("askr.toml");
        std::fs::write(
            &cfg,
            format!(
                "[server]\nlisten = \"127.0.0.1:{}\"\nroot = \"{}\"\n{bad}\n",
                free_port(),
                dir.join("app").to_str().unwrap()
            ),
        )
        .unwrap();
        let out = Command::new(env!("CARGO_BIN_EXE_askr"))
            .args(["serve", "--config", cfg.to_str().unwrap()])
            .output()
            .expect("run askr");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{bad} should be refused");
        assert!(err.contains(says), "{bad}: expected {says:?} in {err}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

// --- Pusher apps ----------------------------------------------------------

/// A WebSocket client as small and raw as the HTTP one above: enough of RFC 6455 to
/// speak Pusher's protocol to Askr (text frames, masked from the client; server frames
/// unmasked, as the RFC requires).
struct Ws {
    sock: TcpStream,
}

impl Ws {
    fn connect(port: u16, path: &str) -> Ws {
        let mut sock = TcpStream::connect(("127.0.0.1", port)).unwrap();
        write!(
            sock,
            "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nUpgrade: websocket\r\n\
             Connection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
             Sec-WebSocket-Version: 13\r\n\r\n"
        )
        .unwrap();
        // Byte by byte, so nothing after the handshake is read into a buffer and lost.
        let mut head = Vec::new();
        let mut b = [0u8; 1];
        sock.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        while !head.ends_with(b"\r\n\r\n") {
            sock.read_exact(&mut b).unwrap();
            head.push(b[0]);
        }
        let head = String::from_utf8_lossy(&head);
        assert!(head.starts_with("HTTP/1.1 101"), "no upgrade: {head}");
        Ws { sock }
    }

    fn send(&mut self, text: &str) {
        let p = text.as_bytes();
        let mut f = vec![0x81u8];
        if p.len() < 126 {
            f.push(0x80 | p.len() as u8);
        } else {
            f.push(0x80 | 126);
            f.extend_from_slice(&(p.len() as u16).to_be_bytes());
        }
        let mask = [0x12u8, 0x34, 0x56, 0x78];
        f.extend_from_slice(&mask);
        f.extend(p.iter().enumerate().map(|(i, b)| b ^ mask[i % 4]));
        self.sock.write_all(&f).unwrap();
    }

    /// The next text message, `CLOSE <code>` for a close frame, or `None` when nothing
    /// arrives within `wait`.
    fn recv(&mut self, wait: Duration) -> Option<String> {
        self.sock.set_read_timeout(Some(wait)).unwrap();
        let mut h = [0u8; 2];
        self.sock.read_exact(&mut h).ok()?;
        let mut len = (h[1] & 0x7f) as usize;
        if len == 126 {
            let mut e = [0u8; 2];
            self.sock.read_exact(&mut e).ok()?;
            len = u16::from_be_bytes(e) as usize;
        } else if len == 127 {
            let mut e = [0u8; 8];
            self.sock.read_exact(&mut e).ok()?;
            len = u64::from_be_bytes(e) as usize;
        }
        let mut payload = vec![0u8; len];
        self.sock.read_exact(&mut payload).ok()?;
        match h[0] & 0x0f {
            0x8 => Some(format!(
                "CLOSE {}",
                payload
                    .get(..2)
                    .map_or(0, |c| u16::from_be_bytes([c[0], c[1]]))
            )),
            _ => Some(String::from_utf8_lossy(&payload).into_owned()),
        }
    }

    /// Connect, and return the socket with the id Pusher's handshake gave it.
    fn pusher(port: u16, key: &str) -> (Ws, String) {
        let mut ws = Ws::connect(port, &format!("/app/{key}?protocol=7&client=js"));
        let hello = ws
            .recv(Duration::from_secs(5))
            .expect("connection_established");
        let v: serde_json::Value = serde_json::from_str(&hello).unwrap();
        assert_eq!(v["event"], "pusher:connection_established", "{hello}");
        let data: serde_json::Value = serde_json::from_str(v["data"].as_str().unwrap()).unwrap();
        let sid = data["socket_id"].as_str().unwrap().to_string();
        (ws, sid)
    }

    fn subscribe(&mut self, channel: &str) {
        self.send(&format!(
            r#"{{"event":"pusher:subscribe","data":{{"channel":"{channel}"}}}}"#
        ));
        let reply = self.recv(Duration::from_secs(5)).unwrap();
        assert!(reply.contains("subscription_succeeded"), "{reply}");
    }
}

/// A trigger signed the way Pusher's server libraries (and Laravel's, PHP and Rust)
/// sign one.
fn trigger(port: u16, id: &str, key: &str, secret: &str, body: &str) -> Resp {
    use hmac::{Hmac, KeyInit, Mac};
    use md5::{Digest, Md5};
    let hex = |b: &[u8]| b.iter().map(|x| format!("{x:02x}")).collect::<String>();
    let path = format!("/apps/{id}/events");
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let query = format!(
        "auth_key={key}&auth_timestamp={ts}&auth_version=1.0&body_md5={}",
        hex(&Md5::digest(body.as_bytes()))
    );
    let mut mac = Hmac::<sha2::Sha256>::new_from_slice(secret.as_bytes()).unwrap();
    mac.update(format!("POST\n{path}\n{query}").as_bytes());
    let sig = hex(&mac.finalize().into_bytes());
    request_with_body(
        port,
        "POST",
        &format!("{path}?{query}&auth_signature={sig}"),
        &[("Content-Type", "application/json")],
        body,
    )
}

const TWO_APPS: &str = r#"
[server]
listen = "127.0.0.1:{PORT}"
root = "{ROOT}"
workers = "2"

[[pusher.app]]
id = "shop"
key = "shop-key"
secret = "shop-secret"

[[pusher.app]]
id = "blog"
key = "blog-key"
secret = "blog-secret"
"#;

/// Subscribe to a presence channel the way Echo does after `/broadcasting/auth`: with
/// `channel_data` and its signature. Returns the reply.
fn presence_subscribe(ws: &mut Ws, sid: &str, secret: &str, channel: &str, user: &str) -> String {
    use hmac::{Hmac, KeyInit, Mac};
    let mut mac = Hmac::<sha2::Sha256>::new_from_slice(secret.as_bytes()).unwrap();
    mac.update(format!("{sid}:{channel}:{user}").as_bytes());
    let sig: String = mac
        .finalize()
        .into_bytes()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let msg = serde_json::json!({
        "event": "pusher:subscribe",
        "data": {"channel": channel, "auth": format!("key:{sig}"), "channel_data": user},
    });
    ws.send(&msg.to_string());
    ws.recv(Duration::from_secs(5))
        .expect("a subscription reply")
}

/// The `data` of a Pusher frame, which the protocol sends as a JSON string.
fn pusher_data(frame: &str) -> (String, serde_json::Value) {
    let v: serde_json::Value = serde_json::from_str(frame).unwrap();
    let data = serde_json::from_str(v["data"].as_str().unwrap_or("null")).unwrap();
    (v["event"].as_str().unwrap_or("").to_string(), data)
}

/// Presence channels list who is there, across workers, and announce who comes and goes:
/// a user with two tabs is one member, apps don't see each other's members, and a
/// worker killed outright has its members announced as gone.
#[test]
fn presence_channels_know_their_members_across_workers() {
    let s = Server::start(
        "pusher-presence",
        &[("index.php", "<?php echo 'ok';")],
        TWO_APPS,
    );
    const ADA: &str = r#"{"user_id":1,"user_info":{"name":"Ada"}}"#;
    const BO: &str = r#"{"user_id":"2","user_info":{"name":"Bo"}}"#;
    const CY: &str = r#"{"user_id":3}"#;

    let (mut ada, ada_id) = Ws::pusher(s.port, "shop-key");
    let reply = presence_subscribe(&mut ada, &ada_id, "shop-secret", "presence-room", ADA);
    let (event, data) = pusher_data(&reply);
    assert_eq!(event, "pusher_internal:subscription_succeeded", "{reply}");
    assert_eq!(
        data,
        serde_json::json!({"presence": {"count": 1, "ids": ["1"], "hash": {"1": {"name": "Ada"}}}})
    );

    let (mut bo, bo_id) = Ws::pusher(s.port, "shop-key");
    let (_, data) = pusher_data(&presence_subscribe(
        &mut bo,
        &bo_id,
        "shop-secret",
        "presence-room",
        BO,
    ));
    assert_eq!(data["presence"]["count"], 2);
    assert_eq!(data["presence"]["ids"], serde_json::json!(["1", "2"]));
    let (event, data) = pusher_data(&ada.recv(Duration::from_secs(3)).expect("member_added"));
    assert_eq!(event, "pusher_internal:member_added");
    assert_eq!(
        data,
        serde_json::json!({"user_id": "2", "user_info": {"name": "Bo"}})
    );
    assert_eq!(
        bo.recv(Duration::from_millis(500)),
        None,
        "not told about itself"
    );

    // The other app's channel of the same name: its own members only.
    let (mut blog, blog_id) = Ws::pusher(s.port, "blog-key");
    let (_, data) = pusher_data(&presence_subscribe(
        &mut blog,
        &blog_id,
        "blog-secret",
        "presence-room",
        CY,
    ));
    assert_eq!(data["presence"]["ids"], serde_json::json!(["3"]));
    assert_eq!(
        ada.recv(Duration::from_millis(500)),
        None,
        "another app's member"
    );

    // A forged channel_data — someone else's user_id under Ada's signature — is refused.
    let (mut eve, eve_id) = Ws::pusher(s.port, "shop-key");
    let forged = serde_json::json!({
        "event": "pusher:subscribe",
        "data": {"channel": "presence-room", "auth": "shop-key:00", "channel_data": BO},
    });
    eve.send(&forged.to_string());
    let reply = eve.recv(Duration::from_secs(3)).unwrap();
    assert!(reply.contains("subscription_error"), "{reply}");
    let _ = eve_id;

    // Ada in a second tab: still one member, so nobody is told.
    let (mut ada2, ada2_id) = Ws::pusher(s.port, "shop-key");
    let (_, data) = pusher_data(&presence_subscribe(
        &mut ada2,
        &ada2_id,
        "shop-secret",
        "presence-room",
        ADA,
    ));
    assert_eq!(data["presence"]["count"], 2);
    assert_eq!(
        bo.recv(Duration::from_millis(500)),
        None,
        "a second tab is no news"
    );
    // One tab closed: still there.
    ada2.send(r#"{"event":"pusher:unsubscribe","data":{"channel":"presence-room"}}"#);
    assert_eq!(
        bo.recv(Duration::from_millis(500)),
        None,
        "one tab left is no news"
    );
    // The last one closed: gone.
    drop(ada);
    let (event, data) = pusher_data(&bo.recv(Duration::from_secs(3)).expect("member_removed"));
    assert_eq!(event, "pusher_internal:member_removed");
    assert_eq!(data, serde_json::json!({"user_id": "1"}));

    // A worker killed outright says no goodbyes; the master's sweep does.
    let bo_worker: i32 = bo_id.split('.').next().unwrap().parse().unwrap();
    let (mut cy, cy_id) = loop {
        let (ws, id) = Ws::pusher(s.port, "shop-key");
        if !id.starts_with(&format!("{bo_worker}.")) {
            break (ws, id);
        }
    };
    let (_, data) = pusher_data(&presence_subscribe(
        &mut cy,
        &cy_id,
        "shop-secret",
        "presence-room",
        CY,
    ));
    assert_eq!(data["presence"]["ids"], serde_json::json!(["2", "3"]));
    unsafe { libc::kill(bo_worker, libc::SIGKILL) };
    let (event, data) = pusher_data(&cy.recv(Duration::from_secs(6)).expect("Bo's departure"));
    assert_eq!(
        event,
        "pusher_internal:member_removed",
        "{}",
        s.log_contents()
    );
    assert_eq!(data, serde_json::json!({"user_id": "2"}));
}

/// Two applications on one Askr, and Laravel's `toOthers()`: an event reaches the
/// subscribers of its own app's channel — in every worker — and not the socket that
/// caused it, nor the same channel name in the other app.
#[test]
fn pusher_apps_keep_their_channels_and_their_senders_apart() {
    let s = Server::start(
        "pusher-apps",
        &[("index.php", "<?php echo 'ok';")],
        TWO_APPS,
    );
    // SSE knows no apps, so it must not get an app's events on a same-named channel.
    let sse = {
        let port = s.port;
        std::thread::spawn(move || {
            let path = "/askr/events?channel=orders";
            request_timed(port, "GET", path, &[], "", Duration::from_secs(2)).body
        })
    };
    let (mut sender, sender_id) = Ws::pusher(s.port, "shop-key");
    let (mut other, _) = Ws::pusher(s.port, "shop-key");
    let (mut blog, _) = Ws::pusher(s.port, "blog-key");
    for ws in [&mut sender, &mut other, &mut blog] {
        ws.subscribe("orders");
    }

    let body = format!(
        r#"{{"name":"shipped","channels":["orders"],"data":"{{\"id\":7}}","socket_id":"{sender_id}"}}"#
    );
    let r = trigger(s.port, "shop", "shop-key", "shop-secret", &body);
    assert_eq!(r.status, 200, "{}", r.body);

    let got = other
        .recv(Duration::from_secs(3))
        .expect("the shop subscriber gets it");
    let v: serde_json::Value = serde_json::from_str(&got).unwrap();
    assert_eq!(v["event"], "shipped");
    assert_eq!(v["channel"], "orders");
    assert_eq!(v["data"], r#"{"id":7}"#);
    assert!(
        !got.contains("_askr"),
        "bookkeeping leaked to the client: {got}"
    );
    assert_eq!(sender.recv(Duration::from_millis(500)), None, "toOthers");
    assert_eq!(
        blog.recv(Duration::from_millis(500)),
        None,
        "another app's channel"
    );
    let sse = sse.join().unwrap();
    assert!(
        !sse.contains("shipped"),
        "an app's event reached SSE: {sse}"
    );

    // The right signature under the other app's key and id is still the other app.
    let r = trigger(s.port, "shop", "blog-key", "blog-secret", &body);
    assert_eq!(r.status, 401, "{}", r.body);
    let r = trigger(s.port, "nope", "shop-key", "shop-secret", &body);
    assert_eq!(r.status, 404, "{}", r.body);

    // What Pusher takes, Askr takes: 10 KB of `data`, a JSON document as Laravel sends
    // it — escaped once more inside the event — on a channel named for a model.
    let model = "App.Models.Organization.Member.9b2f6c1e-3d4a-4f5b-8c7d-0e1f2a3b4c5d.activity";
    other.send(
        &serde_json::json!({"event": "pusher:subscribe", "data": {"channel": model}}).to_string(),
    );
    let ok = other.recv(Duration::from_secs(3)).unwrap_or_default();
    assert!(ok.contains("subscription_succeeded"), "{ok}");
    let mut data = String::from("{\"rows\":[");
    while data.len() < 10_000 {
        data.push_str("{\"id\":1,\"name\":\"a \\\"quoted\\\" name\"},");
    }
    data.push_str("{}]}");
    assert!(data.len() <= 10_240);
    let body = serde_json::json!({"name": "big", "channels": [model], "data": data}).to_string();
    let r = trigger(s.port, "shop", "shop-key", "shop-secret", &body);
    assert_eq!(r.status, 200, "{}", r.body);
    let got = other.recv(Duration::from_secs(3)).expect("the 10 KB event");
    let v: serde_json::Value = serde_json::from_str(&got).unwrap();
    assert_eq!(v["channel"], model);
    assert_eq!(v["data"].as_str(), Some(data.as_str()), "arrives whole");

    // More than the broadcast ring holds is an error the app sees, not a silent 200.
    let big = format!(
        r#"{{"name":"big","channels":["orders"],"data":"{}"}}"#,
        "x".repeat(17_000)
    );
    let r = trigger(s.port, "shop", "shop-key", "shop-secret", &big);
    assert_eq!(r.status, 413, "{}", r.body);

    // A key no app has: Pusher's 4001, which tells pusher-js to stop reconnecting.
    let mut ws = Ws::connect(s.port, "/app/nope?protocol=7");
    let err = ws.recv(Duration::from_secs(3)).unwrap();
    assert!(
        err.contains("pusher:error") && err.contains("4001"),
        "{err}"
    );
    assert_eq!(
        ws.recv(Duration::from_secs(3)).as_deref(),
        Some("CLOSE 4001")
    );
}

/// Without `[[pusher.app]]`, a public Pusher event still reaches `/askr/events` in the
/// shape it always had: the bookkeeping the trigger now records beside it (the socket to
/// leave out) is not part of it. A private channel stays the WebSocket's alone.
#[test]
fn sse_gets_a_pusher_event_as_it_always_did() {
    let s = Server::start(
        "pusher-sse",
        &[("index.php", "<?php echo 'ok';")],
        r#"
[server]
listen = "127.0.0.1:{PORT}"
root = "{ROOT}"
workers = "1"

[pusher]
enabled = true
secret = "s3cret"
"#,
    );
    let listen = |channel: &str| {
        let port = s.port;
        let path = format!("/askr/events?channel={channel}");
        std::thread::spawn(move || {
            request_timed(port, "GET", &path, &[], "", Duration::from_secs(2)).body
        })
    };
    let private = listen("private-orders.7");
    let public = listen("news");
    std::thread::sleep(Duration::from_millis(400));
    for channel in ["private-orders.7", "news"] {
        let body = format!(r#"{{"name":"e","channels":["{channel}"],"data":"payload-{channel}"}}"#);
        assert_eq!(trigger(s.port, "1", "any", "s3cret", &body).status, 200);
    }
    let private = private.join().unwrap();
    let public = public.join().unwrap();
    assert!(
        private.contains("only available over the WebSocket") && !private.contains("payload-"),
        "SSE refuses private channels: {private}"
    );
    assert!(
        public.contains("payload-news"),
        "public events still reach SSE: {public}"
    );
    assert!(
        !public.contains("_askr"),
        "bookkeeping leaked over SSE: {public}"
    );
}

// --- [server.app]: an application Askr runs ---------------------------------------------

/// A stand-in for a Laravel Rust binary, with its process model: the server binds
/// `SERVER_HOST:SERVER_PORT` and answers `/up`; `queue:work` and `schedule:work` run until
/// SIGTERM; `migrate` runs once. Everything it does goes to `FAKE_LOG`, one line each.
/// It boots slowly on purpose, so a swap that did not wait for `/up` would show.
const FAKE_APP: &str = r#"#!/usr/bin/env python3
import os, sys, signal, time, threading
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
base = os.environ["APP_BASE_PATH"]
def note(line):
    with open(os.environ["FAKE_LOG"], "a") as f:
        f.write(line + "\n")
cmd = sys.argv[1] if len(sys.argv) > 1 else "serve"
version = open(os.path.join(base, "version")).read().strip()
pid = os.getpid()
print(f"said {cmd} out", flush=True)
print(f"said {cmd} err", file=sys.stderr, flush=True)
if os.path.exists(os.path.join(base, "long-line")):
    print("L" * 70000, flush=True)
if cmd == "migrate":
    note(f"migrate {version}")
    if os.path.exists(os.path.join(base, "slow-migrate")):
        time.sleep(4)
    sys.exit(1 if os.path.exists(os.path.join(base, "fail-migrate")) else 0)
if cmd in ("queue:work", "schedule:work"):
    note(f"{cmd} {version} {pid} start")
    def stop(*_):
        note(f"{cmd} {version} {pid} stop")
        sys.exit(0)
    signal.signal(signal.SIGTERM, stop)
    while True:
        time.sleep(1)
time.sleep(0.5)
up = 500 if os.path.exists(os.path.join(base, "never-up")) else 200
# A process of its own that it starts and never stops, as a server's worker might be.
child = None
if os.path.exists(os.path.join(base, "spawn-child")):
    import subprocess
    child = subprocess.Popen(["sleep", "300"]).pid
def try_write(rel):
    try:
        with open(os.path.join(base, rel), "w") as f:
            f.write("x")
        return b"wrote"
    except OSError as e:
        return f"denied {e.errno}".encode()
def try_read(path):
    try:
        with open(path, "rb") as f:
            f.read(1)
        return b"read"
    except OSError as e:
        return f"denied {e.errno}".encode()
def try_connect(port):
    import socket
    try:
        socket.create_connection(("127.0.0.1", port), 2).close()
        return b"connected"
    except OSError as e:
        return f"refused {e.errno}".encode()
class H(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    def do_GET(self):
        if self.path.startswith("/try-write/"):
            status, body = 200, try_write(self.path[len("/try-write/"):])
        elif self.path.startswith("/try-read/"):
            status, body = 200, try_read("/" + self.path[len("/try-read/"):])
        elif self.path.startswith("/try-connect/"):
            status, body = 200, try_connect(int(self.path[len("/try-connect/"):]))
        elif self.path.startswith("/cat/"):
            status, body = 200, open(os.path.join(base, self.path[len("/cat/"):]), "rb").read()
        elif self.path.startswith("/env/"):
            status, body = 200, os.environ.get(self.path[len("/env/"):], "").encode()
        elif self.path == "/up" and os.path.exists(os.path.join(base, "sick")):
            status, body = 500, b"database down"
        else:
            if self.path == "/up" and os.path.exists(os.path.join(base, "slow-up")):
                time.sleep(2.5)
            status, body = (up, b"up") if self.path == "/up" else (
                200, f"version={version} pid={pid} base={base} child={child}".encode())
        self.send_response(status)
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)
    def log_message(self, *a):
        pass
srv = ThreadingHTTPServer((os.environ["SERVER_HOST"], int(os.environ["SERVER_PORT"])), H)
note(f"serve {version} {pid} start")
def stop(*_):
    note(f"serve {version} {pid} stop")
    if os.path.exists(os.path.join(base, "quick-stop")):
        os._exit(0)
    threading.Thread(target=srv.shutdown).start()
signal.signal(signal.SIGTERM, stop)
srv.serve_forever()
"#;

fn have_python() -> bool {
    Command::new("python3")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
}

/// A release directory holding the fake app at `version`, plus `flags` (empty files such
/// as `never-up`).
fn fake_release(app: &std::path::Path, version: &str, flags: &[&str]) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let rel = app.join("releases").join(version);
    std::fs::create_dir_all(rel.join("public")).unwrap();
    std::fs::write(rel.join("public/robots.txt"), "static\n").unwrap();
    std::fs::write(rel.join("version"), version).unwrap();
    let bin = rel.join("fake-app");
    std::fs::write(&bin, FAKE_APP).unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    for f in flags {
        std::fs::write(rel.join(f), "").unwrap();
    }
    rel
}

/// Point `app/current` at a release the way a deploy tool does: a new link renamed over
/// the old one.
fn point_current(app: &std::path::Path, version: &str) {
    let tmp = app.join("current.tmp");
    let _ = std::fs::remove_file(&tmp);
    std::os::unix::fs::symlink(app.join("releases").join(version), &tmp).unwrap();
    std::fs::rename(&tmp, app.join("current")).unwrap();
}

fn alive(pid: i32) -> bool {
    pid > 0 && unsafe { libc::kill(pid, 0) } == 0
}

/// Alive and not a zombie: an orphan's new parent may never reap it (a container's
/// `sleep` as pid 1), and a zombie has stopped all the same.
fn running(pid: i32) -> bool {
    if !alive(pid) {
        return false;
    }
    match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(stat) => stat
            .rsplit_once(") ")
            .is_some_and(|(_, rest)| !rest.starts_with('Z')),
        Err(_) => true,
    }
}

fn child_in(body: &str) -> i32 {
    body.split_whitespace()
        .find_map(|w| w.strip_prefix("child="))
        .and_then(|p| p.parse().ok())
        .unwrap_or(0)
}

fn pid_in(body: &str) -> i32 {
    body.split_whitespace()
        .find_map(|w| w.strip_prefix("pid="))
        .and_then(|p| p.parse().ok())
        .unwrap_or(0)
}

/// Lines of the fake app's log, for asserting on what ran.
fn fake_log(path: &std::path::Path) -> String {
    std::fs::read_to_string(path).unwrap_or_default()
}

fn wait_for(what: &str, timeout: Duration, mut f: impl FnMut() -> bool) {
    let deadline = Instant::now() + timeout;
    while !f() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// The whole life of an application Askr runs: it boots after its release command, a
/// deploy swaps to the new build with no failed request, a build that never answers `/up`
/// and one whose migration fails never take traffic, a crash is a pause, and a stop takes
/// every process down with it.
#[test]
fn an_app_askr_runs_is_deployed_without_a_failed_request() {
    if !have_python() {
        eprintln!("skipped: needs python3 for the stand-in application");
        return;
    }
    let dir = unique_dir("managed-app");
    let app = dir.join("app");
    let log = dir.join("fake.log");
    fake_release(&app, "1", &[]);
    fake_release(&app, "2", &[]);
    fake_release(&app, "3", &["never-up"]);
    fake_release(&app, "4", &["fail-migrate"]);
    point_current(&app, "1");
    let release = |v: &str| std::fs::canonicalize(app.join("releases").join(v)).unwrap();

    let mut s = Server::start_in(
        dir.clone(),
        &[],
        &r#"
[server]
listen = "127.0.0.1:{PORT}"
root = "{ROOT}/current/public"
workers = "2"

[server.app]
command = "fake-app"
queue = 2
schedule = true
release = ["migrate --force"]
ready_timeout = 3
drain = 3
env = { FAKE_LOG = "{LOG}" }

[admin]
listen = "127.0.0.1:{ADMIN}"
"#
        .replace("{LOG}", log.to_str().unwrap()),
    );

    // Booted: after its release command, from the release `current` named then.
    let r = get(s.port, "/");
    assert_eq!(r.status, 200, "{}\n{}", r.body, s.log_contents());
    assert!(r.body.starts_with("version=1"), "{}", r.body);
    assert!(
        r.body.contains(&format!("base={}", release("1").display())),
        "APP_BASE_PATH is the release, not the link: {}",
        r.body
    );
    assert_eq!(
        get(s.port, "/robots.txt").body,
        "static\n",
        "statics from the docroot"
    );
    wait_for("queue and scheduler", Duration::from_secs(5), || {
        let l = fake_log(&log);
        l.matches("queue:work 1").count() == 2 && l.contains("schedule:work 1")
    });
    let l = fake_log(&log);
    assert!(
        l.find("migrate 1").unwrap() < l.find("serve 1").unwrap(),
        "release before serve:\n{l}"
    );
    let first_pid = pid_in(&r.body);

    // A deploy under load: every request answered, by the old build until the new one is up.
    let port = s.port;
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let load = {
        let stop = stop.clone();
        std::thread::spawn(move || {
            let mut seen = Vec::new();
            while !stop.load(std::sync::atomic::Ordering::SeqCst) {
                let r = get(port, "/");
                seen.push((r.status, r.body.chars().take(9).collect::<String>()));
            }
            seen
        })
    };
    std::thread::sleep(Duration::from_millis(300));
    point_current(&app, "2");
    s.signal(libc::SIGHUP);
    wait_for("version 2", Duration::from_secs(10), || {
        get(s.port, "/").body.starts_with("version=2")
    });
    std::thread::sleep(Duration::from_millis(500));
    stop.store(true, std::sync::atomic::Ordering::SeqCst);
    let seen = load.join().unwrap();
    assert!(
        seen.iter().all(|(st, _)| *st == 200),
        "a request failed during the swap ({} of {}): {:?}\n{}",
        seen.iter().filter(|(st, _)| *st != 200).count(),
        seen.len(),
        seen.iter()
            .filter(|(st, _)| *st != 200)
            .take(5)
            .collect::<Vec<_>>(),
        s.log_contents()
    );
    assert!(
        seen.iter().any(|(_, b)| b == "version=1"),
        "the old build served while the new one booted"
    );
    wait_for(
        "the old server to drain and exit",
        Duration::from_secs(6),
        || !alive(first_pid),
    );
    wait_for(
        "queue and scheduler on the new build",
        Duration::from_secs(6),
        || {
            let l = fake_log(&log);
            l.matches("queue:work 1").count() == 4 // two starts, two stops
            && l.matches("queue:work 2").count() == 2
            && l.contains("schedule:work 2")
        },
    );
    assert!(fake_log(&log).contains("migrate 2"));

    // A build that never answers /up: started, given ready_timeout, stopped — unseen.
    point_current(&app, "3");
    s.signal(libc::SIGHUP);
    wait_for("the bad build to be tried", Duration::from_secs(5), || {
        fake_log(&log).contains("serve 3")
    });
    for _ in 0..10 {
        let r = get(s.port, "/");
        assert!(r.body.starts_with("version=2"), "{}", r.body);
        std::thread::sleep(Duration::from_millis(300));
    }
    let status = || -> serde_json::Value { serde_json::from_str(&s.admin_status()).unwrap() };
    wait_for(
        "the failed deploy to be reported",
        Duration::from_secs(5),
        || {
            status()["apps"][0]["last_error"]
                .as_str()
                .is_some_and(|e| e.contains("/up"))
        },
    );
    assert_eq!(status()["apps"][0]["state"], "serving");

    // A migration that fails: the new build never even starts.
    point_current(&app, "4");
    s.signal(libc::SIGHUP);
    wait_for("the failed migration", Duration::from_secs(5), || {
        fake_log(&log).contains("migrate 4")
    });
    std::thread::sleep(Duration::from_millis(800));
    assert!(!fake_log(&log).contains("serve 4"), "{}", fake_log(&log));
    assert!(get(s.port, "/").body.starts_with("version=2"));

    // A crash: the same build comes back — not release 4, which `current` names now and
    // whose migration never succeeded — and a request in the gap waits for it.
    let before = pid_in(&get(s.port, "/").body);
    unsafe { libc::kill(before, libc::SIGKILL) };
    let r = get(s.port, "/");
    assert_eq!(r.status, 200, "{}", r.body);
    assert!(r.body.starts_with("version=2"), "{}", r.body);
    assert_ne!(pid_in(&r.body), before);
    assert_eq!(status()["apps"][0]["restarts"], 1);

    // A stop takes every process of the application with it.
    let pids: Vec<i32> = fake_log(&log)
        .lines()
        .filter_map(|l| l.split_whitespace().nth(2)?.parse().ok())
        .collect();
    let askr = s.child.take().unwrap();
    unsafe { libc::kill(askr.id() as i32, libc::SIGTERM) };
    let mut askr = askr;
    let _ = askr.wait();
    wait_for(
        "every application process to exit",
        Duration::from_secs(5),
        || pids.iter().all(|p| !alive(*p)),
    );
}

/// A stop is not a crash. Askr's stop handler signals the application at once; one that
/// exits at once used to be reaped before the master knew it was stopping, taken for a
/// server that died, logged as an error and, after 30 s of life, started again.
#[test]
fn a_stop_is_not_taken_for_a_crash_of_the_application() {
    if !have_python() {
        eprintln!("skipped: needs python3 for the stand-in application");
        return;
    }
    for _ in 0..3 {
        let dir = unique_dir("app-stop");
        let app = dir.join("app");
        let log = dir.join("fake.log");
        fake_release(&app, "1", &["quick-stop"]);
        point_current(&app, "1");
        let mut s = Server::start_in(
            dir.clone(),
            &[],
            &r#"
[server]
listen = "127.0.0.1:{PORT}"
root = "{ROOT}/current/public"
workers = "1"

[server.app]
command = "fake-app"
env = { FAKE_LOG = "{LOG}" }
"#
            .replace("{LOG}", log.to_str().unwrap()),
        );
        assert!(get(s.port, "/").body.starts_with("version=1"));
        let mut askr = s.child.take().unwrap();
        unsafe { libc::kill(askr.id() as i32, libc::SIGTERM) };
        let _ = askr.wait();
        let out = s.log_contents();
        assert!(!out.contains("died"), "{out}");
        assert_eq!(
            fake_log(&log).matches(" start").count(),
            1,
            "{}",
            fake_log(&log)
        );
    }
}

/// `POST /api/reload?app=NAME` deploys that application and nothing else: the other
/// application keeps its process and build, and the PHP workers are not rolled. A name
/// Askr doesn't run is a 404, not a reload of everything.
#[test]
fn a_reload_can_deploy_one_application_alone() {
    if !have_python() {
        eprintln!("skipped: needs python3 for the stand-in application");
        return;
    }
    let dir = unique_dir("app-reload");
    let (shop, blog) = (dir.join("shop"), dir.join("blog"));
    let log = dir.join("fake.log");
    for app in [&shop, &blog] {
        fake_release(app, "1", &[]);
        fake_release(app, "2", &[]);
        point_current(app, "1");
    }
    let s = Server::start_in(
        dir.clone(),
        &[("index.php", "<?php echo 'php pid=', getmypid();")],
        &r#"
[server]
listen = "127.0.0.1:{PORT}"
root = "{ROOT}"
workers = "1"

[[site]]
hosts = ["shop.test"]
root = "{SHOP}/current/public"
[site.app]
command = "fake-app"
env = { FAKE_LOG = "{LOG}" }

[[site]]
hosts = ["blog.test"]
root = "{BLOG}/current/public"
[site.app]
command = "fake-app"
env = { FAKE_LOG = "{LOG}" }

[admin]
listen = "127.0.0.1:{ADMIN}"
"#
        .replace("{SHOP}", shop.to_str().unwrap())
        .replace("{BLOG}", blog.to_str().unwrap())
        .replace("{LOG}", log.to_str().unwrap()),
    );
    let at = |host: &str| request(s.port, "GET", "/", &[("Host", host)]).body;
    assert!(
        at("shop.test").starts_with("version=1"),
        "{}",
        s.log_contents()
    );
    let blog_pid = pid_in(&at("blog.test"));
    assert!(at("blog.test").starts_with("version=1"));
    let php = at("php.test");
    assert!(php.starts_with("php pid="), "{php}");

    point_current(&shop, "2");
    point_current(&blog, "2");
    let r = request(s.admin, "POST", "/api/reload?app=shop.test", &[]);
    assert_eq!(r.status, 200, "{}", r.body);
    assert!(r.body.contains(r#""app":"shop.test""#), "{}", r.body);
    wait_for("the shop's new build", Duration::from_secs(10), || {
        at("shop.test").starts_with("version=2")
    });
    std::thread::sleep(Duration::from_secs(1));
    let b = at("blog.test");
    assert!(b.starts_with("version=1"), "the blog was not deployed: {b}");
    assert_eq!(pid_in(&b), blog_pid);
    assert_eq!(at("php.test"), php, "the PHP worker was not rolled");

    let r = request(s.admin, "POST", "/api/reload?app=nope.test", &[]);
    assert_eq!(r.status, 404, "{}", r.body);
    assert!(r.body.contains("shop.test, blog.test"), "{}", r.body);
    let r = request(s.admin, "POST", "/api/reload?site=blog.test", &[]);
    assert_eq!(r.status, 400, "{}", r.body);
    std::thread::sleep(Duration::from_secs(1));
    assert!(
        at("blog.test").starts_with("version=1"),
        "refused means nothing moved"
    );

    // Without a query, a reload is still everything.
    let r = request(s.admin, "POST", "/api/reload", &[]);
    assert_eq!(r.status, 200, "{}", r.body);
    wait_for("the blog's new build", Duration::from_secs(10), || {
        at("blog.test").starts_with("version=2")
    });
    wait_for("the PHP worker to roll", Duration::from_secs(10), || {
        let p = at("php.test");
        p.starts_with("php pid=") && p != php
    });
}

#[test]
fn app_config_mistakes_are_refused_at_startup() {
    for (bad, says) in [
        (
            "upstream = \"127.0.0.1:9\"\n[server.app]\ncommand = \"bin/app\"",
            "both upstream and app",
        ),
        ("[server.app]\ncommand = \"bin/missing\"", "not found"),
        (
            "[server.app]\ncommand = \"public\"",
            "not an executable file",
        ),
        (
            "[server.app]\ncommand = \"bin/app\"\nenv = { SERVER_PORT = \"80\" }",
            "which Askr chooses",
        ),
        (
            "[server.app]\ncommand = \"bin/app\"\nrelease = [\" \"]",
            "empty command",
        ),
        (
            "[server.app]\ncommand = \"bin/app\"\nsandbox_required = true",
            "no sandbox to require",
        ),
        (
            "[server.app]\ncommand = \"bin/app\"\nsandbox_connect = [0]",
            "port 0",
        ),
        (
            "[server.app]\ncommand = \"bin/app\"\nhealth_interval = 0\nhealth_failures = 2",
            "turns the check off",
        ),
        (
            "[server.app]\ncommand = \"bin/app\"\nhealth_failures = 0",
            "from 1 to 100",
        ),
        (
            "[server.app]\ncommand = \"bin/app\"\nhealth_timeout = 0",
            "health_timeout must be at least 1",
        ),
    ] {
        use std::os::unix::fs::PermissionsExt;
        let dir = unique_dir("app-bad");
        std::fs::create_dir_all(dir.join("app/public")).unwrap();
        std::fs::create_dir_all(dir.join("app/bin")).unwrap();
        let bin = dir.join("app/bin/app");
        std::fs::write(&bin, "#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let cfg = dir.join("askr.toml");
        std::fs::write(
            &cfg,
            format!(
                "[server]\nlisten = \"127.0.0.1:{}\"\nroot = \"{}\"\n{bad}\n",
                free_port(),
                dir.join("app/public").to_str().unwrap()
            ),
        )
        .unwrap();
        let out = Command::new(env!("CARGO_BIN_EXE_askr"))
            .args(["serve", "--config", cfg.to_str().unwrap()])
            .output()
            .expect("run askr");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(!out.status.success(), "{bad} should be refused");
        assert!(err.contains(says), "{bad}: expected {says:?} in {err}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// A server that is running but no longer answers — here stopped with SIGSTOP, as a
/// deadlock looks from outside — is replaced by the same build, and the hung process is
/// killed. A `500` from `/up` is an answer, and changes nothing.
#[test]
fn a_hung_app_is_replaced_and_a_sick_one_is_left_alone() {
    if !have_python() {
        eprintln!("skipped: needs python3 for the stand-in application");
        return;
    }
    let dir = unique_dir("hung-app");
    let app = dir.join("app");
    let log = dir.join("fake.log");
    let rel = fake_release(&app, "1", &[]);
    point_current(&app, "1");
    let s = Server::start_in(
        dir.clone(),
        &[],
        &r#"
[server]
listen = "127.0.0.1:{PORT}"
root = "{ROOT}/current/public"
workers = "1"

[server.app]
command = "fake-app"
queue = 1
drain = 2
health_interval = 1
health_timeout = 1
health_failures = 2
env = { FAKE_LOG = "{LOG}" }

[admin]
listen = "127.0.0.1:{ADMIN}"
"#
        .replace("{LOG}", log.to_str().unwrap()),
    );
    let status = || -> serde_json::Value { serde_json::from_str(&s.admin_status()).unwrap() };
    let r = get(s.port, "/");
    assert_eq!(r.status, 200, "{}\n{}", r.body, s.log_contents());
    let first = pid_in(&r.body);
    wait_for("the queue worker", Duration::from_secs(5), || {
        fake_log(&log).contains("queue:work 1")
    });

    // Sick, not hung: /up says 500 for several checks, and the same process serves on.
    std::fs::write(rel.join("sick"), "").unwrap();
    std::thread::sleep(Duration::from_secs(4));
    assert_eq!(
        pid_in(&get(s.port, "/").body),
        first,
        "{}",
        s.log_contents()
    );
    assert_eq!(status()["apps"][0]["hangs"], 0);
    std::fs::remove_file(rel.join("sick")).unwrap();

    // Hung: the process lives, the port accepts, nothing answers.
    unsafe { libc::kill(first, libc::SIGSTOP) };
    wait_for("a replacement to serve", Duration::from_secs(15), || {
        let st = status();
        st["apps"][0]["hangs"] == 1 && st["apps"][0]["pid"].as_i64() != Some(first as i64)
    });
    let r = get(s.port, "/");
    assert_eq!(r.status, 200, "{}", r.body);
    assert!(r.body.starts_with("version=1"), "{}", r.body);
    assert_ne!(pid_in(&r.body), first);
    let st = status();
    assert_eq!(st["apps"][0]["restarts"], 0, "a hang is not a crash: {st}");
    assert!(
        st["apps"][0]["last_error"].is_null(),
        "cleared once the replacement serves: {st}"
    );
    wait_for(
        "the hung process to be killed",
        Duration::from_secs(8),
        || !alive(first),
    );
    assert!(
        s.log_contents().contains("stopped answering /up"),
        "{}",
        s.log_contents()
    );
    // The queue worker is the same build and was never touched.
    assert_eq!(fake_log(&log).matches("queue:work 1").count(), 1);
}

/// What an application's process starts is its own business, but it stops with it: a
/// deploy, and a stop, reach every process in the group the process Askr started leads.
#[test]
fn what_an_app_starts_stops_with_it() {
    if !have_python() {
        eprintln!("skipped: needs python3 for the stand-in application");
        return;
    }
    let dir = unique_dir("app-group");
    let app = dir.join("app");
    let log = dir.join("fake.log");
    fake_release(&app, "1", &["spawn-child"]);
    fake_release(&app, "2", &["spawn-child"]);
    point_current(&app, "1");
    let mut s = Server::start_in(
        dir.clone(),
        &[],
        &r#"
[server]
listen = "127.0.0.1:{PORT}"
root = "{ROOT}/current/public"
workers = "1"

[server.app]
command = "fake-app"
drain = 2
env = { FAKE_LOG = "{LOG}" }

[admin]
listen = "127.0.0.1:{ADMIN}"
"#
        .replace("{LOG}", log.to_str().unwrap()),
    );
    let r = get(s.port, "/");
    assert!(
        r.body.starts_with("version=1"),
        "{}\n{}",
        r.body,
        s.log_contents()
    );
    let first = child_in(&r.body);
    assert!(running(first), "{}", r.body);

    point_current(&app, "2");
    s.signal(libc::SIGHUP);
    wait_for("version 2", Duration::from_secs(10), || {
        get(s.port, "/").body.starts_with("version=2")
    });
    wait_for(
        "the old build's own process to stop",
        Duration::from_secs(8),
        || !running(first),
    );

    let second = child_in(&get(s.port, "/").body);
    assert!(running(second));
    s.stop_gracefully();
    assert!(!running(second), "left running after Askr stopped");
}

/// A server that does not answer `/up` in time but answers the requests the workers
/// send it is busy, not hung, and is not replaced.
#[test]
fn a_busy_app_is_not_taken_for_a_hung_one() {
    if !have_python() {
        eprintln!("skipped: needs python3 for the stand-in application");
        return;
    }
    let dir = unique_dir("busy-app");
    let app = dir.join("app");
    let log = dir.join("fake.log");
    let rel = fake_release(&app, "1", &[]);
    point_current(&app, "1");
    let s = Server::start_in(
        dir.clone(),
        &[],
        &r#"
[server]
listen = "127.0.0.1:{PORT}"
root = "{ROOT}/current/public"
workers = "1"

[server.app]
command = "fake-app"
health_interval = 1
health_timeout = 1
health_failures = 2
env = { FAKE_LOG = "{LOG}" }

[admin]
listen = "127.0.0.1:{ADMIN}"
"#
        .replace("{LOG}", log.to_str().unwrap()),
    );
    let first = pid_in(&get(s.port, "/").body);
    assert!(first > 0, "{}", s.log_contents());
    std::fs::write(rel.join("slow-up"), "").unwrap();
    let until = Instant::now() + Duration::from_secs(6);
    while Instant::now() < until {
        let r = get(s.port, "/");
        assert_eq!(r.status, 200, "{}", r.body);
        assert_eq!(
            pid_in(&r.body),
            first,
            "replaced while busy\n{}",
            s.log_contents()
        );
        std::thread::sleep(Duration::from_millis(100));
    }
    let st: serde_json::Value = serde_json::from_str(&s.admin_status()).unwrap();
    assert_eq!(st["apps"][0]["hangs"], 0, "{st}");
    assert!(
        s.log_contents().contains("busy, not hung"),
        "{}",
        s.log_contents()
    );
}

/// A server that stops answering while a deploy's `release` runs is noticed then; when
/// that deploy fails, the server is replaced with its own build.
#[test]
fn a_hang_during_a_failed_deploy_is_still_replaced() {
    if !have_python() {
        eprintln!("skipped: needs python3 for the stand-in application");
        return;
    }
    let dir = unique_dir("hung-deploy");
    let app = dir.join("app");
    let log = dir.join("fake.log");
    fake_release(&app, "1", &[]);
    fake_release(&app, "2", &["slow-migrate", "fail-migrate"]);
    point_current(&app, "1");
    let s = Server::start_in(
        dir.clone(),
        &[],
        &r#"
[server]
listen = "127.0.0.1:{PORT}"
root = "{ROOT}/current/public"
workers = "1"

[server.app]
command = "fake-app"
release = ["migrate --force"]
drain = 2
health_interval = 1
health_timeout = 1
health_failures = 2
env = { FAKE_LOG = "{LOG}" }

[admin]
listen = "127.0.0.1:{ADMIN}"
"#
        .replace("{LOG}", log.to_str().unwrap()),
    );
    let first = pid_in(&get(s.port, "/").body);
    assert!(first > 0, "{}", s.log_contents());
    point_current(&app, "2");
    s.signal(libc::SIGHUP);
    wait_for("the release to start", Duration::from_secs(5), || {
        fake_log(&log).contains("migrate 2")
    });
    unsafe { libc::kill(first, libc::SIGSTOP) };
    wait_for("a replacement to serve", Duration::from_secs(20), || {
        let r = get(s.port, "/");
        r.status == 200 && pid_in(&r.body) != first
    });
    let r = get(s.port, "/");
    assert!(r.body.starts_with("version=1"), "its own build: {}", r.body);
    let log = s.log_contents();
    assert!(log.contains("during a deploy"), "{log}");
    wait_for(
        "the hung process to be killed",
        Duration::from_secs(8),
        || !running(first),
    );
}

/// With `log_prefix = true`, every line an application writes says which of its processes
/// wrote it, and a line too long to pass on whole is split, each piece saying so too. By
/// default its output is passed on as it is, as before the key existed.
#[test]
fn an_apps_output_says_which_process_wrote_it() {
    if !have_python() {
        eprintln!("skipped: needs python3 for the stand-in application");
        return;
    }
    for prefixed in [Some(true), None] {
        let dir = unique_dir("app-log");
        let app = dir.join("app");
        let log = dir.join("fake.log");
        fake_release(&app, "1", &["long-line"]);
        point_current(&app, "1");
        let s = Server::start_in(
            dir.clone(),
            &[],
            &r#"
[server]
listen = "127.0.0.1:{PORT}"
root = "{ROOT}/current/public"
workers = "1"

[server.app]
command = "fake-app"
release = ["migrate"]
queue = 1
{PREFIX}env = { FAKE_LOG = "{LOG}" }
"#
            .replace("{LOG}", log.to_str().unwrap())
            .replace(
                "{PREFIX}",
                if prefixed.is_some() {
                    "log_prefix = true\n"
                } else {
                    ""
                },
            ),
        );
        let pid = pid_in(&get(s.port, "/").body);
        assert!(pid > 0);
        wait_for("the queue worker", Duration::from_secs(10), || {
            s.log_contents().contains("said queue:work err")
        });
        let out = s.log_contents();
        let lines: Vec<&str> = out.lines().collect();
        let has = |want: &str| lines.contains(&want);
        let starts = |want: &str| lines.iter().any(|l| l.starts_with(want));
        if prefixed.is_some() {
            let web = format!("server web[{pid}] | ");
            assert!(has(&format!("{web}said serve out")), "{out}");
            assert!(has(&format!("{web}said serve err")), "{out}");
            assert!(starts("server release["), "{out}");
            assert!(
                lines.iter().any(
                    |l| l.starts_with("server release[") && l.ends_with("] | said migrate out")
                ),
                "{out}"
            );
            assert!(
                lines
                    .iter()
                    .any(|l| l.starts_with("server queue[")
                        && l.ends_with("] | said queue:work err")),
                "{out}"
            );
            let long: Vec<&str> = lines
                .iter()
                .filter_map(|l| l.strip_prefix(web.as_str()))
                .filter(|l| l.starts_with('L'))
                .collect();
            assert_eq!(long.len(), 2, "a 70 000-byte line is two pieces");
            assert!(long.iter().all(|l| l.bytes().all(|b| b == b'L')));
            assert_eq!(long.iter().map(|l| l.len()).sum::<usize>(), 70_000);
            assert!(!has("said serve out"), "{out}");
        } else {
            assert!(has("said serve out"), "{out}");
            assert!(has("said migrate err"), "{out}");
            assert!(has("said queue:work out"), "{out}");
            assert!(has(&"L".repeat(70_000)));
            assert!(!out.contains(" | said "), "{out}");
        }
    }
}

/// `[worker] cow` runs the CoW template from a config file, and the template, as the
/// master would, removes the presence members of a worker that was killed.
#[test]
fn a_cow_template_sweeps_the_members_of_a_dead_worker() {
    let worker = "<?php\naskr_cow_ready();\nwhile (askr_handle_request(function (array $r): int { echo 'cow'; return 200; })) {}\n";
    let s = Server::start(
        "cow-presence",
        &[("index.php", "<?php echo 'ok';"), ("worker.php", worker)],
        &TWO_APPS.replace(
            "[[pusher.app]]\nid = \"shop\"",
            "[worker]\nscript = \"{ROOT}/worker.php\"\ncow = true\n\n[[pusher.app]]\nid = \"shop\"",
        ),
    );
    assert_eq!(get(s.port, "/").body, "cow", "{}", s.log_contents());
    let (mut ada, ada_id) = Ws::pusher(s.port, "shop-key");
    presence_subscribe(
        &mut ada,
        &ada_id,
        "shop-secret",
        "presence-room",
        r#"{"user_id":1}"#,
    );
    let (mut bo, bo_id) = Ws::pusher(s.port, "shop-key");
    let r = presence_subscribe(
        &mut bo,
        &bo_id,
        "shop-secret",
        "presence-room",
        r#"{"user_id":2}"#,
    );
    assert_eq!(pusher_data(&r).1["presence"]["count"], 2, "{r}");

    // Every worker, killed outright: nobody says goodbye.
    let out = Command::new("pgrep")
        .args(["-P", &s.pid().to_string()])
        .output()
        .unwrap();
    let workers: Vec<i32> = String::from_utf8_lossy(&out.stdout)
        .split_whitespace()
        .filter_map(|p| p.parse().ok())
        .collect();
    assert!(!workers.is_empty());
    for w in &workers {
        unsafe { libc::kill(*w, libc::SIGKILL) };
    }
    // The template forks new workers at once; the sweep runs every 2 s.
    std::thread::sleep(Duration::from_secs(4));
    let (mut cy, cy_id) = Ws::pusher(s.port, "shop-key");
    let r = presence_subscribe(
        &mut cy,
        &cy_id,
        "shop-secret",
        "presence-room",
        r#"{"user_id":3}"#,
    );
    assert_eq!(
        pusher_data(&r).1["presence"]["ids"],
        serde_json::json!(["3"]),
        "{r}"
    );
}

/// A reload drains every worker. A WebSocket on one is told so — `1001 going away` —
/// so pusher-js reconnects at once, instead of finding its connection cut when the
/// worker exits.
#[test]
fn a_reload_tells_open_websockets_to_go_away() {
    let s = Server::start(
        "pusher-drain",
        &[("index.php", "<?php echo 'ok';")],
        TWO_APPS,
    );
    let (mut ws, _) = Ws::pusher(s.port, "shop-key");
    ws.subscribe("orders");
    s.signal(libc::SIGHUP);
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut seen = Vec::new();
    while Instant::now() < deadline {
        match ws.recv(Duration::from_secs(1)) {
            Some(m) if m.starts_with("CLOSE") => {
                assert_eq!(m, "CLOSE 1001", "{seen:?}");
                return;
            }
            Some(m) => seen.push(m),
            None => {}
        }
    }
    panic!(
        "no close frame during the reload; got {seen:?}\n{}",
        s.log_contents()
    );
}

/// The output guard withholds a response that carries one of the application's secrets
/// (from its `.env`) or the canary Askr planted — buffered ones become a 500 before a byte
/// leaves, a streamed one is cut off before the secret, even one split between chunks —
/// and lets a value that is public by design (Stripe's publishable key) through.
#[test]
fn the_output_guard_withholds_a_response_that_carries_a_secret() {
    const KEY: &str = "base64:Q2hlY2tUaGlzS2V5/IsNotReal+0123456789ab=";
    const PW: &str = "guard-test-database-password";
    const PUBLIC: &str = "pk_live_shown_on_every_checkout_page";
    // Worker mode: that is where a mid-request flush() turns into a streamed response.
    let worker = r#"<?php
$key = '{KEY}'; $pw = '{PW}';
while (askr_handle_request(function (array $r) use ($key, $pw): int {
    parse_str($r['query'] ?? '', $q);
    switch ($q['case'] ?? '') {
        case 'json':
            header('Content-Type: application/json');
            echo json_encode(['app' => ['key' => $key]]);
            return 200;
        case 'canary': echo 'env: ', getenv('ASKR_CANARY'); return 200;
        case 'header': header('X-Debug: ' . $pw); echo 'ok'; return 200;
        case 'stream':
            echo str_repeat('a', 4000); flush();
            usleep(100000);
            echo 'then ', $pw;
            return 200;
        case 'split':
            echo str_repeat('a', 4000), 'pw: ', substr($pw, 0, 10); flush();
            usleep(100000);
            echo substr($pw, 10);
            return 200;
        default: echo 'ordinary page {PUBLIC}'; return 200;
    }
})) {}
"#
    .replace("{KEY}", KEY)
    .replace("{PW}", PW)
    .replace("{PUBLIC}", PUBLIC);
    // A comment after a quoted value, as `.env` files have: the value is still read.
    let env = format!("APP_KEY={KEY}\nDB_PASSWORD=\"{PW}\" # the database\nSTRIPE_KEY={PUBLIC}\n");
    let s = Server::start(
        "output-guard",
        &[
            ("index.php", "<?php\n"),
            ("worker.php", &worker),
            ("../.env", &env),
        ],
        r#"
[server]
listen = "127.0.0.1:{PORT}"
root = "{ROOT}"
workers = "1"
output_guard = true
[worker]
script = "{ROOT}/worker.php"
[admin]
listen = "127.0.0.1:{ADMIN}"
"#,
    );
    s.wait_admin();

    let ok = get(s.port, "/");
    assert_eq!(ok.status, 200);
    assert!(
        ok.body.contains(PUBLIC),
        "a public key is not a secret: {}",
        ok.body
    );

    for case in ["json", "canary", "header"] {
        let r = get(s.port, &format!("/?case={case}"));
        assert_eq!(r.status, 500, "{case}: {}", r.body);
        assert!(
            !r.body.contains("IsNotReal") && !r.body.contains(PW),
            "{case}: {}",
            r.body
        );
        assert!(r.header("x-debug").is_none(), "{case}");
    }

    let r = get(s.port, "/?case=stream");
    assert!(
        r.body.contains("aaaa"),
        "the part before the secret was sent: {}",
        r.body
    );
    assert!(
        !r.body.contains(PW),
        "the chunk with the secret was not: {}",
        r.body
    );
    assert!(
        !r.body.ends_with("0\r\n\r\n"),
        "the transfer was failed, not completed"
    );

    // A secret split by a flush: the end of the first chunk could be its start, so it
    // waits for the second, which shows that it is.
    let r = get(s.port, "/?case=split");
    assert!(r.body.contains("aaaa"), "{}", r.body);
    assert!(
        !r.body.contains(&PW[..10]),
        "not even the start of it: {}",
        r.body
    );

    let status: serde_json::Value = serde_json::from_str(&s.admin_status()).unwrap();
    let g = &status["output_guard"];
    assert_eq!(
        g["secrets"], 2,
        "APP_KEY and DB_PASSWORD, not STRIPE_KEY: {g}"
    );
    assert_eq!(g["withheld"], 5, "{g}");
    assert_eq!(g["canary"], 1, "{g}");

    let log = s.log_contents();
    assert!(
        log.contains("APP_KEY") && log.contains("the CANARY"),
        "{log}"
    );
    assert!(
        !log.contains(PW) && !log.contains("IsNotReal"),
        "names, never values: {log}"
    );
}

/// A cached ESI shell is assembled per request, and what its fragments print is scanned
/// each time, not only when the shell was stored.
#[test]
fn the_output_guard_reads_fragments_assembled_into_a_cached_page() {
    const PW: &str = "esi-guard-database-password";
    let app = r#"<?php
$uri = strtok($_SERVER['REQUEST_URI'] ?? '/', '?');
if ($uri === '/_esi/user') {
    echo file_exists(__DIR__ . '/leak') ? 'debug: {PW}' : 'hello';
    exit;
}
header('Askr-Cache: 300');
header('Askr-ESI: on');
echo 'page <esi:include src="/_esi/user"/>';
"#
    .replace("{PW}", PW);
    let s = Server::start(
        "guard-esi",
        &[
            ("index.php", &app),
            ("../.env", &format!("DB_PASSWORD={PW}\n")),
        ],
        r#"
[server]
listen = "127.0.0.1:{PORT}"
root = "{ROOT}"
workers = "1"
output_guard = true
[cache]
response_slots = 64
"#,
    );
    let a = get(s.port, "/");
    assert_eq!((a.status, a.body.as_str()), (200, "page hello"));
    std::fs::write(s.dir.join("app/leak"), "").unwrap();
    let b = get(s.port, "/");
    assert_eq!(b.status, 500, "{}", b.body);
    assert!(!b.body.contains(PW), "{}", b.body);
}

/// The output guard reads an upstream's responses too. One of known, modest length is
/// read whole, so a secret in it is a 500 rather than a 200 cut off midway. A canary the
/// operator set is left as it is and still guarded.
#[test]
fn the_output_guard_reads_what_an_upstream_answers() {
    const PW: &str = "upstream-guard-db-password";
    const CANARY: &str = "operator-chosen-canary-value";
    let up = EchoUpstream::start(free_port());
    let s = Server::start_in_with_env(
        unique_dir("guard-upstream"),
        &[("../.env", &format!("DB_PASSWORD={PW}\n"))],
        &r#"
[server]
listen = "127.0.0.1:{PORT}"
root = "{ROOT}"
workers = "1"
upstream = "127.0.0.1:{UP}"
output_guard = true
[admin]
listen = "127.0.0.1:{ADMIN}"
"#
        .replace("{UP}", &up.port.to_string()),
        &[("ASKR_CANARY", CANARY)],
    );
    s.wait_admin();

    // The upstream is asked for a body the guard can read, whatever the client takes.
    let ok = request_with_body(
        s.port,
        "POST",
        "/echo",
        &[("Accept-Encoding", "gzip, br")],
        "hello",
    );
    assert_eq!(ok.status, 200);
    assert!(ok.body.contains("BODY:hello"), "{}", ok.body);
    let head = ok.body.to_ascii_lowercase();
    assert!(
        head.contains("accept-encoding: identity") && !head.contains("gzip"),
        "{}",
        ok.body
    );

    let leak = request_with_body(s.port, "POST", "/echo", &[], &format!("pw={PW}"));
    assert_eq!(leak.status, 500, "{}", leak.body);
    assert!(!leak.body.contains(PW));

    let canary = request(s.port, "GET", "/echo", &[("X-Probe", CANARY)]);
    assert_eq!(canary.status, 500, "{}", canary.body);

    let status: serde_json::Value = serde_json::from_str(&s.admin_status()).unwrap();
    let g = &status["output_guard"];
    assert_eq!(
        (g["withheld"].as_u64(), g["canary"].as_u64()),
        (Some(2), Some(1)),
        "{g}"
    );
    up.stop();
}

/// The output guard knows the secrets of an application Askr runs: those in the `env`
/// Askr gives it, and those in its `.env` — the new ones once a deploy of that
/// application alone has swapped to a build with another `.env`, though the PHP workers
/// that read its responses did not roll.
#[test]
fn the_output_guard_follows_an_app_askr_runs() {
    if !have_python() {
        eprintln!("skipped: needs python3 for the stand-in application");
        return;
    }
    const FROM_CONFIG: &str = "whsec_given_by_askr_config_0123";
    let key = |v: &str| format!("base64:Zm9yLXRoZS1yZWxlYXNlLW51bWJlci{v}xMjM0NTY3ODk=");
    let dir = unique_dir("guard-app");
    let shop = dir.join("shop");
    let log = dir.join("fake.log");
    for v in ["1", "2"] {
        let rel = fake_release(&shop, v, &[]);
        std::fs::write(rel.join(".env"), format!("APP_KEY={}\n", key(v))).unwrap();
    }
    point_current(&shop, "1");
    let s = Server::start_in(
        dir.clone(),
        &[("index.php", "<?php\n")],
        &r#"
[server]
listen = "127.0.0.1:{PORT}"
root = "{ROOT}"
workers = "1"
output_guard = true

[[site]]
hosts = ["shop.test"]
root = "{SHOP}/current/public"
[site.app]
command = "fake-app"
env = { FAKE_LOG = "{LOG}", STRIPE_WEBHOOK_SECRET = "{SECRET}" }

[admin]
listen = "127.0.0.1:{ADMIN}"
"#
        .replace("{SHOP}", shop.to_str().unwrap())
        .replace("{LOG}", log.to_str().unwrap())
        .replace("{SECRET}", FROM_CONFIG),
    );
    let at = |path: &str| request(s.port, "GET", path, &[("Host", "shop.test")]);
    let r = at("/");
    assert!(
        r.body.starts_with("version=1"),
        "{}\n{}",
        r.body,
        s.log_contents()
    );

    let r = at("/env/STRIPE_WEBHOOK_SECRET");
    assert_eq!(r.status, 500, "a secret from the config: {}", r.body);
    let r = at("/cat/.env");
    assert_eq!(r.status, 500, "a secret from .env: {}", r.body);

    point_current(&shop, "2");
    let r = request(s.admin, "POST", "/api/reload?app=shop.test", &[]);
    assert_eq!(r.status, 200, "{}", r.body);
    wait_for("the new build", Duration::from_secs(10), || {
        at("/").body.starts_with("version=2")
    });
    let r = at("/cat/.env");
    assert_eq!(
        r.status, 500,
        "the new build's key, after a deploy that did not roll the workers: {}",
        r.body
    );
    assert!(!r.body.contains(&key("2")));
}

/// An application Askr runs under `sandbox_write` and `sandbox_connect` writes only where
/// it was allowed to and connects only to the ports it was allowed to — from its first
/// instruction, since the ruleset is entered before exec. Linux with Landlock only.
#[cfg(target_os = "linux")]
#[test]
fn an_app_askr_runs_writes_and_connects_only_where_its_sandbox_allows() {
    if !have_python() {
        eprintln!("skipped: needs python3 for the stand-in application");
        return;
    }
    let dir = unique_dir("app-sandbox");
    let app = dir.join("app");
    let rel = fake_release(&app, "1", &[]);
    std::fs::create_dir_all(rel.join("storage")).unwrap();
    point_current(&app, "1");
    // Beside the application, under the hidden directory: what it must not read. And
    // a shared .env the release links to, as deploy tools do: what it must.
    std::fs::create_dir_all(dir.join("secret")).unwrap();
    std::fs::write(dir.join("secret/key.txt"), "s3cret").unwrap();
    std::fs::create_dir_all(dir.join("shared")).unwrap();
    std::fs::write(dir.join("shared/env"), "APP_ENV=production\n").unwrap();
    std::os::unix::fs::symlink(dir.join("shared/env"), rel.join(".env")).unwrap();
    // Something to connect to that the sandbox allows, and one it does not.
    let allowed = TcpListener::bind("127.0.0.1:0").unwrap();
    let denied = TcpListener::bind("127.0.0.1:0").unwrap();
    let (allowed_port, denied_port) = (
        allowed.local_addr().unwrap().port(),
        denied.local_addr().unwrap().port(),
    );
    let s = Server::start_in(
        dir.clone(),
        &[],
        &r#"
[server]
listen = "127.0.0.1:{PORT}"
root = "{ROOT}/current/public"
workers = "1"

[server.app]
command = "fake-app"
sandbox_write = ["storage"]
sandbox_connect = [{ALLOWED}]
sandbox_hide = ["{HIDE}"]
env = { FAKE_LOG = "{ROOT}/current/storage/fake.log" }

[admin]
listen = "127.0.0.1:{ADMIN}"
"#
        .replace("{ALLOWED}", &allowed_port.to_string())
        .replace("{HIDE}", dir.to_str().unwrap()),
    );
    s.wait_admin();
    let status: serde_json::Value = serde_json::from_str(&s.admin_status()).unwrap();
    let sandbox = &status["apps"][0]["sandbox"];
    if sandbox["level"] == "none" {
        eprintln!("skipped: this kernel has no Landlock ({sandbox})");
        return;
    }

    assert_eq!(get(s.port, "/try-write/storage/ok").body, "wrote");
    let r = get(s.port, "/try-write/public/shell.php");
    assert_eq!(r.body, "denied 13", "EACCES outside sandbox_write");
    assert!(!rel.join("public/shell.php").exists());

    // Reads: its own release and the .env it links to, yes; the hidden directory and
    // another process's environment, no; its own /proc entry, yes.
    let read = |p: &std::path::Path| get(s.port, &format!("/try-read{}", p.display())).body;
    assert_eq!(read(&rel.join("version")), "read");
    assert_eq!(
        read(&rel.join(".env")),
        "read",
        "a link target in the release"
    );
    assert_eq!(read(&dir.join("secret/key.txt")), "denied 13");
    let master_env = PathBuf::from(format!("/proc/{}/environ", s.pid()));
    assert_eq!(
        read(&master_env),
        "denied 13",
        "another process's environment"
    );
    assert_eq!(read(std::path::Path::new("/proc/self/status")), "read");
    assert_eq!(
        read(std::path::Path::new("/etc/hosts")),
        "read",
        "outside what is hidden"
    );

    // Connections are restricted from Landlock ABI 4 on; an older kernel says so here.
    if sandbox["missing"].is_null() {
        assert_eq!(
            get(s.port, &format!("/try-connect/{allowed_port}")).body,
            "connected"
        );
        let r = get(s.port, &format!("/try-connect/{denied_port}"));
        assert_eq!(
            r.body, "refused 13",
            "EACCES to a port not in sandbox_connect"
        );
    }
    drop((allowed, denied));
}

/// `sandbox_connect` for the PHP workers: PHP connects to a port it lists and to no
/// other, and so does a `[[sidecar]]` beside it, while the workers still reach what Askr
/// itself connects to — an upstream, and an application Askr runs, also after a deploy
/// moved it to a new port (from `app_ports`). Linux with Landlock ABI 4 only.
#[cfg(target_os = "linux")]
#[test]
fn the_workers_connect_only_where_sandbox_connect_lets_them() {
    use std::os::unix::fs::PermissionsExt;
    if !have_python() {
        eprintln!("skipped: needs python3 for the stand-in application");
        return;
    }
    let dir = unique_dir("sandbox-connect");
    let shop = dir.join("shop");
    let log = dir.join("fake.log");
    fake_release(&shop, "1", &[]);
    fake_release(&shop, "2", &[]);
    point_current(&shop, "1");
    let allowed = TcpListener::bind("127.0.0.1:0").unwrap();
    let denied = TcpListener::bind("127.0.0.1:0").unwrap();
    let (a, b) = (
        allowed.local_addr().unwrap().port(),
        denied.local_addr().unwrap().port(),
    );
    let echo = EchoUpstream::start(free_port());
    // A sidecar that tries both ports once, says how it went, and stays up.
    let probe = dir.join("probe.sh");
    let out = dir.join("probe.out");
    std::fs::write(
        &probe,
        format!(
            "#!/bin/bash\nr=\"\"\nfor p in {a} {b}; do\n  if (echo > /dev/tcp/127.0.0.1/$p) 2>/dev/null; \
             then r=\"$r $p:open\"; else r=\"$r $p:denied\"; fi\ndone\necho \"$r\" > {out}\nexec sleep 300\n",
            out = out.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&probe, std::fs::Permissions::from_mode(0o755)).unwrap();

    let s = Server::start_in(
        dir.clone(),
        &[(
            "index.php",
            "<?php $f = @fsockopen('127.0.0.1', (int) $_GET['port'], $errno, $errstr, 2); \
             echo $f ? 'connected' : \"refused $errno\";",
        )],
        &r#"
[server]
listen = "127.0.0.1:{PORT}"
root = "{ROOT}"
workers = "1"
sandbox_connect = [{ALLOWED}]

[queue]
root = "{ROOT}"

[[sidecar]]
command = "{PROBE}"

[[site]]
hosts = ["shop.test"]
root = "{SHOP}/current/public"
[site.app]
command = "fake-app"
env = { FAKE_LOG = "{LOG}" }

[[site]]
hosts = ["up.test"]
root = "{ROOT}"
upstream = "127.0.0.1:{ECHO}"

[admin]
listen = "127.0.0.1:{ADMIN}"
"#
        .replace("{ALLOWED}", &a.to_string())
        .replace("{PROBE}", probe.to_str().unwrap())
        .replace("{SHOP}", shop.to_str().unwrap())
        .replace("{LOG}", log.to_str().unwrap())
        .replace("{ECHO}", &echo.port.to_string()),
    );
    s.wait_admin();
    let status = || -> serde_json::Value { serde_json::from_str(&s.admin_status()).unwrap() };
    let st = status();
    let connect: Vec<u64> = st["sandbox"]["connect"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| p.as_u64().unwrap())
        .collect();
    for p in [u64::from(a), u64::from(echo.port), 19200, 19263] {
        assert!(connect.contains(&p), "{p} not in {connect:?}");
    }
    assert!(!connect.contains(&u64::from(b)), "{connect:?}");
    let php = |port: u16| get(s.port, &format!("/?port={port}")).body;
    wait_for("a worker", Duration::from_secs(10), || !php(a).is_empty());
    if st["sandbox"]["connect_enforced"].as_u64().unwrap_or(0) == 0 && php(b) == "connected" {
        eprintln!("skipped: this kernel can't restrict connections (Landlock ABI 4, Linux 6.7)");
        return;
    }

    assert_eq!(php(a), "connected", "{}", s.log_contents());
    assert_eq!(
        php(b),
        "refused 13",
        "EACCES to a port not in sandbox_connect"
    );

    // The sidecar is held to the same ports.
    wait_for("the sidecar's probe", Duration::from_secs(10), || {
        out.exists()
    });
    let probed = std::fs::read_to_string(&out).unwrap();
    assert_eq!(probed.trim(), format!("{a}:open {b}:denied"), "{probed}");

    // What Askr connects to itself: the upstream, and the application on a port from
    // the range — and again after a deploy moved it.
    let at = |host: &str, path: &str| request(s.port, "GET", path, &[("Host", host)]);
    assert_eq!(at("up.test", "/x").status, 200, "{}", s.log_contents());
    wait_for("the application", Duration::from_secs(10), || {
        at("shop.test", "/").body.starts_with("version=1")
    });
    let port = |r: Resp| r.body.trim().parse::<u16>().unwrap();
    let first = port(at("shop.test", "/env/SERVER_PORT"));
    assert!((19200..=19263).contains(&first), "{first}");
    point_current(&shop, "2");
    let r = request(s.admin, "POST", "/api/reload?app=shop.test", &[]);
    assert_eq!(r.status, 200, "{}", r.body);
    wait_for("the new build", Duration::from_secs(10), || {
        at("shop.test", "/").body.starts_with("version=2")
    });
    let second = port(at("shop.test", "/env/SERVER_PORT"));
    assert!((19200..=19263).contains(&second), "{second}");
    assert_ne!(first, second);
    assert!(
        status()["sandbox"]["connect_enforced"].as_u64().unwrap() >= 2,
        "the worker and the sidecar: {}",
        status()["sandbox"]
    );
    drop((allowed, denied));
    echo.stop();
}

/// `sandbox_learn`: the workers and sidecars run as they would, and what they did —
/// a file PHP writes, ports PHP and a sidecar connect to — comes back from
/// `askr sandbox-report` as the configuration to start from. Linux only.
#[cfg(target_os = "linux")]
#[test]
fn sandbox_learn_suggests_what_the_application_did() {
    use std::os::unix::fs::PermissionsExt;
    let dir = unique_dir("sandbox-learn");
    let app = dir.join("app");
    std::fs::create_dir_all(app.join("public")).unwrap();
    std::fs::create_dir_all(app.join("storage/logs")).unwrap();
    let (php_to, sidecar_to) = (
        TcpListener::bind("127.0.0.1:0").unwrap(),
        TcpListener::bind("127.0.0.1:0").unwrap(),
    );
    let (p, q) = (
        php_to.local_addr().unwrap().port(),
        sidecar_to.local_addr().unwrap().port(),
    );
    std::fs::write(
        app.join("public/index.php"),
        format!(
            "<?php file_put_contents(__DIR__ . '/../storage/logs/app.log', 'x', FILE_APPEND); \
             $f = @fsockopen('127.0.0.1', {p}, $errno, $errstr, 2); \
             echo $f ? 'connected' : \"refused $errno\";"
        ),
    )
    .unwrap();
    let probe = dir.join("probe.sh");
    std::fs::write(
        &probe,
        format!("#!/bin/bash\n(echo > /dev/tcp/127.0.0.1/{q}) 2>/dev/null\nexec sleep 300\n"),
    )
    .unwrap();
    std::fs::set_permissions(&probe, std::fs::Permissions::from_mode(0o755)).unwrap();
    let learned = dir.join("learn.json");

    let s = Server::start_in(
        dir.clone(),
        &[],
        &r#"
[server]
listen = "127.0.0.1:{PORT}"
root = "{ROOT}/public"
workers = "1"
sandbox_learn = "{LEARN}"

[[sidecar]]
command = "{PROBE}"

[admin]
listen = "127.0.0.1:{ADMIN}"
"#
        .replace("{LEARN}", learned.to_str().unwrap())
        .replace("{PROBE}", probe.to_str().unwrap()),
    );
    // Nothing is refused while it learns: the page works as it would.
    for _ in 0..3 {
        let r = get(s.port, "/");
        assert_eq!(r.body, "connected", "{}", s.log_contents());
    }
    assert!(app.join("storage/logs/app.log").exists());

    let report = || {
        let out = Command::new(env!("CARGO_BIN_EXE_askr"))
            .arg("sandbox-report")
            .arg(&learned)
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    // Saved every five seconds.
    wait_for("the learned connections", Duration::from_secs(15), || {
        learned.exists() && {
            let r = report();
            r.contains(&format!("{p}")) && r.contains(&format!("{q}"))
        }
    });
    let r = report();
    let line = |key: &str| {
        r.lines()
            .find(|l| l.starts_with(key))
            .unwrap_or_else(|| panic!("no {key} in\n{r}"))
            .to_string()
    };
    let storage = std::fs::canonicalize(app.join("storage")).unwrap();
    assert!(
        line("sandbox_write").contains(&format!("{:?}", storage.to_str().unwrap())),
        "{r}"
    );
    // PHP connects from a thread of its own: still known as TCP.
    assert!(r.lines().any(|l| l.contains(&format!(" {p} tcp"))), "{r}");
    let connect = line("sandbox_connect");
    assert!(
        connect.contains(&p.to_string()) && connect.contains(&q.to_string()),
        "{r}"
    );
    assert!(r.contains("A starting point"), "{r}");
    let json: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&learned).unwrap()).unwrap();
    assert!(json["requests"].as_u64().unwrap() >= 3, "{json}");
    // It names paths, ports and addresses: its owner's alone.
    let mode = std::fs::metadata(&learned).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "{mode:o}");
    drop((php_to, sidecar_to));
}

/// `sandbox_learn` with an application Askr runs: its processes are watched from their
/// first instruction, nothing is refused meanwhile — its own `sandbox_write` included —
/// and the report suggests `[server.app]` keys relative to it, the same in every build,
/// apart from what the PHP workers did. Linux only.
#[cfg(target_os = "linux")]
#[test]
fn sandbox_learn_watches_an_application_askr_runs() {
    if !have_python() {
        eprintln!("skipped: needs python3 for the stand-in application");
        return;
    }
    let dir = unique_dir("learn-app");
    let app = dir.join("app");
    let rel = fake_release(&app, "1", &[]);
    std::fs::create_dir_all(rel.join("storage")).unwrap();
    point_current(&app, "1");
    let target = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = target.local_addr().unwrap().port();
    let learned = dir.join("learn.json");
    let s = Server::start_in(
        dir.clone(),
        &[],
        &r#"
[server]
listen = "127.0.0.1:{PORT}"
root = "{ROOT}/current/public"
workers = "1"
sandbox_learn = "{LEARN}"

[server.app]
command = "fake-app"
queue = 1
sandbox_write = ["storage"]
env = { FAKE_LOG = "{ROOT}/current/storage/fake.log" }

[admin]
listen = "127.0.0.1:{ADMIN}"
"#
        .replace("{LEARN}", learned.to_str().unwrap()),
    );
    s.wait_admin();
    // Outside its sandbox_write, and to a port it doesn't list: both go through.
    assert_eq!(get(s.port, "/try-write/public/learned").body, "wrote");
    assert_eq!(
        get(s.port, &format!("/try-connect/{port}")).body,
        "connected"
    );
    let status: serde_json::Value = serde_json::from_str(&s.admin_status()).unwrap();
    let sandbox = &status["apps"][0]["sandbox"];
    assert_eq!(sandbox["level"], "none", "{sandbox}");
    assert!(
        sandbox["missing"]
            .as_str()
            .is_some_and(|m| m.contains("sandbox_learn")),
        "{sandbox}"
    );

    let report = || {
        let out = Command::new(env!("CARGO_BIN_EXE_askr"))
            .arg("sandbox-report")
            .arg(&learned)
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    wait_for(
        "the application's connection",
        Duration::from_secs(15),
        || learned.exists() && report().contains(&format!("{port} tcp")),
    );
    let r = report();
    let (workers, app_part) = r
        .split_once("\n[server.app]\n")
        .unwrap_or_else(|| panic!("no [server.app] in\n{r}"));
    let line = |part: &str, key: &str| {
        part.lines()
            .find(|l| l.starts_with(key))
            .unwrap_or_else(|| panic!("no {key} in\n{r}"))
            .to_string()
    };
    // Through `current` (the log) and in the build it resolved to (the write): relative.
    let write = line(app_part, "sandbox_write");
    assert!(
        write.contains("\"storage\"") && write.contains("\"public\""),
        "{r}"
    );
    assert!(!write.contains("releases"), "{r}");
    assert!(
        line(app_part, "sandbox_connect").contains(&port.to_string()),
        "{r}"
    );
    // What the application did is not put down to the workers.
    assert!(
        !line(workers, "sandbox_connect").contains(&port.to_string()),
        "{r}"
    );
    let json: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&learned).unwrap()).unwrap();
    let dirs = json["apps"]["server"]["dirs"].to_string();
    assert!(dirs.contains("releases/1"), "the build it ran in: {dirs}");
    drop(target);
}

// --- [server.app]: a Go application -----------------------------------------------------

/// The Go application in `tests/fixtures/goapp`, built once for the run. `None` without a
/// Go toolchain, unless `ASKR_E2E_GO` is set (CI), where a missing one is a failure.
fn go_app() -> Option<PathBuf> {
    static BUILT: std::sync::OnceLock<Option<PathBuf>> = std::sync::OnceLock::new();
    BUILT
        .get_or_init(|| {
            let have = Command::new("go")
                .arg("version")
                .output()
                .is_ok_and(|o| o.status.success());
            if !have {
                assert!(
                    std::env::var_os("ASKR_E2E_GO").is_none(),
                    "ASKR_E2E_GO is set, and there is no go on PATH"
                );
                return None;
            }
            let out = unique_dir("go-build").join("goapp");
            let built = Command::new("go")
                .args(["build", "-trimpath", "-o"])
                .arg(&out)
                .arg(".")
                .current_dir(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/goapp"))
                .env("CGO_ENABLED", "0")
                .env("GOTOOLCHAIN", "local")
                .output()
                .unwrap();
            assert!(
                built.status.success(),
                "go build failed:\n{}",
                String::from_utf8_lossy(&built.stderr)
            );
            Some(out)
        })
        .clone()
}

/// A release of the Go application at `version`, as `releases/{version}/app`.
fn go_release(app: &std::path::Path, bin: &std::path::Path, version: &str) -> PathBuf {
    let rel = app.join("releases").join(version);
    std::fs::create_dir_all(rel.join("public")).unwrap();
    std::fs::create_dir_all(rel.join("storage")).unwrap();
    std::fs::write(rel.join("public/robots.txt"), "static\n").unwrap();
    std::fs::write(rel.join("version"), version).unwrap();
    std::fs::copy(bin, rel.join("app")).unwrap();
    rel
}

/// A Go `net/http` server, run by Askr with the keys an application other than Laravel
/// Rust needs: told its address in `-addr {host}:{port}`, `HOST`/`PORT` and `ADDR`, asked
/// `/healthz` (its `/up` is a 500), with a queue worker and a release command of its own.
/// It is told where `[egress]` listens, its answers are read by the output guard, and a
/// deploy finishes the request it holds before the old build exits.
#[test]
fn a_go_application_runs_behind_askr() {
    let Some(bin) = go_app() else {
        eprintln!("skipped: needs go for the Go application (set ASKR_E2E_GO to require it)");
        return;
    };
    const SECRET: &str = "whsec_given_by_askr_config_0123";
    let dir = unique_dir("go-app");
    let app = dir.join("app");
    // Outside the builds, so both write to it: under sandbox_write too.
    std::fs::create_dir_all(dir.join("logs")).unwrap();
    let log = dir.join("logs/go.log");
    go_release(&app, &bin, "1");
    go_release(&app, &bin, "2");
    point_current(&app, "1");
    std::fs::create_dir_all(dir.join("keys")).unwrap();
    std::fs::write(dir.join("keys/k"), "sk-test").unwrap();
    let egress = free_port();
    // Landlock is Linux's: elsewhere the keys would only be warned about.
    let sandbox = if cfg!(target_os = "linux") {
        format!(
            "sandbox_write = [\"storage\", \"{}\"]",
            dir.join("logs").display()
        )
    } else {
        String::new()
    };
    let s = Server::start_in(
        dir.clone(),
        &[],
        &r#"
[server]
listen = "127.0.0.1:{PORT}"
root = "{ROOT}/current/public"
workers = "1"
output_guard = true

[server.app]
command = "app"
args = ["serve", "-addr", "{host}:{port}"]
host_env = "HOST"
port_env = "PORT"
addr_env = "ADDR"
health_path = "/healthz"
queue = 1
queue_command = "work"
release = ["migrate"]
drain = 5
env = { GO_LOG = "{LOG}", STRIPE_WEBHOOK_SECRET = "{SECRET}" }
{SANDBOX}

[egress]
listen = "127.0.0.1:{EGRESS}"

[[egress.route]]
name = "api"
target = "https://api.example.com"
secret_file = "{KEYS}/k"

[admin]
listen = "127.0.0.1:{ADMIN}"
"#
        .replace("{LOG}", log.to_str().unwrap())
        .replace("{SECRET}", SECRET)
        .replace("{SANDBOX}", &sandbox)
        .replace("{EGRESS}", &egress.to_string())
        .replace("{KEYS}", dir.join("keys").to_str().unwrap()),
    );

    let r = get(s.port, "/");
    assert_eq!(
        r.status,
        200,
        "{}\n{}\n{}",
        r.body,
        fake_log(&log),
        s.log_contents()
    );
    assert!(r.body.starts_with("go version=1"), "{}", r.body);
    let first_pid = pid_in(&r.body);
    assert_eq!(get(s.port, "/robots.txt").body, "static\n");
    // The server checked that it is the address it listens on.
    assert!(
        get(s.port, "/env/ADDR").body.starts_with("127.0.0.1:"),
        "addr_env"
    );
    wait_for("the queue worker", Duration::from_secs(5), || {
        fake_log(&log).contains("work 1 ")
    });
    let l = fake_log(&log);
    assert!(
        l.find("migrate 1").unwrap() < l.find("serve 1").unwrap(),
        "release before serve:\n{l}"
    );
    assert!(l.contains("healthz 1"), "asked health_path:\n{l}");

    assert_eq!(
        get(s.port, "/env/ASKR_EGRESS_URL").body,
        format!("http://127.0.0.1:{egress}")
    );
    let r = get(s.port, "/env/STRIPE_WEBHOOK_SECRET");
    assert_eq!(r.status, 500, "the output guard withholds it: {}", r.body);
    assert!(!r.body.contains(SECRET));

    s.wait_admin();
    let status: serde_json::Value = serde_json::from_str(&s.admin_status()).unwrap();
    if status["apps"][0]["sandbox"]["level"] != "none" {
        // Every thread of the Go runtime, started before main, holds the ruleset.
        assert_eq!(get(s.port, "/write/storage/x").body, "wrote");
        assert_eq!(get(s.port, "/write/outside").body, "denied");
    }

    // A deploy while the old build holds a request: it finishes it, then exits.
    let port = s.port;
    let slow = std::thread::spawn(move || get(port, "/slow"));
    std::thread::sleep(Duration::from_millis(300));
    point_current(&app, "2");
    s.signal(libc::SIGHUP);
    wait_for("version 2", Duration::from_secs(15), || {
        get(s.port, "/").body.starts_with("go version=2")
    });
    let r = slow.join().unwrap();
    assert_eq!(
        (r.status, r.body.as_str()),
        (200, "slow done by 1"),
        "{}",
        s.log_contents()
    );
    wait_for(
        "the old build to drain and exit",
        Duration::from_secs(10),
        || !alive(first_pid),
    );
    wait_for(
        "the queue worker on the new build",
        Duration::from_secs(10),
        || {
            let l = fake_log(&log);
            l.contains("work 2 ")
                && l.lines()
                    .any(|x| x.starts_with("work 1 ") && x.ends_with(" stop"))
        },
    );
    assert!(
        fake_log(&log).contains(&format!("serve 1 {first_pid} stop")),
        "the Go server drained on SIGTERM:\n{}",
        fake_log(&log)
    );
}

/// `sandbox_learn` on a Go binary: its runtime's threads exist before `main`, and every
/// one of them is watched from exec, so what the report suggests is what it did.
#[cfg(target_os = "linux")]
#[test]
fn sandbox_learn_watches_a_go_application() {
    let Some(bin) = go_app() else {
        eprintln!("skipped: needs go for the Go application (set ASKR_E2E_GO to require it)");
        return;
    };
    let dir = unique_dir("learn-go");
    let app = dir.join("app");
    go_release(&app, &bin, "1");
    point_current(&app, "1");
    let target = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = target.local_addr().unwrap().port();
    let learned = dir.join("learn.json");
    let s = Server::start_in(
        dir.clone(),
        &[],
        &r#"
[server]
listen = "127.0.0.1:{PORT}"
root = "{ROOT}/current/public"
workers = "1"
sandbox_learn = "{LEARN}"

[server.app]
command = "app"
args = ["serve", "-addr", "{host}:{port}"]
host_env = "HOST"
port_env = "PORT"
health_path = "/healthz"
env = { GO_LOG = "{ROOT}/current/storage/go.log" }

[admin]
listen = "127.0.0.1:{ADMIN}"
"#
        .replace("{LEARN}", learned.to_str().unwrap()),
    );
    s.wait_admin();
    assert_eq!(get(s.port, "/write/public/learned").body, "wrote");
    assert_eq!(get(s.port, &format!("/dial/{port}")).body, "connected");

    let report = || {
        let out = Command::new(env!("CARGO_BIN_EXE_askr"))
            .arg("sandbox-report")
            .arg(&learned)
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    wait_for(
        "the Go application's connection",
        Duration::from_secs(15),
        || learned.exists() && report().contains(&format!("{port} tcp")),
    );
    let r = report();
    let (_, app_part) = r
        .split_once("\n[server.app]\n")
        .unwrap_or_else(|| panic!("no [server.app] in\n{r}"));
    let line = |key: &str| {
        app_part
            .lines()
            .find(|l| l.starts_with(key))
            .unwrap_or_else(|| panic!("no {key} in\n{r}"))
            .to_string()
    };
    let write = line("sandbox_write");
    assert!(
        write.contains("\"storage\"") && write.contains("\"public\""),
        "{r}"
    );
    assert!(line("sandbox_connect").contains(&port.to_string()), "{r}");
    drop(target);
}

/// `sandbox_hide` for the PHP workers: the hidden directory and other processes'
/// environments are unreadable, while the application, a shared `.env` it links to and
/// the rest of the system are not. Linux with Landlock only.
#[cfg(target_os = "linux")]
#[test]
fn hidden_paths_are_unreadable_to_php_and_the_application_still_runs() {
    let dir = unique_dir("sandbox-hide");
    std::fs::create_dir_all(dir.join("secret")).unwrap();
    std::fs::write(dir.join("secret/key.txt"), "s3cret").unwrap();
    std::fs::create_dir_all(dir.join("shared")).unwrap();
    std::fs::write(dir.join("shared/env"), "APP_ENV=production\n").unwrap();
    std::os::unix::fs::symlink(dir.join("shared/env"), dir.join("app/.env")).unwrap();
    let hide = dir.to_str().unwrap().to_string();
    let s = Server::start_in(
        dir.clone(),
        &[(
            "public/index.php",
            "<?php $c = @file_get_contents($_GET['p'] ?? __FILE__); \
             echo $c === false ? 'denied' : 'read';",
        )],
        &r#"
[server]
listen = "127.0.0.1:{PORT}"
root = "{ROOT}/public"
workers = "1"
sandbox_hide = ["{HIDE}"]
[admin]
listen = "127.0.0.1:{ADMIN}"
"#
        .replace("{HIDE}", &hide),
    );
    s.wait_admin();
    let status: serde_json::Value = serde_json::from_str(&s.admin_status()).unwrap();
    if status["sandbox"]["landlock"] == 0 {
        eprintln!("skipped: this kernel has no Landlock");
        return;
    }
    assert_eq!(status["sandbox"]["hidden"][0], hide.as_str());

    let read = |p: &str| get(s.port, &format!("/?p={p}")).body;
    assert_eq!(get(s.port, "/").body, "read", "its own front controller");
    assert_eq!(
        read(&format!("{hide}/app/.env")),
        "read",
        "a link target in the app"
    );
    assert_eq!(read(&format!("{hide}/secret/key.txt")), "denied");
    assert_eq!(read(&format!("/proc/{}/environ", s.pid())), "denied");
    assert_eq!(read("/proc/self/status"), "read");
    assert_eq!(read("/etc/hosts"), "read");
}
