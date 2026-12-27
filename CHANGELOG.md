# Changelog

All notable changes to DiskDB are recorded in this file.

The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/). Releases are named after the `version` in `Cargo.toml` and tagged `v<version>`; see [RELEASING.md](RELEASING.md). Each release has an **Upgrade notes** section: read it before replacing a running binary.

## [Unreleased]

### Upgrade notes

- **Nothing is converted, and a database that does not use expiry is not changed at all.** The layout of storage format 2 is the same. The first write that stores an expiry time changes the database's format record from `(2, 2)` to `(3, 2)` (format version 3, readable by version 2), in the same atomic write.
- **Going back to 3.0.0** with a database marked `(3, 2)`: 3.0.0 opens it, hides expired keys and keeps expiry times on writes, but it has no expiry commands and no sweeper, so expired keys stay on disk; its `diskdb migrate` refuses the database as written by a newer version. A database in which no expiry time was ever stored goes back without any difference.
- **A background task now reads the database.** On a format-2 database the server starts a sweeper that looks at up to 1,000 keys every 100 ms once any key has an expiry time, and nothing while none has. `DISKDB_EXPIRE_SWEEP_INTERVAL_MS=0` turns it off.
- **The `SET` options `EX`, `PX`, `EXAT`, `PXAT` and `KEEPTTL` now work** in a format-2 database, where 3.0.0 refused them. A program that relied on the refusal now sets keys that expire.
- **The system clock matters** once keys have expiry times: they are absolute Unix times. Keep the clock synchronised. See "Key expiry" in the README for what the sweeper does when the clock jumps.
- **Every command now takes a shared lock** that `EXEC` takes exclusively, so that a transaction runs alone. Commands run concurrently as before; a pipelined `GET`/`SET` benchmark showed no difference. While an `EXEC` runs, and while one waits to start, other commands wait: a long transaction is a pause for every client.
- **`redis-py`'s `pipeline()` now runs as a transaction** against a format-2 database, since `MULTI` and `EXEC` exist; with 3.0.0 it failed with `unknown command` unless called with `transaction=False`.
- **`INFO` has a ninth section, `transactions`.**
- **Programs that use DiskDB's Rust types** need changes to compile: `Request` has new variants (`SetEx`, `GetEx`, `GetDel`, `Expire`, `Ttl`, `Persist`) and `Request::SetWith` a new field `expiry`; `Config` has four new fields; `CommandEngine` has three new methods with default bodies; `FormatMarker`'s constant `MAX_SUPPORTED_FORMAT_VERSION` is 3. For transactions: `Request` has the variants `Multi`, `Exec`, `Discard`, `Watch` and `Unwatch`; `Config` and `ConnectionLimits` have the field `max_transaction_commands`; `CommandEngine` has the methods `holds_expired` and `begin_transaction`, with default bodies.

### Added

- **Key expiry**, in storage format 2: `EXPIRE`, `PEXPIRE`, `EXPIREAT`, `PEXPIREAT` with `NX`, `XX`, `GT` and `LT`; `TTL`, `PTTL`, `EXPIRETIME`, `PEXPIRETIME`; `PERSIST`; `SET` with `EX`, `PX`, `EXAT`, `PXAT` and `KEEPTTL` (over RESP, combined with `NX`, `XX` and `GET`); `SETEX`, `PSETEX`; `GETEX` with `EX`, `PX`, `EXAT`, `PXAT` and `PERSIST`. Replies and error texts are those of Redis 8. A key is gone for every command from the millisecond it expires; `SET` without `KEEPTTL` and `MSET` clear the expiry time and every other write to a live value keeps it; a time that has already passed deletes the key at once. All but the `SET` options work in the line protocol too.
- **`GETDEL`**, in both storage formats.
- **A sweeper that removes expired keys in the background**, started by both servers on a format-2 database and stopped on shutdown. It walks the keys in order with a budget per run, deletes each expired key under its per-key lock in one write, and rests while no key has an expiry time. It removes nothing while the system clock is more than 10 seconds ahead of the time that really passed, until the clock is back or five minutes have gone by. Settings: `DISKDB_EXPIRE_SWEEP_INTERVAL_MS` (default 100, `0` is off), `DISKDB_EXPIRE_SWEEP_BUDGET` (1000, `0` is off), `DISKDB_EXPIRE_CLOCK_JUMP_MS` (10000), `DISKDB_EXPIRE_CLOCK_HOLD_SECS` (300); an invalid value stops the server with exit status 2. `diskdb check` and `diskdb migrate` start no sweeper.
- **`INFO expiry`**, a new section: `expire_sweeper`, `expire_sweep_interval_ms`, `expire_sweep_budget`, `expired_keys`, `expire_sweep_runs`, `expire_sweep_keys_scanned`, `expire_sweep_passes`, `expire_sweep_skipped_clock_jumps`, `expire_sweep_errors`, `keys_with_expiry_at_last_pass`. `expired_keys` is also in `INFO stats`. The metrics endpoint has the same numbers as `diskdb_expire_sweeper_enabled`, `diskdb_expired_keys_total`, `diskdb_expire_sweep_runs_total`, `diskdb_expire_sweep_keys_scanned_total`, `diskdb_expire_sweep_passes_total`, `diskdb_expire_sweep_clock_skips_total`, `diskdb_expire_sweep_errors_total` and `diskdb_keys_with_expiry_at_last_pass`. The new commands have `cmdstat_` lines of their own.
- **Transactions**, in storage format 2: `MULTI`, `EXEC`, `DISCARD`, `WATCH` and `UNWATCH`, in both servers, over TCP, TLS and the Unix socket, in RESP and in the line protocol. Everything the commands of a transaction write goes to disk as one RocksDB write batch, so after a crash a transaction is there whole or not at all; no other command runs while `EXEC` does; each command sees what the ones before it did and replies what it would reply alone; the clock is read once per `EXEC`. A command that cannot be queued makes `EXEC` reply `EXECABORT` and run nothing; a command that fails while it runs has its error in its place in the reply and the others apply; a storage error fails the whole `EXEC` with nothing written. `WATCH` makes `EXEC` reply a nil array and run nothing when a watched key was written by any connection or transaction, expired, or was removed by the sweeper. A connection that closes inside `MULTI` runs nothing. See "Transactions" in the README.
- **`DISKDB_MAX_TRANSACTION_COMMANDS`** (default 1048576, at least 1): the most commands a connection may queue between `MULTI` and `EXEC`. The queue is also bounded by `DISKDB_MAX_REQUEST_BYTES`. An invalid value stops the server with exit status 2.
- **`INFO transactions`**, a new section: `transactions_executed`, `transaction_commands_executed`, `transactions_aborted_by_watch`, `transactions_discarded_by_errors`, `transactions_discarded`, `transactions_failed`, `watched_keys`, `watching_clients`. The metrics endpoint has them as `diskdb_transactions_executed_total`, `diskdb_transaction_commands_executed_total`, `diskdb_transactions_aborted_by_watch_total`, `diskdb_transactions_discarded_by_errors_total`, `diskdb_transactions_discarded_total`, `diskdb_transactions_failed_total`, `diskdb_watched_keys` and `diskdb_watching_clients`. The five commands have `cmdstat_` lines, the commands of a transaction are counted as themselves, and a slow `EXEC` is in the slow log.
- **Embedded API for transactions**: `CommandExecutor::transaction(requests, watch)` and `CommandExecutor::watch`, with `TransactionOutcome` and `Watch`.
- **Python client**: `transaction(commands)`, `watch(*keys)` and `unwatch()`.
- **Embedded API**: `Database::set_with_ttl`, `expire`, `expire_at`, `ttl`, `persist` and `sweep_expired`; `diskdb::sweeper::Sweeper` for a program that wants the background task without a server.
- **Python client**: `set(..., ex=, px=, exat=, pxat=, keepttl=, nx=, xx=, get=)`, `setex`, `psetex`, `getex`, `getdel`, `expire`, `pexpire`, `expireat`, `pexpireat`, `ttl`, `pttl`, `expiretime`, `pexpiretime` and `persist`.

### Changed

- **`MULTI`, `EXEC`, `DISCARD`, `WATCH` and `UNWATCH`** were `ERR unknown command`.
- **`SET` with `EX`, `PX`, `EXAT`, `PXAT` or `KEEPTTL`** sets the key, where 3.0.0 replied `ERR SET option <name> is not supported: key expiry is not implemented ...`. In a format-1 database the options that store a time are refused with `ERR SET WITH EX is not supported by this database: key expiry needs storage format 2 ...`, and `KEEPTTL` is accepted.
- **`EXPIRE`, `TTL`, `SETEX` and the other new commands** were `ERR unknown command`. In a format-1 database those that would store an expiry time are refused with an error that names `diskdb migrate --to 2`; `TTL` and its siblings reply `-1` or `-2`, and `PERSIST` replies `0`.
- **`INFO`** has the new section `expiry`, and `INFO stats` the new line `expired_keys`.
- **`storage_format` in `INFO server`** is the layout of the database, 1 or 2, as before; the format record of a database with expiry times says format version 3.
- **A database that needs a reader of format version 3** is opened (as a format-2 layout) where 3.0.0 refused it; one that needs version 4 or later is refused as before, and the error now says `this binary supports format version 3`.

### Known differences from Redis

- `EXEC` stops every other command while it runs; keep transactions short.
- A watched key counts as written when a write command named it and did not fail, also when nothing changed: some transactions are retried that Redis would run.
- A command whose arguments cannot be read is refused when queued and discards the transaction; Redis reports it from `EXEC` and runs the rest. `AUTH`, `HELLO` and `BACKUP` cannot be queued.
- No transactions in a format-1 database: `MULTI` and `WATCH` are refused with an error that names `diskdb migrate --to 2`.
- In the line protocol `EXEC` prints the replies one after another without delimiting them.
- `expired_keys` counts keys removed by the sweeper only, not those removed by a command that found them expired.
- Expired keys are found by a walk over all keys, not by an index or by sampling: disk space comes back within one walk.
- The options of `SET` do not exist in the line protocol.
- No `RENAME`, `COPY`, `OBJECT`, `TOUCH`, `EXPIRE` on a format-1 database, or keyspace notifications.

## [3.0.0] - 2026-12-27

Everything since `v2.0` (June 2025, Cargo version 0.1.0), the only earlier release. The server was reworked in this period: it is not a drop-in replacement for the `v2.0` build, so read the upgrade notes. Where a note below says "earlier builds", it means `v2.0` and the builds of `main` between it and this release.

### Upgrade notes

- **Your existing database keeps working and is not converted.** A database opens in the storage format it was created in. Data from before the format record existed is stamped as format 1 the first time it is opened, and left as it is.
- **New databases are created in storage format 2**, which no earlier build can open. To keep creating format-1 databases, set `DISKDB_STORAGE_FORMAT=1` when the database is first created.
- **Going back to an older build.** An older build cannot open a format-2 database: stop the server and run `diskdb migrate --to 1` first, or start the older build on a format-1 backup. Builds from before the format record existed, `v2.0` (Cargo version 0.1.0) among them, must never be pointed at a format-2 database; they do not check the record.
- **Streams and the build of commit `50d8bff`.** Stream entries now keep the order of their fields and repeated fields. The `50d8bff` build reads a format-2 stream entry only when its fields are in ascending order without repeats, so it reports as corrupt a format-2 stream in which this version wrote an entry with fields in another order or a field twice. Format-1 databases are not affected. Do not move a format-2 database with streams back to that build.
- **Content digests of `diskdb check` and `diskdb migrate` changed** for databases with multi-field stream entries: the digest now depends on field order. Do not compare a digest computed by the `50d8bff` build with one computed by this version.
- **The server listens on `127.0.0.1` by default.** It used to listen on all interfaces. Set `DISKDB_BIND=0.0.0.0` (or an address) for remote access; on a non-loopback address the server then refuses to start without a password (`DISKDB_PASSWORD` or `DISKDB_PASSWORD_FILE`) unless `DISKDB_PROTECTED_MODE=off`.
- **The Docker image needs a password to start**, because it binds to `0.0.0.0`. It now runs as the unprivileged user `diskdb` (uid 10001), keeps its data in the volume `/data` (`/data/db`, backups in `/data/backups`), and uses the binary as its entrypoint. A host directory mounted at `/data` must be writable by uid 10001. The previous image ran as root and stored the database in `/app/diskdb`.
- **Invalid settings stop the server** with exit status 2 instead of being ignored. Check your environment for values such as `DISKDB_PORT=99999` or `DISKDB_USE_TLS=maybe` before upgrading.
- **Redis clients and line-protocol clients share one port.** A request that begins with `*` is read as a RESP request. The Rust and Python clients in this repository now speak RESP; the Go client still uses the line protocol.
- **`XRANGE` over RESP replies with one array per entry**, `[id, [field, value, ...]]`, as Redis does, where it replied with one flat array. Update the Python client of this repository together with the server: an older copy of it cannot read the new reply, while the new one reads both. A program that split the flat reply itself must be changed. `redis-py`'s `xrange()` now works without a workaround. The line protocol prints what it always did.
- **`INFO` has a new shape.** It replies with sections of `name:value` lines ending in `\r\n`, as Redis does, instead of four lines separated by `\n`. The `version` and `engine` lines are still there; a program that compared the whole reply must be changed.
- **`LPOP key count` and `RPOP key count` on a missing key** reply over RESP with the nil array (`*-1`) instead of the nil string (`$-1`). Clients show both as nil.
- **Slow commands are written to the server log.** A command that takes 10 ms or more is logged at warning level with its first arguments, so keys and the first 64 bytes of values can reach the log, where earlier builds never logged a command. Passwords are never logged. Set `DISKDB_SLOWLOG_MS=0` to turn this off, or raise the threshold, if your log is read by people who must not see keys.
- **The metrics endpoint is off unless `DISKDB_METRICS_PORT` is set.** When you set it, the port asks for no password and listens on the address `DISKDB_BIND` names: keep it behind a firewall.
- **Programs that embed DiskDB or use its Rust types** need changes to compile: `Request` has new variants, `Config` has two new fields, and `StreamEntry::fields` and `Request::XAdd::fields` changed type. See **Changed**.
- Replies to some other requests changed. They are listed under **Changed** below; the ones most likely to affect a program are the stream ID rule, strict integers, `DEL` counting a repeated key once, and `HSET` and `SET` accepting more arguments.

### Added

- **Storage format 2**, the default for new databases. Each value has a binary layout of its own, and a list, set, hash, sorted set or stream of more than 128 entries or 4096 bytes is stored as one record per entry, so changing one entry no longer rewrites the whole collection. Its layout is frozen by a test. Costs and measurements are in `docs/storage-format-2-tuning.md`. `DISKDB_FORMAT2_TUNING=off` opens a format-2 database without its RocksDB index and read settings.
- **`diskdb migrate --to <1|2>`** converts a database between storage formats in either direction. It never works in place: it builds a verified copy beside the database, swaps the two and keeps the original. `--check-only` lists the keys that cannot be migrated; `--resume` finishes or cleans up an interrupted migration.
- **`diskdb check`** reads a whole database, reports problems (exit status 3) and prints a content digest that can be compared between two databases.
- **Password authentication**: `DISKDB_PASSWORD` or `DISKDB_PASSWORD_FILE`, the `AUTH` command, and a connection closed after five failed attempts in a row. **Protected mode** (`DISKDB_PROTECTED_MODE`, on by default) refuses a non-loopback TCP address without a password.
- **Redis protocol (RESP2)** beside the line protocol, detected per request, with `HELLO`, `QUIT`, `SELECT`, `CLIENT` and `COMMAND` for client set-up. One RESP request may be up to `DISKDB_MAX_REQUEST_BYTES` (64 MiB by default); smaller limits apply before authentication. RESP3 is not supported.
- **Durability modes**: `DISKDB_SYNC=always|everysec|no` (default `everysec`), with a background thread that syncs the write-ahead log once a second.
- **`DISKDB_WAL_RECOVERY=point-in-time|strict`**. A damaged write-ahead log is reported with a `WRITE-AHEAD LOG DAMAGED` line at error level; `strict` refuses to start instead of dropping the writes after the damage.
- **Graceful shutdown** on `SIGTERM` and `SIGINT`: the server stops listening, lets running commands finish, waits up to `DISKDB_SHUTDOWN_TIMEOUT` seconds (default 5), syncs and flushes, and exits with status 0.
- **Unix domain socket** listener: `DISKDB_UNIX_SOCKET`, `DISKDB_UNIX_SOCKET_PERM` (default `600`), and `DISKDB_TCP=off` to serve on the socket only.
- **Embedded API**: `diskdb::Database` runs the engine inside a Rust program without a server, and can be served at the same time by a server started from the same handle. `Server::bind()` returns the listening address before serving, and `start_with_shutdown(future)` stops the server from a program.
- **`BACKUP [name]`** writes a consistent snapshot (a RocksDB checkpoint) under `DISKDB_BACKUP_PATH` (default `<data directory>-backups`) while the server runs.
- **`INFO [section]`** reports on the server in the format of Redis, in the sections `server`, `clients`, `memory`, `persistence`, `stats`, `commandstats` and `storage`: connections, commands processed and failed, per-command call counts and times, latency percentiles, the state of the write-ahead log sync and of the last backup, resident memory, and what RocksDB reports about itself (estimated keys, sizes, pending compaction, write stalls, background errors). `redis-cli info` and `redis-py`'s `info()` read it.
- **Slow log**: a command that takes at least `DISKDB_SLOWLOG_MS` milliseconds (default 10; `0` turns it off) is kept in a ring of the 128 most recent slow commands and written to the log at warning level. `SLOWLOG GET [count]`, `SLOWLOG LEN` and `SLOWLOG RESET` read and clear it. At most 8 arguments of 64 bytes each are kept per entry, and the arguments of `AUTH` and `HELLO ... AUTH` are never recorded.
- **Prometheus metrics endpoint**: with `DISKDB_METRICS_PORT` set, `GET /metrics` on that port, on the address `DISKDB_BIND` names, serves the numbers of `INFO` in the Prometheus text format (`diskdb_command_calls_total`, the histogram `diskdb_command_duration_seconds`, `diskdb_rocksdb_*`, ...). It asks for no password and uses no TLS, and it serves numbers and command names only: no key names, values, slow-log entries, passwords or paths. Unset, the default, there is no endpoint. `0` lets the operating system pick the port, reported in a `listening metrics` line.
- **Commands**: `HSCAN`, `SSCAN` and `ZSCAN` with an optional `COUNT`; `LPOP` and `RPOP` with a count; `DECRBY`; `HSET` with several fields in one write, `HMGET`, `HLEN`; `MSET` (all keys in one write), `MGET`, `STRLEN`, `SETNX`; `DBSIZE` (exact, walks every key); `SLOWLOG`.
- **`SET key value [NX | XX] [GET]`** over RESP. The options that need key expiry (`EX`, `PX`, `EXAT`, `PXAT`, `KEEPTTL`) are refused with an error that says so, and nothing is set; they are never ignored. In the line protocol `SET` has no options: everything after the key is the value.
- **Rust API**: `db.executor().metrics()` gives an embedding program the counters, with `Metrics::info` and `Metrics::prometheus` for the texts; `Request` variants `SetWith`, `SetNx`, `StrLen`, `MGet`, `MSet`, `HSetMany`, `HMGet`, `HLen`, `XRangeEntries`, `InfoSection`, `DbSize` and `Slowlog`; `Storage` trait methods `stats`, `key_count` and `set_strings`, with default bodies; `Config` fields `slowlog_ms` and `metrics_port`.
- **Settings**: `DISKDB_SLOWLOG_MS`, `DISKDB_METRICS_PORT`, `DISKDB_BIND`, `DISKDB_MAX_LINE_BYTES` (1 MiB), `DISKDB_MAX_REQUEST_BYTES`, `DISKDB_IDLE_TIMEOUT`, `DISKDB_CACHE_MB`, `DISKDB_STORAGE_FORMAT`. `DISKDB_PORT=0` lets the operating system pick a port, which the server prints in its `listening tcp` line.
- **Python client**: `password` and `unix_socket_path` options.
- **Packaging and tests**: Linux x86_64 and aarch64 builds and tests in CI; a multi-stage Docker image with a health check, built and smoke-tested in CI; a soak test (`scripts/soak/run.sh`) run in CI on both Linux architectures; a release workflow that attaches Linux binaries to a GitHub release when a `v*` tag is pushed. `DISKDB_PORTABLE=1` builds the C code without `-march=native`.
- MIT `LICENSE` file.

### Changed

- **`XRANGE` over RESP replies with one array per entry**, `[id, [field, value, ...]]`, as Redis does. It used to reply with one flat array of IDs, fields and values. The Python client of this repository reads both from this version on; an older copy of it cannot read the new reply. `redis-py`'s `xrange()`, which failed on the flat reply, works without the `set_response_callback` workaround. A line-protocol `XRANGE` prints what it always did. In the Rust API the RESP parser turns `XRANGE` into `Request::XRangeEntries`; `Request::XRange`, which a line and an embedding program use, replies with the flat array as before.
- **`INFO` reports on the server.** It used to reply with four lines separated by `\n` (a title, the version, the engine) and ignore its argument. It now replies with sections, lines ending in `\r\n`, and `INFO <section>` with that section alone. The `version` and `engine` lines are still there, and `server:diskdb` and `storage_format` are new.
- **`LPOP key count` and `RPOP key count` on a missing key** reply over RESP with the nil array (`*-1`), as Redis does, where builds of `main` before this release replied with the nil string (`$-1`). Without a count, and in the line protocol, nothing changed. (`v2.0` had no count: `LPOP key 2` was an argument-count error. In the Rust API `Request::LPop` and `Request::RPop` have a new `count: Option<usize>` field.)
- **`SET` with more than a key and a value, over RESP,** was refused by builds of `main` before this release with `Protocol error: SET options are not supported`. `NX`, `XX` and `GET` now work; `EX`, `PX`, `EXAT`, `PXAT` and `KEEPTTL` are refused with `ERR SET option <name> is not supported: key expiry is not implemented, so a key cannot be given a time to live`; anything else is `ERR syntax error`. The line protocol is unchanged.
- **`HSET` takes several fields.** `HSET h a 1 b 2` used to be an argument-count error; it now sets both and replies `2`. A line `HSET h a 1 b` (not whole pairs) is still an error. One field and one value behave as before.
- **A command that takes 10 ms or more is logged at warning level**, with its first arguments, and kept in the slow log. `DISKDB_SLOWLOG_MS=0` turns both off. Keys and the first 64 bytes of values can so reach the server log, where before no command was ever logged; passwords cannot.
- **In the Rust API**, `Request` has new variants (listed under **Added**), so a `match` on it without a wildcard arm no longer compiles, and `Config` has two new fields, so a `Config` built without `..Config::default()` no longer compiles. The stored layout of both formats is unchanged.
- **Stream IDs follow the Redis rule.** `XADD` accepts only `*`, `<ms>-*`, `<ms>` and `<ms>-<seq>`, requires an explicit ID to be greater than the stream's last ID, refuses `0-0`, and replies with the ID in canonical form. `XRANGE` returns entries in numeric ID order, reads `<ms>` as an end bound as the whole millisecond, accepts `+` as a start and `-` as an end, and reports an invalid bound for a missing key too. Error texts are those of Redis. Streams that already hold other IDs stay readable.
- **Stream entries keep the order of their fields, and repeated fields.** `XADD s * b 1 a 2 b 3` stores and returns `b 1 a 2 b 3`; it used to keep one `b`, in no fixed order. In the Rust API `StreamEntry::fields` and `Request::XAdd::fields` are a `Vec<(String, String)>`.
- **Integers follow the Redis rule.** A leading `+`, leading zeros, `-0` and surrounding spaces are refused, in an argument (`INCRBY n +5`, `LRANGE l 00 -1`) and in a stored value (`INCR` on a key that holds `+5` or `05` replies `Value is not an integer` and leaves the value alone). Stored text is not rewritten.
- **`DEL` counts each key once**: `DEL a a` replies `1` when `a` existed. `EXISTS` is unchanged.
- **`ZADD`** refuses NaN on every path, including the embedded API, and refuses a score that overflows or underflows (`1e400`, `1e-400`) with `ERR value is not a valid float`. It stores `-0` as `0`. Values already stored are not rewritten.
- **`XRANGE` with a negative `COUNT`** replies with an empty array instead of an error. `COUNT +5` and `COUNT 05` are errors.
- **`SMEMBERS` and `HGETALL` reply in ascending byte order** in a format-2 database. Format 1 returns them in no particular order, as before.
- **Array replies on the line protocol** are written one item per line, without blank lines.
- **Invalid UTF-8** gets an error reply; the connection used to be dropped.
- **A line needs its terminator.** A line-protocol request cut off before its `\n` by the end of the connection is dropped; it used to be executed.
- **Request limits.** A line longer than `DISKDB_MAX_LINE_BYTES` gets an error reply and the connection is closed. With a password set, lines and RESP requests are capped at 16 KiB before `AUTH`.
- **`DISKDB_MAX_CONNECTIONS` is enforced**: connections beyond the limit are closed on accept. `0` is refused at startup.
- **Invalid settings stop the server at startup** with exit status 2 and a message naming the variable and the value: numeric settings that are not a number in range, on/off settings with another value, and `DISKDB_USE_TLS` values other than `true`/`1`/`on`/`yes` and `false`/`0`/`off`/`no`. An empty path variable counts as unset.
- **`diskdb check` exits with status 3** for a table file it cannot read; it used to stop with status 1.
- **Backup names** may not end in `.tmp`. An unnamed `BACKUP` whose name is taken gets a numbered name instead of failing.
- **A TLS handshake must finish within 10 seconds**, or within `DISKDB_IDLE_TIMEOUT` if that is shorter.
- **RocksDB settings**: LZ4 compression, a 10-bit bloom filter and a block cache of `DISKDB_CACHE_MB` megabytes (default 64).
- The Rust and Python clients use RESP. The Python client no longer waits 0.5 s for array replies.
- The Docker image is a multi-stage build on Debian 13 with a slim runtime image, a non-root user, a `/data` volume and a health check (see the upgrade notes).

### Fixed

- Commands that read, change and write a value (`INCR`, `LPUSH`, `HSET`, ...) could lose updates under concurrency; they are serialised per key.
- A client that stopped reading its replies stalled every other connection. Replies are now written by a writer thread, with a thread that watches the runtime.
- A large pipeline written before any reply was read left the connection stuck for ever. The server now reads ahead, up to `DISKDB_MAX_REQUEST_BYTES`, while replies are waiting to be sent.
- A second `SIGTERM` or `SIGINT` during shutdown crashed the server; it now exits at once with status 1, and acknowledged writes are recovered from the write-ahead log at the next start.
- `XADD key *` overflowed after the last sequence number of a millisecond; stream IDs were compared as text; automatically generated IDs could repeat.
- `INCR` overflow, out-of-range `LRANGE` and `ZRANGE` indexes and NaN scores are handled instead of failing or corrupting the reply.
- `BACKUP x` destroyed an existing backup named `x.tmp`. Concurrent backups are serialised.
- A TCP connection that never completed its TLS handshake kept its connection slot for ever. Over TLS, an error reply sent just before closing a connection could be lost.
- `JSON.DEL` deleted keys of any type; it is restricted to JSON keys.
- The server deleted any data directory whose path contained `test_db` at startup.
- The server stopped accepting connections after an accept error.
- `OptimizedServer` could hold back replies until more input arrived.
- C parser and memory pool (`c_parser` and `memory_pool` features): a use-after-free and a double free when parsers shared an arena, an unbounded number buffer in `INCRBY`/`DECRBY`, and a pointer copied on `PooledString` clone.
- `DISKDB_PORT=99999` and similar values silently listened on port 6380.
- The count of failed `AUTH` attempts was never reset by a success.

### Removed

- Dead code: `db.rs`, `legacy.rs`, `commands/get.rs`, `commands/set.rs`, and the unused `sha2` dependency.

### Security

- The default bind address is loopback, and a non-loopback address needs a password (protected mode).
- Unauthenticated connections are limited to 16 KiB requests of at most 10 arguments, so a client without the password cannot make the server buffer large requests.
- The slow log and the warning-level log line for a slow command hold the command's first arguments: keys and the first 64 bytes of values. Anyone who can run `SLOWLOG GET` (which needs `AUTH` when a password is set) or read the server log sees them. `DISKDB_SLOWLOG_MS=0` turns both off.
- The metrics endpoint (`DISKDB_METRICS_PORT`, off by default) asks for no password and uses no TLS, on the address `DISKDB_BIND` names. It serves no key names or values, but it does show how busy the server is, which commands are used, how much data there is and the version. Keep the port behind a firewall.
- The password is never logged, in the slow log either, and is redacted in `Debug` output. Without TLS it crosses the network in clear text: use `DISKDB_USE_TLS` for remote access.

## Earlier history

No changelog was kept before this file. The only earlier release is the tag `v2.0` of June 2025 (commit `d36a077`), whose `Cargo.toml` carries the version 0.1.0. Version 3.0.0 is the first release whose tag (`v3.0.0`) and `Cargo.toml` version agree, and the first to follow [Semantic Versioning](https://semver.org/).

[Unreleased]: https://github.com/transybao1393/DiskDB/compare/v3.0.0...HEAD
[3.0.0]: https://github.com/transybao1393/DiskDB/compare/v2.0...v3.0.0
