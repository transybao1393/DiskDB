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
  <img alt="Version 0.1.0" src="https://img.shields.io/badge/version-0.1.0-1e1b4b">
  <img alt="Status: experimental" src="https://img.shields.io/badge/status-experimental-b45309">
  <img alt="Rust 2021 edition" src="https://img.shields.io/badge/rust-2021_edition-1e1b4b?logo=rust&logoColor=white">
  <img alt="Storage: RocksDB" src="https://img.shields.io/badge/storage-RocksDB-1e1b4b">
  <img alt="Default port 6380" src="https://img.shields.io/badge/port-6380-1e1b4b">
  <a href="LICENSE"><img alt="License: MIT" src="https://img.shields.io/badge/license-MIT-1e1b4b"></a>
</p>

# DiskDB

DiskDB stores every write on disk and speaks a simple line-based text protocol over TCP. The mark is a disk cut into layers: the levels of the LSM tree that RocksDB keeps underneath, with the newest writes on top.

> **Status: experimental (v0.1.0).** DiskDB is a learning and prototyping project. It is not a drop-in Redis replacement and has not been hardened for production. Read [Limitations](#limitations) before relying on it.

## Contents

- [What it is](#what-it-is)
- [Quick start](#quick-start)
- [Configuration](#configuration)
- [Commands](#commands)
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
- **Redis-style commands.** About 40 commands across strings, lists, sets, hashes, sorted sets, JSON documents and streams.
- **Two wire protocols on one port.** A plain-text protocol, one command per line, that you can type into `nc` or `telnet`; and the Redis protocol (RESP2), which carries values with spaces and line breaks and frames every reply. See [Protocol](#protocol).
- **Small codebase.** Roughly 5,000 lines of Rust, plus an optional C parser and memory pool behind feature flags.

DiskDB accepts the Redis wire protocol, version 2 (RESP2), but it is not a drop-in replacement for Redis: it implements about 40 commands, some of them with fewer options or a different reply shape than Redis, and values must be valid UTF-8. `redis-cli` and `redis-py` connect and run the commands listed under [Commands](#commands); see [Redis clients](#redis-clients) for what was tested and what does not work.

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
make docker-build                  # docker build -t diskdb:0.1.0 .
export DISKDB_PASSWORD='choose-a-password'
make docker-run                    # docker run -p 6380:6380 -e DISKDB_PASSWORD --rm diskdb:0.1.0
```

The image sets `DISKDB_BIND=0.0.0.0` so that the published port is reachable, which makes a password mandatory: without `DISKDB_PASSWORD` (or `DISKDB_PASSWORD_FILE` pointing at a mounted secret) the container exits at once with a protected-mode error. The image contains no default password. `-e DISKDB_PASSWORD` with no value passes the variable from your shell, so the password does not appear in the command line. Clients then start with `AUTH <password>`; see [Authentication](#authentication).

### Release tarballs

`make release-macos-arm`, `make release-macos-intel`, `make release-linux-x64` and `make release-linux-arm` build a binary for one target and package it under `builds/`. A macOS Apple Silicon tarball is checked in at `builds/diskdb-0.1.0-macos-aarch64.tar.gz`.

Linux binaries for x86_64 and aarch64 are built by the [CI workflow](.github/workflows/ci.yml) on every push to `main` and attached to the workflow run as artifacts. Set `DISKDB_PORTABLE=1` when building a binary to run on another machine; without it the C code is compiled with `-march=native`.

## Configuration

DiskDB is configured with environment variables. There is no config file and the binary takes no command-line flags.

| Variable | Default | Meaning |
|---|---|---|
| `DISKDB_BIND` | `127.0.0.1` | IP address to listen on. Use `0.0.0.0` (or `::`) for all interfaces |
| `DISKDB_PORT` | `6380` | TCP port to listen on. `0` lets the operating system pick a free port, which the server reports in its `listening tcp` line |
| `DISKDB_TCP` | `on` | Set to `off`, `false` or `0` to disable the TCP listener. Only allowed together with `DISKDB_UNIX_SOCKET`; any other value stops the server at startup |
| `DISKDB_UNIX_SOCKET` | unset | Path of a Unix domain socket to listen on in addition to TCP. See [Unix socket](#unix-socket). Unix platforms only |
| `DISKDB_UNIX_SOCKET_PERM` | `600` | File mode of the Unix socket, in octal. A value that is not an octal mode stops the server at startup |
| `DISKDB_PATH` | `diskdb` | RocksDB data directory |
| `DISKDB_BACKUP_PATH` | `<DISKDB_PATH>-backups` | Directory that `BACKUP` writes to |
| `DISKDB_USE_TLS` | `false` | Set to `true` or `1` to require TLS on TCP connections. The Unix socket never uses TLS |
| `DISKDB_CERT_PATH` | unset | Certificate file; required when TLS is on |
| `DISKDB_KEY_PATH` | unset | Private key file; required when TLS is on |
| `DISKDB_PASSWORD` | unset | Password that every connection must present with `AUTH`. Empty means unset. See [Authentication](#authentication). A password containing whitespace or control characters stops the server at startup |
| `DISKDB_PASSWORD_FILE` | unset | Path of a file holding the password; one trailing newline is ignored. Setting it together with `DISKDB_PASSWORD`, or pointing it at a missing or empty file, stops the server at startup |
| `DISKDB_PROTECTED_MODE` | `on` | When on, the server refuses to start with TCP on a non-loopback address and no password. `off`, `false`, `0` or `no` allows it; any value that is not on/off stops the server at startup |
| `DISKDB_MAX_CONNECTIONS` | `1000` | Connections beyond this limit are closed on accept |
| `DISKDB_MAX_LINE_BYTES` | `1048576` | Longest accepted request line of the line protocol. A longer line gets an error reply and the connection is closed |
| `DISKDB_MAX_REQUEST_BYTES` | `67108864` | Largest accepted RESP request (64 MiB), counting its length headers. A request that declares more gets an error reply and the connection is closed. See [Protocol](#protocol) for the smaller limits before authentication |
| `DISKDB_IDLE_TIMEOUT` | `0` | Seconds a connection may stay silent before it is closed. `0` means no timeout |
| `DISKDB_CACHE_MB` | `64` | RocksDB block cache size in megabytes |
| `DISKDB_SYNC` | `everysec` | When writes are synced to disk: `always`, `everysec` or `no` (case-insensitive). See [Durability](#durability). Any other value stops the server at startup |
| `DISKDB_SHUTDOWN_TIMEOUT` | `5` | Seconds a shutdown waits for open connections to finish before aborting them. See [Shutdown](#shutdown) |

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
- **Smaller requests before `AUTH`.** An unauthenticated connection may send RESP requests of at most 10 arguments and 16 KiB. See [Protocol](#protocol).
- **Per connection.** Authentication belongs to the connection that sent `AUTH`. Every new connection has to authenticate again.
- **Failed attempts.** The fifth failed `AUTH` (or `HELLO ... AUTH`) on a connection is answered and the connection is then closed. There is no delay and no limit across connections, so choose a long random password.
- **No password set.** Connections need no `AUTH`, and `AUTH` returns an error saying that no password is configured.
- **Allowed passwords.** The line protocol separates arguments by whitespace, so a password must not contain whitespace or control characters, and must not start with a quote character. Such a password is rejected at startup. The rule is the same for RESP clients, although RESP could carry such a password.
- **Protected mode.** The server refuses to start when TCP is enabled on a non-loopback address (anything other than `127.0.0.0/8` or `::1`) and no password is set. Either set a password or bind to loopback. `DISKDB_PROTECTED_MODE=off` removes the check, after which anyone who can reach the port has full access, including `BACKUP`. A [Unix socket](#unix-socket) is local and never triggers it.
- **Clear text.** Without TLS the password and all data cross the network unencrypted, and anyone who can observe the traffic can read them. The server logs a warning at startup when a password is set, the address is not a loopback one and TLS is off. Use `DISKDB_USE_TLS=true` for remote access.
- **What it does not cover.** There is one password and no users or per-command permissions. The password is never written to the log. [Embedded use](#embedded-use) involves no connection and is not subject to the password. The `io_uring` server (see [Optional features](#optional-features)) does not implement `AUTH`; a server with a password does not use it.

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

### Shutdown

The server shuts down when it receives `SIGTERM` or `SIGINT` (Ctrl-C), and logs which one arrived:

1. It stops listening, so new connection attempts are refused, and removes the Unix socket file if one was configured.
2. Idle connections are closed at once. A connection that is executing a command finishes it, sends the reply and is then closed; a command that has started is not interrupted. Requests the server has not read yet are not executed. (`OptimizedServer` also executes and answers the complete requests it has already read from the socket, at most one 64 KiB read buffer of them.)
3. It waits up to `DISKDB_SHUTDOWN_TIMEOUT` seconds (default 5) for the connections to close. Any still open after that, for example one blocked sending a reply to a client that is not reading, are aborted and their number is logged as a warning. An aborted connection can be cut off in the middle of a command.
4. It syncs the write-ahead log and flushes RocksDB's in-memory tables to disk, in every `DISKDB_SYNC` mode, then exits with status 0. If that flush fails the error is logged and the exit status is 1.

A second `SIGTERM` or `SIGINT` during shutdown exits immediately with status 1, without the final flush. `docker stop` sends `SIGTERM` and follows it with `SIGKILL` after 10 seconds, so keep `DISKDB_SHUTDOWN_TIMEOUT` far enough below the container's stop timeout to leave time for the flush.

From the library, `Server::start_with_shutdown(future)` and `OptimizedServer::start_with_shutdown(future)` do the same when `future` completes and then return; `start()` runs until an error. To learn the address before serving, for example with `server_port` set to 0, call `bind()` first: it returns a value with `local_addr()`, `unix_socket_path()`, `serve()` and `serve_with_shutdown(future)`. The io_uring server (Linux, `io_uring` feature, TLS off) does not support shutdown and ignores the future.

### Storage format version

Each database records the storage format it is written in and the oldest format version a binary must support to use it. The record is a reserved key in the same RocksDB keyspace as the data; this release reads and writes format versions 1 and 2, and creates version 1 unless told otherwise (see below). A new database, or one created before the record existed, is stamped as version 1 the first time it is opened, and its data is left as it is. If a database requires a newer version than the binary supports, the server prints an error naming both versions and exits with a non-zero status without changing the data. A database written in a newer format that still declares version 1 as its minimum is opened normally and its record is left as it is. Keys that begin with a NUL byte are reserved for such internal records, and commands that name one return an error.

Format version 2 is experimental and opt-in. Setting `DISKDB_STORAGE_FORMAT=2` (or `StorageOptions::new_database_format` for embedded use) creates a new, empty database in format 2; the default is `1`, and any other value stops the server at startup. The setting has no effect on a database that already exists, which always opens in the format it was created in, and `diskdb migrate` converts a database from one format to the other (see [Migrating between storage formats](#migrating-between-storage-formats)). Format 2 stores each value in a binary layout of its own instead of bincode, and `SMEMBERS` and `HGETALL` return their elements in ascending byte order. A list, set, hash, sorted set or stream of more than 128 entries or 4096 bytes is stored as one record per item, member, field or entry, so adding, removing or reading one entry does not rewrite or read the whole collection. The layout may still change, so do not create a format-2 database that you intend to keep. Earlier releases that check the format record refuse to open a format-2 database.

A format-2 database is opened with a few RocksDB and engine settings that a format-1 database does not get (a prefix filter per collection, a bloom filter in the memtable, `SET` without a read of the old value, a memtable flush after 2,000 removed collections, and a background compaction of a collection whose scans step over thousands of removed entries); a format-1 database is opened exactly as before. None of them is part of the on-disk format, so they can differ from one start to the next. `DISKDB_FORMAT2_TUNING=off` (default `on`; `StorageOptions::format2` for embedded use) turns all of them off, which is the configuration to fall back to if one of them is suspected of a wrong result; the cost is the speed they add. What each setting does, what it was measured to gain and cost, how format 2 compares with format 1 in speed and size, and the costs that remain (space for lists and sorted sets, whole-collection reads of mid-sized collections, and scans of a collection whose entries are removed faster than a large database can be compacted) are in [docs/storage-format-2-tuning.md](docs/storage-format-2-tuning.md).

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

The digest covers every key, its type, its expiry time and every element. It does not depend on the order in which the members of a set, the fields of a hash or the members of a sorted set are stored (format 1 keeps them in no particular order and format 2 keeps them sorted), and it does depend on the order of list items and stream entries. `diskdb check` prints the same digest, so two databases can be compared by it.

Exit status: `0` success (also when the database already is in the format asked for); `1` an error, with a message on standard error; `2` a bad command line; `3` the database cannot be migrated as it is, or `check` found a problem.

**Keys that are refused.** To format 2: a record that does not decode; a key that begins with a NUL byte and is not one of DiskDB's own records; a sorted set that holds a NaN score (possible only in data written through the embedded API of an earlier version; format 2 has no encoding for NaN, so remove or rescore the member first). To format 1: a key with an expiry time; a key, member, field, value or ID that is not valid UTF-8; and a key whose value would be larger than `--max-v1-value-bytes` (default 268435456, 256 MiB) as one format-1 value, because format 1 stores a whole collection as one value and holds it in memory to read or change it. A key that has already expired is not carried over and is not an error.

**Streams with old-style IDs** (see the note under [Commands](#commands)) keep their entries, their order and their ID text in both directions. In format 2 such a stream is stored as one record whatever its size.

**Memory.** A migration reads and writes one element at a time, so a collection larger than memory can be migrated to format 2 or checked. The exception is inherent in format 1: a format-1 collection is one value, so reading it holds that value in memory once, and writing it builds that value first, which is what `--max-v1-value-bytes` bounds (at the peak a migration to format 1 used about five times the size of the largest value: 448 MiB for a hash that is 92 MiB as one value). Sorted sets are the other exception: the consistency checker keeps the members of one sorted set in memory while it checks that set.

**Disk space.** The new copy is built while the old one still exists, and the old one is kept afterwards, so a migration needs free space for a second copy of the database. A format-2 copy is usually somewhat smaller than the format-1 original, but large sorted sets take about three times the space and large lists about twice. On Linux the tool compares the free space with the size of the database before it starts and refuses if there is less (`--no-space-check` skips this); on other systems it does not check. Remove the `.pre-migration-*` directory once you no longer need it.

**If a migration is interrupted** (a crash, a kill, a power failure), the database is either still the old one or already the new one, and `<path>.migrating` is left behind. While that directory exists the server refuses to start, and says so, because between the two renames there is no directory at the database's path and starting would create an empty database there. `diskdb migrate --resume` settles it: an unfinished copy is deleted and the database is as it was (run the migration again); a finished copy that was not yet put in place is verified again and put in place. Running `diskdb migrate --to <n>` again also replaces an unfinished copy. Anything at `<path>.migrating` that a migration did not make is reported and never touched.

`diskdb check` reads a database without changing it and exits with status 3 if it finds a problem, each printed on standard output. For format 1 it decodes every value; for format 2 it also runs the consistency checker over every header, directory record and element record. Like a migration, it needs the server to be stopped.

From a program, the same functions are `diskdb::storage::migrate::migrate(path, &MigrateOptions::to(2))` and `check_database(path)`. `MigrateOptions` also carries the inline thresholds a format-2 copy is written with (`inline_max_entries`, `inline_max_bytes`), which the command line leaves at their defaults. The lock that guards a database against a running server belongs to the process, so a program must drop its own `Database` or `RocksDBStorage` for that path before it calls `migrate`; a database open in the same process is not detected.


| Type | Commands |
|---|---|
| Strings | `SET`, `GET`, `INCR`, `DECR`, `INCRBY`, `DECRBY`, `APPEND` |
| Lists | `LPUSH`, `RPUSH`, `LPOP`, `RPOP`, `LRANGE`, `LLEN` |
| Sets | `SADD`, `SREM`, `SISMEMBER`, `SMEMBERS`, `SCARD`, `SSCAN` (optional `COUNT n`) |
| Hashes | `HSET`, `HGET`, `HDEL`, `HGETALL`, `HEXISTS`, `HSCAN` (optional `COUNT n`) |
| Sorted sets | `ZADD`, `ZREM`, `ZRANGE` (optional `WITHSCORES`), `ZSCORE`, `ZCARD`, `ZSCAN` (optional `COUNT n`) |
| JSON | `JSON.SET`, `JSON.GET`, `JSON.DEL` |
| Streams | `XADD`, `XRANGE` (optional `COUNT n`), `XLEN` |
| Keys | `TYPE`, `DEL`, `EXISTS` |
| Server | `PING`, `ECHO`, `INFO`, `BACKUP`, `AUTH` |
| Connection set-up | `HELLO`, `QUIT`, `SELECT`, `CLIENT`, `COMMAND` |

Notes on behaviour that differs from what the command names suggest:

- **JSON paths.** Only the root path (`$` or `.`) works. `JSON.GET doc $.name` returns an error; fetch the whole document and pick the field in your application.
- **`HSET`** takes exactly one field and one value per call.
- **`FLUSHDB`** is recognised but always returns an error. To wipe the database, stop the server and delete the data directory.
- **`INFO`** returns only the version and the storage engine name, as a four-line reply.
- **`BACKUP [name]`** writes a consistent snapshot of the whole database to `<backup directory>/<name>` while the server keeps running, and replies with that path. Without a name it uses `backup-<timestamp>`. Names may contain only letters, digits, `-`, `_` and `.`, and an existing backup is never overwritten. A backup is a complete database directory: to restore, stop the server and start it with `DISKDB_PATH` pointing at a copy of the backup. Keep the backup directory on the same filesystem as the data so that unchanged files are hard-linked instead of copied.
- **`AUTH <password>`** or **`AUTH default <password>`** authenticates the connection when the server has a password. See [Authentication](#authentication).
- **Connection set-up commands** exist so that Redis clients can connect. `HELLO` (no version, or version 2) replies with the server name `diskdb`, the version and `proto 2`; any other version gets a `NOPROTO` error. `QUIT` replies `OK` and closes the connection. `SELECT 0` succeeds and any other database is an error. `CLIENT SETNAME` and `CLIENT SETINFO` reply `OK` and store nothing, `CLIENT GETNAME` replies nil and `CLIENT ID` replies `0`. `COMMAND` and `COMMAND DOCS` reply with an empty array, and `COMMAND COUNT` with `0`.
- **`PING message`** over RESP replies with the message. The line protocol ignores what follows `PING`.
- **Stream IDs** follow the Redis rule. An ID is `<ms>-<seq>`, two unsigned 64-bit decimal numbers, and every entry of a stream has a greater ID than the one before it. `XADD key <id> field value [field value ...]` takes one of:
  - `*`: the server chooses the ID. It is `<now>-0`, where `<now>` is the server's clock in milliseconds, or the ID right after the stream's last ID when the clock is not ahead of it, so IDs keep rising when the clock stands still or goes back. After the last sequence number of a millisecond (`<ms>-18446744073709551615`) comes `<ms+1>-0`.
  - `<ms>-*`: the server chooses the sequence number: `0`, or one more than the last entry's when that entry has the same `<ms>`.
  - `<ms>-<seq>`, or `<ms>` alone, which means `<ms>-0`. It must be greater than the stream's last ID.

  The reply is the ID in the form `<ms>-<seq>`. Leading zeros and a leading `+` on either number are accepted and dropped, as in Redis (`007-01` is stored as `7-1`). Errors: `ERR The ID specified in XADD is equal or smaller than the target stream top item`; `ERR The ID specified in XADD must be greater than 0-0`; `ERR Invalid stream ID specified as stream command argument` for anything else (including spaces and the `(` prefix of Redis's exclusive ranges); and `ERR The stream has exhausted the last possible ID, unable to add more items` once a stream holds `18446744073709551615-18446744073709551615`. The ID is checked before the key, so a bad ID is reported even if the key holds another type.
- **`XRANGE key start end [COUNT n]`** returns the entries from `start` to `end`, both inclusive, in ascending ID order. A bound is `-` (the lowest ID), `+` (the greatest), `<ms>-<seq>`, or `<ms>` alone, which as a start means `<ms>-0` and as an end the whole millisecond. Any other bound is the invalid-ID error, whether or not the key exists. The reply is one flat array (an ID, its fields and values, then the next ID), not the nested arrays Redis sends.
- **Streams written by earlier versions** may hold IDs that are not `<ms>-<seq>`, or that are out of order, because `XADD` used to store any text as an ID. They stay as they are on disk and remain readable. `XLEN` counts every entry. `XRANGE key - +` returns every entry: first the entries whose ID does not parse, in the order they were added, then the others in ascending numeric order, each with the ID text it was stored with. With any other bounds only entries whose ID parses are returned. For `XADD`, the last ID of such a stream is the greatest ID that parses among its entries, or `0-0` if none does.
- **`HSCAN key cursor [COUNT n]`**, **`SSCAN key cursor [COUNT n]`** and **`ZSCAN key cursor [COUNT n]`** read a hash, set or sorted set a part at a time. Start with the cursor `0`; each reply carries the cursor for the next call, and the cursor `0` in a reply means the walk is finished.
  - **Reply.** A two-element array, as in Redis: the next cursor as a string, then an array of the elements. `HSCAN` returns fields and values alternating, `SSCAN` members, `ZSCAN` members and scores alternating, the score printed as `ZSCORE` prints it. A key that does not exist gives the cursor `0` and an empty array; a key of another type is a `WRONGTYPE` error. In the line protocol the cursor is the first line and each item follows on a line of its own; when there are no items the second line is `(empty array)`.
  - **Order and `COUNT`.** Elements come in ascending byte order of the field or member (for `ZSCAN` too: not in score order). A call returns exactly `COUNT` elements (default 10, from 1 to 10000; anything else is `Protocol error: Invalid count`) unless fewer remain, and the call that returns the last element replies with the cursor `0`, so no empty call follows.
  - **`MATCH` is not supported**, and neither is any other option (`NOVALUES`, `NOSCORES`). A call with one is refused with an error that names the option (`Protocol error: HSCAN does not support the MATCH option (filtering by pattern is not implemented); only COUNT is supported`); it is never ignored, because a client that asked for a pattern would otherwise get every element. Filter in the client.
  - **Cursors.** The server keeps no state for a walk. A cursor other than `0` is a decimal number that names the last element returned: the number whose bytes are `01` followed by the bytes of that field or member (after the member `bob` it is `23228258`, which is `0x01626f62`). A call returns the elements strictly after that member. A cursor therefore stays valid for as long as you keep it, across restarts and in both storage formats; used with another key it means the same place in that key's collection, and after the key was deleted and created again the walk simply continues in the new collection (or gets `WRONGTYPE` if the type changed). Anything that is not `0` or such a number, in its plain decimal form, is `Protocol error: Invalid cursor`. The cursor and `COUNT` are checked before the key is looked at.
  - **While the collection changes.** An element that is in the collection from the first call of a walk to the last is returned exactly once. One that is added or removed during the walk is returned once or not at all. Nothing is returned twice, and every walk ends. A value or score is the one stored when its element is reached.
  - **Cursor size.** The number grows with the member it names, about 2.4 digits per byte. It fits in an unsigned 64-bit integer only when that member is at most 7 bytes long. Clients that treat the cursor as text, or as an integer of any size as `redis-py` does, are not affected; a client that parses it into a 64-bit integer fails on a longer member. Tested with `redis-py` 8.2.1: `hscan()`, `sscan()`, `zscan()` and the iterators `hscan_iter()`, `sscan_iter()` and `zscan_iter()` work in both storage formats, as long as `match` and `no_values` are not passed. A call never ends on a field or member longer than 1024 bytes: it returns more than `COUNT` elements, up to the next one that is short enough or to the end. A cursor is therefore at most 2467 digits long.
  - **Cost.** In storage format 2, a call on a collection stored per element reads only the `COUNT` elements it returns and one more, whatever the size of the collection. In storage format 1, and for a small format-2 collection stored in one record, every call reads the whole collection to find its `COUNT` elements, so a full walk of a large format-1 collection costs far more than one `HGETALL`, `SMEMBERS` or `ZRANGE` (measured: 5 to 15 seconds against 5 to 27 milliseconds for 100,000 elements with `COUNT 100`, where format 2 takes 13 to 19 milliseconds for the same walk); there the commands bound the size of a reply, not the work, and a large `COUNT` is the better choice.
- **`DEL`** counts each key once: `DEL a a` replies `1` when `a` existed. **`EXISTS`** counts every mention, as in Redis: `EXISTS a a` replies `2`.
- **`ZADD`** refuses a NaN score with `ERR value is not a valid float` and adds nothing. `inf` and `-inf` are accepted. A sorted set that already holds a NaN score, stored by an earlier version through the embedded API, stays readable; the score prints as `NaN`.
- **Expiry.** There is no `EXPIRE`, `TTL` or `SET ... EX`. Keys live until deleted. `SET` takes a key and a value and no options.
- Using a command on a key of another type returns a `WRONGTYPE` error, as in Redis.

Not implemented: `MGET`/`MSET`, `KEYS`/`SCAN`, `RENAME`, set algebra (`SINTER`, `SUNION`, `SDIFF`), `ZRANK`/`ZREVRANGE`, pub/sub, transactions, Lua scripting, ACL users, multiple databases, replication and clustering.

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

A request is a single line of whitespace-separated tokens ending in `\n` (or `\r\n`). Command names are case-insensitive.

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
- **A line may be at most 1 MiB**, including the value it carries, unless `DISKDB_MAX_LINE_BYTES` is raised.
- **A line cannot start with `*`.** That byte marks a RESP request.

## Clients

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

`db.xrange()` splits the flat list the server sends into entries by position: after an entry's ID, items are read in pairs as a field name and its value, and an item in a field-name position starts the next entry when it is an ID (`<ms>-<seq>`) greater than the current entry's ID. Values are never inspected, so they may contain anything. Two cases are misread: a field whose name is itself an ID greater than its entry's ID, and streams written by earlier versions with IDs that are not `<ms>-<seq>`.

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
- **`redis-py` 8.2.1** with `decode_responses=True`, over TCP and the Unix socket, with no password, with `password=` and with `username="default", password=`: the same command families, a non-transactional pipeline of 403 commands, `info()`, and the mapping of `WRONGTYPE`, wrong-password and missing-password errors to its exception types. By default this version asks for RESP3, is refused, warns once and falls back to RESP2; pass `protocol=2` to avoid the warning. With `protocol=3` set explicitly it fails with the `NOPROTO` error.

No other client was tested. What does not work with them:

- **Commands DiskDB does not have**, which reply `-ERR unknown command`: among them `EXPIRE` and `TTL`, `MGET`/`MSET`, `KEYS`/`SCAN`, pub/sub, and `MULTI`/`EXEC`. In `redis-py`, `pipeline()` uses `MULTI`/`EXEC` unless it is called with `transaction=False`.
- **Options DiskDB does not have**: `SET` with `EX`, `NX` and the like, and `HSET` with more than one field and value (`redis-py`'s `hset(mapping=...)` with several entries) are errors.
- **`XRANGE`** replies with a flat array instead of nested ones, so `redis-py`'s `xrange()` fails while parsing the reply (`IndexError`), and so does `execute_command("XRANGE", ...)`, which applies the same parser. Switch the parser off for the client with `r.set_response_callback("XRANGE", lambda reply, **options: reply)`; both calls then return the flat list. `xadd()` with `*`, an explicit ID or `<ms>-*`, and `xlen()`, work as in Redis.
- **Binary values.** A value that is not valid UTF-8 is refused. `redis-cli --pipe` applies the commands it is given, but then waits for the reply to an `ECHO` of random bytes that DiskDB refuses, so it reports an error and exits only after its 30-second timeout.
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
- **Commands.** The typed methods cover strings and counters (`get`, `set`, `incr`, `incr_by`, `append`), keys (`exists`, `del`, `key_type`), lists (`lpush`, `rpush`, `lpop`, `rpop`, `lrange`), sets (`sadd`, `smembers`, `sismember`), hashes (`hset`, `hget`, `hgetall`) and sorted sets (`zadd`, `zscore`, `zrange`). Every other command goes through `execute(Request)` or `execute_str("...")`, which return a `Response`. `execute_str` uses the server's parser and has its [whitespace rules](#protocol); the other methods take values as they are.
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
| Commands | Hundreds | About 40 |
| Expiry, pub/sub, transactions, scripting | Yes | No |
| Replication and clustering | Yes | No, single node |
| Default port | 6379 | 6380, so both can run side by side |

Moving an application from Redis to DiskDB means checking every command, and every option of it, against the [command list](#commands) and the notes under [Redis clients](#redis-clients). There is no import tool.

## Performance

No end-to-end benchmark against Redis or any other server is published here. Earlier versions of this README quoted throughput figures and a Redis comparison that could not be traced to a reproducible run, so they have been removed. What the repository does contain:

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
| `io_uring` | Linux only; io_uring-based accept and read loop |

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
                                              RocksDBStorage (bincode)
```

Each connection runs on its own Tokio task. Every key maps to one RocksDB entry holding a bincode-serialized `DataType` (string, list, set, hash, sorted set, JSON or stream).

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
├── network/              # buffer pool, pipelined connection, io_uring server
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

`tests/differential_test.rs` runs the same seeded stream of random commands against two storage engines (format 1 and format 2, and format 2 under each combination of its settings) and fails on the first reply that differs. `DISKDB_DIFF_SEED`, `DISKDB_DIFF_STEPS` and `DISKDB_DIFF_EXTRA_SEEDS` choose the seed, the length and the number of extra seeds; a longer run is `DISKDB_DIFF_EXTRA_SEEDS=20 DISKDB_DIFF_STEPS=6000 cargo test --test differential_test`. The measurements in `tests/v2_bench.rs` and `tests/v2_tuning_bench.rs` are ignored by default and are run with `--release -- --ignored --nocapture --test-threads=1`.

The TLS tests in `tests/tls_test.rs` generate a throwaway certificate and need the `openssl` command-line tool on `PATH`.

CI builds and runs all of the above on Linux x86_64 and aarch64. The `io_uring` feature is not built in CI and is untested.

See [TESTING_GUIDE.md](TESTING_GUIDE.md) for more detail.

## Limitations

- **No multi-command transactions.** Each command is atomic for its own key, but there is no way to group several commands.
- **Collections are stored as one value by default.** In storage format 1, the default, each list, set, hash, sorted set or stream is read and rewritten in full on every change, so the cost of an update grows with the size of the collection. Storage format 2 stores large collections one record per entry and removes that cost, but it is experimental and opt-in, takes more disk space for large lists and sorted sets, and has costs of its own (see [Storage format version](#storage-format-version)).
- **Authentication is one shared password.** There are no users, roles or per-command permissions, failed attempts are limited per connection only, and without TLS the password crosses the network in clear text (see [Authentication](#authentication)). With no password set, which is the default, any local user can connect to the loopback port and read, change and back up all data; set a password, or use a [Unix socket](#unix-socket) with `DISKDB_TCP=off` to restrict access to one user or group.
- **No expiry or replication.** Backups are manual: `BACKUP` takes a snapshot, but nothing schedules, rotates or prunes them.
- **Values must be valid UTF-8.** Keys, values, fields and members are stored as text; arbitrary bytes are refused. Over RESP they may contain any characters, including spaces and line breaks, and one request may be up to 64 MiB (`DISKDB_MAX_REQUEST_BYTES`).
- **RESP2 only.** RESP3 is not supported: `HELLO 3` is answered with an error. Redis clients work only as far as the [command list](#commands) goes; see [Redis clients](#redis-clients).
- **The line protocol keeps its constraints.** It loses repeated whitespace, cannot carry line breaks, does not frame array replies and caps a request at 1 MiB (`DISKDB_MAX_LINE_BYTES`), as described under [Protocol](#protocol). The Go client uses it.
- **RocksDB tuning is minimal.** LZ4 compression, a 10-bit bloom filter and a configurable block cache are set, and the WAL sync policy is chosen with `DISKDB_SYNC` (see [Durability](#durability)); write buffers and compaction are RocksDB defaults.

### Behaviour changes

Changes that alter the reply to a request that earlier versions accepted. Stored data is not rewritten by any of them.

- **Stream IDs follow the Redis rule.** `XADD` used to store any text as an ID, in any order. It now accepts only `*`, `<ms>-*`, `<ms>` and `<ms>-<seq>`, requires an explicit ID to be greater than the stream's last ID, refuses `0-0`, and replies with the ID in canonical form. `XRANGE` returns entries in numeric ID order (it used to return them in the order they were added), reads `<ms>` as an end bound as the whole millisecond (it used to mean `<ms>-0`), accepts `+` as a start and `-` as an end, and reports an invalid bound for a missing key too (it used to reply with an empty array). Error texts changed to those of Redis. `XADD key *` after the last sequence number of a millisecond moves to the next millisecond; it used to overflow. Streams that already hold other IDs stay readable; see the stream notes under [Commands](#commands).
- **`DEL` counts each key once.** `DEL a a` replies `1` when `a` existed; it used to reply `2`. `EXISTS` is unchanged.
- **`ZADD` refuses NaN on every path** with `ERR value is not a valid float`. Both wire protocols already refused it (the line protocol and RESP with `Protocol error: Invalid score`); the embedded API (`Database::zadd`, `Database::execute`) used to store it.

## Roadmap

No dates are attached to these. Roughly in priority order:

- Storage format 2 as the default for new databases, once its layout is frozen and its remaining costs are settled
- Binary-safe values, and Redis-shaped replies and options where they differ today (`XRANGE`, multi-field `HSET`, `SET` options)
- Key expiry (`EXPIRE`, `TTL`)
- Key iteration (`SCAN`), `MGET`/`MSET` and JSON path queries
- Starting the optimized server from the binary
- Transactions and pub/sub

## Contributing

Bug reports, feature requests and pull requests are welcome. See [CONTRIBUTING.md](CONTRIBUTING.md).

## License

DiskDB is released under the [MIT License](LICENSE).

## Acknowledgments

- [RocksDB](https://rocksdb.org/), the storage engine
- [Tokio](https://tokio.rs/), the async runtime
- [Redis](https://redis.io/), the inspiration for the command set
