# Hardening / sandbox (Linux)

`--sandbox` shrinks the blast radius of a PHP-level exploit. Even if an attacker
gets code execution inside PHP, the worker can't spawn a shell or tamper with
your code.

```bash
askr serve … \
  --sandbox \
  --sandbox-write /var/www/app/storage --sandbox-write /tmp
```

Two independent layers (Linux only; no effect elsewhere):

## seccomp — no new processes

`--sandbox` installs a seccomp-BPF filter (all threads) that makes
`execve`/`execveat`/`ptrace`/`process_vm_*`/`pidfd_getfd` return `EPERM`. So a compromised
request **can't launch a shell** — `shell_exec`/`exec`/`Symfony\Process` just
fail. It's applied before the PHP/tokio threads are created, so it covers the
thread PHP runs on.

> If your app legitimately shells out (some packages do), those calls will fail
> under `--sandbox`. Test first, or don't enable it for such apps.

## Landlock — write only where allowed

Add `--sandbox-write <dir>` (repeatable) to also restrict the filesystem with
[Landlock](https://landlock.io): the worker may **read** everywhere (so PHP,
extensions and templates keep working) but may **write only under the listed
paths**. A path-traversal or upload exploit then **can't drop a webshell into the
docroot** or modify your code — writes outside the allowlist get `EACCES`.

Typical allowlist for a Laravel app:

```
--sandbox-write /var/www/app/storage      # logs, cache, sessions, compiled views
--sandbox-write /var/www/app/bootstrap/cache
--sandbox-write /tmp                       # uploads (streamed) + sqlite temp
```

Landlock degrades gracefully: on kernels without it (or an older ABI) the filter
is best-effort and never prevents startup — unless `sandbox_required` says otherwise.
Askr asks for **ABI V6** (the newest the library knows; V2 added file re-parenting,
V3 truncate, V4 network, V5 ioctl) and lets the kernel enforce as much of it as it
has. `/api/status` shows `landlock_abi` as the ABI *requested*; a kernel older than
that enforces a narrower ruleset and the worker logs a warning saying so. A kernel
with no Landlock at all is reported as not applied — under best-effort compatibility
the call succeeds while enforcing nothing, which used to look like success.

## Hide what the application has no business reading

Landlock write rules stop an exploit from changing anything. `sandbox_hide` stops it from
reading what it shouldn't: other users' home directories, SSH keys, the other
applications on the machine, and the environment of every other process. Setting it for
the workers turns on `sandbox` too, so the seccomp no-exec filter applies as well, and
`shell_exec` and friends fail.

```toml
[server]
sandbox_write = ["/var/www/app/storage", "/tmp"]
sandbox_hide  = ["/home", "/root", "/srv", "/var/www"]
```

Or `--sandbox-hide /home --sandbox-hide /root …`.

- **Everything else stays readable.** Hidden paths are a deny list, which Landlock
  doesn't have, so Askr works out the complement: it grants every sibling of a hidden
  path, and every sibling of its ancestors, up to `/`. PHP, its extensions, `/etc`,
  `/usr` and the CA bundle keep working without anyone listing them. A symbolic link is
  followed to where it leads, so a link into a hidden directory leads nowhere.
- **Other processes are hidden with it.** `/proc/<pid>` of every other process —
  including `/proc/<pid>/environ`, where their secrets are — is unreadable. The worker's
  own `/proc/self` and the system-wide entries (`/proc/cpuinfo`, `/proc/meminfo`, …)
  are not.
- **What the workers need stays readable**, even under a hidden path: each docroot and
  the directory above it, `[worker] app_base`, the worker script's directory, the TLS
  certificate's and key's directories, Askr's own directory, the write paths, and where
  the application directories' top-level symbolic links lead — a deploy's `.env` and
  `storage` are usually links into `shared/`. Askr logs both lists at startup.
- **A directory listing of an ancestor fails.** With `/var/www` hidden, `scandir('/var')`
  is denied, because `/var` itself is not granted, only its other entries. Opening a
  path under it works.
- **Not between sites.** The workers serve every `[[site]]`, so every site's directory
  is readable to all of them. Separate applications that must not read each other
  belong in separate Askr instances.

What is hidden is fixed when the worker starts. Landlock grants files, not names: what
is beside a hidden path, and beside each directory above it, is granted as it is then.
An entry created later there, or a file replaced by a new one — `/etc/hosts` rewritten,
`/etc/resolv.conf` by NetworkManager — is not readable until the workers roll. So hide
directories, not single files, and keep hidden paths out of `/etc`; Askr warns about one
there. For the same reason a file renamed into a hidden directory stays hidden, and one
written beside a hidden *file* and renamed over it does not. A hidden path that doesn't
exist yet is hidden where it would appear, as long as some directory above it exists: a
file deleted and written again, or a directory created later, stays unreadable.

A path the workers must read that holds a hidden one — an application directory with a
hidden subdirectory, or `/` above a docroot of `/app` — is granted the same way, around
what is hidden. Askr logs such paths at startup, other than `/`.

Moving or linking a file from one directory to another (`rename()`, `link()`) works
between directories the process may read, or, with `sandbox_write`, between write paths.
It needs Landlock ABI 2 (Linux 5.19); on ABI 1 it fails with `EXDEV`. Nothing moves into
or out of what is hidden, and a file directly in a directory above a hidden path (`/tmp`
when `/tmp/keys` is hidden) can't be moved to another directory, though it can be read,
written and renamed where it is.

## Limit where the workers connect

```toml
[server]
sandbox_connect = [5432, 6379, 587]   # the database, Redis, SMTP
```

Or `--sandbox-connect 5432 --sandbox-connect 6379`. The PHP workers, and the queue
workers, scheduler and `[[sidecar]]` commands beside them, may then open TCP connections
only to those ports. PHP can't reach the cloud's metadata service
(`169.254.169.254:80`), an internal service on a port you didn't list, or a port of an
attacker's choosing to send data out. This needs Landlock ABI 4 (Linux 6.7). It turns on
`sandbox` (seccomp no-exec) as well.

Askr adds the ports the workers need for its own work, so listing them is not your job:

- the [egress proxy](EGRESS.md)'s port: call outside APIs through it, and you need not
  list 443 at all;
- the ports of each `upstream`;
- `shadow_to`'s port, and those of `ASKR_OBSERV_DSN` and `ASKR_OTEL_ENDPOINT` in a build
  that sends them;
- the port range of the [applications Askr runs](#applications-askr-runs), `app_ports`.

An application Askr runs gets a new port each time it starts: at a deploy, after a crash,
and when it is replaced because it stopped answering. The workers keep running through
all of that, and their rules are fixed when they start. With `sandbox_connect`, the
applications therefore take their ports from a range the workers may reach,
`app_ports`, `19200-19263` unless you set one. It needs four ports per application, room
for a new build beside old ones that are still finishing their requests; Askr refuses a
narrower range. Without `sandbox_connect`, the kernel picks the ports as before.

Askr logs the full list at startup, and `/api/status` shows it as `sandbox.connect`.

What it doesn't do:

- **It goes by port, not address.** Landlock has no address rules. With 5432 listed, PHP
  may connect to port 5432 on any host; with 443 listed, to any HTTPS server, which is
  why the egress proxy is the better route out.
- **UDP is not restricted, and DNS with it.** HTTP/3 is UDP too.
- **Unix sockets are not affected.**
- **DNS over TCP (port 53)** is refused unless you list 53. A resolver falls back to TCP
  for a large answer.
- One list holds for every site, since the workers serve them all.

On an older kernel the workers log a warning and connect where they like. With
`sandbox_required`, they refuse to serve, as they do for the rest of the sandbox.

## Learn what the application needs

Every rule above can break an application that needs what it takes away, which is why
sandboxes so often stay off. Instead of guessing, let Askr watch:

```bash
askr serve --config askr.toml --sandbox-learn /tmp/learn.json
askr sandbox-report /tmp/learn.json
```

While it learns, each worker, queue worker, scheduler and `[[sidecar]]` process hands
some of its system calls to the master: opening a file, creating, renaming or removing
one, and `connect`. So does every process of an application Askr runs (`[server.app]`,
`[site.app]`: its server, `queue:work`, `schedule:work`, the `release` commands, and what
they start), from its first instruction. The master reads the path or address from the
process's memory, notes it, and lets the call go on unchanged. Nothing is refused, so
nothing breaks. The Landlock rules (`sandbox_write`, `sandbox_hide`, `sandbox_connect`,
the workers' and the applications') are off meanwhile, since what they refuse could not
be seen; seccomp no-exec and the egress proxy's hidden key files stay as they are. The
file is written every five seconds and when Askr stops, readable by its owner alone
(`0600`): it names the application's paths, ports and addresses.

A process that makes itself non-dumpable (`prctl(PR_SET_DUMPABLE, 0)`) closes its memory
to the master, so what it opens and connects to can't be read. Its calls are counted
instead, the log says so once per process, and the report says how many were missed.

`askr sandbox-report` turns it into the configuration to start from:

- **`sandbox_write`**: the directories written in, widened to the first directory inside
  the application (`storage`, `bootstrap`) and to `/tmp`.
- **`sandbox_connect`**: the ports connected to over TCP, without the ones Askr adds
  itself — unless those are all there were, since an empty list restricts nothing. UDP
  ports are listed, but not suggested: Landlock doesn't restrict UDP.
- **`sandbox_hide`**: the directories at `/` that nothing read and no application lives
  in, other than what every process needs (`/usr`, `/etc`, `/lib`, `/var`, …).

It also lists every port with a few of the addresses connected to, the directories
written in, and how much was read under each top-level directory, so you can check the
suggestions.

Each application Askr runs gets a section of its own, `[server.app]` or the `[site.app]`
of the site it belongs to, from what its processes did and nothing the workers did. A
write inside the application is suggested relative to it (`sandbox_write = ["storage"]`),
whether it went through `current` or into the build it resolved to, so the suggestion
holds for the next deploy too; `.` means it wrote in the application's own directory. Its
`sandbox_connect` is every TCP port it connected to but the egress proxy's, which Askr
adds itself.

What to know:

- **It learns what the traffic reached, and nothing else.** A code path the traffic
  never took (the e-mail a password reset sends, a monthly export, a webhook from a
  provider) is not in the report, and would fail under the rules it suggests. Run the
  test suite and a day of staging traffic through it, and read the lists, not only the
  suggestion.
- **Staging, not production.** Each watched system call (opening a file, connecting,
  making a directory) waits for the master to note it: about 10–15 µs each. A page that
  opens no files runs as fast as without; one that reads 20 files and writes one fell
  from about 68,000 to 12,000 requests a second in our measurement (4 workers, p50
  0.18 ms → 1.15 ms).
- **Linux 5.5 or later**, and the master must be able to read its workers' memory:
  `kernel.yama.ptrace_scope` 0 or 1 (most distributions). At 2 or 3 Askr refuses to
  start learning. Not with `sandbox_required`, or an application's, which asks for the
  rules learning turns off, nor with `--cow`.
- **The workers reach the applications on `app_ports`**, which is set while learning too,
  so the workers' suggestion holds once the applications' ports are restricted.

## Fail closed: `--sandbox-required`

By default the sandbox is **advisory**. A kernel without Landlock, a container without
the seccomp capability, or any other missing feature logs a warning and the worker
serves traffic looking exactly like one that hardened successfully. That default is not
changing — an upgrade that started refusing to boot would be worse than the warning —
but you can opt out of it:

```bash
askr serve … --sandbox-write /var/www/app/storage --sandbox-write /tmp --sandbox-required
```

A worker that cannot fully harden then exits (status 78) instead of serving, and the
supervisor's crash-loop guard turns a fleet-wide failure into one clear "giving up".
Before Landlock ABI 3 (Linux 6.2; Debian 12 has 6.1) the kernel can't refuse truncating
a file outside the write paths: PHP can still empty a file it may not write, though not
write one. The workers log a warning and serve, `sandbox_required` or not, since no file
can be written into the docroot. An [application Askr runs](#applications-askr-runs) with
`sandbox_required` is not started on such a kernel.

**It requires `--sandbox-write`**, and refuses to start without it. Seccomp alone blocks
`execve`, which is not how a webshell runs here: Askr *interprets* PHP in-process, so a
`.php` file written into the docroot needs no process creation at all. Landlock write
rules are the control for that, so a "required" sandbox without them would be a promise
the sandbox cannot keep.

## Attestation: what the workers actually got

`/api/status` reports the sandbox twice, side by side:

```json
"sandbox": {"configured": true, "required": true, "hidden": ["/home", "/root"], "connect": [5432, 6379, 9180], "connect_enforced": 10, "workers": 8, "seccomp": 8, "landlock": 8, "landlock_abi": 1}
```

`configured` and `required` are what you asked for. `workers`, `seccomp` and `landlock`
are counted by the workers themselves as they apply it. A fleet where `workers` is 8 and
`landlock` is 6 is serving two workers unhardened — which, without `sandbox_required`,
is exactly the condition that used to log a warning and otherwise look identical to
success. Alert on `seccomp < workers` or `landlock < workers`. `connect_enforced` counts
the processes that restricted their connections to `connect`: the workers and the queue,
scheduler and sidecar processes beside them.

## Config file

```toml
[server]
sandbox = true
sandbox_write = ["/var/www/app/storage", "/var/www/app/bootstrap/cache", "/tmp"]
sandbox_required = false   # true = refuse to serve unhardened (needs sandbox_write)
sandbox_hide = ["/home", "/root", "/srv"]
sandbox_connect = [5432, 6379]   # Linux 6.7+; Askr adds its own
# app_ports = "19200-19263"      # where the applications Askr runs listen
```

## Verified

In a Linux container: with `--sandbox --sandbox-write /tmp`, a request that calls
`shell_exec("id")` returns **EXEC-BLOCKED**, a write to `/tmp` **succeeds**, a
write into the docroot is **DENIED**, and normal pages serve unchanged.

## Applications Askr runs

An application Askr starts itself — a Laravel Rust or [Go](GO.md) binary under
`[server.app]` or `[site.app]` — gets its own Landlock sandbox, set per application:

```toml
[server.app]
command          = "app"
sandbox_write    = ["storage", "/tmp"]    # relative to the build's directory
sandbox_connect  = [443, 5432, 6379]      # TCP ports it may connect to (Linux 6.7+)
sandbox_hide     = ["/home", "/root", "/var/www"]   # what it may not read
sandbox_required = true                   # don't start it unless all of that is enforced
```

- **Files.** Every process of the application — the server, `queue:work`,
  `schedule:work`, the `release` commands — may read everywhere but write only under
  `sandbox_write` (and `/dev/null`). A relative path is taken from the build's directory,
  so a release's `storage` symlink is followed to the shared directory it points at. An
  application that uses SQLite needs its database directory in the list, since SQLite
  writes its journal beside the file.
- **Reads.** `sandbox_hide` works as it does for the workers: everything but the hidden
  paths and other processes' `/proc` entries stays readable. The build's directory, the
  binary's directory, the write paths and where the build's top-level links lead (its
  `.env`) are readable even under a hidden path. The application reads its own
  `/proc/self`, but a process it starts — `schedule:run` — reads only the one it
  inherited, its parent's.
- **Connections.** With `sandbox_connect`, it may open TCP connections only to those
  ports: typically 443 for the APIs it calls and the ports of its database and Redis.
  This is by port, not by address — Landlock has no address rules — so it narrows what a
  compromised application can reach without stopping SSRF to an allowed port. UDP (DNS)
  and Unix sockets are not affected.
- **What it covers.** The ruleset is entered between fork and exec, so the application
  runs restricted from its first instruction, and Landlock is inherited: the
  `schedule:run` that `schedule:work` starts each minute is covered too. There is no
  seccomp filter here, unlike the web workers — the application starts processes of its
  own by design.

Without `sandbox_required`, a kernel that can't enforce all of it — Landlock before ABI 3
(Linux 6.2) can't refuse truncating a file outside `sandbox_write`, before ABI 4 (6.7) it
can't restrict connections — logs a warning and runs the application with what it can
enforce. With it, the application is not started, and
`apps[].last_error` says why. `GET /api/status` reports what each application got:

```json
"apps": [{"name": "app.example.com", "state": "serving", …,
          "sandbox": {"level": "full", "kernel_abi": 6}}]
```

`level` is `full`, `partial` (an older Landlock: enforced, with fewer rights, or without
the network part — `missing` says which), or `none`. While `sandbox_learn` watches, the
application's own keys are off and `missing` says so.

To find what to put in these keys, run a staging day with
[`sandbox_learn`](#learn-what-the-application-needs): the report has a section for each
application.

## Notes

- Sidecars (queue/scheduler) are **not** sandboxed — queue jobs may legitimately
  shell out; only the internet-facing web workers are hardened. Applications Askr runs
  have their own sandbox, above.
- The [egress proxy](EGRESS.md) keeps API keys out of PHP altogether, and hides their
  files from the workers with the same Landlock rules, with or without `sandbox`.
- The [output guard](OUTPUT-GUARD.md) is the other half: it keeps the application's
  secrets out of its responses.
- Combine with the non-root systemd unit + capabilities in [UBUNTU.md](UBUNTU.md)
  for defence in depth.
