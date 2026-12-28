# diskdb-cli

A terminal client for [DiskDB](../README.md): run one command, pipe a script, or work at an interactive prompt with history, completion and built-in help. It also has a few helpers for looking at a running server: live statistics, round-trip latency, `INFO` and the slow log as tables.

It speaks the Redis protocol (RESP2) to the server over TCP, TLS or a Unix socket, and authenticates with `AUTH` when given a password. It is a separate crate with its own `Cargo.lock`: building it does not build the server or RocksDB.

```
$ diskdb-cli
127.0.0.1:6380> SET greeting "hello world"
OK
127.0.0.1:6380> GET greeting
"hello world"
127.0.0.1:6380> MULTI
OK
127.0.0.1:6380(TX)> INCR visits
QUEUED
127.0.0.1:6380(TX)> EXEC
1) (integer) 1
127.0.0.1:6380> help expire

  EXPIRE key seconds [NX | XX | GT | LT]
  summary: Set a key's time to live in seconds; 0 or less deletes it
  group: expiry
```

## Build and install

You need a Rust toolchain (1.87 or later). On Linux, TLS uses the system's OpenSSL, so its headers are needed too (`apt-get install pkg-config libssl-dev`); on macOS nothing else is.

```bash
cd cli
cargo build --release            # the binary is target/release/diskdb-cli
cargo install --path .           # or: install it into ~/.cargo/bin
```

It runs on macOS and Linux. Windows is not supported: the client uses Unix sockets and POSIX terminal calls.

## Connecting

| Option | Meaning |
|---|---|
| `-h`, `--host HOST` | Server host name or address. Default `127.0.0.1` |
| `-p`, `--port PORT` | Server TCP port. Default `6380`, the server's default |
| `-s`, `--socket PATH` | Connect through the server's Unix socket instead of TCP |
| `-u`, `--url URL` | Everything in one argument: `diskdb://[:password@]host[:port]`, `diskdbs://...` for TLS, `unix:///path/to/socket`. Cannot be combined with `-h`, `-p` or `-s` |
| `--tls` | Use TLS, for a server started with `DISKDB_USE_TLS=true` |
| `--cacert FILE` | A PEM certificate, or CA certificate, to trust in addition to the system's. This is how to connect to a server with a self-signed certificate |
| `--insecure` | **Unsafe.** Do not verify the server's certificate or host name. The connection is encrypted, but anyone who can intercept it can read and change it. A warning is printed every time |
| `--askpass` | Ask for the password at a prompt that does not echo |
| `--password-file FILE` | Read the password from a file; one trailing newline is ignored. A file that other users can read gets a warning |
| `--connect-timeout SECONDS` | How long to wait for the connection and the TLS handshake. Default 5; `0` means no limit |
| `--timeout SECONDS` | How long to wait for a reply. Default 60; `0` means no limit. Raise it for a `BACKUP` or `DBSIZE` of a very large database |

```bash
diskdb-cli -h db.internal -p 7000 PING
diskdb-cli -s /run/diskdb/diskdb.sock DBSIZE
diskdb-cli -u diskdbs://db.example:6380 --cacert server.pem --askpass
diskdb-cli -u unix:///run/diskdb/diskdb.sock
```

**Passwords.** The password comes from, in this order: `--askpass`, `--password-file`, a `-u` URL, or the environment variable `DISKDB_CLI_PASSWORD`. There is deliberately no option that takes the password as its value, because the command line is visible to other users in the process list and stays in the shell's history. A password inside a `-u` URL has the same problem; it is accepted, with a warning on standard error. The password is never printed, and is sent again after a reconnect.

In URLs, the user name may be left out or be `default` (the only one the server has), a password with special characters is percent-encoded (`p%40ss` for `p@ss`), `redis://` and `rediss://` are read as `diskdb://` and `diskdbs://`, and the only database is `/0`.

The server's Unix socket never uses TLS, so `--tls` with `-s` is an error. Without TLS, the password and the data cross the network in clear text.

## One command

```bash
diskdb-cli [OPTIONS] COMMAND [ARG...]
```

Everything from the command name on is sent as it is, one argument per shell word, so values may contain spaces, line breaks and leading dashes (`LRANGE jobs 0 -1`). Options of `diskdb-cli` itself go **before** the command.

The exit status is `0` when the server replied without an error, `1` when the reply was an error (it is still printed) or the server could not be reached, and `2` for a mistake on the command line.

```bash
$ diskdb-cli SET greeting "hello world"
OK
$ diskdb-cli LPUSH greeting x; echo "status $?"
WRONGTYPE Operation against a key holding the wrong kind of value
status 1
$ visits=$(diskdb-cli INCR visits)        # raw output in a pipe: just the number
```

`-x` takes the last argument from standard input, for values that are awkward on a command line. One trailing newline is dropped; everything else is kept:

```bash
diskdb-cli -x SET page < page.html
date | diskdb-cli -x SET last-run
```

`diskdb-cli help` and `diskdb-cli help SET` print the built-in command help without connecting.

## Commands from standard input

When no command is given and standard input is not a terminal, each line is one command, with the [quoting rules](#quoting) of the prompt. Blank lines are skipped, and a line `quit` ends the input.

```bash
printf 'SET a 1\nINCR a\nGET a\n' | diskdb-cli
diskdb-cli < setup.txt
```

Commands are pipelined: up to 64 commands (or 32 KiB) are sent in one write and their replies are then read in order, and a batch is also sent as soon as no more input is waiting, so a slow producer still gets its replies. Replies are printed in the order of the commands. An error reply does not stop the script; it is printed in its place and makes the exit status `1`. A line that cannot be split (an unclosed quote) is reported on standard error with its line number and skipped, also with status `1`. A lost connection ends the run.

Loading very large data sets from a file of raw protocol, as `redis-cli --pipe` does, is not implemented; see [Not done](#not-done).

## The interactive prompt

Without a command, on a terminal, `diskdb-cli` opens a prompt that shows where it is connected: `host:port> `, or the socket path.

- **Editing and history.** The usual line editing keys (arrows, Ctrl-A/E, Ctrl-R to search). Lines are kept across sessions in a history file that only you can read (mode `0600`): `$DISKDB_CLI_HISTFILE` if set (set it to an empty value to keep no history), else `$XDG_DATA_HOME/diskdb-cli/history` if `XDG_DATA_HOME` is set, else `~/.diskdb_cli_history`. **A line that contains `AUTH` is never saved**, so a password typed as `AUTH <password>` or `HELLO 2 AUTH default <password>` does not reach the file. A line that starts with a space is not saved either. The password is visible on screen while you type it; `--askpass` avoids that.
- **Completion.** Tab completes command names, in the letter case you typed, then a command's subcommands and option words: `SLOWLOG ` + Tab offers `GET LEN RESET`, `SET k v K` + Tab gives `KEEPTTL`, `INFO st` + Tab offers `stats storage`. While you type a command name, its arguments are shown dimmed after the cursor.
- **Help.** `help` lists all commands by group; `help <command>` shows a command's arguments and what it does; `help @<group>` shows a group (`help @expiry`).
- **Transactions.** Between `MULTI` and `EXEC` or `DISCARD` the prompt shows `(TX)`: `127.0.0.1:6380(TX)> `.
- **Keys.** Ctrl-C drops the line being typed. Ctrl-D, `quit` or `exit` leaves. `clear` clears the screen.
- **Reconnecting.** If the server closed the connection while it was idle (a restart, an idle timeout), the next command opens a new connection, authenticates again and runs; a note on standard error says so. A transaction that was open is gone with the old connection, and the note says that too. If the connection breaks *while a command is waiting for its reply*, the command is **not** sent again, because it may already have run (`INCR` twice is worse than an error): the prompt reports it, reconnects, and leaves repeating the command to you. If the server is down, the command fails with an explanation and the prompt stays; it shows `(not connected)` until a command gets through.

### Quoting

Arguments are separated by spaces. To put a space or a special character in an argument, quote it, as in `redis-cli`:

| Written | Argument |
|---|---|
| `"a b"` | `a b` |
| `"line1\nline2"` | two lines; also `\r`, `\t`, `\b`, `\a`, `\\`, `\"` |
| `"\x00\xff"` | the two bytes `00` and `ff` (any byte as two hexadecimal digits) |
| `'a "b" \n'` | exactly `a "b" \n`: nothing is special in single quotes except `\'` |
| `""` | the empty argument |

A closing quote must be followed by a space or the end of the line. DiskDB stores text, so the server refuses an argument that is not valid UTF-8; the client sends whatever bytes you write.

`--repl` runs the same prompt loop when standard input is not a terminal: it prints the prompt and each line it read, then the reply, so the output reads like a session. It is meant for demonstrations and tests.

## Output

| Format | When | What it looks like |
|---|---|---|
| Terminal | Standard output is a terminal, or `--no-raw` | The format of `redis-cli`: `OK`, `(integer) 3`, `(nil)`, `(error) ERR ...`, `(empty array)`, strings in double quotes, arrays numbered and nested |
| Raw | Standard output is a pipe or a file, or `--raw` | A string's bytes as they are, an integer in decimal, an empty line for nil, an error's text; arrays one item per line, nested arrays flattened |
| JSON | `--json` | One line of JSON per reply |

In the terminal format a string is always on one line: `"` and `\` are escaped, control characters are written `\n`, `\t`, `\x1b` and so on, and bytes that are not valid UTF-8 as `\xHH`. Text in any script is shown as it is. What is printed can be typed back as an argument.

**JSON.** A status (`OK`, `PONG`) and a string are a JSON string, an integer a number, nil is `null`, an array an array. An error reply is `{"error": "<message>"}`. A string that is not valid UTF-8 cannot be a JSON string, so it becomes `{"base64": "<standard base64 with padding>"}`; DiskDB itself stores only UTF-8, so this does not happen with a DiskDB server. The output is valid JSON for every reply.

```bash
$ diskdb-cli --json HGETALL user:1
["city","London","name","Ada"]
$ diskdb-cli --json XRANGE events - +
[["5-1",["action","login"]]]
```

**Colour** is used only in the terminal format on a terminal: errors in red, strings in green, numbers in yellow. `--no-color`, or the environment variable `NO_COLOR`, turns it off.

The helpers below print their tables whether or not the output is a terminal; `--raw` and `--json` change them as described with each.

## Helpers

Each of these connects, does its work with ordinary commands and exits. They take no command.

### `--info [SECTION]`

`INFO`, with names and values lined up and the command statistics as a table. A section name limits it: `server`, `clients`, `memory`, `persistence`, `stats`, `expiry`, `transactions`, `commandstats`, `storage`. An unknown section is an error that lists the sections.

```
$ diskdb-cli --info commandstats
# Commandstats
command             calls         usec    usec/call   failed
GET                     2           16         8.00        0
SET                     5          663       132.60        0
```

`--raw` prints the server's text unchanged. `--json` prints one object: `{"server": {"version": "3.0.0", "tcp_port": 6380, ...}, "commandstats": {"set": {"calls": 5, ...}}}`, with values as numbers where they are numbers.

### `--stat [-i SECONDS] [--samples N]`

One line of statistics every interval (default 1 second) until Ctrl-C, or for `N` lines:

```
time         ops/s       rss  clients    ~records   expired  errors   p99(us)
22:00:03         -    15.03M        1           8         0       0       512
22:00:04      1520    15.03M        3           8         0       2       512
```

- `ops/s`: commands the server processed since the previous line, per second, not counting this client's own.
- `rss`: resident memory of the server process. `clients`: open connections, this one included.
- `~records`: RocksDB's estimate of the number of records (`rocksdb_estimated_keys`). It is free to read but is not the number of keys: every entry of a large collection is a record. `--exact-keys` replaces the column with `keys`, the exact count from `DBSIZE`, which walks every key at every interval and is slow on a large database.
- `expired`: keys removed by the expiry sweeper since the server started, with `(+n)` when it grew. `errors`: error replies since the previous line. `p99(us)`: the server's own 99th-percentile command time since it started.

`--json` prints one object per line.

### `--latency [-i SECONDS] [--samples N]`

Sends `PING` about a hundred times a second and reports the round-trip time as seen by the client, network included: minimum, average, maximum and 99th percentile. On a terminal the line is updated in place every interval; otherwise a line is printed per interval. Ctrl-C, or `--samples N`, ends it with a final line over all samples.

```
min: 0.047 ms, avg: 0.068 ms, max: 0.115 ms, p99: 0.115 ms (20 samples)
```

The percentile is taken over the most recent 100,000 samples; the other three cover all of them.

### `--slowlog [COUNT]`

The newest `COUNT` entries of the slow log (default 10; `-1` for all) as a table. Times are UTC.

```
    ID  TIME (UTC)               DURATION  COMMAND
    12  2026-12-26 23:59:59        2.50 s  DBSIZE
    11  2026-12-26 23:58:07     50.898 ms  SADD huge member-0 "two words"
```

`--json` prints an array of `{"id", "time", "duration_usec", "command"}`; `--raw` the plain reply.

### `--scan [--pattern P] [--type T] [--long] [--count N]`

Lists keys by walking the keyspace with `SCAN`, one round trip per batch, printing as it goes, so memory use does not grow with the database. Keys come in the server's order: ascending byte order in DiskDB, each key once.

- `--pattern` keeps the keys that match a glob (`user:*`, `h?llo`, `k[0-9]*`; byte-wise and case-sensitive). It is sent to the server as `MATCH`. A pattern that begins with literal text, such as `user:*`, makes DiskDB read only that part of the keyspace.
- `--type` keeps the keys of one type: `string`, `list`, `set`, `zset`, `hash`, `stream` or `json`. It is sent as `TYPE`, in lower case. A name the server does not have is an error (status 1), not an empty listing.
- `--long` adds each key's type and time to live, asked for with `TYPE` and `TTL` pipelined per batch.
- `--count` (default 1000, at most 10000) is `SCAN`'s `COUNT`: how many keys the server looks at per round trip, not how many it returns. With a filter a batch can be empty while the walk goes on.
- `--json` prints one line per key, with `--long` as `{"key", "type", "ttl"}` (`ttl` is `null` without an expiry time). `--raw` prints the key's bytes, with `--long` as `type<TAB>ttl<TAB>key` (`-1` without an expiry time).

```
$ diskdb-cli --scan --pattern 'user:*' --long
TYPE           TTL  KEY
string           -  user:1
string        317s  user:2
hash             -  user:3
```

**Which servers.** `SCAN` and `KEYS` are in DiskDB builds after 3.0.0. The released 3.0.0 has neither: against it `--scan` ends with status 1 and `this server has no SCAN command, so its keys cannot be listed`, with a hint about `HSCAN`, `SSCAN`, `ZSCAN` and `DBSIZE`. Both report `version:3.0.0` in `INFO` until the next release, so the version alone does not tell them apart.

**A server that refuses an option.** When the first call is refused with an `ERR` reply that is not about an unknown command, an unknown type name or the cursor, the client sends it again without `TYPE`, and if that is refused too, without `MATCH`, and applies that filter itself (the type with one pipelined `TYPE` per key). A line on standard error says so (`note: the server refused SCAN with TYPE (...); filtering by type in the client instead`). Redis before 6.0, which has `MATCH` but not `TYPE`, is such a server.

**A lost cursor.** The cursor is opaque text to the client. DiskDB keeps the cursors it issued and forgets them when it restarts, and the least recently used ones when more than `DISKDB_SCAN_CURSORS` are in use. If the server answers `ERR invalid cursor` in the middle of a listing, the client stops with status 1 and says that the listing is incomplete and after how many keys. It does not start again from the beginning by itself, because that would print the keys already listed a second time. Run the command again.

## Using the library

The crate is also a library, `diskdb_cli`, with no dependency on the server: the RESP2 codec and reply type (`resp`), a blocking client over TCP, TLS and Unix sockets with `AUTH`, pipelining and reconnection (`conn`), URL parsing (`url`), the argument tokenizer (`tokenize`), the three output formats (`format`), an `INFO` parser (`info`), the command table (`help`) and glob matching (`glob`).

```rust
use diskdb_cli::{Client, ConnectOptions, Target, Value};

let options = ConnectOptions::new(Target::Tcp { host: "127.0.0.1".into(), port: 6380 });
let mut client = Client::connect(options)?;
client.command(&["SET", "greeting", "hello world"])?;
assert_eq!(client.command(&["GET", "greeting"])?, Value::Bulk(b"hello world".to_vec()));
```

The decoder treats the server as untrusted input: it allocates for the bytes that arrive, not for the lengths a reply declares, limits nesting to 64 levels, and returns an error for anything that is not RESP2.

**The command table** behind `help` and completion is one file, [`src/commands.tsv`](src/commands.tsv): group, name, arguments, summary and completion words, tab-separated, taken from the server's README. A new server command is one new line there.

## Tests

```bash
cd cli
cargo test
```

- **Unit tests** cover the RESP codec (every type, nesting, replies that arrive a byte at a time, bad and huge lengths, and three randomised tests: round trips, random bytes, and valid replies with bytes changed, removed or cut off), the tokenizer, URLs, the output formats, glob patterns, the `INFO` parser, the command table, completion and the history file's mode.
- **`tests/cli.rs`** runs the built binary against a real DiskDB server, started for each test on a free port from 6700 to 6749 with its own data directory: every data type, exit statuses, standard input, `-x`, JSON, the helpers (`--scan` with every option when the server has `SCAN`, and its message when it does not), the Unix socket, passwords, TLS with a certificate made by the `openssl` command, and reconnecting after the server restarts. The server binary is `$DISKDB_SERVER_BIN`, else `../target/release/diskdb`, else `../target/debug/diskdb`; without one these tests print `SKIPPED` and pass (`cargo test -- --nocapture` shows it). The TLS test is skipped the same way without `openssl`. `DISKDB_CLI_TEST_DIR` chooses where the test data goes (default: Cargo's `target/tmp`).
- **`tests/version.rs`** fails when the version in `Cargo.toml` here differs from the one in the server's `Cargo.toml` in the parent directory: the client is released with the server and carries its version.
- **`tests/scripted.rs`** runs the binary against a small scripted server, for what a real one does not do on demand: a `SCAN` that follows DiskDB's contract but refuses `TYPE` or `MATCH`, or loses its cursor in the middle of a listing, strings that are not UTF-8, slow-log entries, malformed and truncated replies, a server that never answers, a connection that dies mid-command. It needs no server binary.

The line editor itself (Tab, Ctrl-C, Ctrl-D, history recall, colour) needs a terminal and is not covered by `cargo test`; the loop behind it is, through `--repl`.

## Not done

- **Bulk loading** (`redis-cli --pipe`): sending a large file of raw protocol and counting the replies. Piping commands to standard input is pipelined but parses each line.
- **Listing keys against DiskDB 3.0.0**, which has no `SCAN`; later builds have it. See [`--scan`](#--scan---pattern-p---type-t---long---count-n).
- **Repeating a command** (`redis-cli -r`), `MONITOR` and pub/sub modes (the server has neither), cluster and RESP3.
- **Windows.**

## License

MIT, like DiskDB. See [LICENSE](../LICENSE).
