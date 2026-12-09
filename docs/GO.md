# Go applications

A Go binary that is its own HTTP server — `net/http`, or Gin, Echo, Chi or Fiber on top of
it — can be run by Askr the way a [Laravel Rust](LARAVEL-RUST.md) binary is:

- It starts on a loopback port that Askr chooses.
- On a deploy, the new build starts beside the running one, and traffic moves once the new build answers.
- A server that hangs is replaced.
- Its queue worker and scheduler, if it has them, are supervised.
- Every process runs in a Landlock sandbox.

Askr sits in front of it with TLS, static files, the [output guard](OUTPUT-GUARD.md) and
the [egress proxy](EGRESS.md).

The keys below tell Askr how the binary is started and asked. Their defaults are what
Laravel Rust expects, so a Go application names its own. The end-to-end suite builds a
`net/http` server ([`tests/fixtures/goapp`](../crates/askr/tests/fixtures/goapp/main.go))
and runs it behind Askr this way. On Linux it also runs that server under Landlock and
under `sandbox_learn`.

## Configuration

```toml
[server]
listen  = "0.0.0.0:443"
root    = "/var/www/app/current/public"   # static files; may be empty
workers = "2"                              # only proxying: a couple is plenty

[server.app]
command     = "app"                        # the binary, relative to `dir`
args        = ["serve", "-addr", "{host}:{port}"]
port_env    = "PORT"                       # also told in PORT
health_path = "/healthz"
release     = ["migrate"]                  # `app migrate` before the build serves
queue       = 2                            # two `app work` processes
queue_command = "work"
env = { GOMEMLIMIT = "512MiB" }

[acme]
enabled = true
domains = ["app.example.com"]
```

`dir` defaults to the directory above `root`, so `root` can be an empty `public`
directory when the binary embeds its assets. Next to PHP sites, use `[site.app]` under
the application's `[[site]]`.

| Key | Default | Meaning |
| --- | --- | --- |
| `args` | `[]` | The web server's arguments, one per item. `{host}` and `{port}` become the address Askr chose: `["-addr", "{host}:{port}"]`. |
| `host_env` | `SERVER_HOST` | The variable the server is told its host in, always `127.0.0.1`. `""`: not told. |
| `port_env` | `SERVER_PORT` | The variable it is told its port in, e.g. `PORT`. `""`: not told; then `addr_env` or `{port}` in `args` must tell it. |
| `addr_env` | — | A variable it is told `host:port` in, e.g. `HTTP_ADDR` = `127.0.0.1:41234`, for an application that reads one address. |
| `health_path` | `/up` | What Askr asks to know that a new build is up and that a serving one is not hung, e.g. `/healthz`. |
| `queue_command` | `queue:work` | The arguments a queue worker gets after `command`, split on spaces: `"work --queue default"`. |
| `schedule_command` | `schedule:work` | The same, for the scheduler that `schedule = true` keeps running. |

The rest is shared with Laravel Rust: `command`, `dir`, `queue`, `schedule`, `release`,
`env`, `ready_timeout`, `drain`, the `health_*` keys, the `sandbox_*` keys and
`log_prefix`. See [Laravel Rust](LARAVEL-RUST.md#let-askr-run-it) for each one, and for
how a start, a deploy and hang detection work. Every process also gets `APP_BASE_PATH`,
the build's directory, as its working directory and in the environment.

A new build counts as up at any answer below 500, a `404` included, and a serving one
counts as not hung at any answer at all. So point `health_path` at a route the
application has, or a wrong path goes unnoticed until a build is broken.

## On the application's side

**Listen where you are told, on loopback.** Read the address from the flag or from the
variables named in `port_env` or `addr_env`, and only from there. Askr chooses a new port for each build.

**Finish what you hold on SIGTERM.** On a deploy the old build gets SIGTERM about a
second after the new one serves, and gets SIGKILL after `drain` (25 s by default).
`Shutdown` stops accepting and waits for the requests in flight. `ListenAndServe`
returns as soon as `Shutdown` begins, so wait for `Shutdown` itself before exiting:

```go
srv := &http.Server{Addr: *addr, Handler: mux}
ctx, stop := signal.NotifyContext(context.Background(), syscall.SIGTERM)
defer stop()
drained := make(chan struct{})
go func() {
	<-ctx.Done()
	shut, cancel := context.WithTimeout(context.Background(), 20*time.Second)
	defer cancel()
	srv.Shutdown(shut)
	close(drained)
}()
if err := srv.ListenAndServe(); err != nil && !errors.Is(err, http.ErrServerClosed) {
	log.Fatal(err)
}
<-drained
```

A queue worker should do the same: finish its job, then exit.

**Trust Askr as a proxy, and only Askr.** Requests come from `127.0.0.1`. Askr sets:

- `X-Forwarded-For`: the client address, appended to what a trusted proxy in front of
  Askr sent.
- `X-Forwarded-Proto`.
- `X-Forwarded-Host`.

Take the client address from the right of `X-Forwarded-For`, and only when the
connection comes from loopback.

**Queues and schedules inside the server.** Many Go applications run their workers in
the server process. Then leave `queue` and `schedule` at their defaults. Askr runs only
what you name.

## Calling APIs through the egress proxy

With [`[egress]`](EGRESS.md) set, every application Askr runs gets `ASKR_EGRESS_URL`:

- `http://127.0.0.1:9180` when the proxy listens on TCP.
- `unix:/path` when it listens on a socket.

Askr sets it, so `app.env` can't. Point the client at a route under it, and send no key,
because Askr adds it:

```go
base := os.Getenv("ASKR_EGRESS_URL") + "/openai/v1" // TCP
req, _ := http.NewRequest("POST", base+"/chat/completions", body)
```

Over a socket, dial it and keep any host in the URL:

```go
sock := strings.TrimPrefix(os.Getenv("ASKR_EGRESS_URL"), "unix:")
client := &http.Client{Transport: &http.Transport{
	DialContext: func(ctx context.Context, _, _ string) (net.Conn, error) {
		var d net.Dialer
		return d.DialContext(ctx, "unix", sock)
	},
}}
req, _ := http.NewRequest("POST", "http://egress/openai/v1/chat/completions", body)
```

## Sandbox

Askr enters the Landlock ruleset between `fork` and `exec`, so the sandbox applies
from the binary's first instruction. That includes the threads the Go runtime starts
before `main`, which can't be sandboxed from inside the application. See
[Sandbox](SANDBOX.md#applications-askr-runs) for `sandbox_write`, `sandbox_hide`,
`sandbox_connect` and `sandbox_required`. To find what to put in them, run it on staging
with [`sandbox_learn`](SANDBOX.md#learn-what-the-application-needs), which works on Go
binaries.

**DNS and `sandbox_connect`.** Go's resolver asks over UDP, which Landlock doesn't
restrict. It retries over TCP port 53 when an answer is too large for UDP, and always
uses TCP with `options use-vc` in `/etc/resolv.conf`. If the application resolves names
and `sandbox_connect` is set, list 53 as well. Otherwise those lookups fail.

## CPU and memory

Since Go 1.25, `GOMAXPROCS` follows the cgroup CPU limit on Linux, so a container or a
systemd unit with `CPUQuota` is respected. Without a limit, Go uses every core. On a
machine shared with the PHP workers, set `GOMAXPROCS` and `GOMEMLIMIT` in `env`.

## Not yet

Not yet supported, as for Laravel Rust:

- **WebSocket routes of the application's own.** Askr's
  [Pusher endpoint](BROADCAST.md) works.
- **The response cache in front of the application.**
- **HTTPS or Unix-socket upstreams.**

There is no preset for a Go framework. A preset needs the framework's conventions
verified against a real application first. Set the keys above.
