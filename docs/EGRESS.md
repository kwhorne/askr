# Egress proxy: API keys PHP never sees

A Laravel application holds the keys to the APIs it calls (OpenAI, Anthropic, Stripe,
Postmark…) in `.env`, so they are in its environment, its configuration and its memory.
Anything that goes wrong inside the application can expose them: a `dd()` left in a
route, a debug page, an error report, a dependency that reads what it shouldn't, or code
an attacker got to run. A leaked key works from anywhere until someone rotates it.

With the egress proxy the key isn't in the application. The application calls Askr on
loopback (`http://127.0.0.1:9180/openai/v1/…`), and Askr adds the key and sends the
request to the API. If the application is compromised, the attacker can use the API
through the proxy only while they are in, only against that API, and Askr logs and
counts every call. They can't take the key with them.

```toml
[[egress.route]]
name        = "openai"
target      = "https://api.openai.com"
secret_file = "/var/lib/askr/keys/openai"
```

```dotenv
# The application's .env: no key, just where to send the calls
OPENAI_BASE_URL=http://127.0.0.1:9180/openai/v1
```

Linux only, in practice: the guarantee depends on [Landlock](SANDBOX.md) hiding the key
files from PHP. See [What it relies on](#what-it-relies-on).

## Routes

Each `[[egress.route]]` is one API:

| Key | Default | Meaning |
| --- | --- | --- |
| `name` | — | The first path segment: `/{name}/…`. Letters, digits, `-` and `_`. |
| `target` | — | `https://host[:port]`, and nothing else: the request's path follows it. `http://` only to loopback, so a key never travels in the clear. |
| `secret_file` | — | The file holding the key. Absolute, and outside the application (see below). A trailing newline is ignored. |
| `header` | `Authorization` | The header the key goes in. |
| `value` | `Bearer {secret}` | The header's value; `{secret}` is replaced by the key. |
| `timeout` | `300` | Seconds to wait for the API's response headers. Long, because a model answering without streaming sends nothing until it is done. |
| `paths` | any | Path prefixes on `target` the route allows. See [Limits](#limits). |
| `methods` | any | Methods the route allows, in capitals: `["POST"]`. |
| `rate` | — | Requests a minute, with bursts up to as many. |

`[egress]` itself:

| Key | Default | Meaning |
| --- | --- | --- |
| `listen` | `127.0.0.1:9180` | Where the proxy listens: loopback `host:port`, or `unix:/path` for a socket only Askr's user can connect to. Anything off loopback is refused. |
| `required` | `false` | Refuse to start unless the key files can be hidden from PHP. |
| `ca_file` | — | PEM certificates to trust for `https` targets, besides the system's. Read with the system's roots when Askr starts; a file that can't be read stops the start. |

Common APIs:

```toml
[[egress.route]]
name        = "anthropic"
target      = "https://api.anthropic.com"
secret_file = "/var/lib/askr/keys/anthropic"
header      = "x-api-key"
value       = "{secret}"

[[egress.route]]
name        = "stripe"
target      = "https://api.stripe.com"
secret_file = "/var/lib/askr/keys/stripe"

[[egress.route]]
name        = "postmark"
target      = "https://api.postmarkapp.com"
secret_file = "/var/lib/askr/keys/postmark"
header      = "X-Postmark-Server-Token"
value       = "{secret}"
```

Most SDKs take a base URL, so only that setting changes: `withBaseUri()` on the
`openai-php/client` factory, `api_base` for Stripe's PHP client, or the base URL of a
Laravel `Http::` call. Give the SDK any placeholder as its key if it insists on one:
Askr replaces the header it goes in.

## Limits

A route with no limits forwards whatever the application sends to that API. An
attacker inside the application gets the same: they can list your files at OpenAI, or
issue refunds through Stripe. Give the route what the application needs and nothing
more:

```toml
[[egress.route]]
name        = "openai"
target      = "https://api.openai.com"
secret_file = "/var/lib/askr/keys/openai"
paths       = ["/v1/chat/completions", "/v1/embeddings"]
methods     = ["POST"]
rate        = 120        # requests a minute
```

- **`paths`**: each entry allows itself and what lies below it. `/v1/chat` allows
  `/v1/chat/completions` but not `/v1/chatter`; end it with `/` (`/v1/models/`) to
  allow only what is below. Anything else is a `403`. With `paths` set, a path with an
  encoded `/`, `\` or `%` (`%2F`, `%5C`, `%25`) is refused too, so an API that decodes
  them, once or twice, can't be led out of the prefix.
- **`methods`**: anything else is a `405`, with `Allow` listing what is. A header that
  asks the API for another method (`X-HTTP-Method-Override`, `X-HTTP-Method`,
  `X-Method-Override`) is dropped, so the method checked is the one the API runs.
- **`rate`**: a token bucket per route. A burst of up to `rate` requests goes through at
  once, and after that one request per `60 / rate` seconds. Over it is a `429` with
  `Retry-After` in seconds; the request isn't sent. The limit is per Askr instance and
  starts full again when the proxy restarts.

These checks come before the key. A request they turn away never reaches the API.

An instance has up to 32 routes.

## In a Laravel application

Keep the API's address in configuration, and point it at the proxy in `.env`:

```php
// config/services.php
'openai' => [
    'url' => env('OPENAI_URL', 'https://api.openai.com/v1'),
],
```

```dotenv
OPENAI_URL=http://127.0.0.1:9180/openai/v1
```

```php
use Illuminate\Http\Client\RequestException;
use Illuminate\Support\Facades\Http;

$answer = Http::baseUrl(config('services.openai.url'))
    ->timeout(120)
    // Over the route's rate: wait and try again, a few times.
    ->retry(3, 2000, fn ($e) => $e instanceof RequestException
        && $e->response->status() === 429)
    ->post('chat/completions', [
        'model' => config('services.openai.model'),
        'messages' => [['role' => 'user', 'content' => $question]],
    ])
    ->json('choices.0.message.content');
```

No `withToken()`: Askr adds the key. In local development without Askr, set `OPENAI_URL`
to the API itself and add the token there, or run Askr locally with the same route.

An [application Askr runs](LARAVEL-RUST.md#let-askr-run-it) is told where the proxy is:
`ASKR_EGRESS_URL` is `http://127.0.0.1:9180`, or `unix:/run/askr/egress.sock` on a socket.
See [Go](GO.md#calling-apis-through-the-egress-proxy) for a client that dials either.

Over a unix socket (`listen = "unix:/run/askr/egress.sock"`), tell curl where the
socket is. The host in the URL is then ignored:

```php
Http::withOptions(['curl' => [CURLOPT_UNIX_SOCKET_PATH => '/run/askr/egress.sock']])
    ->baseUrl('http://localhost/openai/v1')
    ->post('chat/completions', [/* … */]);
```

## What happens to a request

- `TRACE` and `CONNECT` are a `405` on every route, and `methods` can't allow them:
  `TRACE` would echo the request, key included, back to the application.
- The first path segment picks the route. The rest of the path and the query go to
  `target`. A path with `..` or `.` segments (plain or percent-encoded) is a `400`, and a
  name no route has is a `404`. Then the route's [limits](#limits): `405`, `403`, `429`.
- The client's own `Authorization`, the route's header, cookies, method overrides, and
  `X-Forwarded-*` / `Forwarded` are dropped, so the API never learns the visitor's address
  from it. `Host`
  is the target's. Everything else passes through, the body included.
- Redirects are not followed; the application gets them as they are.
- Responses stream: a streamed completion (SSE) reaches the application as it is
  written.
- An answer that carries the route's own key back never reaches the application. An
  endpoint that echoes the request, or an error message that quotes the key, would
  otherwise hand PHP what the proxy keeps from it. In a header it is a `502`; in the
  body, the answer stops before the key and the application sees it cut short. Both are
  logged as an error and counted as `failed`. To make the body readable, the proxy asks
  the API for an uncompressed answer (`Accept-Encoding: identity`; PHP's HTTP client
  decodes nothing it did not get compressed), and an API that compresses it all the
  same gets a `502`. A key shorter than 16 characters is not looked for, as the
  [output guard](OUTPUT-GUARD.md) doesn't.
- An API that doesn't answer is a `502`. One that doesn't answer in `timeout` is a `504`.
  A route whose key file can't be read answers `503` and sends nothing. A key file must
  be a regular file of at most 16 KB.
- The proxy serves up to 1024 connections at once; the next waits to be accepted. A
  client has 30 seconds to send a request's headers, and an idle keep-alive connection
  is closed after 30 seconds. A connection it can't accept (out of file descriptors) is
  logged and the proxy goes on.

`GET /api/status` lists each route under `egress[]`: `forwarded` (the API answered,
whatever the status, and PHP got the answer), `failed` (it didn't answer, or its answer
was withheld for carrying the key or being compressed), `refused` (no key, or a method or path the
route doesn't allow), `limited` (over `rate`), and `secret`: `loaded`, `missing` or
`pending`.

Every forwarded call is logged at `info` with the route, method, path, status and time
taken. The query string isn't logged, since the application may have put something in
it. A refused or limited call, an unknown route and a missing key are logged as a
warning.

## Rotating a key

Write the new key to the file and reload (`systemctl reload askr`, `kill -HUP`, or
`POST /api/reload`). The proxy reads every key file again. There's no restart, and
requests already in flight finish with the key they had. Writing it in place, renaming
a new file over it, deleting and writing it again, or Kubernetes' `..data` swap of a
mounted secret all keep it hidden from PHP, even from a worker that started while the
file was missing, since the whole directory is hidden.

## What it relies on

The key has to be somewhere PHP can't reach.

- **A process of its own.** The proxy runs as a separate process, which the master
  starts before the workers. It contains no PHP, and it reads the key files itself
  after it starts. The master never reads them, so no worker inherits a key, not even
  one that is restarted later. If the proxy dies, the master starts it again after 1, 2, 4…
  up to 30 seconds.
- **Not dumpable** (Linux). Other processes running as the same user can't read its
  memory through `/proc/<pid>/mem`, and it leaves no core dump.
- **No programs** (Linux). The proxy runs under the same seccomp filter as a
  [sandboxed worker](SANDBOX.md#seccomp--no-new-processes): it cannot `execve`, trace
  another process, read its memory or take its file descriptors. A flaw in how it reads
  an API's answer can't become a program run with the keys.
- **Keys wiped when let go.** The proxy wipes the copies of a key it makes: the file's
  contents as soon as the header is built, and the header's own bytes once the last
  request that carries it is done, so after a rotation the old key doesn't linger in
  freed memory. Copies in hyper's and rustls's write buffers, and the one the proxy keeps
  to look for the key in answers, are not wiped. Together with *Not dumpable*, this
  narrows what a memory read could find; it is not a guarantee.
- **A socket only Askr's user can open.** With `listen = "unix:…"`, the socket is created
  under a umask that leaves it to its owner, so there is no moment in which another user
  could connect before it is `chmod 600`.
- **Hidden files** (Linux 5.13+, Landlock). Every worker, queue worker, the scheduler,
  every `[[sidecar]]` command and every
  [application Askr runs](LARAVEL-RUST.md#let-askr-run-it) is kept from reading the key
  files, as [`sandbox_hide`](SANDBOX.md#hide-what-the-application-has-no-business-reading)
  keeps it from hiding paths. Other processes' `/proc` entries are hidden with them. This
  works without `sandbox = true`: nothing else is restricted.
- **Key files outside the application.** Hiding a file can't take it out of a directory
  PHP must read. Askr refuses to start if a `secret_file` is inside the docroot, the
  directory above it, an application's directory, Askr's own directory, or anything
  else the workers must read (where `.env` and `storage` links lead, for example), or
  anywhere an application Askr runs may write. Put the keys in `/var/lib/askr/keys`
  (`chmod 700`, owned by Askr's user), or use systemd's `LoadCredential=` and point
  `secret_file` at `/run/credentials/askr.service/…`. Askr warns about a key file other
  users can read.
- **A directory of their own.** What is hidden is the directory that holds the key files,
  whole, not the files one by one: Landlock grants files, not names, so a file written
  beside a hidden key and renamed over it would be readable. The directory must therefore
  hold nothing PHP or an application needs, and Askr refuses to start if it does, or if
  it is `/`. Avoid `/etc/askr/keys`: the files beside a hidden directory, and beside each
  directory above it, are granted as they are when a worker starts, so an `/etc/hosts` or
  `/etc/resolv.conf` replaced later is unreadable to the workers until they restart.
  Askr warns about a hidden path under `/etc`.

Without Landlock (macOS, or a Linux kernel older than 5.13), the proxy still works and
still keeps the keys out of the application's environment and configuration. But PHP
could read a key file directly, and Askr says so at startup. Set `required = true` to
refuse to start like that.

## What it doesn't cover

- **Using the API while compromised.** An attacker inside the application can make the
  calls the application could. The proxy keeps them to one API (and, with
  [limits](#limits), to the paths, methods and rate you allow), logs and counts them,
  and ends when the hole is closed.
- **Other processes on the host.** On loopback TCP, any local process can make calls
  through the proxy (though it can't read the key). On a shared host, use
  `listen = "unix:/run/askr/egress.sock"`, which only Askr's user can connect to, and
  point the HTTP client at the socket.
- **Keys PHP needs itself:** `APP_KEY`, database passwords, the secret it verifies
  incoming webhooks with. The [output guard](OUTPUT-GUARD.md) watches responses for
  those.
- **Signed requests.** AWS (SigV4) signs the whole request rather than sending a key in
  a header, and OAuth refresh flows exchange tokens. Neither fits a header added on the
  way out.
- **One instance.** The routes are per Askr, and so are the counters.
