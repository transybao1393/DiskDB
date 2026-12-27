# DiskDB server image.
#
#   docker build -t diskdb .
#   docker run -d --name diskdb -p 6380:6380 -e DISKDB_PASSWORD -v diskdb-data:/data diskdb
#
# Two stages: the first compiles the server (RocksDB and the C parser are
# built from source, which takes several minutes), the second holds only the
# binary and the shared libraries it needs.
#
# Needs BuildKit (the default builder since Docker 23) for the cache mounts.

# Both stages must use the same Debian release: the binary is linked against
# the builder's glibc, libstdc++ and OpenSSL.
ARG RUST_VERSION=1
ARG DEBIAN_RELEASE=trixie

# ---------------------------------------------------------------------------
FROM rust:${RUST_VERSION}-${DEBIAN_RELEASE} AS builder

# The rust image already has gcc, g++ and make. On top of that:
#   clang, libclang-dev    bindgen generates the RocksDB bindings with libclang
#   pkg-config, libssl-dev native-tls links the system OpenSSL
RUN apt-get update \
    && apt-get install -y --no-install-recommends \
        clang libclang-dev pkg-config libssl-dev \
    && rm -rf /var/lib/apt/lists/*

WORKDIR /src

# Only what the build reads. benches/ is needed because Cargo.toml declares
# its files as [[bench]] targets and cargo refuses a manifest whose targets
# are missing.
COPY Cargo.toml Cargo.lock build.rs ./
COPY src ./src
COPY benches ./benches

# Without this, build.rs compiles the C code with -march=native and the
# image would only run on CPUs like the one that built it.
ENV DISKDB_PORTABLE=1

RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target,sharing=locked \
    cargo build --release --locked --bin diskdb \
    && cp target/release/diskdb /usr/local/bin/diskdb

# ---------------------------------------------------------------------------
FROM debian:${DEBIAN_RELEASE}-slim AS runtime

# The binary links libssl, libcrypto and libstdc++ dynamically. The openssl
# package depends on the OpenSSL library package of the release, whatever it
# is called there (libssl3, libssl3t64).
RUN apt-get update \
    && apt-get install -y --no-install-recommends openssl libstdc++6 \
    && rm -rf /var/lib/apt/lists/*

# An unprivileged user with a fixed id, so that a host directory mounted at
# /data can be given to it: chown 10001:10001 <dir>.
RUN groupadd --gid 10001 diskdb \
    && useradd --uid 10001 --gid diskdb --home-dir /data --no-create-home \
        --shell /usr/sbin/nologin diskdb \
    && install -d -o diskdb -g diskdb -m 0750 /data

COPY --from=builder --chmod=0755 /usr/local/bin/diskdb /usr/local/bin/diskdb
COPY --chmod=0755 scripts/docker/healthcheck.sh /usr/local/bin/diskdb-healthcheck

LABEL org.opencontainers.image.title="DiskDB" \
      org.opencontainers.image.description="Redis-style key-value server that stores its data on disk with RocksDB" \
      org.opencontainers.image.source="https://github.com/transybao1393/DiskDB" \
      org.opencontainers.image.licenses="MIT"

# The database and the backups written by BACKUP live in the volume.
ENV DISKDB_PATH=/data/db \
    DISKDB_BACKUP_PATH=/data/backups

# Listen on all interfaces so the published port is reachable from the host.
# On a non-loopback address the server refuses to start without a password
# (protected mode), and this image deliberately contains none. Supply one
# when the container is started:
#   docker run -e DISKDB_PASSWORD ...                        (taken from your shell)
#   docker run -e DISKDB_PASSWORD_FILE=/run/secrets/... ...  (a mounted secret)
# Without a password the container exits at once with status 2 and a message
# that says so. Without TLS the password crosses the network in clear text:
# publish the port only to trusted networks, or to the host's loopback
# address (-p 127.0.0.1:6380:6380).
ENV DISKDB_BIND=0.0.0.0

USER diskdb
WORKDIR /data
VOLUME ["/data"]
EXPOSE 6380

# SIGTERM starts a graceful shutdown: connections are closed, the write-ahead
# log is synced and the process exits with status 0. It waits up to
# DISKDB_SHUTDOWN_TIMEOUT seconds (default 5) for busy connections, inside
# the 10 seconds `docker stop` allows before it sends SIGKILL.
STOPSIGNAL SIGTERM

# Healthy means the server answers a PING on its port (see the script; it
# needs no password). A database with a long write-ahead log to replay can
# take longer than the start period to listen: raise it with
# --health-start-period if that is your case.
HEALTHCHECK --interval=30s --timeout=5s --start-period=15s --retries=3 \
    CMD ["/usr/local/bin/diskdb-healthcheck"]

# `docker run IMAGE` runs the server; arguments go to the binary, for the
# offline tools (stop the server first, they open the database themselves):
#   docker run --rm -v diskdb-data:/data IMAGE check
#   docker run --rm -v diskdb-data:/data IMAGE migrate --to 1
ENTRYPOINT ["/usr/local/bin/diskdb"]
