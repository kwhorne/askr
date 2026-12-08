# Output guard

`output_guard` keeps the application's own secrets out of its responses. Every byte PHP or
an upstream sends passes through Askr before it reaches the network, so Askr looks for the
values that must never be in it — and withholds the response if one is.

```toml
[server]
output_guard = true
```

Or `askr serve --output-guard`.

## What it looks for

- **The application's secrets.** Askr reads them where Laravel does: the process
  environment, and the `.env` of each application it serves (the directory above
  each `root`, `[worker] app_base`, and each `[server.app]`/`[site.app]` `dir`) — quoted
  values, comments after them and multi-line values (a PEM key) as Laravel reads them —
  and the `env` Askr gives each `[server.app]`/`[site.app]`. A name in both the
  environment and a `.env` is guarded with both values: with several sites, one
  `DB_PASSWORD` in Askr's environment does not leave every other site's unguarded. A
  variable counts as a secret by its name:

  | Guarded | Not guarded by name |
  | --- | --- |
  | `APP_KEY`, `APP_PREVIOUS_KEYS`, Askr's `ASKR_ADMIN_TOKEN`, `*_SECRET`, `*_SECRET_KEY`, `*_SECRET_ACCESS_KEY`, `*_PASSWORD`, `*_PRIVATE_KEY` | `*_KEY`, `*_API_KEY`, `*_TOKEN`, and anything starting `VITE_`, `MIX_`, `PUBLIC_`, `NEXT_PUBLIC_`, `NUXT_PUBLIC_`, `REACT_APP_` |

  A URL or DSN — `*_URL`, `*_URI`, `*_DSN`, such as `DATABASE_URL`, `DB_URL`,
  `REDIS_URL`, `MAIL_URL` — is guarded for the password in it
  (`scheme://user:password@host/…`), as written and percent-decoded. The rest of it is a
  host name, so a URL without a password, `APP_URL` among them, is not guarded.

  The right-hand column is left out on purpose. Some of those are public by design and
  printed on every page — Stripe's publishable `STRIPE_KEY`, a maps key, `PUSHER_APP_KEY`
  — and a guard that fails every page gets turned off. Name the secret ones yourself:

  ```toml
  [server]
  output_guard     = true
  output_guard_env = ["OPENAI_API_KEY", "ANTHROPIC_API_KEY", "GITHUB_TOKEN"]
  ```

- **The canary.** At startup Askr puts a random value in its environment, `ASKR_CANARY`,
  where every worker and every application it runs inherits it. Nothing has a reason to
  print it. If a response carries it, something printed the whole environment: a
  `phpinfo()`, a debug page, `getenv()` dumped into JSON. Rename it with
  `output_guard_canary = "AWS_BACKUP_SECRET"` if you'd rather it looked tempting; set the
  variable yourself to choose its value.

- **Key shapes**, with `output_guard_patterns = true`: Stripe live secret and restricted
  keys (`sk_live_…`, `rk_live_…`), GitHub tokens (`ghp_…`, `github_pat_…`), Anthropic and
  OpenAI project keys (`sk-ant-…`, `sk-proj-…`), and PEM private key blocks. Off by
  default: a site that documents these formats would print them. An AWS access key id
  (`AKIA…`) is not among them — it is an identifier, not the secret, and AWS's own
  documentation prints example ones.

The workers read these when they start, so a deploy that rolls them (`POST /api/reload`,
SIGHUP, `systemctl reload askr`) brings the new values. A deploy of one application Askr runs
(`POST /api/reload?app=NAME`) does not roll them; they read the values again when its new
build starts serving, and when one restarts after a crash.

Each value is looked for as written, JSON-escaped (`json_encode` writes `/` as `\/`) and
HTML-escaped (Blade's `{{ }}`), and `APP_KEY` also without its `base64:` prefix. Values
shorter than 16 characters are not guarded — a short password also occurs in ordinary text
— and Askr names them at startup.

## What happens when it finds one

| Response | What the client gets |
| --- | --- |
| Buffered (the usual PHP response) | `500 Internal Server Error`, before a byte of the original leaves. It is not cached. |
| Streamed (`flush()` in worker mode, an upstream body larger than 1 MB or of unknown length) | The status and headers are already sent, so the transfer is cut off at the chunk that holds the value. The client sees a truncated response, not the secret — nor its start: when a chunk ends with what could begin one, those few bytes wait for the next chunk (or the end of the body) to show whether it is. |
| From an upstream, known length up to 1 MB | Read whole, then `500` as for PHP. |
| A header carries it | `500`. |
| A cached page with ESI fragments | Each request's assembly is scanned, fragments and all: `500`. |

The client is told nothing about why. The log says, by name, never by value:

```
ERROR output guard: a secret was in a response. Withheld host=app.example.com path=/debug secret=DB_PASSWORD
ERROR output guard: the CANARY was in a response — something printed the whole environment. Withheld; find out what did
```

`GET /api/status` counts it:

```json
"output_guard": {"secrets": 6, "withheld": 2, "canary": 1, "unscanned": 0}
```

`secrets` is how many variables are guarded. `canary` above 0 means investigate.
`unscanned` counts upstream responses the guard could not read because they came
compressed. With the guard on, Askr asks the upstream for an uncompressed body
(`Accept-Encoding: identity`) and compresses for the client itself after the scan, so this
stays at 0 unless an upstream compresses regardless of what it was asked.

## What it is not

It catches the accident: a `dd()` left in, a debug page in production, an endpoint that
serialises `config()`, an exception message that quotes a DSN. It does **not** stop someone
who already runs code in PHP: they can encode a value before printing it, and nothing that
matches bytes can see through that. Pair it with the [sandbox](SANDBOX.md), which limits
what such code can do.

It also doesn't read:

- static files, which Askr serves from disk without PHP (keep `.env` out of the docroot —
  Askr refuses to serve dotfiles anyway);
- what PHP compresses itself (`zlib.output_compression`);
- values encoded some other way (base64 of a secret, URL-encoding, hex).

The scan is one Aho-Corasick pass over the body as it passes through, linear in its size.
