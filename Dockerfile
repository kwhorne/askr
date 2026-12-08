# Askr base image — the whole PHP application server in one layer.
#
# Built on ubuntu:24.04 to match the exact environment the release tarballs are
# built and CI-tested on (glibc 2.39): a binary linked against glibc 2.39 won't
# start on an older base (glibc is backward-, not forward-compatible). We do NOT
# recompile — we drop in the relocatable release package (binary + libphp with
# rpath $ORIGIN/lib), so this build is just fetch + package.
#
#   docker build --build-arg ASKR_VERSION=1.13.1 -t askr .
#
# Multi-arch: buildx sets TARGETARCH (amd64 / arm64); we fetch the matching
# tarball. See docs/DOCKER.md for the app-image and compose examples.

# ---- fetch the relocatable release tarball ----
FROM ubuntu:24.04 AS fetch
ARG ASKR_VERSION=1.13.1
# "" = the default build; "-full" pulls the sql-backend + observ tarball.
ARG ASKR_VARIANT=""
ARG TARGETARCH
RUN set -eux; \
    for i in 1 2 3 4 5 6; do \
      apt-get -o Acquire::Retries=5 update \
        && apt-get -o Acquire::Retries=5 install -y --no-install-recommends curl ca-certificates minisign \
        && break; \
      echo "apt attempt $i failed (mirror flaky); retrying in 15s"; sleep 15; \
    done; \
    rm -rf /var/lib/apt/lists/*
# The key `askr upgrade` trusts, from the source being built — not from the release
# page, which is what the signature has to be checked against.
COPY keys/release.pub /tmp/release.pub
RUN set -eux; \
    case "$TARGETARCH" in \
      amd64) A=x86_64 ;; \
      arm64) A=aarch64 ;; \
      *) echo "unsupported arch: $TARGETARCH" >&2; exit 1 ;; \
    esac; \
    # --retry-all-errors so a Docker build kicked off by the same tag push waits
    # for the release job to finish uploading the asset (404 → retry).
    TGZ="askr-${ASKR_VERSION}-linux-${A}${ASKR_VARIANT}.tar.gz"; \
    BASE="https://github.com/kwhorne/askr/releases/download/v${ASKR_VERSION}/${TGZ}"; \
    curl -fsSL --retry 30 --retry-delay 20 --retry-all-errors -o "/tmp/${TGZ}" "$BASE"; \
    # Verify before unpacking. A .sha256 is published next to every tarball, so building
    # without checking it left a supply-chain step on the table for no reason: a corrupted
    # or tampered asset would have been unpacked and shipped. The checksum file names the
    # tarball, so running sha256sum -c from /tmp resolves it; a mismatch fails the build.
    curl -fsSL --retry 30 --retry-delay 20 --retry-all-errors -o "/tmp/${TGZ}.sha256" "${BASE}.sha256"; \
    ( cd /tmp && sha256sum -c "${TGZ}.sha256" ); \
    # The checksum comes from the same release page as the tarball, so it proves the
    # download intact, not who made it. The minisign signature does: it verifies against
    # keys/release.pub from this source tree, as `askr upgrade` does.
    curl -fsSL --retry 30 --retry-delay 20 --retry-all-errors -o "/tmp/${TGZ}.minisig" "${BASE}.minisig"; \
    minisign -Vm "/tmp/${TGZ}" -p /tmp/release.pub; \
    mkdir -p /opt/askr; \
    tar xzf "/tmp/${TGZ}" -C /opt/askr --strip-components=1

# ---- minimal runtime ----
FROM ubuntu:24.04 AS runtime
LABEL org.opencontainers.image.source="https://github.com/kwhorne/askr"
LABEL org.opencontainers.image.description="Askr — the whole PHP application server (embedded PHP, no FPM/nginx) in one container."
LABEL org.opencontainers.image.licenses="MIT"

# Runtime libraries the laravel-profile libphp links (openssl/libxml2/oniguruma/
# sqlite + icu/curl/gd stack/zip/pgsql), plus curl for the healthcheck and CA
# certs for outbound TLS.
# Retry the whole update+install (with per-fetch Acquire::Retries) so a transient
# archive/security.ubuntu.com outage on the runner doesn't fail the release build.
RUN set -eux; \
    for i in 1 2 3 4 5 6; do \
      apt-get -o Acquire::Retries=5 update \
        && apt-get -o Acquire::Retries=5 install -y --no-install-recommends \
          libssl3 libxml2 libonig5 libsqlite3-0 \
          libicu74 libcurl4 libpng16-16 libjpeg-turbo8 libfreetype6 libwebp7 \
          libzip4 libpq5 zlib1g \
          ca-certificates curl \
        && break; \
      echo "apt attempt $i failed (mirror flaky); retrying in 15s"; sleep 15; \
    done; \
    rm -rf /var/lib/apt/lists/*

COPY --from=fetch /opt/askr /opt/askr
# `askr` on PATH, so `docker exec <container> askr why /` and `askr top` work as they do
# on a host. Through the launcher, for the same opcache settings the server gets. The
# launcher follows the link to find its directory (1.8.1 on); checked here, so a build
# against a release whose launcher does not is a failed build rather than a command
# that runs itself for ever.
RUN ln -s /opt/askr/askr-run.sh /usr/local/bin/askr \
    && timeout 10 askr --version
# System user (auto UID). ubuntu:24.04 already reserves UID 1000 for `ubuntu`, so
# we don't force one.
RUN useradd -r -m -d /home/askr askr \
    && mkdir -p /etc/askr /var/www/app \
    && chown -R askr:askr /var/www/app

USER askr
# 8000 = HTTP (map to 80/443 on the host — no root/setcap needed in-container);
# 9000 = admin/metrics (bind to 127.0.0.1 in your config).
EXPOSE 8000 9000

# Uses the built-in admin API. Enable the admin plane on 127.0.0.1:9000 in your
# config for this to work.
# /healthz, not /api/status: the latter returns PIDs and memory figures, so it's gated
# by ASKR_ADMIN_TOKEN — and a probe that needs a credential eventually reports a healthy
# container as unhealthy and gets it restarted. /healthz is unauthenticated by design and
# answers liveness only.
HEALTHCHECK --interval=10s --timeout=3s --start-period=20s \
  CMD curl -sf http://127.0.0.1:9000/healthz || exit 1

# askr-run.sh wires up the libphp path + opcache (validate_timestamps=0).
# docker stop → SIGTERM → graceful drain; docker kill -s HUP → rolling reload.
STOPSIGNAL SIGTERM
ENTRYPOINT ["/opt/askr/askr-run.sh"]
CMD ["serve", "--config", "/etc/askr/askr.toml"]
