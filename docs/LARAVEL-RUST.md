# Laravel Rust behind Askr

[Laravel Rust](https://laravel.com/rust/docs) compiles an application into one binary that
is its own HTTP server: it listens on `127.0.0.1:8000`, speaks HTTP/1.1, and expects
something in front of it to terminate TLS. Askr can be that front, for one such
application or for several next to PHP sites on the same instance, with `upstream`.

> Laravel Rust is in beta (0.x). What this page says about it was checked against
> `laravel-rust` 0.1.4, both its source and a running application.

## What Askr does in front of it

| | |
| --- | --- |
| **TLS, HTTP/2 and HTTP/3** | Askr terminates them, with [auto-TLS](AUTOTLS.md) if you want it. The application only ever sees HTTP/1.1 on loopback, which is all it speaks. |
| **Static files** | Anything that exists under `root` (the application's `public/`) is served by Askr, with compression, `304`s and ranges. Hashed assets under `build/` get `Cache-Control: public, max-age=31536000, immutable`. The application sends no `Cache-Control` at all. |
| **Everything else** | Forwarded to the application over a pooled keep-alive connection. |
| **Forwarding headers** | `Host` is passed through unchanged, which is what the application's host check needs. `X-Forwarded-For`, `-Proto` and `-Host` are **set** by Askr, not appended to, so whatever a client claims is dropped (unless it came through one of your own `trusted_proxies`). |
| **Compression** | Responses of a known length that the application didn't compress (it doesn't) get Brotli or gzip, and the `ETag` becomes weak. |
| **Streaming** | Server-sent events and other responses without a known length pass through as they are produced. They are never buffered or compressed. |
| **Restarts** | On SIGTERM the application stops accepting connections at once. Askr holds new requests and retries for `upstream_retry` seconds (default 10), so a restart is a pause, not a burst of `502`s. |
| **The rest** | [Redirects](HOSTING.md#2-redirects--wwwapex-and-httphttps), [rate limits](CONFIGURATION.md#ratelimit), the access log and metrics work as they do for PHP. |

## Configuration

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

The request body is read in full before it is forwarded, up to `max_body_size` (default
`16M`, the same as the application's multipart limit). Buffering is what makes the retry
safe for a `POST`, and nginx buffers request bodies by default for the same reason.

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

Run `queue:work` and `schedule:run` from the same binary in their own units or timers, as
the [Laravel Rust deployment guide](https://laravel.com/rust/docs/deployment) describes.

## Deploys and restarts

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

Limits: channel names up to 64 bytes, events up to 3 KB, and no member lists on presence
channels yet (see [Features](FEATURES.md#limits)).

## Differences from running the binary directly

- **A file beats a route.** The application tries its routes first and `public/` last.
  Askr serves a file that exists in `root` first, as nginx's `try_files` does. This matters
  only if a route and a file have the same path.
- **Security headers on static files.** The application adds `X-Frame-Options` and
  `X-Content-Type-Options` to everything it serves. Files Askr serves from `root` don't get
  them, just as they don't behind nginx or Caddy.

## Not yet

- **Presence members.** Presence channels are authorized, but Askr does not yet track
  who is in them.
- **WebSocket passthrough.** `Upgrade` requests are not forwarded to the application.
- **The response cache** applies to PHP only. Upstream responses are never stored.
- **HTTPS or Unix-socket upstreams.** The application serves neither.
- **Supervising the binary.** Askr does not start or restart the application itself yet.
  Use systemd as above.
