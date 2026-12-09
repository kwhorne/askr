# Laravel Rust behind Askr

[Laravel Rust](https://laravel.com/rust/docs) compiles an application into one binary that
is its own HTTP server: it listens on `127.0.0.1:8000`, speaks HTTP/1.1, and expects
something in front of it to terminate TLS. Askr can be that front, for one such
application or for several next to PHP sites on the same instance. It can also run the
application, with its queue worker and scheduler, and deploy a new build with no failed
request (`[server.app]` / `[site.app]`). Or you run the binary yourself and point
`upstream` at it.

> Laravel Rust is in beta (0.x). What this page says about it was checked against
> `laravel-rust` 0.1.4, both its source and a running application.

## What Askr does in front of it

| | |
| --- | --- |
| **TLS, HTTP/2 and HTTP/3** | Askr terminates them, with [auto-TLS](AUTOTLS.md) if you want it. The application only ever sees HTTP/1.1 on loopback, which is all it speaks. |
| **Static files** | Anything that exists under `root` (the application's `public/`) is served by Askr, with compression, `304`s and ranges. Hashed assets under `build/` get `Cache-Control: public, max-age=31536000, immutable`. The application sends no `Cache-Control` at all. |
| **Everything else** | Forwarded to the application over a pooled keep-alive connection. |
| **Forwarding headers** | `Host` is passed through unchanged, which is what the application's host check needs. `X-Forwarded-For`, `-Proto` and `-Host` are **set** by Askr, not appended to, so whatever a client claims is dropped (unless it came through one of your own `trusted_proxies`). |
| **Compression** | Responses of a known length that the application didn't compress (it doesn't) get Brotli or gzip, and the `ETag` becomes weak. One over 256 KiB is compressed as it streams, 64 KiB at a time, so its first byte doesn't wait for all of it. |
| **Streaming** | Server-sent events and other responses without a known length pass through as they are produced. They are never buffered or compressed. |
| **Deploys** | With `[server.app]`, the new build starts beside the old one and takes traffic once `/up` answers. See [Let Askr run it](#let-askr-run-it). |
| **Restarts** | On SIGTERM the application stops accepting connections at once. Askr holds new requests and retries for `upstream_retry` seconds (default 10), so a restart is a pause, not a burst of `502`s. A `GET` (or other idempotent request) that hits a connection the application dropped is sent once more; a `POST` only goes over a connection idle for less than 1.5 s, so an application that closes idle connections can't drop one under it. |
| **The rest** | [Redirects](HOSTING.md#2-redirects--wwwapex-and-httphttps), [rate limits](CONFIGURATION.md#ratelimit), the access log and metrics work as they do for PHP. |

## Let Askr run it

```toml
[server]
listen  = "0.0.0.0:443"
root    = "/var/www/app/public"
workers = "2"                       # only proxying: a couple of workers is plenty

[server.app]
command  = "app"                    # the binary, relative to the directory above root
queue    = 2                        # `app queue:work` processes
schedule = true                     # one `app schedule:work`
release  = ["migrate --force"]      # run with the new build before it serves

[acme]
enabled = true
domains = ["app.example.com"]
```

Next to PHP sites it is `[site.app]`, under the application's `[[site]]`:

```toml
[[site]]
hosts = ["app.example.com"]
root  = "/var/www/app/public"

[site.app]
command = "app"
queue   = 1
```

| Key | Default | Meaning |
| --- | --- | --- |
| `command` | — | The binary. Relative to `dir` unless absolute. It must exist and be executable when Askr starts. |
| `dir` | the directory above `root` | The application's base path: its working directory and `APP_BASE_PATH`. |
| `queue` | `0` | `queue:work` processes to keep running. |
| `schedule` | `false` | Keep one `schedule:work` running. It runs `schedule:run` every minute itself, so no cron entry is needed. |
| `release` | `[]` | Commands run with the new build, in order, before it serves: `["migrate --force"]`. One that fails stops the deploy. |
| `env` | — | Environment for every process, as a table: `env = { RUST_LOG = "info" }`. It comes on top of Askr's own environment and the application's `.env`. `SERVER_HOST` and `SERVER_PORT` (the variables `host_env`, `port_env` and `addr_env` name) are Askr's to set, and so is `ASKR_EGRESS_URL` with `[egress]`. |
| `ready_timeout` | `30` | Seconds a new build gets to answer `/up`. |
| `drain` | `25` | Seconds an old process gets to finish after SIGTERM, before SIGKILL. The application's own `SERVER_SHUTDOWN_TIMEOUT` is 20. |
| `health_interval` | `10` | Seconds between `/up` checks of the server that is serving. `0` turns them off. |
| `health_timeout` | `5` | Seconds a check waits for an answer. At least 1. |
| `health_failures` | `3` | Checks in a row without an answer before the server is replaced. From 1 to 100. With `health_interval = 0`, setting this or `health_timeout` is an error: they would do nothing. |
| `sandbox_write` | `[]` | Linux: every process of the application may write only under these paths, relative to `dir`. Usually `["storage", "/tmp"]`. See [Sandbox](SANDBOX.md#applications-askr-runs). |
| `sandbox_hide` | `[]` | Linux: paths it may not read, e.g. `["/home", "/root"]`, and other processes' `/proc` entries. Its build and `.env` stay readable. |
| `sandbox_connect` | `[]` | Linux 6.7+: the TCP ports it may connect to, e.g. `[443, 5432, 6379]`. Empty: not restricted. With `[egress]`, the proxy's port is added to a non-empty list, and the key files' directories are hidden from every application. |
| `sandbox_required` | `false` | Don't start it unless the kernel enforces all of the sandbox. |
| `log_prefix` | `false` | `true` starts each line it writes with the process that wrote it: `shop.test web[4242] \| …`. See **Output** below. |
| `args`, `host_env`, `port_env`, `addr_env`, `health_path`, `queue_command`, `schedule_command` | Laravel Rust's | How the binary is started and asked, for an application other than Laravel Rust. See [Go](GO.md#configuration). |

`upstream_timeout` and `upstream_retry` apply as they do to `upstream`. `upstream` and `app`
can't both be set on the same server or site. `--cow` can't run applications.

To find what the `sandbox_*` keys should say, run it on staging with
[`sandbox_learn`](SANDBOX.md#learn-what-the-application-needs): `askr sandbox-report`
suggests them from what its processes did.

**How it starts.** Askr runs the `release` commands, then starts the binary with
`SERVER_HOST=127.0.0.1`, `SERVER_PORT` set to a free port (from `[server] app_ports`
when that is set, or with the workers' [`sandbox_connect`](SANDBOX.md#limit-where-the-workers-connect)),
and `APP_BASE_PATH`. It asks
`/up` every 100 ms until it gets an answer below 500, and only then sends traffic to it.
After that it starts the queue workers and the scheduler. The probe sends the site's first
host as `Host` (`localhost` for `[server.app]`), and a `400` from the trusted-host check
counts as up: the server is answering.

**How a deploy works.** Put the new build in place, then reload as for PHP:
`systemctl reload askr`, `kill -HUP`, or `POST /api/reload`. That deploys every
application and rolls the PHP workers. To deploy one application alone, name it:
`POST /api/reload?app=app.example.com` (the site's first host, or `server` for
`[server.app]`; `GET /api/status` lists them under `apps[].name`). The other
applications and the PHP workers are left alone. See
[Admin](ADMIN.md#post-apireload).

1. The `release` commands run with the new build. One that fails stops here.
2. The new server starts on a new port, beside the old one, which keeps serving.
3. When `/up` answers, every web worker sends new requests to the new port at once,
   through shared memory. Nothing else is restarted.
4. A second later the old server gets SIGTERM. It finishes what it is serving, and gets
   SIGKILL only if it is still running after `drain`.
5. The queue workers and the scheduler get SIGTERM, finish the job they hold, and are
   started again from the new build.

A build that does not answer `/up` within `ready_timeout` is stopped, and the running one
keeps serving. So is a build whose `release` command fails. Either way, Askr logs why, and
`GET /api/status` shows it under `apps[].last_error`. A reload that arrives during a
release command waits for it rather than interrupting a migration.

During the swap both builds run against the same database for a few seconds. Migrations
have to work with the old code as well as the new, which is true of any zero-downtime
deploy.

**Release directories.** Each build runs in `dir` as it resolved when that build started.
With `dir = "/var/www/app/current"` and `current` pointing at `releases/42`, the old server
keeps reading `releases/41` until it exits, while the new one reads `releases/42`. If you
replace the binary in place instead, use `mv`, not `cp`: a running executable can't be
overwritten ("Text file busy"), but it can be renamed over. Reload right after:
`schedule:work` starts each minute's `schedule:run` from its own executable, and on Linux
that path reads `… (deleted)` once the file has been renamed over, so scheduled tasks fail
until the reload replaces it. Release directories don't have this problem.

**When it crashes.** Askr starts the same build again, from the same release directory,
without its `release` commands. A request that arrives meanwhile waits up to
`upstream_retry`. A build that keeps dying is restarted after 1, 2, 4… up to 30 seconds, and
`apps[].restarts` counts it. Queue workers and the scheduler are restarted the same way. A
crashing application never stops Askr or its other sites.

**When it hangs.** A server can still be running and no longer answer: a deadlock, a
request that blocks the event loop, a process stopped by a debugger. Askr asks `/up` every
`health_interval` seconds. If `health_failures` checks in a row get no answer within
`health_timeout`, it starts the same build beside the hung one, as after a crash, and
swaps to it once it answers. The hung process gets SIGTERM, and SIGKILL after `drain`.
Until the swap the hung server keeps the port, so a replacement that can't start changes
nothing; it is checked again and replaced at the next run of failures. `apps[].hangs`
counts replacements, and the log says when `/up` went quiet and when it answered again.

Only silence counts. Any answer is the server speaking, a `500` included. Laravel's `/up`
answers 500 when, say, the database is down, and a new process would not fix that. Nor does
a server that answers the requests Askr sends it while its `/up` is slow: it is busy, not
hung, and starting a second one at that moment would only add load. Askr logs it ("busy,
not hung") and does not count it. With the defaults a hung server is replaced after about
30 seconds; set `health_interval` and `health_failures` lower to replace it sooner. A
server that hangs while a deploy runs its `release` commands is noticed then: the deploy
replaces it, and if the deploy fails, the same build is started beside it at once. Queue
workers and the scheduler have no `/up`, so Askr restarts them when they exit but can't
tell when one hangs.

**What a process starts stops with it.** Each process Askr starts leads a process group of
its own, and every signal Askr sends it — the SIGTERM of a deploy, a replacement or a stop,
and the SIGKILL after `drain` — goes to the whole group: a worker the server forked, the
`schedule:run` the scheduler started. One that outlives its leader (the leader crashed, or
left it running) is told to stop and killed after `drain`, so nothing keeps running the old
build or holding its port. A process that leaves the group on purpose (`setsid`, a daemon)
is its own.

**When Askr stops**, every process of the application gets SIGTERM and has `drain` seconds,
and Askr waits for all of them. On Linux the processes Askr started also get SIGTERM if
Askr itself is killed; what those started gets it only if they pass it on.

**Output.** The application's stdout and stderr go where Askr's go (the journal, under
systemd), as they are. With `log_prefix = true`, each line starts with the site, the
process and its pid:

```text
shop.test release[4238] | a line `migrate --force` wrote
shop.test web[4242] | a line the server wrote
shop.test queue[4250] | a line a queue worker wrote
```

`web` is the server, `queue` a `queue:work`, `schedule` the `schedule:work`, `release`
a `release` command; the name is `server` under `[server.app]`. stdout stays stdout and
stderr stays stderr. A line is passed on whole, so the lines of different processes never
mix; one longer than 64 KiB is split, each piece with the prefix. What a process starts
writes through it too, under its pid. Askr passes the lines on, so if Askr itself is
killed (SIGKILL, out of memory), what the application writes after that is lost.

Without it, which the default is so that a log shipper reading one JSON object per line
keeps working, the processes write to Askr's stdout and stderr themselves, and nothing
says which of them wrote a line.

Each process runs in its own process group, so Ctrl+C in a terminal reaches Askr, which
then stops the application in order.

**Secrets.** With `output_guard = true` under `[server]`, a response from the application
that carries one of its secrets — `APP_KEY`, `DB_PASSWORD`, `*_SECRET`, read from its `.env`
— is withheld. See [Output guard](OUTPUT-GUARD.md).

**Limits.** The processes inherit Askr's limits. Set `LimitNOFILE=65535` in Askr's unit:
the binary doesn't raise its own limit, and running out shows up as "unable to open
database file" rather than "too many open files".

## Or run it yourself, with `upstream`

One application per instance:

```toml
[server]
listen   = "0.0.0.0:443"
root     = "/var/www/app/public"
upstream = "127.0.0.1:8000"
workers  = "2"                      # only proxying: a couple of workers is plenty

[acme]
enabled = true
domains = ["app.example.com"]
```

No `index.php` is needed. Next to PHP sites, give the application its own `[[site]]`:

```toml
[[site]]
hosts    = ["app.example.com"]
root     = "/var/www/app/public"
upstream = "127.0.0.1:8000"
```

| Key | Default | Meaning |
| --- | --- | --- |
| `upstream` | — | `"host:port"`, or a list such as `["127.0.0.1:8000", "127.0.0.1:8001"]`. Requests go round robin. A refused connection moves on to the next address. |
| `upstream_timeout` | `60` | Seconds to wait for response headers before Askr answers `504`. The application's own request timeout is 30 seconds, so it normally answers first. |
| `upstream_retry` | `10` | Seconds to keep retrying while every address refuses connections, before Askr answers `502`. |

A request body up to 64 KiB is read in full before it is forwarded, so that it can be
sent again while the application restarts. A larger one — an upload — streams to the
application as it arrives, once the application has accepted a connection: a restart
is still a pause, and the upload is never held in memory whole. Either way the limit is
`max_body_size` (default `16M`, the same as the application's multipart limit), and
`upstream_timeout` counts from the end of the body.

## On the application's side

**Trust Askr as a proxy.** Without this, the application sees every visitor as
`127.0.0.1` and builds `http://` URLs. This is set in code, in `src/app.rs`:

```rust
.with_middleware(|middleware, _| {
    middleware.trust_proxies(["127.0.0.1"]);
    // ...
})
```

The application reads `X-Forwarded-For` from the right and stops at the first address it
does not trust. Askr sends only addresses it has checked, so the client address the
application gets is the real one.

**`APP_URL` must be the public URL.** In production the application answers only the
`APP_URL` host and its subdomains, and answers `400` to everything else. Askr passes `Host`
through, so this works as long as `APP_URL` is right. List other hostnames with
`trust_hosts`.

**Run it on loopback.** `SERVER_HOST` defaults to `127.0.0.1`, which is right here. Only
Askr should be able to reach the application.

A systemd unit for the application:

```ini
[Unit]
Description=app (Laravel Rust)
After=network.target

[Service]
User=www-data
WorkingDirectory=/var/www/app
ExecStart=/var/www/app/app
Environment=SERVER_PORT=8000
# The binary doesn't raise its own limit, and running out shows up as
# "unable to open database file" rather than "too many open files".
LimitNOFILE=65535
# The application drains for SERVER_SHUTDOWN_TIMEOUT (20 s) after SIGTERM.
TimeoutStopSec=30
Restart=always

[Install]
WantedBy=multi-user.target
```

Run `queue:work` and `schedule:work` from the same binary in their own units, as the
[Laravel Rust deployment guide](https://laravel.com/rust/docs/deployment) describes.

### Deploys and restarts

`systemctl restart app` stops the old process (it finishes what it is serving, up to
`SERVER_SHUTDOWN_TIMEOUT`) and then starts the new one. From the moment the old process
gets SIGTERM until the new one listens, connections are refused. Askr holds the requests
that arrive in that window and sends them as soon as the new process accepts.

- Keep `upstream_retry` longer than the gap. That gap is the time the old process takes to
  drain plus the new one's startup. Usually that is well under the 10-second default. If
  long requests are common, raise `upstream_retry` or lower `SERVER_SHUTDOWN_TIMEOUT`.
- For no wait at all, run two instances on two ports (`upstream = ["127.0.0.1:8000",
  "127.0.0.1:8001"]`) and restart them one at a time. While one is down, every request goes
  to the other.

Replace the binary with `mv`, not `cp`: a running executable can't be overwritten
("Text file busy"), but it can be renamed over.

## Broadcasting

Askr can take Reverb's place for a Laravel Rust application. The application publishes
with Pusher's HTTP API, `POST /apps/{id}/events`, and signs channel authorization with its
`REVERB_APP_SECRET`. Askr checks both the same way. Give the application its own
[`[[pusher.app]]`](CONFIGURATION.md#pusherapp):

```toml
[[pusher.app]]
id     = "app"
key    = "app-key"
secret = "a-long-random-secret"
```

```dotenv
BROADCAST_CONNECTION=reverb
REVERB_APP_ID=app
REVERB_APP_KEY=app-key
REVERB_APP_SECRET=a-long-random-secret
REVERB_HOST=app.example.com   # Askr; the trigger to it is never forwarded upstream
REVERB_PORT=443
REVERB_SCHEME=https
VITE_REVERB_APP_KEY="${REVERB_APP_KEY}"
VITE_REVERB_HOST="${REVERB_HOST}"
VITE_REVERB_PORT="${REVERB_PORT}"
VITE_REVERB_SCHEME="${REVERB_SCHEME}"
```

The `reverb` Cargo feature and `reverb:start` are not needed. `VITE_REVERB_*` is compiled
into the JavaScript, so run `npm run build` after setting it.

Checked end to end with `laravel-rust` 0.1.4 and `pusher-js` 8.6:

- a public broadcast reaches the other sockets and not the one that sent it (`to_others()`);
- a private channel is authorized by the application and verified by Askr;
- an app with another key gets nothing on a channel of the same name;
- an event too large for Askr's broadcast ring fails in the application with `413`;
- an unknown key gets Pusher's error `4001`.

Presence channels list their members and announce who joins and leaves (see
[Features](FEATURES.md#presence-channels)). Limits: Pusher's 164-byte channel names
(Askr's ring takes 200, for SSE), and Pusher's 10 KB of event data (see [Features](FEATURES.md#limits)).

## Differences from running the binary directly

- **A file beats a route.** The application tries its routes first and `public/` last.
  Askr serves a file that exists in `root` first, as nginx's `try_files` does. This matters
  only if a route and a file have the same path.
- **Security headers on static files.** The application adds `X-Frame-Options` and
  `X-Content-Type-Options` to everything it serves. Files Askr serves from `root` don't get
  them, just as they don't behind nginx or Caddy.

## Not yet

- **WebSocket passthrough.** `Upgrade` requests are not forwarded to the application.
- **The response cache** applies to PHP only. Upstream responses are never stored.
- **HTTPS or Unix-socket upstreams.** The application serves neither.
