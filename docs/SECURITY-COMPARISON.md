# Security compared

What Askr does to contain a compromised PHP application, set beside what FrankenPHP,
RoadRunner, Swoole / OpenSwoole and nginx + PHP-FPM do, from their own documentation and
source. It is a comparison of **what each server has built in**, not a verdict on which is
"more secure": a server is one layer, and most of an application's security is in the
application.

Checked on 8 December 2026, against these versions:

| Server | Version | Checked in |
|---|---|---|
| Askr | 1.13.0 | this repository |
| FrankenPHP | 1.14.1 | [php/frankenphp](https://github.com/php/frankenphp/tree/v1.14.1) |
| RoadRunner | 3.3.2 | [roadrunner-server/roadrunner](https://github.com/roadrunner-server/roadrunner/tree/v3.3.2) |
| Swoole | 6.3.1 | [swoole/swoole-src](https://github.com/swoole/swoole-src/tree/v6.3.1) |
| OpenSwoole | 26.11.1 | [openswoole/ext-openswoole](https://github.com/openswoole/ext-openswoole/tree/v26.11.1) |
| nginx + PHP-FPM | nginx 1.31.10, PHP 8.6.0 | [nginx/nginx](https://github.com/nginx/nginx/tree/release-1.31.10), [php/php-src `sapi/fpm`](https://github.com/php/php-src/tree/php-8.6.0/sapi/fpm) |

Laravel Octane (2.26.0) is not a column: it runs on FrankenPHP, RoadRunner or Swoole, and
its [`config/octane.php`](https://github.com/laravel/octane/blob/v2.26.0/config/octane.php)
has no security settings of its own, so an Octane application has what the server under it
has.

Something marked **–** is neither documented nor found in the source at that version. If
you know otherwise, open an issue with the link and it will be corrected.

## Two different goals

The servers don't all aim at the same thing, and the table only makes sense with that in
mind.

**FrankenPHP** states its model plainly in its
[security document](https://github.com/php/frankenphp/blob/v1.14.1/docs/security.md): the
PHP application's code is *"trusted by provenance"*, and vulnerabilities in it are *"out of
scope"*. What FrankenPHP guards is its own surface: carrying request data faithfully into
PHP and back (no header injection, no path traversal past the document root, a timeout for
slow request bodies), keeping one request's state from reaching another, and memory safety
at the Go ↔ C boundary. It does that carefully.

**Askr** has that job too, and adds a second one: assume the application *is* compromised
— an upload that becomes a webshell, a deserialisation bug, a dependency gone bad — and
keep what it can then do small. Most of the rows below are about that second goal, which
is why Askr has entries the others don't. It isn't a claim that the others are careless;
they set the boundary elsewhere.

## The table

| | Askr 1.13 | FrankenPHP | RoadRunner | Swoole / OpenSwoole | nginx + PHP-FPM |
|---|---|---|---|---|---|
| The server's own code | Rust; `unsafe` in three named places [¹](#sources) | Go, with PHP embedded through CGO [²](#sources) | Go | C / C++ | C |
| Where PHP runs | forked worker processes [¹](#sources) | threads inside the server process [²](#sources) | separate PHP processes, over pipes | inside the PHP process; workers forked, or threads in thread mode | separate pool processes |
| Kernel blocks running programs (seccomp) | ✔ `--sandbox` [³](#sources) | – | – | – | – |
| Filesystem confinement | ✔ Landlock: writes to an allowlist, paths hidden from reading [³](#sources) | – | – | chroot for workers, as root [⁴](#sources) | chroot per pool [⁵](#sources) |
| Workers as a separate user | – (the whole server runs as a non-root user under systemd [⁶](#sources)) | – | ✔ `server.user` [⁷](#sources) | ✔ `user` / `group` [⁴](#sources) | ✔ `user` per pool [⁵](#sources) |
| Limits where PHP connects | ✔ `sandbox_connect`: TCP ports, not addresses; Linux 6.7+ [³](#sources) | – | – | – | – |
| Refuses to serve unhardened | ✔ `sandbox_required` [³](#sources) | – | – | – | – |
| Withholds a response that carries a secret | ✔ output guard [⁸](#sources) | – | – | – | – |
| Keeps API keys out of PHP | ✔ egress proxy [⁹](#sources) | – | – | – | – |
| Suggests its confinement from what the application did | ✔ `sandbox-learn`, `askr sandbox-report`; staging [³](#sources) | – | – | – | – |
| Environment | other processes' `/proc` environment hidden [³](#sources) | `putenv()` sandboxed per thread [²](#sources) | – | – | `clear_env` on by default [⁵](#sources) |
| Signed releases | minisign [¹⁰](#sources) | GitHub artifact attestation [¹¹](#sources) | GPG `.asc` in each archive [⁷](#sources) | no release binaries | PGP `.asc` for nginx and PHP [¹²](#sources) |
| Self-update that checks the signature | ✔ `askr upgrade` refuses an unverified release [¹⁰](#sources) | no updater | no updater | – | – |

## What the table doesn't say

- **Askr's sandbox and key hiding are Linux only, and off until turned on.** On other
  systems `--sandbox` and `sandbox_hide` have no effect, and the egress proxy's guarantee
  depends on Landlock hiding the key files. See [SANDBOX.md](SANDBOX.md) for what each
  kernel version enforces.
- **Askr limits connections by port, and the operating system can do more for any
  server.** `sandbox_connect` restricts TCP by port, not by address, and leaves UDP (DNS)
  alone: it narrows what a compromised application can reach, without stopping a request
  to an allowed port on another host. systemd's `IPAddressAllow=` / `IPAddressDeny=`
  restrict a service's connections by address, without ports, and nftables can match a
  service's cgroup by address and port [¹³](#sources); either works with every server in
  the table, Askr included. PHP-FPM can also put each pool in an AppArmor hat
  (`apparmor_hat`, when built with `--with-fpm-apparmor`), whose network rules the
  operating system's profile sets [¹⁴](#sources).
- **Learning a policy isn't new either.** AppArmor's `aa-genprof` / `aa-logprof` and
  SELinux's `audit2allow` build a profile from what a process did, for any server
  [¹⁵](#sources). What `askr sandbox-report` adds is suggesting Askr's own keys, for the
  workers and for each application Askr runs, from the requests it served. Like those
  tools, it only knows the code paths the traffic took.
- **PHP-FPM and Swoole separate users; Askr doesn't.** A PHP-FPM pool per site, each with
  its own user and chroot, keeps one site's compromise from another's files by the
  operating system's oldest mechanism. Askr runs every site it serves as one user and leans
  on Landlock instead.
- **Every server can use PHP's own `disable_functions` and `open_basedir`.** Those are
  enforced inside PHP. Askr's seccomp and Landlock are enforced by the kernel, outside PHP's
  own checks; that is the difference, not that the others can do nothing.
- **FrankenPHP's per-thread `putenv()` sandbox and PHP-FPM's `clear_env`** address a real
  leak — a secret set in one request reaching a child process or another request — that the
  table can only name in a word.
- **A server is one layer.** None of this replaces keeping the application and its
  dependencies patched, which is where most compromises start.

## Sources

1. Askr [ARCHITECTURE.md](ARCHITECTURE.md) — forked workers and where `unsafe` lives.
2. FrankenPHP [docs/internals.md](https://github.com/php/frankenphp/blob/v1.14.1/docs/internals.md#L12) — *"embeds the PHP interpreter directly into Go via CGO. Each PHP execution runs on a real POSIX thread"*; [docs/security.md](https://github.com/php/frankenphp/blob/v1.14.1/docs/security.md#L50) — per-thread environment sandboxing.
3. Askr [SANDBOX.md](SANDBOX.md) — seccomp no-exec, the Landlock write allowlist, `sandbox_hide`, `sandbox_connect`, `sandbox_required`, and learning them with `sandbox-learn`.
4. Swoole [ext-src/swoole_server.cc](https://github.com/swoole/swoole-src/blob/v6.3.1/ext-src/swoole_server.cc#L2264) — the `chroot`, `user` and `group` settings, applied to workers when started as root; OpenSwoole [src/server/worker.cc](https://github.com/openswoole/ext-openswoole/blob/v26.11.1/src/server/worker.cc#L344).
5. PHP-FPM [sapi/fpm/www.conf.in](https://github.com/php/php-src/blob/php-8.6.0/sapi/fpm/www.conf.in) — `user` (line 28), `chroot` (420), `clear_env` (448, on by default in [fpm_conf.c](https://github.com/php/php-src/blob/php-8.6.0/sapi/fpm/fpm/fpm_conf.c#L636)), `security.limit_extensions` (456).
6. Askr [UBUNTU.md](UBUNTU.md) — a non-root systemd unit with `CAP_NET_BIND_SERVICE`.
7. RoadRunner [.rr.yaml](https://github.com/roadrunner-server/roadrunner/blob/v3.3.2/.rr.yaml#L60) — *"Username (not UID) for the worker processes"*; [release.yml](https://github.com/roadrunner-server/roadrunner/blob/v3.3.2/.github/workflows/release.yml#L86) — `gpg --detach-sign`, the `rr.asc` shipped in each archive.
8. Askr [OUTPUT-GUARD.md](OUTPUT-GUARD.md).
9. Askr [EGRESS.md](EGRESS.md).
10. Askr [UPGRADING.md](UPGRADING.md) — `askr upgrade` verifies a minisign signature and refuses a release it can't verify; [CHANGELOG.md](../CHANGELOG.md) 1.10.1 — the Docker image verifies the release tarball's signature too.
11. FrankenPHP [docs/production.md](https://github.com/php/frankenphp/blob/v1.14.1/docs/production.md#L250) — *"Every binary is signed with a GitHub artifact attestation"*, verified with `gh attestation verify`.
12. [nginx-1.31.10.tar.gz.asc](https://nginx.org/download/nginx-1.31.10.tar.gz.asc), [php-8.6.0.tar.gz.asc](https://www.php.net/distributions/php-8.6.0.tar.gz.asc).
13. systemd [`IPAddressAllow=`, `IPAddressDeny=`](https://www.freedesktop.org/software/systemd/man/latest/systemd.resource-control.html); nftables [matching on a socket's cgroup and owner](https://wiki.nftables.org/wiki-nftables/index.php/Matching_packet_metainformation).
14. PHP-FPM [fpm_conf.c](https://github.com/php/php-src/blob/php-8.6.0/sapi/fpm/fpm/fpm_conf.c#L158-L160) and [fpm_unix.c](https://github.com/php/php-src/blob/php-8.6.0/sapi/fpm/fpm/fpm_unix.c#L588-L621) — `apparmor_hat`, built with `--with-fpm-apparmor` ([config.m4](https://github.com/php/php-src/blob/php-8.6.0/sapi/fpm/config.m4#L303-L306)).
15. [aa-genprof(8)](https://manpages.ubuntu.com/manpages/noble/man8/aa-genprof.8.html), [aa-logprof(8)](https://manpages.ubuntu.com/manpages/noble/man8/aa-logprof.8.html), [audit2allow(1)](https://man7.org/linux/man-pages/man1/audit2allow.1.html).
