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
- **Plain-text protocol.** One command per line over TCP, with optional TLS. You can talk to it with `nc` or `telnet`.
- **Small codebase.** Roughly 5,000 lines of Rust, plus an optional C parser and memory pool behind feature flags.

DiskDB does **not** speak the Redis wire protocol (RESP). `redis-cli`, `redis-py`, `ioredis`, Jedis and other Redis clients will not work with it. Use the clients in this repository or a raw TCP connection.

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

The server listens on `127.0.0.1:6380`, so it is reachable only from the same machine, and stores its data in `./diskdb`. Set `DISKDB_BIND=0.0.0.0` to accept connections from other hosts. Set `RUST_LOG=info` to see log output.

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
make docker-build     # docker build -t diskdb:0.1.0 .
make docker-run       # docker run -p 6380:6380 --rm diskdb:0.1.0 (the image sets DISKDB_BIND=0.0.0.0)
```

### Release tarballs

`make release-macos-arm`, `make release-macos-intel`, `make release-linux-x64` and `make release-linux-arm` build a binary for one target and package it under `builds/`. A macOS Apple Silicon tarball is checked in at `builds/diskdb-0.1.0-macos-aarch64.tar.gz`.

Linux binaries for x86_64 and aarch64 are built by the [CI workflow](.github/workflows/ci.yml) on every push to `main` and attached to the workflow run as artifacts. Set `DISKDB_PORTABLE=1` when building a binary to run on another machine; without it the C code is compiled with `-march=native`.

## Configuration

DiskDB is configured with environment variables. There is no config file and the binary takes no command-line flags.

| Variable | Default | Meaning |
|---|---|---|
| `DISKDB_BIND` | `127.0.0.1` | IP address to listen on. Use `0.0.0.0` (or `::`) for all interfaces |
| `DISKDB_PORT` | `6380` | TCP port to listen on |
| `DISKDB_PATH` | `diskdb` | RocksDB data directory |
| `DISKDB_BACKUP_PATH` | `<DISKDB_PATH>-backups` | Directory that `BACKUP` writes to |
| `DISKDB_USE_TLS` | `false` | Set to `true` or `1` to require TLS |
| `DISKDB_CERT_PATH` | unset | Certificate file; required when TLS is on |
| `DISKDB_KEY_PATH` | unset | Private key file; required when TLS is on |
| `DISKDB_MAX_CONNECTIONS` | `1000` | Connections beyond this limit are closed on accept |
| `DISKDB_MAX_LINE_BYTES` | `1048576` | Longest accepted request line. A longer line gets an error reply and the connection is closed |
| `DISKDB_IDLE_TIMEOUT` | `0` | Seconds a connection may stay silent before it is closed. `0` means no timeout |
| `DISKDB_CACHE_MB` | `64` | RocksDB block cache size in megabytes |

For TLS, the certificate file is tried first as a PKCS#12 bundle with an empty password, then as a PEM certificate paired with a PKCS#8 PEM key.

```bash
DISKDB_PORT=7000 DISKDB_PATH=/var/lib/diskdb RUST_LOG=info ./target/release/diskdb
```

## Commands

| Type | Commands |
|---|---|
| Strings | `SET`, `GET`, `INCR`, `DECR`, `INCRBY`, `DECRBY`, `APPEND` |
| Lists | `LPUSH`, `RPUSH`, `LPOP`, `RPOP`, `LRANGE`, `LLEN` |
| Sets | `SADD`, `SREM`, `SISMEMBER`, `SMEMBERS`, `SCARD` |
| Hashes | `HSET`, `HGET`, `HDEL`, `HGETALL`, `HEXISTS` |
| Sorted sets | `ZADD`, `ZREM`, `ZRANGE` (optional `WITHSCORES`), `ZSCORE`, `ZCARD` |
| JSON | `JSON.SET`, `JSON.GET`, `JSON.DEL` |
| Streams | `XADD`, `XRANGE` (optional `COUNT n`), `XLEN` |
| Keys | `TYPE`, `DEL`, `EXISTS` |
| Server | `PING`, `ECHO`, `INFO`, `BACKUP` |

Notes on behaviour that differs from what the command names suggest:

- **JSON paths.** Only the root path (`$` or `.`) works. `JSON.GET doc $.name` returns an error; fetch the whole document and pick the field in your application.
- **`HSET`** takes exactly one field and one value per call.
- **`FLUSHDB`** is recognised but always returns an error. To wipe the database, stop the server and delete the data directory.
- **`INFO`** returns only the version and the storage engine name, as a four-line reply.
- **`BACKUP [name]`** writes a consistent snapshot of the whole database to `<backup directory>/<name>` while the server keeps running, and replies with that path. Without a name it uses `backup-<timestamp>`. Names may contain only letters, digits, `-`, `_` and `.`, and an existing backup is never overwritten. A backup is a complete database directory: to restore, stop the server and start it with `DISKDB_PATH` pointing at a copy of the backup. Keep the backup directory on the same filesystem as the data so that unchanged files are hard-linked instead of copied.
- **Expiry.** There is no `EXPIRE`, `TTL` or `SET ... EX`. Keys live until deleted.
- Using a command on a key of another type returns a `WRONGTYPE` error, as in Redis.

Not implemented: `MGET`/`MSET`, `KEYS`/`SCAN`, `RENAME`, set algebra (`SINTER`, `SUNION`, `SDIFF`), `ZRANK`/`ZREVRANGE`, pub/sub, transactions, Lua scripting, `AUTH`, multiple databases, replication and clustering.

## Protocol

Requests are a single line of whitespace-separated tokens ending in `\n`. Command names are case-insensitive.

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

Consequences of this format:

- **Whitespace is not preserved.** The value of `SET`, `APPEND`, `ECHO` and `JSON.SET` is the rest of the line re-joined with single spaces, so leading, trailing and repeated spaces are lost. Every other argument must be a single token with no spaces. There is no quoting: `SET k "a b"` stores the quotes as part of the value.
- **Values cannot contain newlines** and are not binary-safe.
- **Replies are not self-describing.** A stored string `OK`, `(nil)` or `42` looks the same as a status, a missing key or an integer.
- **Arrays have no length prefix.** A client cannot tell where an array reply ends except by knowing the expected size or waiting for a timeout. The Python client waits up to 0.5 seconds after the last item, so `lrange`, `smembers`, `hgetall`, `zrange` and `xrange` are slow.

## Clients

### Python

> **Do not run `pip install diskdb`.** That name on PyPI belongs to an unrelated project. Install the client from this repository instead.

```bash
pip install ./clients/python
```

The client needs Python 3.7 or later and has no dependencies.

```python
from diskdb import DiskDB

with DiskDB(host="localhost", port=6380) as db:
    # Strings and counters
    db.set("user:1000", "Ada")
    db.get("user:1000")                    # "Ada"
    db.incr("visits")                      # 1

    # Lists
    db.rpush("jobs", "email", "invoice")   # 2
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

`db.pipeline()` exists for code organisation only. It sends each command immediately and does not batch them.

More examples are in [`clients/python/examples.py`](clients/python/examples.py).

### Go

[`clients/golang_adapter.go`](clients/golang_adapter.go) is a single-file client (`package diskdb`) that supports `NewClient`, `Set`, `Get` and `Close`. It is not published as a Go module; copy the file into your project. For other commands, write lines to the TCP connection directly:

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

The crate exposes `diskdb::OptimizedClient`, an async client with a connection pool and request pipelining, intended for use with the optimized server described under [Performance](#performance).

## How it differs from Redis

| | Redis | DiskDB |
|---|---|---|
| Storage | In memory, optional persistence | On disk in RocksDB, always persisted |
| Dataset size | Bounded by RAM | Bounded by disk |
| Wire protocol | RESP | Line-based text, not RESP-compatible |
| Clients | Large ecosystem | Python and Go clients in this repository |
| Commands | Hundreds | About 40 |
| Expiry, pub/sub, transactions, scripting | Yes | No |
| Replication and clustering | Yes | No, single node |
| Default port | 6379 | 6380, so both can run side by side |

Moving an application from Redis to DiskDB means changing the client library and checking every command against the [command list](#commands). There is no import tool.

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

To measure on your own hardware:

```bash
cargo bench                                   # Criterion benches in benches/
python tests/redis_diskdb_comparison.py       # needs redis-py, a Redis on 6379 and DiskDB on 6380
```

### Optional features

| Cargo feature | Effect |
|---|---|
| `c_parser` | Parse requests with the C parser in `src/native/`. It differs from the default parser: `SET`, `APPEND`, `ECHO` and `JSON.SET` take a single-token value unless it is quoted, and quotes around an argument are stripped |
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
    let config = Config::from_env();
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
├── server.rs             # TCP/TLS accept loop
├── connection.rs         # per-connection read, execute, reply loop
├── protocol.rs           # Request and Response types, Rust parser
├── commands/             # CommandExecutor
├── data_types.rs         # DataType and per-type operations
├── storage/              # Storage trait and RocksDB backend
├── tls.rs                # TLS acceptor setup
├── optimized_server.rs   # OptimizedServer (library only)
├── network/              # buffer pool, pipelined connection, io_uring server
├── client/               # Rust client and connection pool
├── ffi/                  # Rust bindings to the C code (feature-gated)
└── native/               # C parser, arena, slab allocator, memory pool
clients/                  # Python and Go clients
benches/                  # Criterion benchmarks
tests/                    # Rust tests and the Redis comparison script
```

## Testing

```bash
cargo test                                   # Rust tests
cargo bench                                  # Criterion benchmarks
cd clients/python && python -m pytest test_diskdb.py   # Python client; needs pytest and a server on port 6380
```

The tests behind the `c_parser` and `memory_pool` features share global allocator counters, so run them one at a time:

```bash
cargo test --features memory_pool -- --test-threads=1
```

The TLS tests in `tests/tls_test.rs` generate a throwaway certificate and need the `openssl` command-line tool on `PATH`.

CI builds and runs all of the above on Linux x86_64 and aarch64. The `io_uring` feature is not built in CI and is untested.

See [TESTING_GUIDE.md](TESTING_GUIDE.md) for more detail.

## Limitations

- **No multi-command transactions.** Each command is atomic for its own key, but there is no way to group several commands.
- **Collections are stored as one value.** Each list, set, hash, sorted set or stream is read and rewritten in full on every change, so the cost of an update grows with the size of the collection.
- **No authentication.** The server listens only on the loopback interface by default. If you set `DISKDB_BIND` to another address, anyone who can reach the port can read, change and back up all data, so do not expose it to an untrusted network.
- **No expiry or replication.** Backups are manual: `BACKUP` takes a snapshot, but nothing schedules, rotates or prunes them.
- **Protocol constraints** on whitespace, newlines and array framing, as described under [Protocol](#protocol).
- **Values are capped by the line limit.** A request line, including the value it carries, may be at most 1 MiB unless `DISKDB_MAX_LINE_BYTES` is raised.
- **RocksDB tuning is minimal.** LZ4 compression, a 10-bit bloom filter and a configurable block cache are set; write buffers, compaction and durability settings are RocksDB defaults.

## Roadmap

No dates are attached to these. Roughly in priority order:

- A length-prefixed or RESP-compatible protocol, so that values are binary-safe and arrays are framed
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
