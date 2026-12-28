<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="assets/logo-dark.svg">
    <img src="assets/logo-light.svg" alt="DiskDB" width="320">
  </picture>
</p>

<p align="center">
  A persistent key-value server with Redis-style commands, written in Rust on top of RocksDB.
</p>

<p align="center">
  <a href="https://github.com/transybao1393/DiskDB/actions/workflows/ci.yml"><img alt="CI" src="https://github.com/transybao1393/DiskDB/actions/workflows/ci.yml/badge.svg?branch=main"></a>
  <img alt="Version 3.0.0" src="https://img.shields.io/badge/version-3.0.0-1e1b4b">
  <img alt="Status: pre-production" src="https://img.shields.io/badge/status-pre--production-b45309">
  <img alt="Rust 2021 edition" src="https://img.shields.io/badge/rust-2021_edition-1e1b4b?logo=rust&logoColor=white">
  <img alt="Storage: RocksDB" src="https://img.shields.io/badge/storage-RocksDB-1e1b4b">
  <img alt="Default port 6380" src="https://img.shields.io/badge/port-6380-1e1b4b">
  <a href="LICENSE"><img alt="License: MIT" src="https://img.shields.io/badge/license-MIT-1e1b4b"></a>
</p>

# DiskDB

DiskDB stores every write on disk and speaks a simple line-based text protocol over TCP. The mark is a disk cut into layers: the levels of the LSM tree that RocksDB keeps underneath, with the newest writes on top.

> **Status: pre-production (v3.0.0, not yet released).** DiskDB is a single-node server with password authentication, TLS, durability modes, online backups, graceful shutdown and metrics, and CI runs its tests, a soak test and a Docker smoke test on Linux x86_64 and aarch64. It has no production use behind it yet, and it has no replication: one machine holds the only copy of the data apart from the backups you take. It is not a drop-in Redis replacement. Read [Limitations](#limitations) before relying on it.

## Contents

- [What it is](#what-it-is)
- [Quick start](#quick-start)
- [Configuration](#configuration)
- [Commands](#commands)
- [Observability](#observability)
- [Protocol](#protocol)
- [Clients](#clients)
- [Embedded use](#embedded-use)
- [How it differs from Redis](#how-it-differs-from-redis)
- [Performance](#performance)
- [Architecture](#architecture)
- [Testing](#testing)
- [Limitations](#limitations)
- [Roadmap](#roadmap)
- [Contributing](#contributing)
- [License](#license)

## What it is

- **Persistent by default.** Every write goes straight to RocksDB, so data survives a restart without any snapshot or append-only-file setup.
- **Redis-style commands.** Nearly 60 commands across strings, lists, sets, hashes, sorted sets, JSON documents and streams.
- **Two wire protocols on one port.** A plain-text protocol, one command per line, that you can type into `nc` or `telnet`; and the Redis protocol (RESP2), which carries values with spaces and line breaks and frames every reply. See [Protocol](#protocol).
- **One codebase you can read.** Roughly 25,000 lines of Rust including the tests that sit beside the code, plus an optional C parser and memory pool behind feature flags.

DiskDB accepts the Redis wire protocol, version 2 (RESP2), but it is not a drop-in replacement for Redis: it implements nearly 60 commands, some of them with fewer options or a different reply shape than Redis, and values must be valid UTF-8. `redis-cli` and `redis-py` connect and run the commands listed under [Commands](#commands); see [Redis clients](#redis-clients) for what was tested and what does not work.

## Quick start

### Prerequisites

You need a Rust toolchain and a C/C++ compiler. RocksDB is compiled from source by the `rocksdb` crate, so the first build takes several minutes.

```bash
# macOS
xcode-select --install
brew install cmake

# Debian / Ubuntu
apt-get update && apt-get install -y \
    build-essential pkg-config libssl-dev cmake clang
```

### Build and run

```bash
git clone https://github.com/transybao1393/DiskDB.git
cd DiskDB
cargo run --release
```

The server listens on `127.0.0.1:6380`, so it is reachable only from the same machine, and stores its data in `./diskdb`. To accept connections from other hosts, set `DISKDB_BIND=0.0.0.0` together with a password (`DISKDB_PASSWORD`); without one the server refuses to start on a non-loopback address. See [Authentication](#authentication). Set `RUST_LOG=info` to see log output.

Once it is listening, the server prints one line per listener to standard output (log output goes to standard error):

```
listening tcp 127.0.0.1:6380
listening unix /run/diskdb/diskdb.sock
```

The second line appears only when a [Unix socket](#unix-socket) is configured. With `DISKDB_PORT=0` the operating system picks a free port and the `listening tcp` line is where a supervisor or test script reads which one.

If the port is taken, by another DiskDB server for instance, the server says so and exits with status 1 without touching the other one:

```
diskdb: cannot listen: address 127.0.0.1:6380 is already in use: another program, perhaps another DiskDB server, is listening on port 6380. Stop it, or choose another port with DISKDB_PORT (or another address with DISKDB_BIND)
```

### Try it

```bash
$ nc localhost 6380
SET greeting hello world
OK
GET greeting
hello world
INCR visits
1
LPUSH jobs a b c
3
LRANGE jobs 0 -1
c
b
a
TYPE jobs
list
GET missing
(nil)
```

### Docker

There is no published image. Build one locally:

```bash
docker build -f dockerfile -t diskdb .
export DISKDB_PASSWORD='choose-a-password'
docker run -d --name diskdb -p 127.0.0.1:6380:6380 -e DISKDB_PASSWORD -v diskdb-data:/data diskdb
```

`make docker-build` and `make docker-run` run the same two commands.

The image listens on all interfaces inside the container (`DISKDB_BIND=0.0.0.0`) so that the published port is reachable, which makes a password mandatory: without `DISKDB_PASSWORD` (or `DISKDB_PASSWORD_FILE` pointing at a mounted secret) the container exits at once with status 2 and a protected-mode error. The image contains no default password. `-e DISKDB_PASSWORD` with no value passes the variable from your shell, so the password does not appear in the command line. Clients then start with `AUTH <password>`; see [Authentication](#authentication). Without TLS the password crosses the network in clear text: publish the port to the host's loopback address as above, or to trusted networks only.

- **Data** lives in the volume `/data`: the database in `/data/db`, backups written by `BACKUP` in `/data/backups`. The server runs as the unprivileged user `diskdb` (uid 10001); a host directory mounted at `/data` must be writable by that uid (`chown 10001:10001 <dir>`).
- **Stopping.** `docker stop` sends `SIGTERM`; the server finishes running commands, syncs and exits with status 0, within `DISKDB_SHUTDOWN_TIMEOUT` (5 s) plus the flush. See [Shutdown](#shutdown).
- **Health.** The image has a health check that sends `PING` to the server's port; it needs no password.
- **Metrics.** The image declares (`EXPOSE`) only port 6380, and the [metrics endpoint](#metrics-endpoint) is off unless `DISKDB_METRICS_PORT` is set. To use it, set the variable and publish that port too: add `-e DISKDB_METRICS_PORT=9121 -p 127.0.0.1:9121:9121` to `docker run`. The endpoint asks for no password, so publish it to the loopback address or to the network your Prometheus is on, not to the world.
- **Offline tools.** Arguments go to the binary. Stop the server container first:

  ```bash
  docker run --rm -v diskdb-data:/data diskdb check
  docker run --rm -v diskdb-data:/data diskdb migrate --to 1
  ```

The image is built and smoke-tested on x86_64 and aarch64 by the [CI workflow](.github/workflows/ci.yml) (`scripts/docker/smoke-test.sh`). To build on Debian 12 instead of 13, add `--build-arg DEBIAN_RELEASE=bookworm`.

### Releases

Starting with version 3.0.0, which is not released yet, Linux binaries for x86_64 and aarch64 are attached to each [GitHub release](https://github.com/transybao1393/DiskDB/releases) as `diskdb-<version>-linux-<arch>.tar.gz`, with a `SHA256SUMS` file (`sha256sum -c SHA256SUMS --ignore-missing`). They are built on Ubuntu 24.04 and link glibc and OpenSSL 3 dynamically, so they need a distribution at least that recent (Ubuntu 24.04, Debian 13); elsewhere, build from source or use the Docker image. Until 3.0.0 is out, build from source. What changed in each release, and what to do before upgrading, is in [CHANGELOG.md](CHANGELOG.md); how releases are made is in [RELEASING.md](RELEASING.md).

Binaries are distributed through GitHub Releases only; none is kept in the repository. `make release-macos-arm`, `make release-macos-intel`, `make release-linux-x64` and `make release-linux-arm` build a binary for one target locally, for your own use, and package it under `builds/`, which git ignores. Set `DISKDB_PORTABLE=1` when building a binary to run on another machine; without it the C code is compiled with `-march=native`.

## Configuration

DiskDB is configured with environment variables. There is no config file and the binary takes no command-line flags. A variable that is set to an empty value counts as unset. A value that is not valid for its variable (a port that is not a number from 0 to 65535, `DISKDB_MAX_CONNECTIONS=-1`, `DISKDB_USE_TLS=maybe`) is never ignored: the server prints a message naming the variable and the value and exits with status 2, before the database is opened.

| Variable | Default | Meaning |
|---|---|---|
| `DISKDB_BIND` | `127.0.0.1` | IP address to listen on. Use `0.0.0.0` (or `::`) for all interfaces |
| `DISKDB_PORT` | `6380` | TCP port to listen on. `0` lets the operating system pick a free port, which the server reports in its `listening tcp` line. Anything that is not a number from 0 to 65535 stops the server at startup |
| `DISKDB_TCP` | `on` | Set to `off`, `false` or `0` to disable the TCP listener. Only allowed together with `DISKDB_UNIX_SOCKET`; any other value stops the server at startup |
| `DISKDB_UNIX_SOCKET` | unset | Path of a Unix domain socket to listen on in addition to TCP. See [Unix socket](#unix-socket). Unix platforms only |
| `DISKDB_UNIX_SOCKET_PERM` | `600` | File mode of the Unix socket, in octal. A value that is not an octal mode stops the server at startup |
| `DISKDB_PATH` | `diskdb` | RocksDB data directory |
| `DISKDB_BACKUP_PATH` | `<DISKDB_PATH>-backups` | Directory that `BACKUP` writes to |
| `DISKDB_USE_TLS` | `false` | Set to `true`, `1`, `on` or `yes` to require TLS on TCP connections; `false`, `0`, `off` and `no` turn it off. Any other value stops the server at startup. The Unix socket never uses TLS. A TLS handshake must complete within 10 seconds, or within `DISKDB_IDLE_TIMEOUT` or (with a password set) what is left of `DISKDB_AUTH_TIMEOUT` if that is shorter; a connection that has not finished it by then is closed |
| `DISKDB_CERT_PATH` | unset | Certificate file; required when TLS is on |
| `DISKDB_KEY_PATH` | unset | Private key file; required when TLS is on |
| `DISKDB_PASSWORD` | unset | Password that every connection must present with `AUTH`. Empty means unset. See [Authentication](#authentication). A password containing whitespace or control characters stops the server at startup |
| `DISKDB_PASSWORD_FILE` | unset | Path of a file holding the password; one trailing newline is ignored. Setting it together with `DISKDB_PASSWORD`, or pointing it at a missing or empty file, stops the server at startup |
| `DISKDB_PROTECTED_MODE` | `on` | When on, the server refuses to start with TCP on a non-loopback address and no password. `off`, `false`, `0` or `no` allows it; any value that is not on/off stops the server at startup |
| `DISKDB_MAX_CONNECTIONS` | `1000` | Connections beyond this limit are closed on accept. Must be a number of at least 1 |
| `DISKDB_MAX_LINE_BYTES` | `1048576` | Longest accepted request line of the line protocol. A longer line gets an error reply and the connection is closed. Must be a number of at least 1. See [Authentication](#authentication) for the smaller limit before `AUTH` |
| `DISKDB_MAX_REQUEST_BYTES` | `67108864` | Largest accepted RESP request (64 MiB), counting its length headers. A request that declares more gets an error reply and the connection is closed. Must be a number of at least 1. See [Protocol](#protocol) for the smaller limits before authentication |
| `DISKDB_MAX_TRANSACTION_COMMANDS` | `65536` | The most commands one connection may queue between `MULTI` and `EXEC`. The queued commands may also hold at most `DISKDB_MAX_REQUEST_BYTES` together, counting 64 bytes for each on top of its arguments. A command over either limit gets an error reply and its transaction is discarded. See [Transactions](#transactions). Must be a number of at least 1 |
| `DISKDB_SCAN_CURSORS` | `10000` | How many `SCAN` cursors the server remembers. A walk in progress holds up to two. When more are in use, the cursor that went unused longest is forgotten: the walk it belonged to gets `ERR invalid cursor: ...` on its next call and starts again from `0`. See [`SCAN`](#commands). Must be a number of at least 1 |
| `DISKDB_KEYS_LIMIT` | `1000000` | The most keys one `KEYS` returns. A pattern that matches more is refused with an error that points to `SCAN`. Must be a number of at least 1 |
| `DISKDB_IDLE_TIMEOUT` | `0` | Whole seconds a connection may stay silent before it is closed. `0` means no timeout |
| `DISKDB_AUTH_TIMEOUT` | `10` | With a password set: whole seconds a connection has, from the moment it is accepted, to authenticate before it is closed. A TLS handshake counts towards it. `0` means no deadline. Without a password it has no effect. See [Authentication](#authentication). Anything that is not a whole number of seconds stops the server at startup |
| `DISKDB_CACHE_MB` | `64` | RocksDB block cache size in whole megabytes |
| `DISKDB_SYNC` | `everysec` | When writes are synced to disk: `always`, `everysec` or `no` (case-insensitive). See [Durability](#durability). Any other value stops the server at startup |
| `DISKDB_WAL_RECOVERY` | `point-in-time` | What to do at startup when the write-ahead log is damaged: `point-in-time` recovers the writes before the damage and reports it, `strict` refuses to start. See [Durability](#durability). Any other value stops the server at startup |
| `DISKDB_STORAGE_FORMAT` | `2` | Storage format a database that does not exist yet is created in: `2` or `1`. It has no effect on an existing database, which keeps its format. See [Storage format version](#storage-format-version). Any other value stops the server at startup |
| `DISKDB_FORMAT2_TUNING` | `on` | Set to `off` to open a format-2 database without its index and read settings. See [Storage format version](#storage-format-version). Any value that is not on/off stops the server at startup |
| `DISKDB_SHUTDOWN_TIMEOUT` | `5` | Whole seconds a shutdown waits for open connections to finish before aborting them. See [Shutdown](#shutdown) |
| `DISKDB_SLOWLOG_MS` | `10` | A command that takes at least this many milliseconds is kept in the slow log and written to the log as a warning. `0` turns the slow log off. See [Observability](#observability). Anything that is not a whole number of at least 0 stops the server at startup |
| `DISKDB_EXPIRE_SWEEP_INTERVAL_MS` | `100` | Milliseconds between two runs of the sweeper that removes expired keys from a format-2 database. `0` turns the sweeper off: expired keys are still hidden from every command, but their records stay on disk until a write to the same key removes them. See [Key expiry](#key-expiry). Anything that is not a whole number of at least 0 stops the server at startup |
| `DISKDB_EXPIRE_SWEEP_BUDGET` | `1000` | The most keys one run of the sweeper looks at; the next run goes on where this one stopped. `0` turns the sweeper off. Anything that is not a whole number of at least 0 stops the server at startup |
| `DISKDB_EXPIRE_CLOCK_JUMP_MS` | `10000` | The sweeper removes nothing while the system clock is more than this many milliseconds ahead of where the time that really passed puts it (a clock set forward by mistake would otherwise delete every key with a time to live). At least 1; anything else stops the server at startup |
| `DISKDB_EXPIRE_CLOCK_HOLD_SECS` | `300` | How many seconds a forward jump of the clock must last before the sweeper takes the new time as the right one and sweeps again. `0` accepts it at the next run. Anything that is not a whole number of at least 0 stops the server at startup |
| `DISKDB_METRICS_PORT` | unset | TCP port of the Prometheus metrics endpoint, on the address `DISKDB_BIND` names. Unset means no endpoint. `0` lets the operating system pick a port, which the server reports in a `listening metrics` line. It must differ from `DISKDB_PORT`, and a port that cannot be listened on stops the server at startup, as does anything that is not a number from 0 to 65535. The endpoint asks for no password; see [Observability](#observability) |

For TLS, the certificate file is tried first as a PKCS#12 bundle with an empty password, then as a PEM certificate paired with a PKCS#8 PEM key.

```bash
DISKDB_PORT=7000 DISKDB_PATH=/var/lib/diskdb RUST_LOG=info ./target/release/diskdb
```

### Authentication

By default there is no password and the server listens only on the loopback interface. Set one password for the whole server with `DISKDB_PASSWORD`, or put it in a file and name the file in `DISKDB_PASSWORD_FILE` (for Docker or Kubernetes secrets):

```bash
DISKDB_PASSWORD='choose-a-password' ./target/release/diskdb
DISKDB_PASSWORD_FILE=/run/secrets/diskdb_password ./target/release/diskdb
```

- **`AUTH`.** With a password set, every connection (TCP, TLS and Unix socket) starts unauthenticated. Until it sends `AUTH <password>`, every other command, `PING` included, is answered with `ERROR: NOAUTH Authentication required.` and is not executed. `AUTH default <password>` is accepted as well, for clients written for Redis; `default` is the only username. A wrong password gets `ERROR: WRONGPASS invalid username-password pair or user is disabled.` Over RESP the same errors are sent as `-NOAUTH ...` and `-WRONGPASS ...`.
- **`HELLO`.** `HELLO 2 AUTH default <password>`, which Redis clients send when given a username, authenticates in the same way and counts as an attempt when it fails. `HELLO` without `AUTH` on an unauthenticated connection gets `NOAUTH`. `HELLO 3` gets `NOPROTO` whether or not the connection is authenticated, so a client can fall back to RESP2 first.
- **Smaller requests before `AUTH`.** An unauthenticated connection may send RESP requests of at most 10 arguments and 16 KiB, and lines of at most 16 KiB (16,384 bytes). A longer line gets an error reply (`ERROR: Protocol error: line exceeds 16384 bytes`; `NOAUTH` from `OptimizedServer`) as soon as it is too long, and the connection is closed. See [Protocol](#protocol).
- **Per connection.** Authentication belongs to the connection that sent `AUTH`. Every new connection has to authenticate again.
- **Failed attempts.** The fifth failed `AUTH` (or `HELLO ... AUTH`) in a row on a connection is answered and the connection is then closed. A successful `AUTH` starts the count again. A failed `AUTH` on a connection that is already authenticated leaves it authenticated and counts like any other. There is no delay and no limit across connections, so choose a long random password.
- **A deadline.** A connection that has not authenticated within `DISKDB_AUTH_TIMEOUT` seconds (10 by default) of being accepted is closed, without a reply. The time is counted from the accept, not from the last request, so commands that are refused and failed `AUTH` attempts do not extend it, and over TLS the handshake is part of it (the handshake's own limit of 10 seconds still applies, whichever is shorter). This is what keeps connections that never authenticate from holding every slot of `DISKDB_MAX_CONNECTIONS`: they give their slots back after the deadline. A connection that has authenticated is not affected and may idle as long as `DISKDB_IDLE_TIMEOUT` allows. `0` sets no deadline. `auth_timeout_connections` in `INFO clients` counts the connections closed this way.
- **No password set.** Connections need no `AUTH`, and `AUTH` returns an error saying that no password is configured.
- **Allowed passwords.** The line protocol separates arguments by whitespace, so a password must not contain whitespace or control characters, and must not start with a quote character. Such a password is rejected at startup. The rule is the same for RESP clients, although RESP could carry such a password.
- **Protected mode.** The server refuses to start when TCP is enabled on a non-loopback address (anything other than `127.0.0.0/8` or `::1`) and no password is set. Either set a password or bind to loopback. `DISKDB_PROTECTED_MODE=off` removes the check, after which anyone who can reach the port has full access, including `BACKUP`. A [Unix socket](#unix-socket) is local and never triggers it.
- **Clear text.** Without TLS the password and all data cross the network unencrypted, and anyone who can observe the traffic can read them. The server logs a warning at startup when a password is set, the address is not a loopback one and TLS is off. Use `DISKDB_USE_TLS=true` for remote access.
- **What it does not cover.** There is one password and no users or per-command permissions. The password is never written to the log. [Embedded use](#embedded-use) involves no connection and is not subject to the password.

### HTTP requests are refused

The server does not speak HTTP on its database port, and closes a connection that sends it. A web page can make a browser send an HTTP request to any address the browser can reach, `127.0.0.1` included, and it chooses the body of a `POST`; read as the line protocol, the body would be commands. So a line-protocol request whose first word is `POST`, `PUT`, `DELETE`, `PATCH`, `OPTIONS`, `HEAD`, `CONNECT` or `TRACE`, or starts with `Host:` (in any letter case), or is a `GET` request line (`GET /path HTTP/1.1`), ends the connection: it gets no reply, nothing that arrived with it or after it is executed, and the server logs a warning that names the peer. `rejected_http_requests` in `INFO clients` counts them. Redis does the same for `POST` and `Host:`.

```bash
curl --http0.9 --data-binary $'SET victim pwned\nBACKUP web\n' http://127.0.0.1:6380/
# curl: (52) Empty reply from server      -- and no key is set, no backup is made
```

None of these words is a DiskDB command, and `GET key` takes exactly one argument, so no valid line is affected. RESP requests are not looked at for this: over RESP any of these words may be a key or a value. This closes one way in; it is not a substitute for a password when anything untrusted can reach the port. The [metrics endpoint](#metrics-endpoint) is separate and does speak HTTP.

### Unix socket

Clients on the same machine can connect through a Unix domain socket instead of loopback TCP. It skips the TCP/IP stack, and access is controlled by file permissions rather than by who can reach a port.

```bash
DISKDB_UNIX_SOCKET=/run/diskdb/diskdb.sock ./target/release/diskdb                  # TCP and the socket
DISKDB_UNIX_SOCKET=/run/diskdb/diskdb.sock DISKDB_TCP=off ./target/release/diskdb   # the socket only
```

- **Same behaviour as TCP.** The protocol, the line limit, the idle timeout, [authentication](#authentication) and graceful shutdown are identical, and `DISKDB_MAX_CONNECTIONS` is one limit shared by both listeners.
- **Permissions.** The socket is created with mode `600`, so only the user the server runs as can connect. `DISKDB_UNIX_SOCKET_PERM=660` also admits the socket's group. The socket is created inside a temporary directory that only the owner can enter, given its mode there and then moved to the configured path, so it is never reachable with looser permissions than configured. The directory the socket lives in must exist and be writable by the server.
- **No TLS.** `DISKDB_USE_TLS` applies to TCP only. Connections on the Unix socket are plain text even when TLS is on; they never leave the machine.
- **Existing files.** A socket file left behind by a server that was killed is replaced at startup. If another process is accepting connections on the socket, or the path is anything other than a socket (a regular file, a directory, a symbolic link), the server exits with an error and leaves it alone.
- **Cleanup.** The socket file is removed on shutdown.
- **Path length.** The operating system limits socket paths to 103 bytes on macOS and the BSDs and 107 bytes on Linux. Binding needs a temporary name of about 20 bytes in the same directory, so the directory part has to leave room for that. A path that is too long is a startup error.

Measured on one machine (release build, Apple Silicon, macOS, default `DISKDB_SYNC`), one client per transport against the same server, median of 9 runs of small alternating `SET` and `GET` commands:

| Workload | Loopback TCP | Unix socket | Ratio |
|---|---|---|---|
| One command, wait for the reply, repeat | 51K commands/s | 90K commands/s | 1.75x |
| 100 commands per write, then read 100 replies | 355K commands/s | 388K commands/s | 1.09x |

The gain is in per-round-trip overhead, so it is large for request/response traffic and small once commands are pipelined and the time goes to executing them. These figures are from macOS; Linux loopback TCP is cheaper and the difference there is likely to be smaller. To measure on your own hardware:

```bash
cargo test --release --test unix_socket_bench -- --ignored --nocapture
```

### Durability

Every write is appended to RocksDB's write-ahead log (WAL) before it is acknowledged. `DISKDB_SYNC` controls when the WAL is forced from the operating system's cache to the disk:

| Mode | What happens | What can be lost |
|---|---|---|
| `always` | The WAL is synced before each write is acknowledged | Nothing that was acknowledged |
| `everysec` (default) | Writes are acknowledged without a sync; a background thread syncs the WAL once a second if anything was written | About the last second of acknowledged writes, on power failure or an operating system crash |
| `no` | DiskDB never syncs the WAL itself; the operating system writes it out when it chooses | An unbounded amount of recent writes, on power failure or an operating system crash |

In all three modes a crash or `kill -9` of the DiskDB process alone loses no acknowledged write, because the data is already in the operating system's cache. The modes differ only when the machine itself goes down. `always` makes each write wait for a disk sync, so write throughput is limited by how fast the disk can sync. These guarantees also depend on the disk and filesystem honouring sync requests. On macOS the bundled RocksDB syncs with `fsync`/`fdatasync`, which does not flush the drive's own write cache, so `always` and `everysec` are weaker there than on Linux.

**A damaged write-ahead log.** At startup RocksDB replays the log to restore the writes that were not yet in table files. `DISKDB_WAL_RECOVERY` (`wal_recovery` in `StorageOptions`) says what happens when the log cannot be read to its end:

| Mode | A log that is damaged | A log whose last record is incomplete |
|---|---|---|
| `point-in-time` (default) | The writes before the damage are recovered and every write after it is dropped. The server starts, and logs at error level a line that begins `WRITE-AHEAD LOG DAMAGED`, with the log file, the number of bytes dropped and RocksDB's reason | Recovered up to that record, with a warning. This is what a crash or power failure in the middle of a write leaves behind, and it loses nothing that was synced |
| `strict` | The server refuses to start, with exit status 1 and an error that names the setting. Nothing in the directory is changed, so the files can be copied or examined, and the same database opens again under `point-in-time` | Refused in the same way |

Under either mode a database that was shut down cleanly opens, and so does one whose process was killed with `kill -9` while running with `DISKDB_SYNC=always` (both tested on macOS). Under `strict` a crash that cut the last record short needs a restart with `point-in-time`; that is the price of the mode, and under `everysec` or `no` it is to be expected after a machine failure.

What neither mode can do:

- **Damage is reported once.** `point-in-time` discards the damaged part of the log as it recovers, so the next start is silent. The `WRITE-AHEAD LOG DAMAGED` line of that one start, and RocksDB's own `LOG` files in the data directory, are the record of it. From a program, `RocksDBStorage::wal_findings()` returns what the open found.
- **A log cut short inside a record looks like a crash.** A file truncated in the middle of a record cannot be told from a write that was interrupted, so it gets the warning, not the error. A log cut exactly between two records is not detected in any mode: the writes after the cut are gone without a message.
- **`diskdb check` sees only part of it.** Run before the server next starts, it reports a log with a failed checksum as a problem (exit status 3). It does not report truncation, and once a server has started under `point-in-time` there is nothing left for it to find.

If losing acknowledged writes silently is worse for you than not starting, run with `DISKDB_WAL_RECOVERY=strict`, and keep [backups](#commands): a write dropped from a damaged log can only come back from one.

### Shutdown

The server shuts down when it receives `SIGTERM` or `SIGINT` (Ctrl-C), and logs which one arrived:

1. It stops listening, so new connection attempts are refused, and removes the Unix socket file if one was configured.
2. Idle connections are closed at once. A connection that is executing a command finishes it, sends the reply and is then closed; a command that has started is not interrupted. Requests the server has not read yet are not executed. (`OptimizedServer` also executes and answers the complete requests it has already read from the socket, at most one 64 KiB read buffer of them.)
3. It waits up to `DISKDB_SHUTDOWN_TIMEOUT` seconds (default 5) for the connections to close. Any still open after that, for example one blocked sending a reply to a client that is not reading, are aborted and their number is logged as a warning. An aborted connection can be cut off in the middle of a command.
4. It syncs the write-ahead log and flushes RocksDB's in-memory tables to disk, in every `DISKDB_SYNC` mode, then exits with status 0. If that flush fails the error is logged and the exit status is 1.

A second `SIGTERM` or `SIGINT` during shutdown exits immediately with status 1, without the final flush and without closing the database, as `kill -9` would end it: every acknowledged write is in the write-ahead log and is recovered at the next start (see [Durability](#durability)). A second signal that arrives after the shutdown has finished its work changes nothing, and the status is 0. `docker stop` sends `SIGTERM` and follows it with `SIGKILL` after 10 seconds, so keep `DISKDB_SHUTDOWN_TIMEOUT` far enough below the container's stop timeout to leave time for the flush.

From the library, `Server::start_with_shutdown(future)` and `OptimizedServer::start_with_shutdown(future)` do the same when `future` completes and then return; `start()` runs until an error. To learn the address before serving, for example with `server_port` set to 0, call `bind()` first: it returns a value with `local_addr()`, `unix_socket_path()`, `serve()` and `serve_with_shutdown(future)`.

### Storage format version

Each database records the storage format it is written in and the oldest format version a binary must support to use it. The record is a reserved key in the same RocksDB keyspace as the data; this release reads and writes storage formats 1 and 2, and the format versions 1 to 3 that mark them. A new, empty database is created in format 2 unless told otherwise (see below). Format version 3 is storage format 2 in which a key has been given an expiry time: the layout is the same, and the record changes from `(2, 2)` to `(3, 2)`, format version 3 readable by version 2, in the same write that stores the first expiry time (see [Key expiry](#key-expiry)); a database in which no key was ever given one keeps the record `(2, 2)` that version 3.0.0 wrote. A database that holds data from before the record existed is stamped as version 1 the first time it is opened, and its data is left as it is. If a database requires a newer version than the binary supports, the server prints an error naming both versions and exits with a non-zero status without changing the data. A database written in a newer format that still declares version 1 as its minimum is opened normally and its record is left as it is. Keys that begin with a NUL byte are reserved for such internal records, and commands that name one return an error.

**Format 2 is the default for new databases, and its layout is stable.** A database created by this release stays readable and writable by later ones; the bytes of every kind of record are pinned by a test (`the_format_2_layout_is_frozen` in `tests/v2_format_test.rs`), and a change to them would be a new format version with a migration, not a change to format 2. Format 2 stores each value in a binary layout of its own instead of bincode. A list, set, hash, sorted set or stream of more than 128 entries or 4096 bytes is stored as one record per item, member, field or entry, so adding, removing or reading one entry does not rewrite or read the whole collection.

What that means for a database you already have, and for the choice of format:

- **Existing databases keep their format.** A database opens in the format it was created in, whatever the setting says. A format-1 database is not converted by upgrading the binary or by any setting; it is served as format 1, exactly as before, until you convert it.
- **To stay on format 1 for a new database**, set `DISKDB_STORAGE_FORMAT=1` (`StorageOptions { new_database_format: 1, .. }` for embedded use) when the database is first created. The setting only matters at that moment; the values are `1` and `2`, and any other value stops the server at startup. Format 1 remains fully supported.
- **To convert a database** in either direction, stop the server and run `diskdb migrate --to 2` or `diskdb migrate --to 1` (see [Migrating between storage formats](#migrating-between-storage-formats)). The original is kept.
- **An older release cannot open a format-2 database.** Releases that check the format record refuse it with an error and leave it untouched; releases from before the record existed do not understand the data at all and must not be pointed at it. To go back to an older release, migrate the database to format 1 first with this release, or start the older release on a format-1 backup.
- **Reply order differs.** In format 2, `SMEMBERS` and `HGETALL` return their elements in ascending byte order of the member or field. Format 1 returns them in no particular order. No reply ever promised an order, but a program or test that compares such a reply as a list, rather than as a set or a map, can see a difference.
- **A NaN score cannot be stored.** `ZADD` refuses NaN in both formats. A format-1 database can still hold one written through the embedded API of an earlier version; format 2 has no encoding for it, so the storage layer refuses it too and a migration to format 2 lists such members instead of converting them.

A format-2 database is opened with a few RocksDB and engine settings that a format-1 database does not get (a prefix filter per collection, a bloom filter in the memtable, `SET` without a read of the old value, a memtable flush after 2,000 removed collections, and a background compaction of a collection whose scans step over thousands of removed entries); a format-1 database is opened exactly as before. None of them is part of the on-disk format, so they can differ from one start to the next. `DISKDB_FORMAT2_TUNING=off` (default `on`; `StorageOptions::format2` for embedded use) turns all of them off, which is the configuration to fall back to if one of them is suspected of a wrong result; the cost is the speed they add.

Format 2 is not better at everything. The costs that remain, each measured in [docs/storage-format-2-tuning.md](docs/storage-format-2-tuning.md) together with what each setting does, what it gains and how the two formats compare in speed and size:

- **Disk space for large collections other than hashes.** Measured per collection of 1,000 to 1,000,000 entries against the same collection in format 1: a list takes 2.3 to 2.5 times the space, a sorted set 2.9 to 3.3 times (it is stored twice, by member and by score), a stream 1.7 to 1.8 times, a set 1.2 to 1.6 times and a hash 0.8 to 1.0 times, because each element carries its own key. A mixed database was 1.17 times the size of its format-1 copy after compaction. Collections small enough to be stored in one record are the same size or slightly smaller.
- **Whole-collection reads of mid-sized collections.** Reading all of a hash, set or list of 130 to 500 entries (`HGETALL`, `SMEMBERS`, `LRANGE 0 -1`) walks one record per element and was 2.1 to 2.8 times slower than decoding the one format-1 value. Sorted sets and streams of that size were about 10% faster.
- **`SET`** was 11 to 13% slower than in format 1 with the data in memory.
- **Scans of collections that are rewritten constantly inside a larger database.** Removed and replaced elements stay on disk as tombstones until RocksDB compacts them away, and every scan of the collection steps over them. The engine asks for that compaction itself, which holds a scan to a few hundred microseconds in a small database; in a database of hundreds of megabytes under continuous changes a scan still reaches several milliseconds between two compactions. Format 1 has no such effect.

If one of these matters more to a workload than the cost of rewriting a whole collection on every change, create the database with `DISKDB_STORAGE_FORMAT=1`.

### Migrating between storage formats

`diskdb migrate` converts a database to the other storage format, in either direction. It never changes a database in place: it reads the database through a read-only handle, builds a new one beside it, checks the new one against the old, and only then swaps the two directories. The old database is kept under a new name, and nothing deletes it.

```
diskdb migrate --to <1|2> [--path <dir>] [--check-only] [--max-v1-value-bytes <n>] [--no-space-check] [--quiet]
diskdb migrate --resume [--path <dir>]
diskdb check [--path <dir>]
```

`--path` defaults to `DISKDB_PATH`, and then to the server's default path. Started with no arguments, the binary is the server, as before; any other argument is an error.

**Stop the server first.** A migration takes the lock that a running server holds on its database. If the database is in use, the tool says so and exits without touching anything; while a migration runs, a server cannot start on that database. An embedded program must close the database before it calls the migration (see below).

What `diskdb migrate --to 2 --path /data/diskdb.db` does:

1. Reads the whole database once, computing a content digest and looking for keys that cannot be carried over. If there are any, it prints them on standard output, one per line (the key as a quoted string, a tab, the reason), prints a summary on standard error, and exits with status 3. Nothing has been written at that point. `--check-only` stops after this step in any case, so it is the way to find out in advance whether a migration will go through.
2. Builds the new database in `/data/diskdb.db.migrating`.
3. Reads the new database back from disk and compares its digest with the first one; a format-2 result must also pass the consistency checker. On any difference the new copy is deleted, the database is left as it was, and the exit status is 1.
4. Renames `/data/diskdb.db` to `/data/diskdb.db.pre-migration-v1-<unix time>` and `/data/diskdb.db.migrating` to `/data/diskdb.db`.
5. Prints the number of keys of each type, the digest, and where the old database was kept.

The digest covers every key, its type, its expiry time and every element. It does not depend on the order in which the members of a set, the fields of a hash or the members of a sorted set are stored (format 1 keeps them in no particular order and format 2 keeps them sorted), and it does depend on the order of list items and stream entries, and on the order of the fields within a stream entry, which both formats keep as written. `diskdb check` prints the same digest, so two databases can be compared by it.

Exit status: `0` success (also when the database already is in the format asked for); `1` an error, with a message on standard error; `2` a bad command line; `3` the database cannot be migrated as it is, or `check` found a problem.

**Keys that are refused.** To format 2: a record that does not decode; a key that begins with a NUL byte and is not one of DiskDB's own records; a sorted set that holds a NaN score (possible only in data written through the embedded API of an earlier version; format 2 has no encoding for NaN, so remove or rescore the member first). To format 1: a key with an expiry time; a key, member, field, value or ID that is not valid UTF-8; and a key whose value would be larger than `--max-v1-value-bytes` (default 268435456, 256 MiB) as one format-1 value, because format 1 stores a whole collection as one value and holds it in memory to read or change it. A key that has already expired is not carried over and is not an error.

**Streams with old-style IDs** (see the note under [Commands](#commands)) keep their entries, their order and their ID text in both directions. In format 2 such a stream is stored as one record whatever its size.

**Memory.** A migration reads and writes one element at a time, so a collection larger than memory can be migrated to format 2 or checked. The exception is inherent in format 1: a format-1 collection is one value, so reading it holds that value in memory once, and writing it builds that value first, which is what `--max-v1-value-bytes` bounds (at the peak a migration to format 1 used about five times the size of the largest value: 448 MiB for a hash that is 92 MiB as one value). Sorted sets are the other exception: the consistency checker keeps the members of one sorted set in memory while it checks that set.

**Disk space.** The new copy is built while the old one still exists, and the old one is kept afterwards, so a migration needs free space for a second copy of the database. Do not count on a format-2 copy being smaller: the mixed database measured in [docs/storage-format-2-tuning.md](docs/storage-format-2-tuning.md) is 1.24 times the size of its format-1 original as built and 1.17 times after a full compaction. By type the ratio runs from 0.83 (large hashes) to 3.26 (large sorted sets), with large lists at about twice. On Linux the tool compares the free space with the size of the database before it starts and refuses if there is less (`--no-space-check` skips this); on other systems it does not check. Remove the `.pre-migration-*` directory once you no longer need it.

**If a migration is interrupted** (a crash, a kill, a power failure), the database is either still the old one or already the new one, and `<path>.migrating` is left behind. While that directory exists the server refuses to start, and says so, because between the two renames there is no directory at the database's path and starting would create an empty database there. `diskdb migrate --resume` settles it: an unfinished copy is deleted and the database is as it was (run the migration again); a finished copy that was not yet put in place is verified again and put in place. Running `diskdb migrate --to <n>` again also replaces an unfinished copy. Anything at `<path>.migrating` that a migration did not make is reported and never touched.

`diskdb check` reads a database without changing it and exits with status 3 if it finds a problem, each printed on standard output. For format 1 it decodes every value; for format 2 it also runs the consistency checker over every header, directory record and element record. A table file that cannot be read (a failed block checksum, for example) is a problem like any other, with status 3, in both formats; so is a write-ahead log with a failed checksum (see [Durability](#durability)). That includes damage that keeps RocksDB from opening the database at all, which is printed as one problem. Status 1 is left for what is not a finding about the data: no database at that path, a database in use, a format this release does not know. Like a migration, it needs the server to be stopped.

From a program, the same functions are `diskdb::storage::migrate::migrate(path, &MigrateOptions::to(2))` and `check_database(path)`. `MigrateOptions` also carries the inline thresholds a format-2 copy is written with (`inline_max_entries`, `inline_max_bytes`), which the command line leaves at their defaults. The lock that guards a database against a running server belongs to the process, so a program must drop its own `Database` or `RocksDBStorage` for that path before it calls `migrate`; a database open in the same process is not detected.

## Commands

| Type | Commands |
|---|---|
| Strings | `SET` (optional `NX`, `XX`, `GET`, `EX`, `PX`, `EXAT`, `PXAT`, `KEEPTTL` over RESP), `SETNX`, `SETEX`, `PSETEX`, `GET`, `GETEX`, `GETDEL`, `MSET`, `MGET`, `STRLEN`, `INCR`, `DECR`, `INCRBY`, `DECRBY`, `APPEND`, `GETRANGE` |
| Lists | `LPUSH`, `RPUSH`, `LPOP`, `RPOP` (optional count), `LRANGE`, `LLEN`, `LINDEX`, `LTRIM` |
| Sets | `SADD`, `SREM`, `SISMEMBER`, `SMEMBERS`, `SCARD`, `SSCAN` (optional `MATCH pattern`, `COUNT n`) |
| Hashes | `HSET` (one or more fields), `HGET`, `HMGET`, `HDEL`, `HGETALL`, `HKEYS`, `HVALS`, `HLEN`, `HEXISTS`, `HINCRBY`, `HSCAN` (optional `MATCH pattern`, `COUNT n`) |
| Sorted sets | `ZADD`, `ZREM`, `ZINCRBY`, `ZRANGE` (optional `WITHSCORES`, `REV`), `ZREVRANGE`, `ZRANGEBYSCORE`, `ZREVRANGEBYSCORE` (optional `WITHSCORES`, `LIMIT offset count`), `ZCOUNT`, `ZRANK`, `ZSCORE`, `ZCARD`, `ZSCAN` (optional `MATCH pattern`, `COUNT n`) |
| JSON | `JSON.SET`, `JSON.GET`, `JSON.DEL` |
| Streams | `XADD`, `XRANGE`, `XREVRANGE` (optional `COUNT n`), `XLEN` |
| Keys | `TYPE`, `DEL`, `UNLINK`, `EXISTS`, `DBSIZE`, `SCAN` (optional `MATCH pattern`, `COUNT n`, `TYPE type`), `KEYS` |
| Expiry | `EXPIRE`, `PEXPIRE`, `EXPIREAT`, `PEXPIREAT` (optional `NX`, `XX`, `GT`, `LT`), `TTL`, `PTTL`, `EXPIRETIME`, `PEXPIRETIME`, `PERSIST` |
| Transactions | `MULTI`, `EXEC`, `DISCARD`, `WATCH`, `UNWATCH` |
| Server | `PING`, `ECHO`, `INFO` (optional section), `SLOWLOG`, `BACKUP`, `AUTH` |
| Connection set-up | `HELLO`, `QUIT`, `SELECT`, `CLIENT`, `COMMAND` |

Notes on behaviour that differs from what the command names suggest:

- **JSON paths.** Only the root path (`$` or `.`) works. `JSON.GET doc $.name` returns an error; fetch the whole document and pick the field in your application.
- **`HSET key field value [field value ...]`** sets any number of fields in one write and replies with how many of them are new. A field given twice counts once and keeps its last value. **`HMGET key field [field ...]`** replies with one value or nil per field asked for, in that order, and with all nils for a missing key. **`HLEN`** is the number of fields. In storage format 2, `HSET` and `HMGET` on a hash stored per element read only the fields they name, and `HLEN` reads the count from the header.
- **`SET key value [NX | XX] [GET]`**, over RESP. `NX` sets the key only if it does not exist and `XX` only if it does; when the condition does not hold nothing is written and the reply is nil. `GET` makes the reply the old value (nil if there was none) whether or not the key was set, and is `WRONGTYPE`, with nothing written, when the key holds another type. `EX seconds`, `PX milliseconds`, `EXAT unix-seconds` and `PXAT unix-milliseconds` give the key a time to live and `KEEPTTL` keeps the one it has (see [Key expiry](#key-expiry)); two of these five together, `NX` with `XX`, or anything else after the value is `ERR syntax error`. In the line protocol `SET` has no options: everything after the key is the value, so the line `SET k v NX` stores `v NX` (a build with the `c_parser` feature takes a one-token value only and refuses that line). **`SETNX key value`** replies `1` if it set the key and `0` if the key existed, in both protocols.
- **`MSET key value [key value ...]`** sets every key in one write: after a crash either all of them are there or none. It replaces values of any type, as `SET` does, and a key named twice gets its last value. If any key is refused (a reserved name), none is set. **`MGET key [key ...]`** replies with one value or nil per key; a key that holds another type is nil, not an error. In the line protocol the values of `MSET` are single tokens. **`STRLEN`** is the length of a string in bytes, `0` for a missing key.
- **`DBSIZE`** is the exact number of keys. It walks every key (without reading the elements of large collections in format 2), so its cost grows with the number of keys: 0.26 seconds for 2.2 million small strings in a release build on an Apple Silicon laptop. For a number that costs nothing, read `rocksdb_estimated_keys` in the `storage` section of `INFO`, which is RocksDB's estimate and counts records, not keys.
- **Integers** are read by the Redis rule, both as arguments (`INCRBY`, `DECRBY`, the indexes of `LRANGE` and `ZRANGE`, every `COUNT`, the count of `LPOP` and `RPOP`, `SELECT`, the version of `HELLO`) and as the stored value that `INCR`, `DECR`, `INCRBY` and `DECRBY` count from: an optional `-`, then digits with no leading zero, within the signed 64-bit range. `+5`, `05`, `-0`, ` 5` and `5.0` are not integers.
- **`LPOP key [count]`** and **`RPOP key [count]`**. Without a count the reply is one item, or nil. With a count it is an array of up to `count` items in the order they were popped (`RPOP` gives the last item first), an empty array for a count of 0, and nil when the key does not exist (over RESP the nil array `*-1`, as in Redis). A count that is not a non-negative integer is `ERR value is out of range, must be positive`. In storage format 2 a pop from a list stored per element reads and deletes only the items it returns.
- **`ZADD` scores** are decimal numbers, or `inf`, `+inf`, `-inf`, `infinity` in any letter case. A number too large for a double (`1e400`), one too small to tell from zero (`1e-400`) and `nan` are refused with `ERR value is not a valid float`; other text is `Protocol error: Invalid score`. A score of `-0` is stored as `0`. A sorted set written by an earlier version may still hold `-0`, which reads back as `-0` and sorts before `0` until the member is written again.
- **Stream entries keep their fields as written.** `XADD` stores the field-value pairs in the order given, and a field given twice is stored twice; `XRANGE` returns them that way, in both storage formats.
- **`FLUSHDB`** is recognised but always returns an error. To wipe the database, stop the server and delete the data directory.
- **`INFO [section]`** reports on the server in the format of Redis, and **`SLOWLOG GET [count]`**, **`SLOWLOG LEN`** and **`SLOWLOG RESET`** read and clear the log of slow commands. See [Observability](#observability).
- **`BACKUP [name]`** writes a consistent snapshot of the whole database to `<backup directory>/<name>` while the server keeps running, and replies with that path. Without a name it uses `backup-<timestamp in milliseconds>`, with `-2`, `-3`, ... appended when a backup of the same millisecond exists. Names may contain only letters, digits, `-`, `_` and `.`, may not start with `.` or end in `.tmp`, and an existing backup is never overwritten: `BACKUP` with the name of one replies `Backup '<name>' already exists`. Backups are taken one at a time. Requests that arrive together wait for each other, so of several for the same name exactly one succeeds, and several without a name each get their own. A backup that fails leaves no directory behind. A backup is a complete database directory: to restore, stop the server and start it with `DISKDB_PATH` pointing at a copy of the backup. Keep the backup directory on the same filesystem as the data so that unchanged files are hard-linked instead of copied.
- **`AUTH <password>`** or **`AUTH default <password>`** authenticates the connection when the server has a password. See [Authentication](#authentication).
- **Connection set-up commands** exist so that Redis clients can connect. `HELLO` (no version, or version 2) replies with the server name `diskdb`, the version and `proto 2`; any other version gets a `NOPROTO` error. `QUIT` replies `OK` and closes the connection. `SELECT 0` succeeds and any other database is an error. `CLIENT SETNAME` and `CLIENT SETINFO` reply `OK` and store nothing, `CLIENT GETNAME` replies nil and `CLIENT ID` replies `0`. `COMMAND` and `COMMAND DOCS` reply with an empty array, and `COMMAND COUNT` with `0`.
- **`PING message`** over RESP replies with the message. The line protocol ignores what follows `PING`.
- **Stream IDs** follow the Redis rule. An ID is `<ms>-<seq>`, two unsigned 64-bit decimal numbers, and every entry of a stream has a greater ID than the one before it. `XADD key <id> field value [field value ...]` takes one of:
  - `*`: the server chooses the ID. It is `<now>-0`, where `<now>` is the server's clock in milliseconds, or the ID right after the stream's last ID when the clock is not ahead of it, so IDs keep rising when the clock stands still or goes back. After the last sequence number of a millisecond (`<ms>-18446744073709551615`) comes `<ms+1>-0`.
  - `<ms>-*`: the server chooses the sequence number: `0`, or one more than the last entry's when that entry has the same `<ms>`.
  - `<ms>-<seq>`, or `<ms>` alone, which means `<ms>-0`. It must be greater than the stream's last ID.

  The reply is the ID in the form `<ms>-<seq>`. Leading zeros and a leading `+` on either number are accepted and dropped, as in Redis (`007-01` is stored as `7-1`). Errors: `ERR The ID specified in XADD is equal or smaller than the target stream top item`; `ERR The ID specified in XADD must be greater than 0-0`; `ERR Invalid stream ID specified as stream command argument` for anything else (including spaces and the `(` prefix of Redis's exclusive ranges); and `ERR The stream has exhausted the last possible ID, unable to add more items` once a stream holds `18446744073709551615-18446744073709551615`. The ID is checked before the key, so a bad ID is reported even if the key holds another type.
- **`XRANGE key start end [COUNT n]`** returns the entries from `start` to `end`, both inclusive, in ascending ID order. A `COUNT` of 0 or below returns no entries. A bound is `-` (the lowest ID), `+` (the greatest), `<ms>-<seq>`, or `<ms>` alone, which as a start means `<ms>-0` and as an end the whole millisecond. Any other bound is the invalid-ID error, whether or not the key exists. Over RESP the reply is the one Redis sends: an array with one `[id, [field, value, ...]]` array per entry. A line-protocol request prints the same items one per line: an ID, its fields and values, then the next ID.
- **Streams written by earlier versions** may hold IDs that are not `<ms>-<seq>`, or that are out of order, because `XADD` used to store any text as an ID. They stay as they are on disk and remain readable. `XLEN` counts every entry. `XRANGE key - +` returns every entry: first the entries whose ID does not parse, in the order they were added, then the others in ascending numeric order, each with the ID text it was stored with. With any other bounds only entries whose ID parses are returned. For `XADD`, the last ID of such a stream is the greatest ID that parses among its entries, or `0-0` if none does.
- **`SCAN cursor [MATCH pattern] [COUNT n] [TYPE type]`** lists the keys of the database a part at a time, and **`KEYS pattern`** returns every key that matches in one reply. Both work in both storage formats.
  - **The walk.** Start with the cursor `0`. Each reply is a two-element array, as in Redis: the next cursor as a string, then an array of keys. The cursor `0` in a reply means the walk is finished. Keys come in ascending byte order. In the line protocol the cursor is the first line and each key follows on a line of its own; when there are none the second line is `(empty array)`.
  - **`COUNT`** is how many keys one call looks at, not how many it returns (default 10; a value above 10000 is accepted and means 10000; below 1 is `ERR syntax error`). With `MATCH` or `TYPE` a call returns those of the keys it looked at that pass, which can be none while the walk still goes on: loop until the cursor is `0`, never until a reply is empty. Without a filter every call but the last returns exactly `COUNT` keys, and the call that looks at the last key replies with the cursor `0`, so no empty call follows.
  - **`MATCH`** takes a glob pattern by the rules of Redis: `*` any run of bytes, `?` one byte, `[abc]` and `[a-z]` one byte of a class, `[^a]` one byte outside it, and `\` before a character to take it literally. It is matched byte by byte against the whole key, so `?` takes one byte of a character that has several, and upper and lower case differ. A pattern that begins with literal text is answered from the keys that begin with that text: `user:*` seeks to the first key under `user:` and the walk ends at the first key that is not, however many other keys the database holds. A pattern without any wildcard looks at one key.
  - **`TYPE`** takes the names `TYPE` replies with, in any case: `string`, `list`, `set`, `zset`, `hash`, `stream` and `json`. Any other name is `ERR unknown type name '...'`.
  - **What a walk guarantees.** A key that exists from the first call of a walk to the last, and passes the filters, is returned exactly once. A key that is created, deleted or expires during the walk is returned once or not at all. No key is returned twice, and every walk ends. A key whose value has expired is never returned, whether or not the sweeper has removed it yet, and neither are the database's internal records (the elements of large collections among them).
  - **Cursors.** A cursor is a decimal integer below 2^63, so it fits the 64-bit integer, signed or not, that Redis clients keep it in. It is a number the server drew for the place the walk has reached, and the server remembers which place: up to `DISKDB_SCAN_CURSORS` cursors (10,000 by default), of which a walk in progress holds two, its current one and the one before, so that a call whose reply was lost can be sent again. A walk that reaches the end frees its cursors; an abandoned one keeps them until they are the least recently used when room is needed. **A cursor is only good on the server process that issued it.** After a restart, on another server (a replica, once there are replicas: a walk has to stay on the server it started on), after its walk has finished, or once it has been forgotten, a cursor gets `ERR invalid cursor: the server does not know this cursor (...); start again from cursor 0`; the server never restarts a walk silently and never skips ahead. A cursor that is not a number is `ERR invalid cursor`. `MATCH`, `TYPE` and `COUNT` may change from one call of a walk to the next.
  - **Cost.** A call reads the records of the `COUNT` keys it looks at through a RocksDB iterator of its own, which sees the database as of one moment. It takes none of the server's locks, so it neither waits for a transaction nor keeps one or any other command waiting, and it steps over the elements of large collections with one seek. In a release build on an Apple Silicon laptop, on a database of 1.2 million keys: a call with `COUNT 10` took 0.05 to 0.07 ms, a call with `COUNT 10000` 0.85 ms when no key matched and 1.6 ms when it returned 10,000 keys, and a whole walk with `redis-py`'s `scan_iter(count=10000)` 0.9 seconds. While one client looped over `SCAN` with a pattern that matches nothing, the `PING` of another client took 0.05 to 0.08 ms at the median and 0.2 to 0.8 ms at the 99th percentile, against 0.11 ms and 0.5 ms on the idle server.
  - **`KEYS pattern`** is one walk over every key that can match (every key of the database, unless the pattern begins with literal text), as of one moment, without a lock: 95 ms on the same 1.2 million keys for a pattern that matched nothing, 7 ms for `key:0000*` (10,000 keys under that prefix). The keys come in ascending order. A pattern that matches more than `DISKDB_KEYS_LIMIT` keys (1,000,000 by default), or more than 256 MiB of key names, is refused with `ERR KEYS would return more than ...`: walk those with `SCAN`. Use `KEYS` at a prompt, and `SCAN` in a program.
  - **Inside `MULTI`** both are refused when they are sent (`ERR Command not allowed inside a transaction`) and the transaction is discarded: a walk reads the database as it is on disk, which is not what the commands queued before it will have made of it. Redis allows `SCAN` there.
  - **Clients.** Tested with `redis-py` 8.2.1 (`scan()`, `scan_iter(match=, count=, _type=)`, `keys()`) and `redis-cli` 8.0.2 (`--scan`, `--scan --pattern 'user:*'`), in both storage formats.
- **`HSCAN key cursor [MATCH pattern] [COUNT n]`**, **`SSCAN key cursor [MATCH pattern] [COUNT n]`** and **`ZSCAN key cursor [MATCH pattern] [COUNT n]`** read a hash, set or sorted set a part at a time. Start with the cursor `0`; each reply carries the cursor for the next call, and the cursor `0` in a reply means the walk is finished.
  - **Reply.** A two-element array, as in Redis: the next cursor as a string, then an array of the elements. `HSCAN` returns fields and values alternating, `SSCAN` members, `ZSCAN` members and scores alternating, the score printed as `ZSCORE` prints it. A key that does not exist gives the cursor `0` and an empty array; a key of another type is a `WRONGTYPE` error. In the line protocol the cursor is the first line and each item follows on a line of its own; when there are no items the second line is `(empty array)`.
  - **Order and `COUNT`.** Elements come in ascending byte order of the field or member (for `ZSCAN` too: not in score order). A call returns exactly `COUNT` elements (default 10, from 1 to 10000; anything else is `Protocol error: Invalid count`) unless fewer remain, and the call that returns the last element replies with the cursor `0`, so no empty call follows.
  - **`MATCH pattern`** returns only the elements whose field or member matches a glob pattern, by the same rules as for `SCAN`. The call walks over the same `COUNT` elements and replies with the same cursor as without the pattern, and returns those of them that match: as in Redis, `COUNT` is then the number of elements a call looks at, and a call can return fewer, also none, before the walk is over. A pattern does not narrow what is read: a walk with one reads the whole collection.
  - **No other option** is taken (`NOVALUES`, `NOSCORES`). A call with one is refused with an error that names the option (`Protocol error: HSCAN does not support the NOVALUES option; only MATCH and COUNT are supported`); it is never ignored, because a client that asked for it would otherwise get a reply in a shape it does not expect.
  - **Cursors.** The server keeps no state for a walk. A cursor other than `0` is a decimal number that names the last element returned: the number whose bytes are `01` followed by the bytes of that field or member (after the member `bob` it is `23228258`, which is `0x01626f62`). A call returns the elements strictly after that member. A cursor therefore stays valid for as long as you keep it, across restarts and in both storage formats; used with another key it means the same place in that key's collection, and after the key was deleted and created again the walk simply continues in the new collection (or gets `WRONGTYPE` if the type changed). Anything that is not `0` or such a number, in its plain decimal form, is `Protocol error: Invalid cursor`. The cursor and `COUNT` are checked before the key is looked at.
  - **While the collection changes.** An element that is in the collection from the first call of a walk to the last is returned exactly once. One that is added or removed during the walk is returned once or not at all. Nothing is returned twice, and every walk ends. A value or score is the one stored when its element is reached.
  - **Cursor size.** The number grows with the member it names, about 2.4 digits per byte. It fits in an unsigned 64-bit integer only when that member is at most 7 bytes long. Clients that treat the cursor as text, or as an integer of any size as `redis-py` does, are not affected; a client that parses it into a 64-bit integer fails on a longer member. Tested with `redis-py` 8.2.1: `hscan()`, `sscan()`, `zscan()` and the iterators `hscan_iter()`, `sscan_iter()` and `zscan_iter()` work in both storage formats, with and without `match=`; `no_values=True` is refused. A call never ends on a field or member longer than 1024 bytes: it returns more than `COUNT` elements, up to the next one that is short enough or to the end. A cursor is therefore at most 2467 digits long.
  - **Cost.** In storage format 2, a call on a collection stored per element reads only the `COUNT` elements it returns and one more, whatever the size of the collection. In storage format 1, and for a small format-2 collection stored in one record, every call reads the whole collection to find its `COUNT` elements, so a full walk of a large format-1 collection costs far more than one `HGETALL`, `SMEMBERS` or `ZRANGE` (measured: 5 to 15 seconds against 5 to 27 milliseconds for 100,000 elements with `COUNT 100`, where format 2 takes 13 to 19 milliseconds for the same walk); there the commands bound the size of a reply, not the work, and a large `COUNT` is the better choice.
- **Commands added for Redis clients**, in both storage formats, in RESP and the line protocol, and inside `MULTI`. Their replies and error texts are those of Redis 8 unless a line here says otherwise.
  - **`GETRANGE key start end`** is the part of a string from byte `start` to byte `end`, both inclusive; negative numbers count from the end, and a missing key is the empty string. The positions count bytes. Because a DiskDB reply is text, a range that begins or ends inside a multi-byte UTF-8 character is refused with `ERR the range begins or ends inside a multi-byte UTF-8 character`, where Redis sends the bytes.
  - **`LINDEX key index`** is the element at an index (`0` the first, `-1` the last), or nil. **`LTRIM key start stop`** keeps the elements from `start` to `stop` and removes the others; a list left with no element is deleted, with its expiry time. On a format-2 list stored per element both read and write only the elements they return or remove.
  - **`HINCRBY key field increment`** adds to the integer in a hash field and replies with the new value; a missing hash or field counts as 0. `ERR hash value is not an integer` when the field holds anything else (by the rule under "Integers" above), `ERR increment or decrement would overflow` when the sum leaves the signed 64-bit range; nothing is written in either case. There is no `HINCRBYFLOAT`. **`HKEYS key`** and **`HVALS key`** are the fields and the values of a hash, in ascending byte order of the field, the order `HGETALL` uses (Redis promises no order).
  - **`ZINCRBY key increment member`** adds to a member's score and replies with the new score, printed as `ZSCORE` prints it; a missing sorted set or member counts as 0. An increment that is not a number is `ERR value is not a valid float`, and `inf` added to `-inf` is `ERR resulting score is not a number (NaN)`.
  - **`ZRANGEBYSCORE key min max [WITHSCORES] [LIMIT offset count]`** returns the members with a score from `min` to `max`, lowest score first, and **`ZREVRANGEBYSCORE key max min [WITHSCORES] [LIMIT offset count]`** the same members highest first. An end is a number, `-inf` or `+inf`, and `(` before it excludes the score itself (`(5`). `LIMIT` skips `offset` of the members selected and returns at most `count`; a negative count means all that are left, and a negative offset selects nothing. Anything else as an end is `ERR min or max is not a float`. **`ZCOUNT key min max`** is how many members such a range holds. On a format-2 sorted set stored per element these seek to the first score of the range and read only what they return (`ZCOUNT`: what it counts).
  - **`ZREVRANGE key start stop [WITHSCORES]`** is `ZRANGE` counted from the highest score. `ZRANGE key start stop REV` is the same command and is counted as `zrevrange` in the statistics; the other options `ZRANGE` has in Redis (`BYSCORE`, `BYLEX`, `LIMIT`) are errors.
  - **`ZRANK key member`** is the member's position counted from the lowest score, `0` for the first, or nil. Its cost grows with the rank: it walks the members before it (in Redis it is logarithmic). There is no `WITHSCORE` option and no `ZREVRANK`.
  - **`XREVRANGE key end start [COUNT n]`** is `XRANGE` from the greatest ID down. Note that the greater bound comes first; with the bounds the other way round the reply is empty.
  - **`UNLINK key [key ...]`** is `DEL` under another name. Redis frees the memory of an unlinked value in the background; DiskDB has no such work to put off, so `UNLINK` deletes before it replies, exactly as `DEL` does, and counts a key named twice once. It is counted as `unlink` in the statistics.
  - **Expiry.** `HINCRBY`, `ZINCRBY` and `LTRIM` keep the expiry time of the key they write, as every write to a live value does.
- **`DEL`** counts each key once: `DEL a a` replies `1` when `a` existed. **`EXISTS`** counts every mention, as in Redis: `EXISTS a a` replies `2`.
- **`ZADD`** refuses a NaN score with `ERR value is not a valid float` and adds nothing. `inf` and `-inf` are accepted. A sorted set in a format-1 database that already holds a NaN score, stored by an earlier version through the embedded API, stays readable; the score prints as `NaN`. A format-2 database cannot hold one.
- **Expiry** has a section of its own: [Key expiry](#key-expiry). So have **transactions**: [Transactions](#transactions).
- Using a command on a key of another type returns a `WRONGTYPE` error, as in Redis.

Not implemented: `RANDOMKEY`, `RENAME`, set algebra (`SINTER`, `SUNION`, `SDIFF`), `HINCRBYFLOAT`, `INCRBYFLOAT`, `ZREVRANK`, pub/sub, Lua scripting (`EVAL`, `EVALSHA`; see [Redis clients](#redis-clients) for what that means for locks), ACL users, multiple databases, replication and clustering.

### Key expiry

A key of any type can be given a time at which it expires. From that millisecond on the key does not exist for any command: reads answer as for a missing key, `EXISTS`, `TYPE`, `DBSIZE` and `MGET` do not see it, and a write starts a new value. Expiry needs storage format 2, the default; see the end of this section for a format-1 database.

| Command | What it does | Reply |
|---|---|---|
| `EXPIRE key seconds [NX \| XX \| GT \| LT]`, `PEXPIRE key milliseconds [...]` | Sets the time to live, counted from now | `1` if it was set, `0` if the key does not exist or the condition did not hold |
| `EXPIREAT key unix-seconds [...]`, `PEXPIREAT key unix-milliseconds [...]` | Sets the time of expiry | the same |
| `TTL key`, `PTTL key` | The time left, in seconds (rounded to the nearest) or milliseconds | `-2` if the key does not exist, `-1` if it has no expiry time |
| `EXPIRETIME key`, `PEXPIRETIME key` | The time of expiry, in Unix seconds or milliseconds | `-2` and `-1` as above |
| `PERSIST key` | Removes the expiry time | `1` if there was one |
| `SET key value EX seconds \| PX milliseconds \| EXAT unix-seconds \| PXAT unix-milliseconds \| KEEPTTL` | Sets the value and its expiry time in one write; combines with `NX`, `XX` and `GET`. RESP only | as `SET` |
| `SETEX key seconds value`, `PSETEX key milliseconds value` | The same as `SET` with `EX` or `PX` | `OK` |
| `GETEX key [EX seconds \| PX milliseconds \| EXAT unix-seconds \| PXAT unix-milliseconds \| PERSIST]` | Reads a string and sets or removes its expiry time; without an option it is `GET` | the value, or nil |
| `GETDEL key` | Reads a string and deletes it | the value, or nil |

The rules are those of Redis 8, error texts included:

- **Conditions.** `NX` sets the time only if the key has none, `XX` only if it has one, `GT` only if the new time is later than the current one, `LT` only if it is earlier. A key without an expiry time counts as living for ever: `GT` never holds for it and `LT` always does. `XX` may be combined with `GT` or `LT`; `NX` with any other, or `GT` with `LT`, is an error.
- **A time that has passed deletes the key at once.** `EXPIRE key 0`, a negative time to live, and `EXPIREAT` with a time in the past delete the key and reply `1`. `SET` and `GETEX` with an `EXAT` or `PXAT` in the past reply as usual and leave no key.
- **Which writes keep the time.** `SET` without `KEEPTTL`, `SETEX`, `PSETEX`, `MSET` and `Storage::set` replace the value and its expiry time. Every other write to a live value keeps it: `APPEND`, `INCR`, a push or pop, `SADD`, `HSET`, `ZADD`, `XADD`, `JSON.SET` and the rest change the value and leave the time alone, also when a collection grows from one record into one record per element. A key that is deleted, or emptied by `LPOP`, `SREM`, `HDEL` or `ZREM`, and then created again starts without one.
- **Times that cannot be used** are errors and change nothing: a time to live of zero or less in `SET`, `SETEX`, `PSETEX` and `GETEX` is `ERR invalid expire time in 'set' command` (with the command's name), and so is, in every command, a time that does not fit in a signed 64-bit count of milliseconds. A time that is not an integer is `ERR value is not an integer or out of range`.
- **In the line protocol** all of these work except the options of `SET`, where everything after the key is the value; use `SETEX` or `PSETEX`, or `SET` followed by `EXPIRE`.

**How expired keys are removed.** Expiry is exact for readers and lazy on disk. Every command compares a key's expiry time with the clock, so a key is gone at its millisecond whether or not anything has removed it. The record, and for a large collection its elements, is removed in one of two ways: by the next write command that names the key, or by the sweeper, a background task that walks the keys of the database in order, `DISKDB_EXPIRE_SWEEP_BUDGET` keys every `DISKDB_EXPIRE_SWEEP_INTERVAL_MS` milliseconds (1,000 keys every 100 ms by default), and deletes those that have expired, each under the same per-key lock and in the same single write as a `DEL`. There is no index of expiry times: the sweeper reads every key's header in turn, so the space of an expired key is given back within one walk, about `keys / 10,000` seconds with the defaults, not at the moment it expires. While no key has an expiry time the sweeper reads nothing: after one walk that found none it rests until a command stores one. `DBSIZE`, backups and `diskdb check` are not disturbed by records that have expired and are still stored: `DBSIZE` does not count them, a backup carries them and the database opened from it hides them the same way, and `diskdb check` reports them as sound.

**The clock.** Expiry times are absolute Unix times in milliseconds, compared with the system clock of the machine. They survive a restart, a `kill -9` (as any write does under the [sync mode](#durability) in use), a backup and a copy of the database to another machine. If the system clock is set forward, keys expire early for readers, and come back if it is set right again before they are removed; if it is set back, they live longer. Since deleting is not undone by correcting the clock, the sweeper checks each run against a monotonic clock: when the system clock is more than `DISKDB_EXPIRE_CLOCK_JUMP_MS` (10 seconds) ahead of the time that really passed since its last run, it removes nothing, logs `The system clock jumped forward by ...` at error level once, and counts the run in `expire_sweep_skipped_clock_jumps`. It sweeps again when the clock is back, or when the jump has lasted `DISKDB_EXPIRE_CLOCK_HOLD_SECS` (5 minutes), which it then takes for the right time, with a warning in the log. A machine or virtual machine that was suspended looks the same to the guard, because the monotonic clock stands still meanwhile: after it resumes, the sweeper waits out the hold time before it removes anything, and logs the same error. The guard covers the sweeper only, and only a running server: a write command that finds an expired key removes it whatever the clock did, and a server started while the clock is wrong has nothing to compare it with. Keep the clock of a machine that holds keys with a time to live synchronised.

**Observability.** `INFO expiry` and the metrics endpoint report the sweeper's settings and counters (see [Observability](#observability)). `expired_keys` counts the keys the sweeper removed; a key removed by a write command that found it expired is not counted, which differs from Redis.

**The storage format record.** The first write that stores an expiry time also changes the database's record from `(2, 2)` to `(3, 2)`, in the same atomic write, and the server logs it once. Nothing else about the database changes, and it is never changed back. The record says that the database may hold expiry times; the layout of every record is that of format 2, in which the expiry field existed from the start. What this means for going back to version 3.0.0: that version opens a database marked `(3, 2)` and honours the expiry times when reading (it hides expired keys and keeps the time on writes), but it has no expiry commands and no sweeper, so expired keys stay on disk, and its `diskdb migrate` refuses the database as written by a newer version. A database in which no expiry time was ever stored is byte for byte what 3.0.0 writes.

**Format 1 has no expiry.** In a format-1 database `EXPIRE`, `PEXPIRE`, `EXPIREAT`, `PEXPIREAT`, `SETEX`, `PSETEX`, and `SET` and `GETEX` with an option that sets a time, are refused with `ERR EXPIRE is not supported by this database: key expiry needs storage format 2 and this database is in storage format 1 (`diskdb migrate --to 2` converts it)`, and nothing is written. The commands that cannot store a time work: `TTL` and its siblings answer `-1` or `-2`, `PERSIST` answers `0`, `GETEX` without an option or with `PERSIST` is `GET`, `SET ... KEEPTTL` is `SET`, and `GETDEL` works. `diskdb migrate --to 1` refuses a format-2 database while a live key has an expiry time, and names the keys; keys that have already expired are not carried over.

**Embedded use.** `Database` has `set_with_ttl`, `expire`, `expire_at`, `ttl` and `persist`, and every command is available through `execute`. Reads hide expired keys as in the server. A `Database` that serves no network clients has no sweeper of its own: call `db.sweep_expired(budget)` from a task of yours as often as suits the program, or start `diskdb::sweeper::Sweeper` on `db.executor()`. A server made from the handle (`db.server(config)`) starts the sweeper with the server.

### Transactions

`MULTI` starts a transaction on a connection. Every command sent after it is checked and kept, and answered `+QUEUED`; `EXEC` then runs them all and replies with an array that holds the reply of each, in order. `DISCARD` drops the queue instead. Transactions need storage format 2, the default; see the end of this section for a format-1 database.

```
MULTI                      +OK
DECRBY stock 1             +QUEUED
RPUSH orders order-17      +QUEUED
EXEC                       *2  :4  :1
```

What `EXEC` guarantees:

- **All or nothing on disk.** Everything the commands write goes to RocksDB as one write batch. After a crash, `kill -9` or power failure, either all of it is there or none of it, under the same [sync mode](#durability) rules as a single command: with `DISKDB_SYNC=always`, a transaction whose `EXEC` was answered is on disk.
- **Nothing runs in between.** While `EXEC` runs, no other command of any connection runs, and the expiry sweeper waits. No client sees a transaction half done.
- **Each command sees the ones before it.** A command in a transaction replies exactly what it would reply if it were sent alone at that point, for every type and for collections on either side of the size at which they are stored one record per entry.
- **One moment in time.** The clock is read once per `EXEC`: every command of the transaction sees the same time, so a key cannot expire half-way through.

Errors:

- **A command that cannot be queued**, because it is unknown, has the wrong number of arguments, has an argument that cannot be read (`SET k v EX soon`), or is not allowed in a transaction, is answered with its error at once, and the following `EXEC` runs nothing and replies `-EXECABORT Transaction discarded because of previous errors.`
- **A command that fails while it runs**, such as `LPUSH` on a string (`WRONGTYPE`) or `INCR` on text, has its error as its element of the array. It wrote nothing, and the other commands are applied. There is no rollback, as in Redis.
- **A storage error** (an I/O error, a record that cannot be decoded) fails the whole `EXEC` with an error reply, and nothing is written. `transactions_failed` counts these.
- `MULTI` inside `MULTI` is `ERR MULTI calls can not be nested`; `EXEC` or `DISCARD` without `MULTI` is `ERR EXEC without MULTI` or `ERR DISCARD without MULTI`.

**`WATCH key [key ...]`** makes the next transaction of the connection conditional: if any watched key is written between the `WATCH` and the `EXEC`, by any connection (this one included), by a transaction, or by expiring, `EXEC` runs nothing and replies with a nil array (`*-1`), and the client reads again and retries. That is the way to change a value according to what it was. `EXEC`, `DISCARD`, `UNWATCH` and the end of the connection forget the watched keys. `WATCH` after `MULTI` is `ERR WATCH inside MULTI is not allowed`.

- **What counts as a write** is a write command that names the key and does not reply with an error, whether or not it changed anything: `DEL` of a key that does not exist, `SADD` of a member that is there, and `EXPIRE ... NX` whose condition did not hold all make a watching transaction retry. A command that replied with an error does not.
- **Expiry counts.** A watched key that existed when it was watched and has expired by the time of `EXEC` makes it run nothing, whether or not the sweeper has removed the record. A key that had already expired when it was watched has not changed by staying expired.
- **Writes through the `Storage` trait** of an embedding program (`storage.set(...)`) are not seen by `WATCH`, and do not wait for a running `EXEC`. Writes through `Database` and `CommandExecutor` are and do.

**What may be queued.** Every data command, `PING`, `ECHO`, `INFO`, `DBSIZE`, `SLOWLOG`, `SELECT`, `CLIENT`, `COMMAND` and `UNWATCH` (which does nothing there). Refused when sent after `MULTI`, with `ERR Command not allowed inside a transaction`, and the transaction is then discarded by `EXEC`: `BACKUP`, `AUTH`, `HELLO`, `SCAN` and `KEYS` (`HSCAN`, `SSCAN` and `ZSCAN` may be queued). `QUIT` is not queued: it closes the connection, and the queue is dropped. So is the queue of a connection that closes or is cut off before `EXEC`: nothing of it runs.

**Limits.** A connection may queue `DISKDB_MAX_TRANSACTION_COMMANDS` commands (65,536 by default) that together hold at most `DISKDB_MAX_REQUEST_BYTES` (64 MiB). The command that goes over is refused with `ERR the transaction is too large: ...` and the transaction is discarded. The queue and what the transaction writes are held in memory until `EXEC` has finished.

**`EXEC` blocks every other command while it runs**, on all connections, for as long as its commands take; an `EXEC` that is waiting to start also holds back commands that arrive after it, until the commands already running have finished and it has run. A transaction of a few commands costs what the commands cost. A transaction of a hundred thousand commands, or one that reads a very large collection, stalls every client for that long: keep transactions short. Outside `EXEC` commands run concurrently as before; the cost of the shared lock they now take was not measurable in a pipelined `GET`/`SET` benchmark (see [Performance](#performance)). `BACKUP` and `DBSIZE` outside a transaction do not wait for a running `EXEC` and are not held back by one waiting; each reads one consistent state of the database, from before or after the transaction, never half of it. An external review measured it on a 2-core Linux machine: a transaction of 20 `LRANGE key 0 -1` reads of a 50,000-entry list stalled another client for up to 264 ms, where the same 20 reads sent without `MULTI` delayed it by at most 24 ms. The default of `DISKDB_MAX_TRANSACTION_COMMANDS` bounds the number of commands in one transaction, not what each of them costs.

**In the line protocol** the five commands work as well. `EXEC` prints the replies one after the other, each as it would be printed alone, so a reply of several lines is not delimited; `(empty array)` for an empty transaction and `(nil)` when a watched key was written. Use RESP when the replies must be told apart.

**Observability.** `INFO transactions` and the metrics endpoint count transactions that ran, were aborted by `WATCH`, were discarded, or failed (see [Observability](#observability)). `MULTI`, `EXEC`, `DISCARD`, `WATCH` and `UNWATCH` have `cmdstat_` lines, and the commands of a transaction are counted as themselves when `EXEC` runs them. An `EXEC` that takes longer than the slow-log threshold is in the [slow log](#slow-log) as `EXEC`; its commands are not listed.

**How long `EXEC` kept everyone waiting** is measured for each one, from the moment it has the exclusive lock until it gives it up (the wait to get the lock is not part of it; that is in the command's own time). `INFO transactions` has `exec_lock_holds` (how many times the lock was taken, an `EXEC` stopped by `WATCH` included), `exec_lock_hold_usec_total`, `exec_lock_hold_usec_max` (the longest since the server started) and `exec_lock_holds_slow` (holds of at least `DISKDB_SLOWLOG_MS`); the metrics endpoint has `diskdb_exec_lock_holds_total`, `diskdb_exec_lock_hold_seconds_total`, `diskdb_exec_lock_hold_max_seconds` and `diskdb_exec_lock_holds_slow_total`. Each slow hold is also written to the log at warning level, with the number of commands it ran:

```
WARN diskdb::metrics] EXEC held the exclusive lock for 212.480 ms while it ran 20 command(s): no other command ran meanwhile (DISKDB_SLOWLOG_MS=10)
```

With `DISKDB_SLOWLOG_MS=0` nothing is counted as slow or logged; the other three numbers are kept. A rising `exec_lock_holds_slow`, or an `exec_lock_hold_usec_max` near the latency the clients can tolerate, means some client sends transactions that are too long: shorten them, or lower `DISKDB_MAX_TRANSACTION_COMMANDS`.

**Embedded use.** A transaction belongs to a connection, so `Database::execute(Request::Multi)` is an error. An embedding program calls `db.executor().transaction(requests, watch)`, which runs the requests under the same guarantees and returns `TransactionOutcome::Executed(replies)` or `Aborted`; `executor.watch(&mut watch, &keys)` builds the watch.

**Format 1 has no transactions.** A format-1 database stores a whole collection as one value, and its writes cannot be collected into one atomic batch without rewriting it. `MULTI` and `WATCH` are refused there with `ERR transactions are not supported by this database: MULTI and WATCH need storage format 2 and this database is in storage format 1 (`diskdb migrate --to 2` converts it)`; the connection is not put into a transaction, so the commands a client sends next run one by one and its `EXEC` is `ERR EXEC without MULTI`.

## Observability

Three things show what the server is doing: the `INFO` command, the slow log, and an optional metrics endpoint for Prometheus. All three read the same counters, which both servers and an embedded `Database` keep for every command. Counting costs two clock reads, a short summary of the arguments for the slow log and a few atomic additions per command, with no lock; see [Performance](#performance) for the measured cost.

### INFO

`INFO` replies with one bulk string of `# Section` titles and `name:value` lines that end in `\r\n`, as Redis does, so `redis-cli info` and `redis-py`'s `info()` read it. `INFO <section>` (in any letter case) replies with that section only; `all`, `default` and `everything` mean every section, `keyspace` is the storage section, and a name that is no section gets an empty reply.

| Section | What it holds |
|---|---|
| `server` | `server:diskdb`, `version`, `os`, `process_id`, `uptime_in_seconds`, `uptime_in_days`, `engine`, `storage_format`, `sync_mode`, `tcp_port`, `bind_address`, `unix_socket`, `tls`, `metrics_port` (0 when there is none) |
| `clients` | `connected_clients`, `maxclients` (`DISKDB_MAX_CONNECTIONS`), `rejected_connections` (closed on accept at the limit), `auth_timeout_connections` (closed for not authenticating within `DISKDB_AUTH_TIMEOUT`), `rejected_http_requests` (closed for [sending HTTP](#http-requests-are-refused)) |
| `memory` | `used_memory_rss` and `used_memory_rss_human`: the resident memory of the process, on Linux and macOS (0 elsewhere). It includes the RocksDB block cache and memtables |
| `persistence` | `sync_mode`; with `everysec`, `wal_last_sync_time` (Unix seconds), `wal_seconds_since_last_sync`, `wal_unsynced_writes` (1 when a write is waiting for the next sync), `wal_syncs`, `wal_sync_failures`; `last_backup_status` (`none`, `ok` or `failed`), `last_backup_time`, `backup_in_progress`, `backups_completed`, `backups_failed` |
| `stats` | `total_connections_received`, `total_commands_processed`, `total_error_replies`, `rejected_connections`, `instantaneous_ops_per_sec`, `latency_p50_usec`, `latency_p99_usec`, `latency_p999_usec`, `slowlog_threshold_ms`, `slowlog_len`, `slow_commands`, `expired_keys` |
| `expiry` | `expire_sweeper` (`on` or `off`), `expire_sweep_interval_ms`, `expire_sweep_budget`, `expired_keys`, `expire_sweep_runs`, `expire_sweep_keys_scanned`, `expire_sweep_passes` (walks that reached the last key), `expire_sweep_skipped_clock_jumps`, `expire_sweep_errors`, `keys_with_expiry_at_last_pass` |
| `transactions` | `transactions_executed` (`EXEC` that ran its commands), `transaction_commands_executed` (the commands they ran), `transactions_aborted_by_watch` (`EXEC` that ran nothing because a watched key was written), `transactions_discarded_by_errors` (`EXEC` answered `EXECABORT`), `transactions_discarded` (`DISCARD`, or a connection that ended inside `MULTI`), `transactions_failed` (`EXEC` that failed on a storage error, nothing written), `watched_keys` and `watching_clients` (now), `exec_lock_holds`, `exec_lock_hold_usec_total`, `exec_lock_hold_usec_max` and `exec_lock_holds_slow` (how often and how long `EXEC` held the lock that stops every other command; see [Transactions](#transactions)) |
| `commandstats` | One `cmdstat_<command>:calls=...,usec=...,usec_per_call=...,rejected_calls=0,failed_calls=...` line for every command called at least once |
| `storage` | `engine`, then what RocksDB reports about itself: `rocksdb_estimated_keys`, `rocksdb_live_data_bytes`, `rocksdb_sst_files_bytes`, `rocksdb_live_sst_files_bytes`, `rocksdb_memtable_bytes`, `rocksdb_block_cache_bytes`, `rocksdb_pending_compaction_bytes`, `rocksdb_running_compactions`, `rocksdb_running_flushes`, `rocksdb_level0_files`, `rocksdb_write_stopped`, `rocksdb_delayed_write_rate`, `rocksdb_background_errors` |

How to read some of them:

- **Times are measured in the executor**, from the moment a parsed command is handed over until its reply is ready. That includes waiting for another command on the same key and for the disk, and excludes reading the request from the socket and writing the reply. Under many concurrent writers `usec_per_call` therefore shows queueing, not only work.
- **The latency percentiles** cover every command since the server started and come from a histogram whose buckets double in width, so a percentile is the upper edge of its bucket: read `latency_p99_usec:512` as "99% took at most about half a millisecond".
- **`instantaneous_ops_per_sec`** is the average rate since the previous time it was read (by `INFO` or a scrape), over at least 0.9 seconds.
- **`failed_calls`** counts commands that replied with an error (`WRONGTYPE`, a value that is not an integer). A request that never became a command (an unknown command, a wrong number of arguments, a refused request before `AUTH`) is counted only in `total_error_replies`. Requests the line protocol answers with `ERROR:` are counted the same way.
- **`AUTH`, `HELLO` and `QUIT`** are counted in `commandstats` but not timed, so they are not in the latency percentiles. The forms of one command share a line: `SET` with options is `cmdstat_set`, `HSET` with several fields `cmdstat_hset`. `PING message` over RESP is counted as `echo`.
- **`rocksdb_estimated_keys`** counts records, and an estimate at that: in storage format 2 every entry of a large collection is a record. `DBSIZE` is the exact number of keys.
- **`rocksdb_write_stopped:1`** or a `rocksdb_delayed_write_rate` above 0 means RocksDB is holding writes back because compaction cannot keep up; a rising `rocksdb_pending_compaction_bytes` comes first. `rocksdb_background_errors` above 0 means a flush or compaction failed: check the disk and the log.
- **`expired_keys`** counts keys removed by the sweeper since the server started (see [Key expiry](#key-expiry)). **`keys_with_expiry_at_last_pass`** is the number of keys with an expiry time that the sweeper's last complete walk left in the database, `-1` before the first walk has finished; it is as old as that walk, and `INFO` never walks the keys to compute it. `expire_sweep_skipped_clock_jumps` above 0 means the system clock jumped forward and the sweeper waited; `expire_sweep_errors` above 0 means a sweep failed on a storage error, which the log names.
- With a password set, `INFO` and `SLOWLOG` need `AUTH` like any other command.

Counters start at zero when the process starts and are not stored.

### Slow log

A command that takes at least `DISKDB_SLOWLOG_MS` milliseconds (default 10; `0` turns the slow log off) is kept in memory in a ring of the 128 most recent slow commands, and written to the log at warning level:

```
WARN diskdb::metrics] Slow command: SADD huge member-0 member-1 ... (299994 more arguments) took 50.898 ms (DISKDB_SLOWLOG_MS=10)
```

- **`SLOWLOG GET [count]`** replies with the newest entries first, 10 unless a count is given; a negative count means all of them. Each entry is the six-element array of Redis: a number that rises by one with every slow command, the Unix time in seconds when the command started, its duration in microseconds, the command and its arguments, and two empty strings where Redis puts the client's address and name, which DiskDB does not record.
- **`SLOWLOG LEN`** is the number of entries held and **`SLOWLOG RESET`** removes them.
- **Arguments are shortened**: at most 8 are kept, each cut to 64 bytes with a note of how much was left out, so one entry is a few hundred bytes however large the command was. Keys and the start of values are in there; anyone who may read the slow log or the server log sees them.
- **Passwords are never recorded.** The arguments of `AUTH` and of `HELLO ... AUTH` are replaced before they reach the slow log or the log line.
- The duration is the one described under `INFO`. A slow entry usually means a large collection in storage format 1 (every change rewrites the whole value), a large `DBSIZE`, `SMEMBERS` or `HGETALL`, or a disk that stalled on a sync.

### Metrics endpoint

With `DISKDB_METRICS_PORT` set, the server answers `GET /metrics` on that port, on the address `DISKDB_BIND` names, in the Prometheus text format. Unset, which is the default, there is no endpoint.

```bash
DISKDB_METRICS_PORT=9121 ./target/release/diskdb
curl http://127.0.0.1:9121/metrics
```

```yaml
scrape_configs:
  - job_name: diskdb
    static_configs:
      - targets: ["127.0.0.1:9121"]
```

The samples are the numbers of `INFO` under names that start with `diskdb_`: `diskdb_command_calls_total{cmd="set"}`, `diskdb_command_seconds_total`, `diskdb_command_errors_total`, the histogram `diskdb_command_duration_seconds`, `diskdb_connected_clients`, `diskdb_connections_received_total`, `diskdb_connections_rejected_total`, `diskdb_commands_processed_total`, `diskdb_error_replies_total`, `diskdb_slow_commands_total`, `diskdb_process_resident_memory_bytes`, `diskdb_wal_last_sync_timestamp_seconds`, `diskdb_wal_unsynced_writes`, `diskdb_last_backup_timestamp_seconds`, `diskdb_last_backup_success`, the expiry sweeper's `diskdb_expire_sweeper_enabled`, `diskdb_expired_keys_total`, `diskdb_expire_sweep_runs_total`, `diskdb_expire_sweep_keys_scanned_total`, `diskdb_expire_sweep_passes_total`, `diskdb_expire_sweep_clock_skips_total`, `diskdb_expire_sweep_errors_total` and `diskdb_keys_with_expiry_at_last_pass`, the transaction counters `diskdb_transactions_executed_total`, `diskdb_transaction_commands_executed_total`, `diskdb_transactions_aborted_by_watch_total`, `diskdb_transactions_discarded_by_errors_total`, `diskdb_transactions_discarded_total`, `diskdb_transactions_failed_total`, `diskdb_watched_keys` and `diskdb_watching_clients`, `diskdb_exec_lock_holds_total`, `diskdb_exec_lock_hold_seconds_total`, `diskdb_exec_lock_hold_max_seconds`, `diskdb_exec_lock_holds_slow_total`, `diskdb_auth_timeout_connections_total`, `diskdb_rejected_http_requests_total`, one gauge per RocksDB number (`diskdb_rocksdb_pending_compaction_bytes`, ...), and `diskdb_info` with the version, storage format and sync mode as labels.

- **The endpoint asks for no password and does not use TLS**, even when the server does, because Prometheus has to be able to scrape it. It serves numbers and command names only: no key, value, field or member, no slow-log entry, no password and no path. What it does show to anyone who can reach the port is how busy the server is, which commands are used, how much data there is and the version. With `DISKDB_BIND=0.0.0.0` the endpoint is on every interface too: keep the port behind a firewall, or leave the endpoint off.
- It speaks only as much HTTP as a scrape needs: `GET` and `HEAD` of `/metrics`, one request per connection, at most 16 connections at a time, a request of at most 8 KiB that must arrive within 5 seconds. Any other path is 404 and any other method 405.
- The Unix socket has no metrics endpoint; with `DISKDB_TCP=off` the endpoint is still served over TCP when the port is set.
- A program that embeds DiskDB reads the same numbers from `db.executor().metrics()`; `Metrics::prometheus` and `Metrics::info` give the texts.

Useful alerts: `diskdb_rocksdb_write_stopped == 1`, `diskdb_rocksdb_background_errors > 0`, `time() - diskdb_wal_last_sync_timestamp_seconds > 5` while `diskdb_wal_unsynced_writes == 1`, `diskdb_last_backup_success == 0`, `diskdb_connected_clients` close to `diskdb_max_clients`, a rising `rate(diskdb_slow_commands_total[5m])`, `increase(diskdb_exec_lock_holds_slow_total[5m]) > 0` (a transaction paused every client for longer than the slow-log threshold), `increase(diskdb_rejected_http_requests_total[5m]) > 0` (something sent HTTP to the database port), and `increase(diskdb_expire_sweep_clock_skips_total[5m]) > 0` or `increase(diskdb_expire_sweep_errors_total[5m]) > 0`.

## Protocol

The server speaks two protocols on every listener (TCP, TLS and Unix socket) and decides which one a request is in from its first byte:

- A request that starts with `*` is in the **Redis protocol (RESP2)** and is answered in RESP2.
- Any other request is a **line** and is answered in the line protocol's plain text.

The choice is made per request, so one connection may mix both, and each reply is in the protocol of its request. Use RESP from programs: arguments may contain any text and every reply says where it ends. Use lines when typing into `nc` or `telnet`, or from scripts with simple values.

### RESP2

A request is an array of bulk strings: the command name and its arguments, each with its length.

```
*3\r\n$3\r\nSET\r\n$8\r\ngreeting\r\n$11\r\nhello world\r\n
```

- **Arguments are taken exactly as sent.** They may be empty and may contain spaces, tabs, `\r`, `\n` and any other character. Command names are case-insensitive.
- **Arguments must be valid UTF-8**, because values are stored as text. A request with an argument that is not gets an error reply and is not executed; the connection stays usable.
- **Only arrays of bulk strings are accepted as requests.** Inline commands in the Redis sense are the line protocol described below. RESP3 is not supported.

Replies:

| Reply | Wire form |
|---|---|
| Success with no value | `+OK\r\n` |
| String | bulk string: `$5\r\nhello\r\n` |
| Missing key or field | null bulk string: `$-1\r\n` |
| Integer | `:42\r\n` |
| Array | `*2\r\n` followed by its two elements; the empty array is `*0\r\n` |
| Error | `-ERR message\r\n` |
| `PING` without a message, `TYPE` | simple string: `+PONG\r\n`, `+list\r\n` |

An error message that already starts with one of the codes `WRONGTYPE`, `NOAUTH`, `WRONGPASS`, `NOPROTO` or `ERR` keeps it; every other message is sent as `-ERR <message>`. An unknown command gets `-ERR unknown command '<name>'`. A command with the wrong number of arguments gets an error that starts with `-ERR Protocol error:` and names the command; the connection stays open.

Malformed framing closes the connection, because the server can no longer tell where the next request starts: a length that is not a number, a negative length (other than `*-1`), a missing `\r\n`, an array element that is not a bulk string, a nested array. The server replies `-ERR Protocol error: <reason>` first. `*0` and `*-1` are ignored without a reply.

Limits:

- **Request size.** One request, counting its length headers, may be at most `DISKDB_MAX_REQUEST_BYTES` (64 MiB by default) and have at most 1,048,576 arguments. A request that declares more is refused with a protocol error as soon as the offending length is read, and the connection is closed. `DISKDB_MAX_LINE_BYTES` does not apply to RESP requests.
- **Before authentication.** When the server has a [password](#authentication), a connection that has not authenticated may send requests of at most 10 arguments and 16 KiB (16,384 bytes). Larger ones are refused with `-ERR Protocol error: unauthenticated multibulk length` or `unauthenticated bulk length` and the connection is closed.
- **Memory.** The server allocates memory for the bytes it has received, not for the lengths a client declares.

### Line protocol

A request is a single line of whitespace-separated tokens ending in `\n` (or `\r\n`). Command names are case-insensitive. The line terminator is required: if the connection ends in the middle of a line, what was received is dropped and not executed, so a `SET` that was cut off cannot store part of its value.

```
COMMAND arg1 arg2 ...\n
```

Responses are plain text, one line each:

| Response | Wire form |
|---|---|
| Success with no value | `OK` |
| String | the value itself |
| Integer | the number in decimal |
| Missing key or field | `(nil)` |
| Empty array | `(empty array)` |
| Array | one item per line, with no count line |
| Error | `ERROR: <message>` |

Consequences of this format, none of which apply to RESP:

- **Whitespace is not preserved.** The value of `SET`, `APPEND`, `ECHO` and `JSON.SET` is the rest of the line re-joined with single spaces, so leading, trailing and repeated spaces are lost. Every other argument must be a single token with no spaces. There is no quoting: `SET k "a b"` stores the quotes as part of the value.
- **Values cannot contain newlines.** A value with a line break that was stored through RESP is printed as it is, so its reply spans several lines.
- **Replies are not self-describing.** A stored string `OK`, `(nil)` or `42` looks the same as a status, a missing key or an integer.
- **Arrays have no length prefix.** A client cannot tell where an array reply ends except by knowing the expected size or waiting for a timeout.
- **A line may be at most 1 MiB**, including the value it carries, unless `DISKDB_MAX_LINE_BYTES` is raised. Before a connection has [authenticated](#authentication) the limit is 16 KiB.
- **A line cannot start with `*`.** That byte marks a RESP request.
- **A line that is part of an HTTP request closes the connection.** See [HTTP requests are refused](#http-requests-are-refused).

## Clients

### Command-line client

[`cli/`](cli/) holds `diskdb-cli`, a terminal client in the manner of `redis-cli`: one command per invocation with an exit status, commands piped to standard input, or an interactive prompt with history, tab completion, built-in help for every command and a `(TX)` marker inside `MULTI`. It connects over TCP, TLS or the Unix socket, takes the password from a hidden prompt, a file or `DISKDB_CLI_PASSWORD`, prints replies for people, for scripts (`--raw`) or as JSON, and has helpers for a running server: `--stat`, `--latency`, `--info` and `--slowlog`. It is a separate crate that does not build the server or RocksDB:

```bash
cd cli && cargo build --release
./target/release/diskdb-cli                      # prompt on 127.0.0.1:6380
./target/release/diskdb-cli SET greeting "hello world"
./target/release/diskdb-cli --stat
```

All options, the quoting rules and examples are in [`cli/README.md`](cli/README.md). Its `--scan` helper lists keys with [`SCAN`](#commands), sending `--pattern` as `MATCH` and `--type` as `TYPE`. The released DiskDB 3.0.0 has no `SCAN`: against it `--scan` ends with status 1 and a message that says so; builds after 3.0.0 have it. The client carries the server's version number (a test in `cli/tests/version.rs` fails when the two `Cargo.toml` files differ).

### Desktop viewer

[`viewer/`](viewer/) holds DiskDB Viewer, a small desktop application (Tauri 2) for looking at the data in a server: keys grouped by namespace and loaded a page at a time with `SCAN`, search, and a paged view for every type, each open key in its own tab. It connects over TCP, TLS or the Unix socket, asks for the password each time and never stores it, and is read-only until editing is switched on; the commands it may send are a fixed list enforced in its Rust side. It is a separate project that does not build the server or RocksDB:

```bash
cd viewer && pnpm install --frozen-lockfile
cargo tauri dev -- -j 4      # run it
cargo tauri build -- -j 4    # build the application
```

Prerequisites, the security model and the limits are in [`viewer/README.md`](viewer/README.md). Listing keys needs a server with `SCAN`, which DiskDB has after 3.0.0; the search and the type filter are then done by the server (`MATCH`, `TYPE`). Against 3.0.0, which has no `SCAN`, the viewer says so and still opens a key by its exact name. The viewer carries the server's version number.

### Python

> **Do not run `pip install diskdb`.** That name on PyPI belongs to an unrelated project. Install the client from this repository instead.

```bash
pip install ./clients/python
```

The client needs Python 3.7 or later and has no dependencies. It talks RESP2 to the server, so keys and values are stored exactly as given, including spaces and line breaks, and replies that are lists (`lrange`, `smembers`, `hgetall`, `zrange`, `xrange`) are read without waiting for a timeout. Values are `str` and are sent as UTF-8.

```python
from diskdb import DiskDB

with DiskDB(host="localhost", port=6380) as db:
    # Strings and counters
    db.set("user:1000", "Ada")
    db.get("user:1000")                    # "Ada"
    db.set("note", "two  spaces\nand a line break")
    db.get("note")                         # "two  spaces\nand a line break"
    db.incr("visits")                      # 1

    # Lists
    db.rpush("jobs", "email", "invoice")   # 2
    db.lrange("jobs", 0, -1)               # ["email", "invoice"]
    db.lpop("jobs")                        # "email"
    db.llen("jobs")                        # 1

    # Sets
    db.sadd("tags", "rust", "db")          # 2
    db.sismember("tags", "rust")           # True
    db.scard("tags")                       # 2

    # Hashes
    db.hset("user:1001", "name", "Grace")
    db.hget("user:1001", "name")           # "Grace"
    db.hexists("user:1001", "name")        # True

    # Sorted sets
    db.zadd("scores", {"ada": 2500, "grace": 3200})
    db.zscore("scores", "grace")           # 3200.0
    db.zcard("scores")                     # 2

    # JSON documents (root path only)
    db.json_set("profile:ada", "$", {"city": "London", "langs": ["en"]})
    db.json_get("profile:ada", "$")["city"]       # "London"

    # Streams
    entry_id = db.xadd("events", {"action": "login"})   # e.g. "1798218743634-0"
    db.xlen("events")                      # 1

    # Keys
    db.type("scores")                      # "zset"
    db.exists("visits", "missing")         # 1
    db.delete("visits")                    # 1
```

Errors are raised as exceptions:

```python
from diskdb import DiskDB, DiskDBError, TypeMismatchError

db = DiskDB()
try:
    db.set("k", "text")
    db.lpush("k", "item")        # list command on a string key
except TypeMismatchError as e:
    print("wrong type:", e)
except DiskDBError as e:         # base class: connection and command errors
    print("diskdb error:", e)
```

To connect through the server's [Unix socket](#unix-socket) instead of TCP, pass its path: `DiskDB(unix_socket_path="/run/diskdb/diskdb.sock")`.

For a server with a [password](#authentication), pass it as `DiskDB(password="...")`. The client sends `AUTH` right after connecting, and again whenever it reconnects. A refused password raises `AuthenticationError`, as does any command on a connection that has not authenticated.

`db.pipeline()` exists for code organisation only. It sends each command immediately and does not batch them.

`db.xadd()` takes the fields as a dictionary or as a list of `(field, value)` tuples; the list form can name a field twice. Each entry `db.xrange()` returns is `{"id": ..., "fields": {...}, "pairs": [...]}`: `pairs` is the list of `(field, value)` tuples exactly as stored, and `fields` is the same as a dictionary, which keeps only the last value of a repeated field. (`pairs` is new; code that compared a whole entry with a two-key dictionary needs the third key.)

`db.xrange()` reads the reply as the server sends it, one `[id, [field, value, ...]]` array per entry, so nothing is guessed from what a field name or value looks like. Against a server from before that reply changed (see [Behaviour changes](#behaviour-changes)), which sends one flat list, the client still splits it by position: after an entry's ID, items are read in pairs as a field name and its value, and an item in a field-name position starts the next entry when it is an ID (`<ms>-<seq>`) greater than the current entry's ID. With such a server two cases are misread: a field whose name is itself an ID greater than its entry's ID, and streams with IDs that are not `<ms>-<seq>`. A client older than this one cannot read `xrange()` replies from this server: update the two together.

More examples are in [`clients/python/examples.py`](clients/python/examples.py).

### Go

[`clients/golang_adapter.go`](clients/golang_adapter.go) is a single-file client (`package diskdb`) that supports `NewClient`, `Set`, `Get` and `Close`. It uses the line protocol, so its values cannot contain spaces or line breaks. It is not published as a Go module; copy the file into your project. For other commands, write lines to the TCP connection directly:

```go
conn, err := net.Dial("tcp", "localhost:6380")
if err != nil {
    panic(err)
}
defer conn.Close()

reader := bufio.NewReader(conn)
fmt.Fprintf(conn, "SET visits 1000\n")
reply, _ := reader.ReadString('\n')   // "OK\n"
fmt.Fprintf(conn, "GET visits\n")
reply, _ = reader.ReadString('\n')    // "1000\n"
```

### Rust

The crate exposes `diskdb::OptimizedClient`, an async client with a connection pool and request pipelining, intended for use with the optimized server described under [Performance](#performance). It sends RESP2: `execute(Request)` and `execute_pipeline(Vec<Request>)` return each reply as a `Response`, including arrays with their items. It has no TLS, Unix socket or `AUTH` support. A Rust program can also skip the server altogether; see [Embedded use](#embedded-use).

### Redis clients

Clients written for Redis can connect, because the server speaks RESP2 and answers the commands they send while setting up a connection (`HELLO`, `AUTH`, `SELECT 0`, `CLIENT SETNAME`, `CLIENT SETINFO`, `COMMAND DOCS`). What was tested, on macOS against a release build:

- **`redis-cli` 8.0.2**, one command per invocation, commands piped to its standard input, and over the Unix socket (`-s`): `PING`, strings with spaces and line breaks, lists, sets, hashes, sorted sets, streams, `TYPE`, error replies, and a password given with `-a` or `--user default --pass`. `redis-cli -3` prints that `HELLO 3` failed and carries on in RESP2. `redis-cli -n 1` prints that `SELECT` failed.
- **`redis-py` 8.2.1** with `decode_responses=True`, over TCP and the Unix socket, with no password, with `password=` and with `username="default", password=`: the same command families, a non-transactional pipeline of 403 commands, `info()` and `info(section)`, `slowlog_get()`, `slowlog_len()` and `slowlog_reset()`, `xrange()`, `hset(mapping=...)` alone and in a pipeline, `hmget()`, `hlen()`, `mget()`, `mset()`, `setnx()`, `strlen()`, `dbsize()`, `set()` with `nx=`, `xx=` and `get=`, `lpop()` with a count on a missing key, and the mapping of `WRONGTYPE`, wrong-password and missing-password errors to its exception types. By default this version asks for RESP3, is refused, warns once and falls back to RESP2; pass `protocol=2` to avoid the warning. With `protocol=3` set explicitly it fails with the `NOPROTO` error.

No other client was tested. What does not work with them:

- **Commands DiskDB does not have**, which reply `-ERR unknown command`: among them `RANDOMKEY`, `RENAME` and pub/sub. `SCAN` and `KEYS` work: `redis-py`'s `scan_iter(match=..., count=..., _type=...)` and `keys()`, and `redis-cli --scan --pattern 'user:*'`, were run against a release build. `MULTI`/`EXEC` and `WATCH` work in a format-2 database: `redis-py`'s `pipeline()` (which uses `MULTI`/`EXEC` unless it is called with `transaction=False`), `pipeline().watch()` with `WatchError`, and `Redis.transaction(func, *keys)` were run against a debug build, as were `MULTI`/`EXEC` typed into `redis-cli`. In a format-1 database they are errors (see [Transactions](#transactions)).
- **Options DiskDB does not have**: `XADD` options such as `MAXLEN`, and `NOVALUES` and `NOSCORES` on `HSCAN` and `ZSCAN`, are errors. `SET` with `EX`, `PX`, `EXAT`, `PXAT` or `KEEPTTL` (`redis-py`'s `set(..., ex=10)`) works in a format-2 database and is an error that says why, with nothing set, in a format-1 database (see [Key expiry](#key-expiry)).
- **Lua scripting is out of scope**: `EVAL`, `EVALSHA` and `SCRIPT` reply `-ERR unknown command`, and there is no plan to add them. Whatever a client builds on scripts therefore does not work. The one most programs meet is **`redis-py`'s `Lock`** (`r.lock(name)`): it acquires the lock with `SET name token NX PX ms`, which works, and then fails in `release()`, `extend()` and `reacquire()`, which are scripts, so the lock stays until it times out. Take the lock with `SET` yourself and release it in a transaction that watches the key, which does what the release script does (delete the key only if it still holds your token), in a format-2 database:

  ```python
  token = uuid.uuid4().hex
  if r.set("lock:orders", token, nx=True, px=30_000):      # acquired, for at most 30 seconds
      try:
          ...                                              # the work the lock protects
      finally:
          def release(pipe):                               # called with "lock:orders" watched
              if pipe.get("lock:orders") == token:         # still ours?
                  pipe.multi()
                  pipe.delete("lock:orders")               # runs only if the key was not written since WATCH
          r.transaction(release, "lock:orders")
  ```

  If the lock expired and another client took it between the `GET` and the `EXEC`, the `EXEC` runs nothing, `redis-py` calls `release` again, the token no longer matches and the other client's lock is left alone. Always give the lock an expiry time (`PX`), so that a client that dies does not hold it for ever. `scripts/compat/redis_py_check.py` runs this recipe, and checks that `Lock.release()` fails, against a real server.
- **Binary values.** A value that is not valid UTF-8 is refused: see [Limitations](#limitations). `redis-cli --pipe` applies the commands it is given, but then waits for the reply to an `ECHO` of random bytes that DiskDB refuses, so it reports an error and exits only after its 30-second timeout.
- **JSON commands** go through `execute_command("JSON.SET", key, "$", text)`; RedisJSON client helpers were not tested, and only the root path works.

## Embedded use

A Rust program can open a database directly with `diskdb::Database` and run commands as function calls, with no server, socket or protocol in between. Add the crate as a dependency, together with Tokio.

```rust
use diskdb::protocol::Request;
use diskdb::Database;

#[tokio::main]
async fn main() -> diskdb::Result<()> {
    let db = Database::open("./data")?;

    // Typed methods for the common commands
    db.set("greeting", "hello world").await?;
    assert_eq!(db.get("greeting").await?, Some("hello world".to_string()));
    assert_eq!(db.incr("visits").await?, 1);
    db.rpush("queue", &["a", "b"]).await?;
    assert_eq!(db.lrange("queue", 0, -1).await?, ["a", "b"]);

    // Any command: as a client line, or as a Request value (no parsing)
    db.execute_str("ZADD scores 12.5 alice").await?;
    db.execute(Request::XLen { key: "events".to_string() }).await?;

    db.backup(Some("nightly")).await?;
    db.flush().await
}
```

[`examples/embedded.rs`](examples/embedded.rs) is a longer, runnable version: `cargo run --example embedded`.

- **Opening.** `Database::open(path)` uses the defaults (`everysec` sync mode, 64 MB block cache, backups in `<path>-backups`). `Database::open_with_options(path, &StorageOptions { .. })` sets the sync mode, cache size and backup directory. Both apply the [storage format version](#storage-format-version) check, as the server does at startup. A directory can be open only once at a time, in one process: a second `open` returns an error.
- **Commands.** The typed methods cover strings and counters (`get`, `set`, `incr`, `incr_by`, `append`), expiry (`set_with_ttl`, `expire`, `expire_at`, `ttl`, `persist`, and `sweep_expired`, which a program without a server calls to have expired keys removed; see [Key expiry](#key-expiry)), keys (`exists`, `del`, `key_type`), lists (`lpush`, `rpush`, `lpop`, `rpop`, `lpop_count`, `rpop_count`, `lrange`), sets (`sadd`, `smembers`, `sismember`), hashes (`hset`, `hget`, `hgetall`) and sorted sets (`zadd`, `zscore`, `zrange`). Every other command goes through `execute(Request)` or `execute_str("...")`, which return a `Response`. `execute_str` uses the server's parser and has its [whitespace rules](#protocol); the other methods take values as they are.
- **Errors.** Every method returns `diskdb::Result`. Whatever the server would answer with an `ERROR:` line is an `Err(DiskDBError)` here: text that does not parse, a key of the wrong type, a storage failure. An `Ok` never holds `Response::Error`. A missing key is not an error; it is `None`, `0`, `false` or an empty collection.
- **Runtime.** The methods are `async` and need a Tokio runtime, current-thread or multi-thread. From synchronous code, keep a runtime and drive each call with it:

  ```rust
  let runtime = tokio::runtime::Builder::new_current_thread().build()?;
  runtime.block_on(db.set("key", "value"))?;
  ```

- **Sharing.** A `Database` is `Send + Sync`, and cloning it is cheap. Clones refer to the same database, and read-modify-write commands such as `INCR` are atomic across all of them.
- **Closing.** The database closes when the last clone, and any server created from it, is dropped. In `everysec` mode the write-ahead log is synced one last time at that point, so completed writes are on disk. Memtables are not written to table files on drop (they are replayed from the log at the next open); `flush()` does both. With `SyncMode::No` nothing is synced on drop.

- **No authentication.** The [password](#authentication) applies to network connections. Embedded calls involve no connection and are never asked for it, whatever `Config::password` says; `AUTH` sent through `execute` returns an error. Whoever can call the handle has full access.

### Embedded and served at once

To also accept network clients on the same database, create the server from the handle:

```rust
let db = Database::open(&config.database_path)?;
let server = db.server(config)?;            // or db.optimized_server(config)?
tokio::spawn(async move { server.start().await });
db.incr("visits").await?;                   // atomic with INCRs from clients
```

The server made this way shares the handle's `CommandExecutor`, which holds the per-key locks that make commands like `INCR`, `LPUSH` and `HSET` atomic. Only the network settings of `config` are used; the storage settings were fixed when the database was opened.

`Server::new(config, storage)` and `OptimizedServer::new(config, storage)` each create an executor of their own. Two of those on one storage handle, or one of them next to a `Database` on the same storage, do not share locks, and concurrent updates to one key from the two sides can be lost. Use `db.server(config)`, or `Server::with_executor(config, executor)`, when more than one party works on a database.

### Embedded throughput

One task alternating a small `SET` and `GET` over 1,000 keys, default sync mode, release build, on the same Apple Silicon Mac and workload as the [Unix socket](#unix-socket) request/response figures (median of 9 runs of 40,000 commands):

| Access | Commands/s |
|---|---|
| Server over loopback TCP | 51K |
| Server over Unix socket | 90K |
| Embedded, `execute_str` (parsed text) | 700K |
| Embedded, `execute(Request)` | 710K |
| Embedded, typed `set` / `get` | 705K |

The difference is the socket round trip. Parsing is a small part of a command, so the three embedded entry points measure the same within run-to-run variation. These figures are for the default `everysec` mode, where a write does not wait for the disk. With `SyncMode::Always` every write does, and that wait dominates whichever way the command arrives. To measure on your own hardware:

```bash
cargo test --release --test embedded_bench -- --ignored --nocapture
```

## How it differs from Redis

| | Redis | DiskDB |
|---|---|---|
| Storage | In memory, optional persistence | On disk in RocksDB, always persisted |
| Dataset size | Bounded by RAM | Bounded by disk |
| Wire protocol | RESP2 and RESP3 | RESP2 and a line-based text protocol |
| Values | Binary-safe | UTF-8 text |
| Clients | Large ecosystem | Python, Go and Rust clients in this repository; Redis clients for the commands DiskDB has (see [Redis clients](#redis-clients)) |
| Commands | Hundreds | About 90 |
| Key expiry | Yes | Yes, in storage format 2 (see [Key expiry](#key-expiry)) |
| Transactions | Yes | `MULTI`/`EXEC`/`DISCARD`/`WATCH`/`UNWATCH`, in storage format 2 (see [Transactions](#transactions)) |
| Pub/sub, scripting | Yes | No |
| Replication and clustering | Yes | No, single node |
| Default port | 6379 | 6380, so both can run side by side |

Replies that differ for commands both have (compared with Redis 8.0.2):

- **Scores are printed without an exponent.** `ZSCORE`, `ZRANGE ... WITHSCORES` and `ZSCAN` print a score as plain decimal digits however large or small it is: `1e21` comes back as `1000000000000000000000` and `1.7976931348623157e308` as 309 digits, where Redis prints `1e+21` and `1.7976931348623157e+308`. Hexadecimal scores (`0x10`), which Redis accepts, are refused.
- **The commands added for Redis clients** (`GETRANGE`, `LINDEX`, `LTRIM`, `HINCRBY`, `HKEYS`, `HVALS`, `ZINCRBY`, `ZREVRANGE`, `ZRANGEBYSCORE`, `ZREVRANGEBYSCORE`, `ZCOUNT`, `ZRANK`, `XREVRANGE`, `UNLINK`) reply as Redis does, with its error texts, also for a wrong number of arguments. What differs: `GETRANGE` refuses a range that cuts a multi-byte character; `HKEYS` and `HVALS` are sorted by field; `ZRANK` has no `WITHSCORE` and costs time in proportion to the rank; `ZRANGE` has `REV` but not `BYSCORE`, `BYLEX` or `LIMIT`; `UNLINK` deletes before it replies; scores are printed as described above. See [Commands](#commands).
- **Error texts and argument-count errors are DiskDB's own** for the other commands. A wrong number of arguments, a value that is not an integer, a bad index or count are errors in both, but with different words (`Protocol error: ...`, `Value is not an integer`); only `WRONGTYPE`, `NOAUTH`, `WRONGPASS`, `NOPROTO`, the stream ID errors and the two errors quoted under [Commands](#commands) for `ZADD` and `LPOP`/`RPOP` have the Redis text. Match on the kind of error, not on its text.
- **`INFO`** has the format of Redis but its own sections and names (see [Observability](#observability)): a dashboard built for Redis finds `connected_clients`, `total_commands_processed`, `instantaneous_ops_per_sec`, `used_memory_rss` and the `cmdstat_` lines, and not `used_memory`, `keyspace_hits` or a `db0` line. `SLOWLOG GET` entries have empty strings for the client's address and name.
- **`DBSIZE`** counts the keys by walking them; in Redis it is a stored number.
- **`SET` options exist over RESP only.** `MSET` and `MGET` are as in Redis, except that there is no `MSETNX`.
- **Expiry.** The commands and their replies are those of Redis. What differs: `expired_keys` in `INFO` counts only keys the background sweeper removed; expired keys are found by walking all keys in order rather than by sampling keys that have a time to live, so the space of an expired key that nothing writes to is given back within one walk of the database; a write to a live value never changes its expiry time, also for the commands that have no equivalent in Redis; `EXPIRE` and its siblings have no effect in a format-1 database, where they are refused; and there are no keyspace notifications, `OBJECT`, `TOUCH`, `RENAME` or `COPY`.
- **Transactions.** Replies and error texts are those of Redis. What differs: `EXEC` stops every other command of every connection while it runs, where Redis, being single-threaded, never runs two commands at once anyway; a watched key counts as written when a write command named it without an error, also when the command changed nothing, so a transaction is retried in some cases where Redis would run it (never the other way round); a command whose arguments cannot be read (`SET k v EX soon`, `INCRBY k x`) is refused when it is queued and the transaction is discarded, where Redis queues it and reports the error from `EXEC` while the other commands run (Redis refuses only unknown commands and wrong argument counts at that point); `AUTH` and `HELLO` cannot be queued, where Redis runs them in the transaction, nor can `BACKUP`; the queue has a size limit; and there are no scripts, so nothing but `WATCH` makes a transaction conditional.
- **`JSON.GET`** needs the path argument (`JSON.GET doc $`), and the reply is the document as DiskDB stores it: reformatted without insignificant whitespace, with the keys of each object in sorted order, and not wrapped in an array.
- **Scan cursors are strict.** `HSCAN`, `SSCAN` and `ZSCAN` take `0` or a cursor in its plain decimal form; `00` and `+0`, which Redis reads as 0, are `Protocol error: Invalid cursor`. `COUNT` must be 1 to 10000. Their cursors can be longer than 64 bits (see [Commands](#commands)); those of `SCAN` never are.
- **`SCAN` and `KEYS`.** The reply shapes, the options and the glob rules are those of Redis. What differs: keys come in ascending byte order, and a key that stays is returned exactly once (Redis may return a key several times); `COUNT` is an exact bound on the keys one call looks at, and anything above 10000 means 10000; a cursor is remembered by the server, so it is unknown after a restart, on another server, after its walk has ended and once more than `DISKDB_SCAN_CURSORS` newer cursors are in use, and an unknown cursor is `ERR invalid cursor: ...` where Redis would walk on from some other place; `TYPE` with a name that is no type is an error where Redis returns nothing, and the type of a JSON document is `json` (`ReJSON-RL` is accepted for it); `KEYS` refuses a pattern that matches more than `DISKDB_KEYS_LIMIT` keys; both are refused inside `MULTI`; and a key or pattern must be valid UTF-8, like every argument. `RANDOMKEY` does not exist.
- **`redis-benchmark`** must be given its tests with `-t`, with `ping_mbulk` in place of `ping`: `-t ping` and the default run include an inline `PING`, which DiskDB answers in the line protocol (`PONG` without the `+`), so the tool stops with `Protocol error, got "P" as reply type byte`. `redis-benchmark -p 6380 -t ping_mbulk,set,get,incr,lpush,rpush,lpop,rpop,sadd,hset,zadd,lrange_100,mset -q` runs every one of those tests (checked with redis-benchmark 8.0.2). `spop`, `lrange_300` and above work or not as the [command list](#commands) says: there is no `SPOP`, `ZPOPMIN` or `XREADGROUP`.

Still different, and not planned for this release: `XADD` options such as `MAXLEN`.

Moving an application from Redis to DiskDB means checking every command, and every option of it, against the [command list](#commands) and the notes under [Redis clients](#redis-clients). There is no import tool.

## Performance

The throughput figures in this README (here, under [Unix socket](#unix-socket) and under [Embedded throughput](#embedded-throughput)) were measured when a new database was created in storage format 1, and have not been repeated since format 2 became the default. For strings, which is what they exercise, the two formats were measured separately: `GET` the same and `SET` 11 to 13% slower in format 2 ([docs/storage-format-2-tuning.md](docs/storage-format-2-tuning.md)).

No end-to-end benchmark against Redis or any other server is published here. Earlier versions of this README quoted throughput figures and a Redis comparison that could not be traced to a reproducible run, so they have been removed. What the repository does contain:

**The lock that transactions need.** Every command takes a shared lock that `EXEC` takes exclusively (see [Transactions](#transactions)). Its cost was measured on an Apple Silicon Mac with `redis-benchmark -t set` and `-t get`, 1,000,000 requests each, 50 connections, pipelines of 16, 64-byte values, 100,000 keys, default sync mode, against two release builds of the same source, one with the lock and the bookkeeping for `WATCH` compiled out. Three runs each, requests per second:

| | `SET` | `GET` |
|---|---|---|
| Without the lock | 309K, 300K, 313K | 1.08M, 1.27M, 1.26M |
| With it | 307K, 314K, 303K | 1.18M, 1.23M, 1.02M |
| With it, after a `WATCH` was used | 309K, 313K, 299K | 1.22M, 1.25M, 1.20M |

The runs differ from each other by more than the builds do. This says what the lock costs while no transaction runs; it is not a measure of DiskDB against anything else.

**Parser micro-benchmark** (release build, Apple Silicon, from [`benchmark_results/c_parser_performance.md`](benchmark_results/c_parser_performance.md)):

| Operation | Rust parser | C parser (`c_parser` feature) | Ratio |
|---|---|---|---|
| Simple `GET` | 9.1M ops/s | 15.2M ops/s | 1.7x |
| Simple `SET` | 6.6M ops/s | 9.1M ops/s | 1.4x |
| `LPUSH` with 5 items | 2.8M ops/s | 3.2M ops/s | 1.1x |
| `ZADD` with 5 members | 1.95M ops/s | 1.93M ops/s | 1.0x |

These numbers cover parsing only. Parsing is a small part of a request, so they say little about server throughput.

**Storage layer** (release build, Apple Silicon, no network, from [`benchmark_results/baseline_report.md`](benchmark_results/baseline_report.md)): about 130K `SET` and 490K `GET` operations per second.

**Line protocol versus RESP** ([`tests/resp_bench.rs`](tests/resp_bench.rs); release binary, loopback TCP, Apple Silicon laptop, default `everysec` sync mode, one client, alternating `SET` and `GET` of 14-byte values over 1,000 keys, median of 9 runs):

| Workload | Line protocol | RESP |
|---|---|---|
| One command per round trip | about 50,000 commands/s | about 50,000 commands/s |
| 100 commands per write | about 340,000 commands/s | about 350,000 commands/s |

The binary runs `Server`; `OptimizedServer` was not measured. Across three invocations the RESP median was between 0.99 and 1.01 times the line protocol's for single round trips and 1.03 to 1.04 times for batches, which is inside the spread between runs of one invocation.

**Cost of the counters** behind `INFO`, the slow log and the metrics endpoint (release binary, loopback TCP, Apple Silicon laptop, `redis-benchmark` 8.0.2 with `-t set,get -r 100000`, the binary before the counters and the one after run in turn):

| Workload | `SET` | `GET` |
|---|---|---|
| 1 connection (`-c 1`), 22 pairs of runs | 1.8% slower (standard error 0.5) | 2.8% slower (standard error 0.9) |
| 50 connections (`-c 50`), 3 pairs of runs | 0.9% faster | 0.2% slower |
| 50 connections, 16 commands per write (`-P 16`), 3 pairs of runs | 1.2% slower | 0.8% faster |

One run differs from the next by 2 to 4%, so only the first row is a difference that was measured rather than noise. Called in a loop inside one process, with no socket, a command costs about 45 nanoseconds more than before (`PING` 193 to 235 ns, `GET` about 345 to 395 ns). Setting `DISKDB_SLOWLOG_MS=0` skips the argument summary, about half of that; no difference from it could be measured over TCP.

To measure on your own hardware:

```bash
cargo test --release --test resp_bench -- --ignored --nocapture   # line protocol versus RESP
cargo bench                                   # Criterion benches in benches/
python tests/redis_diskdb_comparison.py       # needs redis-py, a Redis on 6379 and DiskDB on 6380
```

### Optional features

| Cargo feature | Effect |
|---|---|
| `c_parser` | Parse line-protocol requests with the C parser in `src/native/`; RESP requests are always decoded in Rust. It differs from the default parser: `SET`, `APPEND`, `ECHO` and `JSON.SET` take a single-token value unless it is quoted, and quotes around an argument are stripped |
| `memory_pool` | Enable the C slab allocator and pooled types; implies `c_parser` |

```bash
cargo build --release --features c_parser
```

### Optimized server

`diskdb::OptimizedServer` adds pooled buffers, batched replies for pipelined requests (up to 100 commands per write), `TCP_NODELAY` and a 30 second idle read timeout (`DISKDB_IDLE_TIMEOUT` overrides it). It is available from the library only. The `diskdb` binary always starts the standard server, so to use the optimized one you need your own `main`:

```rust
use diskdb::{storage::rocksdb_storage::RocksDBStorage, Config, OptimizedServer};
use std::sync::Arc;

#[tokio::main]
async fn main() -> diskdb::Result<()> {
    let config = Config::from_env()?;
    let storage = Arc::new(RocksDBStorage::new(&config.database_path)?);
    OptimizedServer::new(config, storage)?.start().await
}
```

## Architecture

```
client ── TCP or TLS ──▶ Server ──▶ Connection ──▶ Request::parse
                                                        │
                                                 CommandExecutor
                                                        │
                                                  Storage trait
                                                        │
                                     RocksDBStorage (storage format 2 or 1)
```

Each connection runs on its own Tokio task and executes its commands on the runtime's worker threads. Two things keep one connection's slow command from holding up the others:

- **Writes.** An unsynced write (`DISKDB_SYNC=everysec` or `no`) is a `write` system call into the operating system's cache, normally a matter of microseconds, and is done on the worker thread of the connection that issued it. The operating system can hold it back, though, for as long as a sync of the same file or of a busy disk takes: several hundred milliseconds, and over a second, have been measured on macOS. So only one write at a time is applied that way. A write that arrives while another is in progress, or while the once-a-second sync is running, is queued for a dedicated writer thread and awaited without blocking a worker; however long writes are held back, at most one worker thread is stuck in one. With `DISKDB_SYNC=always` every write is applied on Tokio's blocking pool. In every mode the write is in the write-ahead log before it is acknowledged, exactly as [Durability](#durability) says.
- **A blocked worker.** While any command is executing, a watch thread outside the runtime hands the runtime an empty task once a millisecond. Without it, a worker thread blocked in a command (the one write above, a read of a block that is not cached, a custom `Storage` that blocks) could leave every other connection waiting, `PING` included, although other worker threads were free, because the blocked thread was the one that had been polling the sockets. With it, the other connections are picked up within about a millisecond. Both servers have it; it needs the multi-threaded Tokio runtime, and one free worker thread.

- **Pipelines.** A client may send any number of requests before it reads a reply. While replies wait for the client to read them, the server keeps taking the client's requests in, without executing them, up to `DISKDB_MAX_REQUEST_BYTES` (64 MiB) of them per connection; without that, a client that sends a whole pipeline first and reads afterwards (as `redis-py`'s `pipeline()` does) and a server waiting for room to reply would each wait for the other for ever. A client that never reads thus makes the server hold at most that much of its input, plus the one reply being written; then the server stops reading from it, so a client that sends more than that without reading any reply still waits for ever. Nothing is taken in ahead from a connection that has not authenticated.

What still waits: a write waits for the writes ahead of it (RocksDB applies them one after another), so while the operating system holds a write back, all writers wait, on any key; readers and commands that touch no storage do not. Used as a library without a server ([Embedded use](#embedded-use)), the first point applies and the second does not.

Every key maps to one RocksDB entry. In storage format 2, the default for new databases, that entry is a header record in DiskDB's own binary layout: it holds the whole value of a string, a JSON document or a small collection, and for a large collection it points to one further record per element. In storage format 1 it is a bincode-serialized `DataType` (string, list, set, hash, sorted set, JSON or stream) holding the whole value. See [Storage format version](#storage-format-version).

```
src/
├── main.rs               # binary entry point
├── lib.rs                # library exports
├── config.rs             # environment-variable configuration
├── server.rs             # accept loop: Server, BoundServer
├── listener.rs           # TCP and Unix socket listeners
├── connection.rs         # per-connection read, execute, reply loop; request reader for both protocols
├── auth.rs               # password type and per-connection AUTH state
├── protocol.rs           # Request and Response types, Rust parser
├── resp.rs               # RESP2 request decoder and reply encoder
├── commands/             # CommandExecutor
├── database.rs           # Database: embedded use without a server
├── data_types.rs         # DataType and per-type operations
├── storage/              # Storage trait and RocksDB backend
├── tls.rs                # TLS acceptor setup
├── optimized_server.rs   # OptimizedServer (library only)
├── network/              # buffer pool, pipelined connection
├── client/               # Rust client and connection pool
├── ffi/                  # Rust bindings to the C code (feature-gated)
└── native/               # C parser, arena, slab allocator, memory pool
clients/                  # Python and Go clients
examples/                 # embedded.rs and the parser benchmarks
benches/                  # Criterion benchmarks
tests/                    # Rust tests and the Redis comparison script
```

## Testing

```bash
cargo test                                   # Rust tests
cargo bench                                  # Criterion benchmarks
cd clients/python && python -m pytest test_diskdb.py   # Python client; needs pytest and a server on port 6380
```

The Python Unix socket tests are skipped unless `DISKDB_TEST_UNIX_SOCKET` holds the path the server was started with (`DISKDB_UNIX_SOCKET`). The Python password tests need a second server that has a password and are skipped unless `DISKDB_TEST_AUTH_PORT` and `DISKDB_TEST_PASSWORD` hold its port and password; the server on port 6380 must have none.

Tests that start a server use port 0 and read the port back, from `Server::bind` in the same process or from the binary's `listening tcp` line, so tests running in parallel cannot be given the same port.

The tests behind the `c_parser` and `memory_pool` features share global allocator counters, so run them one at a time:

```bash
cargo test --features memory_pool -- --test-threads=1
```

`tests/transaction_test.rs` tests transactions: every rule of `MULTI`, `EXEC`, `DISCARD` and `WATCH` over connections to both servers; seeded random transactions over all types run once through `EXEC` and once as plain commands on a second database, with every reply, the final contents, the checker and the digest compared; clients that move amounts between keys with `MULTI` and with `WATCH` and retry while readers check that the total never changes; and the binary killed with `kill -9` in a stream of multi-key transactions under `DISKDB_SYNC=always`, after which every acknowledged transaction must be there whole and none in part.

`tests/expiry_test.rs` tests key expiry on a clock the test moves, so nothing in it waits for time to pass: every command and option, what each write command does with a key that has an expiry time or has expired, the sweeper and its clock guard, and a seeded stream of random commands, clock steps, sweeps and restarts whose every reply is compared with a small in-memory model of the Redis rules (`DISKDB_EXPIRY_MODEL_SEED` and `DISKDB_EXPIRY_MODEL_STEPS` choose the run). `tests/expiry_server_test.rs` runs the same feature in both servers and in the binary on the real clock, with short times to live and polling: the sweeper, `kill -9` after expiry times were set, and a database as version 3.0.0 wrote it.

`tests/differential_test.rs` runs the same seeded stream of random commands against two storage engines (format 1 and format 2, and format 2 under each combination of its settings) and fails on the first reply that differs. `DISKDB_DIFF_SEED`, `DISKDB_DIFF_STEPS` and `DISKDB_DIFF_EXTRA_SEEDS` choose the seed, the length and the number of extra seeds; a longer run is `DISKDB_DIFF_EXTRA_SEEDS=20 DISKDB_DIFF_STEPS=6000 cargo test --test differential_test`. The measurements in `tests/v2_bench.rs` and `tests/v2_tuning_bench.rs` are ignored by default and are run with `--release -- --ignored --nocapture --test-threads=1`.

The TLS tests in `tests/tls_test.rs` generate a throwaway certificate and need the `openssl` command-line tool on `PATH`.

`scripts/soak/run.sh` (needs Python with redis-py; `SOAK_PYTHON` names the interpreter) runs the soak test against `target/release/diskdb` locally in about four minutes: load from 12 clients with every read verified, among it `MULTI`/`EXEC` transactions that must be whole or absent after a kill, `SIGKILL` and `SIGTERM` under load, connection churn, a backup and `diskdb check`. CI runs it on both Linux architectures.

`tests/compat_commands_test.rs` tests the commands added for Redis clients (`HINCRBY`, `ZRANGEBYSCORE`, `LTRIM` and the others) over connections to both servers in both storage formats: every reply and error text, collections on both sides of the per-element threshold against a model, the commands inside `MULTI`, expiry times kept, and the statistics. `scripts/compat/redis_py_check.py --bin target/release/diskdb` (needs Python with redis-py) calls each of them through `redis-py`'s own methods, alone and in a `MULTI`/`EXEC` pipeline, against a server it starts on an empty database in each storage format, and runs the lock recipe from [Redis clients](#redis-clients).

CI builds and runs all of the above on Linux x86_64 and aarch64.

See [TESTING_GUIDE.md](TESTING_GUIDE.md) for more detail.

## Limitations

- **A transaction stops everything else.** `EXEC` runs alone: every other command waits until it is done, so a long transaction is a pause for all clients. There is no rollback of commands that ran before one that failed, no scripting, and no transactions in a format-1 database (see [Transactions](#transactions)).
- **Large collections have a cost in either storage format.** In storage format 2, the default for new databases, a collection of more than 128 entries or 4096 bytes is stored one record per entry: a change touches only that entry, but large lists and sorted sets take two to three times the disk space, reading the whole of a hash, set or list of a few hundred entries is two to three times slower, and a collection that is rewritten constantly inside a large database is slower to scan until it is compacted. In storage format 1, which existing databases keep and new ones get with `DISKDB_STORAGE_FORMAT=1`, each list, set, hash, sorted set or stream is one value that is read and rewritten in full on every change, so the cost of an update grows with the size of the collection, and a collection must fit in memory. See [Storage format version](#storage-format-version).
- **An older release cannot open a database created by this one.** New databases are format 2, which releases before it refuse or cannot read. Migrate to format 1 first to go back (see [Migrating between storage formats](#migrating-between-storage-formats)).
- **Authentication is one shared password.** There are no users, roles or per-command permissions, failed attempts are limited per connection only, and without TLS the password crosses the network in clear text (see [Authentication](#authentication)). With no password set, which is the default, any local user can connect to the loopback port and read, change and back up all data; set a password, or use a [Unix socket](#unix-socket) with `DISKDB_TCP=off` to restrict access to one user or group.
- **No replication.** Backups are manual: `BACKUP` takes a snapshot, but nothing schedules, rotates or prunes them.
- **Expired keys are removed by a walk over all keys.** There is no index of expiry times, so the disk space of an expired key that no command writes to is given back only when the sweeper reaches it: with the default settings it looks at 10,000 keys a second, whether or not they have a time to live (it rests while none has). A database with a great many keys, few of which expire, pays that walk for as long as one key has an expiry time; raise `DISKDB_EXPIRE_SWEEP_BUDGET` to reclaim space sooner, or lower it to read less. Readers are not affected: an expired key is hidden at once. Expiry needs storage format 2 and a system clock that is right (see [Key expiry](#key-expiry)).
- **Counters are not stored.** What `INFO`, the slow log and the metrics endpoint report starts at zero with the process, and the slow log holds the 128 most recent entries. Keep history in Prometheus or in the server log. See [Observability](#observability).
- **Every argument must be valid UTF-8; binary values are not supported yet.** Keys, values, fields and members are stored as text, and a request with an argument that is not valid UTF-8 (a compressed or serialised value, an image, a `pickle`) is refused with an error and nothing is stored. This is a known gap with Redis, whose values are binary-safe, and it is waiting for a design decision, since it reaches the storage layout, both protocols and every client; until then, encode binary data as text (Base64, for example) before storing it. Over RESP they may contain any characters, including spaces and line breaks, and one request may be up to 64 MiB (`DISKDB_MAX_REQUEST_BYTES`).
- **RESP2 only.** RESP3 is not supported: `HELLO 3` is answered with an error. Redis clients work only as far as the [command list](#commands) goes; see [Redis clients](#redis-clients).
- **The line protocol keeps its constraints.** It loses repeated whitespace, cannot carry line breaks, does not frame array replies and caps a request at 1 MiB (`DISKDB_MAX_LINE_BYTES`), as described under [Protocol](#protocol). The Go client uses it.
- **RocksDB tuning is minimal.** LZ4 compression, a 10-bit bloom filter and a configurable block cache are set, and the WAL sync policy is chosen with `DISKDB_SYNC` (see [Durability](#durability)); write buffers and compaction are RocksDB defaults.

### Behaviour changes

Changes in version 3.0.0 that alter the reply to a request that earlier versions accepted, or what a new database is. Earlier versions are `v2.0` (June 2025) and the builds of `main` since then. Stored data is not rewritten by any of them. [CHANGELOG.md](CHANGELOG.md) lists the same changes under **Changed**, and what to do about them before an upgrade under **Upgrade notes**.

- **`XRANGE` over RESP replies with one array per entry**, `[id, [field, value, ...]]`, as Redis does. It used to reply with one flat array of IDs, fields and values. A client that split the flat reply itself must be changed. The Python client in this repository reads both from this version on; an older copy of it cannot read the new reply (its `xrange()` fails), so update the client together with the server. `redis-py`'s `xrange()`, which failed on the flat reply, now works without the `set_response_callback` workaround. A line-protocol `XRANGE` prints what it always did. In the Rust API the RESP parser turns `XRANGE` into the new `Request::XRangeEntries`; `Request::XRange`, which a line and an embedding program use, replies with the flat array as before.
- **`INFO` reports on the server.** It used to reply with four lines separated by `\n` (a title, the version, the engine) and ignore its argument. It now replies with the sections described under [Observability](#observability), lines ending in `\r\n`, and `INFO <section>` with that section alone. The `version` and `engine` lines are still there, and `server:diskdb` and `storage_format` are new; a program that compared the whole reply must be changed.
- **`LPOP key count` and `RPOP key count` on a missing key** reply over RESP with the nil array (`*-1`), as Redis does, where they replied with the nil string (`$-1`). Clients show both as nil. Without a count, and in the line protocol, nothing changed.
- **`SET` with more than a key and a value, over RESP,** used to be refused with `Protocol error: SET options are not supported`. `NX`, `XX` and `GET` now work; `EX`, `PX`, `EXAT`, `PXAT` and `KEEPTTL` are refused with `ERR SET option <name> is not supported: key expiry is not implemented, so a key cannot be given a time to live`; anything else is `ERR syntax error`. The line protocol is unchanged: all that follows the key is the value. (Version 3.0.0 refused them; they work since the version after it, see [Key expiry](#key-expiry).)
- **`HSET` takes several fields.** `HSET h a 1 b 2` used to be an argument-count error; it now sets both and replies `2`. A line `HSET h a 1 b` (not whole pairs) is still an error. One field and one value behave as before.
- **A command that takes 10 ms or more is logged at warning level**, with its first arguments, and kept in the slow log. Set `DISKDB_SLOWLOG_MS=0` to have neither. Keys and the first 64 bytes of values can so reach the server log, where before no command was ever logged; passwords cannot.
- **In the Rust API**, `Request` has new variants (`SetWith`, `SetNx`, `StrLen`, `MGet`, `MSet`, `HSetMany`, `HMGet`, `HLen`, `XRangeEntries`, `InfoSection`, `DbSize`, `Slowlog`), so a `match` on it without a wildcard arm no longer compiles; the `Storage` trait has three new methods with default bodies (`stats`, `key_count`, `set_strings`); `Config` has two new fields (`slowlog_ms`, `metrics_port`), so a `Config` built without `..Config::default()` no longer compiles. The stored layout of both formats is unchanged.
- **New databases are created in storage format 2.** Earlier versions created format 1 unless `DISKDB_STORAGE_FORMAT=2` was set. Existing databases are not affected: they open in the format they were created in and are not converted. In a new database, `SMEMBERS` and `HGETALL` reply in ascending byte order instead of no particular order, large lists, sorted sets and streams take more disk space, and the database cannot be opened by an older release. `DISKDB_STORAGE_FORMAT=1` (or `new_database_format: 1` in `StorageOptions`) creates a format-1 database as before, and `diskdb migrate` converts in either direction. `StorageOptions::default()`, `Database::open` and `RocksDBStorage::new` follow the same default. See [Storage format version](#storage-format-version).
- **Stream IDs follow the Redis rule.** `XADD` used to store any text as an ID, in any order. It now accepts only `*`, `<ms>-*`, `<ms>` and `<ms>-<seq>`, requires an explicit ID to be greater than the stream's last ID, refuses `0-0`, and replies with the ID in canonical form. `XRANGE` returns entries in numeric ID order (it used to return them in the order they were added), reads `<ms>` as an end bound as the whole millisecond (it used to mean `<ms>-0`), accepts `+` as a start and `-` as an end, and reports an invalid bound for a missing key too (it used to reply with an empty array). Error texts changed to those of Redis. `XADD key *` after the last sequence number of a millisecond moves to the next millisecond; it used to overflow. Streams that already hold other IDs stay readable; see the stream notes under [Commands](#commands).
- **`DEL` counts each key once.** `DEL a a` replies `1` when `a` existed; it used to reply `2`. `EXISTS` is unchanged.
- **Stream entries keep the order of their fields, and repeated fields.** `XADD s * b 1 a 2 b 3` used to store two fields: the later value of `b` replaced the earlier one, and `XRANGE` returned the fields in no fixed order in a format-1 database (it could differ between two reads of the same entry) and in ascending order in a format-2 database. It now stores and returns `b 1 a 2 b 3`, in both formats and through a migration. Entries written before the change keep the fields they have; a format-1 entry is returned in the order its bytes hold, which no longer varies. In the Rust API `StreamEntry::fields` and `Request::XAdd::fields` are a `Vec<(String, String)>` where they were a `HashMap` and a `Vec` respectively; the stored layout of both formats is unchanged. One thing does not go backwards: the build of commit `50d8bff` reads a format-2 stream entry only if its fields are in ascending order without repeats, so it reports as corrupt a format-2 stream holding an entry that this release wrote with its fields in another order or with a field twice (format-1 databases are not affected). The content digest of `diskdb check` and `diskdb migrate` now depends on field order, so a digest of a database with multi-field stream entries computed by an earlier version does not compare with one computed by this version.
- **Integers follow the Redis rule.** A leading `+`, leading zeros, `-0` and surrounding spaces are no longer accepted, either in an integer argument (`INCRBY n +5` and `LRANGE l 00 -1` are now errors) or in a stored value (`INCR` on a key that holds `+5` or `05` now replies `Value is not an integer` and leaves the value alone; it used to count from 5). The stored text is not changed by this; `SET` it to a plain integer to count from it again.
- **`ZADD` refuses a score that overflows or underflows.** `ZADD z 1e400 m` used to store `inf`, and `1e-400` used to store `0`; both are now `ERR value is not a valid float`. `inf`, `+inf`, `-inf` and `infinity` are accepted as before.
- **`ZADD` stores `-0` as `0`.** `ZADD z -0 m` followed by `ZSCORE z m` used to reply `-0`, and the member sorted before members with the score `0`; it now replies `0` and ties with them. This applies on every path, including `Database::zadd`. A `-0` already stored is not rewritten.
- **`XRANGE` with a negative `COUNT`** replies with an empty array, as in Redis; it used to be `Protocol error: Invalid count`. `COUNT +5` and `COUNT 05` are now errors.
- **`LPOP` and `RPOP` take a count.** `LPOP key 2` used to be an argument-count error. In the Rust API `Request::LPop` and `Request::RPop` have a new `count: Option<usize>` field.
- **`diskdb check` exits with status 3 for a table file it cannot read.** For a format-2 database, and in either format when the damage kept the database from opening, it used to stop with `check failed` and status 1, without a line on standard output.
- **A damaged write-ahead log is reported.** Recovery is as before (the writes before the damage), but the start that finds it now logs `WRITE-AHEAD LOG DAMAGED` at error level, and `DISKDB_WAL_RECOVERY=strict` refuses to start instead. See [Durability](#durability).
- **Invalid numeric settings stop the server.** `DISKDB_PORT`, `DISKDB_MAX_CONNECTIONS`, `DISKDB_MAX_LINE_BYTES`, `DISKDB_MAX_REQUEST_BYTES`, `DISKDB_IDLE_TIMEOUT`, `DISKDB_SHUTDOWN_TIMEOUT` and `DISKDB_CACHE_MB` used to be ignored when they were not a number in range: `DISKDB_PORT=99999` listened on 6380. So did 0 for the two size limits. `DISKDB_MAX_CONNECTIONS=0`, which accepted no connection at all, is refused as well. `DISKDB_USE_TLS` used to turn TLS off for any value other than `true` or `1`, without a word; it now accepts `true`/`1`/`on`/`yes` and `false`/`0`/`off`/`no` and refuses the rest. All of them exit with status 2 and name the variable and the value. An empty `DISKDB_PATH`, `DISKDB_BACKUP_PATH`, `DISKDB_CERT_PATH` or `DISKDB_KEY_PATH` now counts as unset.
- **A line needs its terminator.** A line-protocol request that the connection ended before its `\n` used to be executed with what had arrived. It is now dropped, as an incomplete RESP request always was.
- **Lines are capped at 16 KiB before `AUTH`.** With a password set, an unauthenticated connection could send a line of up to `DISKDB_MAX_LINE_BYTES` (1 MiB), which the server buffered. The RESP limit before authentication now applies to lines too.
- **A successful `AUTH` resets the count of failed attempts.** The connection used to be closed at the fifth failure in its lifetime; it is now closed at the fifth in a row.
- **A large pipeline written before any reply is read completes.** A client that wrote more requests than the socket buffers hold before reading any reply (about 1,000 `GET`s over a Unix socket, 100,000 over TCP) left the connection stuck for ever, the server waiting to reply and the client waiting to send. The server now takes in up to `DISKDB_MAX_REQUEST_BYTES` of requests while its replies wait. A pipeline whose unread requests exceed that (64 MiB by default: some 2.7 million short `GET`s) still has to be read as it is sent, or sent in parts. See [Architecture](#architecture).
- **A TLS handshake has a time limit** of 10 seconds, or `DISKDB_IDLE_TIMEOUT` if that is shorter. A TCP connection that never sent a ClientHello used to stay open, and keep its connection slot, for ever.
- **Backup names may not end in `.tmp`.** RocksDB builds the backup `x` in a directory `x.tmp` that it empties first, so `BACKUP x` destroyed an existing backup named `x.tmp`. An unnamed `BACKUP` whose name was taken used to fail with `already exists`; it now gets a numbered name.
- **`ZADD` refuses NaN on every path** with `ERR value is not a valid float`. Both wire protocols already refused it (the line protocol and RESP with `Protocol error: Invalid score`); the embedded API (`Database::zadd`, `Database::execute`) used to store it.

## Roadmap

No dates are attached to these. Roughly in priority order:

- Binary-safe values
- JSON path queries
- Replication, so that a second machine holds a copy
- Starting the optimized server from the binary
- Pub/sub

## Contributing

Bug reports, feature requests and pull requests are welcome. See [CONTRIBUTING.md](CONTRIBUTING.md).

## License

DiskDB is released under the [MIT License](LICENSE).

## Acknowledgments

- [RocksDB](https://rocksdb.org/), the storage engine
- [Tokio](https://tokio.rs/), the async runtime
- [Redis](https://redis.io/), the inspiration for the command set
