# DiskDB Viewer

A small desktop application for looking at the data in a [DiskDB](../README.md) server: browse keys by namespace, search them, open a key in a tab and read its value, whatever its type. It is read-only until you switch editing on.

It is a [Tauri 2](https://tauri.app) application: the window is the system web view, and everything that talks to the server is Rust. It is a separate project from the server. Building it does not build DiskDB or RocksDB, and nothing in the server depends on it.

- [What it does](#what-it-does)
- [Prerequisites](#prerequisites)
- [Run it while developing](#run-it-while-developing)
- [Build it](#build-it)
- [Tests](#tests)
- [Security model](#security-model)
- [Limits](#limits)
- [Layout](#layout)

## What it does

**Connections.** Connect by host and port or by Unix socket, with or without TLS, with or without a password. With TLS, the CA or server certificate file can be typed as a path or picked with "Choose…", which opens the system's file chooser. A connection can be remembered; its password never is (see [Security model](#security-model)). Failures say what went wrong: nothing listening, name not found, timeout, TLS, password required, password wrong. If the connection drops the status bar says so, and the next action reconnects.

**Key list.** The left panel groups keys by namespace, the part of the name up to the first `:`. Keys without one are under "(no prefix)". Groups fold; a group with more than 500 keys starts folded. "Flat list" shows the names without groups, and the type menu shows one type only.

The list is built with `SCAN`, a page at a time, so the server is never asked for every key at once. DiskDB returns keys in ascending byte order, each once. The first 10,000 keys load on connect. "Continue" loads the next 10,000 and "Scan all" loads everything up to a limit (200,000 by default, changed on the Server page). The footer always says how much has been looked at: "Scanned 11,000 of ~120,219 keys". While a search or a type filter is on, that figure is the number of keys the server was asked to look at (`COUNT`), not a count it reports. The type, size and expiry under each name are fetched only for the rows on screen. The list draws only the visible rows, so a namespace with 100,000 keys scrolls like one with ten.

**Search.** <kbd>⌘K</kbd> (<kbd>Ctrl</kbd>+<kbd>K</kbd> elsewhere) goes to the search box. Plain text finds keys that contain it (`orders` searches for `*orders*`). Text with `*`, `?` or `[` is used as a pattern as it stands (`user:1*`). The search runs on the server through `SCAN ... MATCH`, and the type menu through `SCAN ... TYPE`, so only the matching names cross the connection. A pattern that begins with literal text (`user:1*`) makes DiskDB read only that part of the keyspace. Patterns are case-sensitive and compare bytes. Pressing <kbd>Enter</kbd> with nothing selected in the list opens the key with exactly that name, which also works on a server that cannot list keys.

**If the server forgets where a listing was.** DiskDB keeps the position of a listing on its side, and loses it when it restarts (or, with very many listings open at once, when `DISKDB_SCAN_CURSORS` is exceeded). It then answers `ERR invalid cursor`. The viewer empties the list and loads it again from the start, shows a message, and keeps the line "Listed again from the start" under the list until the next search or rescan. After two such restarts in a row it stops and shows the error; "Retry" then lists from the start once more.

**Values.** Each open key is a tab. Every view loads a page at a time (100 by default):

| Type | View |
|---|---|
| string | Text, pretty-printed JSON when it parses, or a hex dump. The first 64 KB is shown; "Show more" reads on. |
| hash | Fields and values, paged with `HSCAN`. |
| list | Index and item from the head, with "Jump to tail". |
| set | Members, paged with `SSCAN`. |
| sorted set | Rank, member and score, lowest or highest score first. |
| stream | Entries newest first where the server has `XREVRANGE`, otherwise oldest first with a note. |
| JSON document | Pretty-printed. |

A long value in a table cell is cut at 4 KB with "show all". Bytes that are not text are shown as hex and never interpreted. "Copy as JSON" copies what is loaded. The expiry beside the name counts down.

**Editing.** The switch "Allow editing" in the status bar asks for confirmation and then adds: delete a key (the dialog names it), set or remove an expiry, edit a string, and add, edit or remove a hash field. With the switch off, these commands are refused by the Rust side, not merely hidden.

**Server page.** Click the server version in the status bar: `INFO` as cards, the per-command statistics as a table, the slow log, and the viewer's own settings. The status bar shows version, commands per second, memory and connected clients, refreshed every two seconds.

**Keyboard.** <kbd>⌘K</kbd> search, arrow keys to move through the list, <kbd>Enter</kbd> to open, <kbd>←</kbd>/<kbd>→</kbd> to fold and unfold a group, <kbd>⌘W</kbd> to close the tab; arrow keys also move between tabs when one has focus. Everything is a real button, input or table with a label, focus is always visible, and animation is off when the system asks for reduced motion. The window follows the system's light or dark appearance.

## Prerequisites

All platforms:

- Rust 1.90 or later (built here with 1.97) and Cargo
- Node.js 20 or later (built here with 23.7) and [pnpm](https://pnpm.io) 10
- The Tauri command line, version 2: `cargo install tauri-cli --version "^2" --locked`

Then, by system:

- **macOS**: the Xcode command line tools (`xcode-select --install`). The web view is part of the system.
- **Linux** (Debian or Ubuntu names; other distributions have the same libraries):
  ```bash
  sudo apt install libwebkit2gtk-4.1-dev build-essential curl wget file libxdo-dev libssl-dev libayatana-appindicator3-dev librsvg2-dev
  ```
- **Windows**: the "Desktop development with C++" workload of Microsoft C++ Build Tools, and WebView2, which Windows 10 (1803 and later) and 11 already have.

Only macOS (Apple silicon) has been built and run so far; see [Limits](#limits).

## Run it while developing

```bash
cd viewer
pnpm install --frozen-lockfile
cargo tauri dev -- -j 4
```

This starts Vite on `http://localhost:1420` and opens the application window on it, reloading as files change.

Opening `http://localhost:1420` in an ordinary browser (`pnpm dev` alone) shows the same interface on invented data, since a browser has no Rust side to call. That stand-in exists only in development: it is not in a built application.

## Build it

```bash
cd viewer
pnpm install --frozen-lockfile
cargo tauri build -- -j 4
```

On macOS the result is `src-tauri/target/release/bundle/macos/DiskDB Viewer.app` (about 4.6 MB). It is signed ad hoc only, so it runs on the machine that built it; giving it to other people needs a Developer ID signature and notarisation, which this project does not set up. To get a `.dmg`, or packages on Linux and Windows, change `bundle.targets` in `src-tauri/tauri.conf.json` from `["app"]` to `"all"`.

Versions are pinned: exact versions in `package.json` with `pnpm-lock.yaml`, and `src-tauri/Cargo.lock`. Both lock files belong in version control.

## Tests

```bash
cd viewer
pnpm typecheck          # TypeScript, no output files
pnpm test               # unit tests of the pure front-end logic

cd src-tauri
cargo test -j 4 --lib   # RESP codec, command allow-list, binary values, saved connections
DISKDB_SERVER_BIN=/path/to/diskdb cargo test -j 4 --test integration
```

The integration tests start a real server for each test, on a free port with a temporary database, and call every back-end command against it. They look for the server in `DISKDB_SERVER_BIN`, then `../../target/release/diskdb`, then `../../target/debug/diskdb`, and skip with a note when there is none. The scan tests need a DiskDB with `SCAN` (any build after 3.0.0): they check paging, `MATCH`, every `TYPE` including `json`, that the viewer sends no `TYPE` command of its own when the server filters, and a cursor from before a restart. Against 3.0.0 they check instead that the viewer says it cannot list keys, and print a note. Tests that need what DiskDB does not have (arbitrary bytes in a key, a server that takes `TYPE json` without knowing it) also run against a private `redis-server` when one is on the `PATH` or in `VIEWER_TEST_REDIS_BIN`, and skip otherwise; they never use a Redis that is already running. One test plays a scripted server for what a real one does not do on demand: empty pages at fixed places, a `TYPE` that refuses `json`, a cursor forgotten in the middle of a walk.

`pnpm test` also runs the store against a scripted back end (`src/store.test.ts`): the "Connection lost, reconnecting…" state of the status bar and its return to "Connected", and the restart of a listing whose position the server forgot.

`cargo test -j 4 --test version` fails when the viewer's three version numbers (`package.json`, `src-tauri/tauri.conf.json`, `src-tauri/Cargo.toml`) differ from each other or from the server's in the root `Cargo.toml`: the viewer is released with the server and carries its version.

The Cargo feature `selftest` is for checking the built application where the screen cannot be captured. With it, and with `DISKDB_VIEWER_SELFTEST_SCRIPT` naming a JavaScript file, the application runs that file in its window and offers it three extra commands: save a picture of the web view (macOS only), write a text file, quit. A normal build has none of this; do not ship a build made with `--features selftest`.

## Security model

- **The web view cannot reach the server or the network.** The content security policy is `default-src 'none'` with scripts, styles and fonts from the application itself only, so there is no remote content, no inline script and no `eval`. The only thing the page can talk to is the Rust side, through the commands listed in `src-tauri/src/lib.rs`. The Tauri capability file grants the window no plug-in permissions at all: no file system, shell, HTTP or dialog access. The one dialog, the file chooser for the CA file, is opened by the Rust side through a command that takes no arguments and returns the chosen path; the page cannot ask for another kind of dialog, a starting directory or a file's contents.
- **The Rust side sends only commands on a fixed list.** `src-tauri/src/policy.rs` has two lists. The read list (`PING`, `INFO`, `DBSIZE`, `SCAN`, `TYPE`, `EXISTS`, `TTL`, `PTTL`, `GET`, `STRLEN`, `HGET`, `HLEN`, `HSCAN`, `LRANGE`, `LLEN`, `SCARD`, `SSCAN`, `ZRANGE`, `ZCARD`, `XRANGE`, `XREVRANGE`, `XLEN`, `JSON.GET`, and `SLOWLOG GET`/`LEN`) is always allowed. The write list (`DEL`, `EXPIRE`, `PERSIST`, `SET`, `HSET`, `HDEL`) is allowed only while editing is on. Anything else is refused before it is sent, whatever the page asks for. There is no command that passes arbitrary text to the server.
- **Read-only is the default and is enforced in Rust.** Editing is a property of the connection held on the Rust side, off after every connect.
- **Passwords are not stored.** The password is asked for at every connect, kept in memory by the Rust side for reconnecting, and dropped on disconnect. The saved-connections file, `connections.json` in the application's configuration directory (`~/Library/Application Support/dev.diskdb.viewer/` on macOS), holds names and addresses only; it is written with owner-only permissions on Unix. The system keychain is not used.
- **Data is never treated as markup.** Key names and values are inserted as text, never as HTML, and the policy above would stop a script even if one got in. Values that are not valid UTF-8, or that contain control characters, are shown as hex.
- **TLS.** Certificates are checked against the Mozilla root list compiled into the application, or against the CA file you give. A self-signed server certificate works when that same certificate is the CA file: it is then accepted only if the server presents exactly that certificate, and the host name is not checked in that one case. There is no switch that turns verification off. TLS 1.2 and 1.3, through rustls.
- **No telemetry and no update checks.** The application opens no connection other than the one to the server you name.
- **Replies are not trusted.** The reply parser has limits on line length, bulk length, array length and nesting, and a reply that breaks the protocol closes the connection with an error instead of being guessed at.

## Limits

Of the viewer:

- **Built and run on macOS (Apple silicon) only.** Linux and Windows should build from the prerequisites above but have not been tried. The <kbd>⌘W</kbd> menu item exists on macOS; elsewhere the key is handled in the page.
- **A string is fetched whole**, because DiskDB has no `GETRANGE`: up to 32 MiB without asking, with a confirmation above that, and at most 4 MiB is handed to the window at a time.
- **A JSON document cannot be paged or sized**: `JSON.GET key $` returns all of it, and the list shows "JSON document" where other types show a size.
- **A set or sorted-set member longer than 64 KiB is shown cut**, and there is no way to see the rest.
- **The key list holds at most 500,000 names** (200,000 by default). Past that, narrow the search.
- **Sorting is by code unit**, not by language rules, and the namespace separator is always `:`.
- **Editing is deliberately small**: no creating keys, no editing lists, sets, sorted sets, streams or JSON documents, no renaming.
- **The file chooser for the CA file has been tried on macOS only.** On Linux it goes through the desktop portal (`xdg-desktop-portal`), not GTK, because the GTK version the dialog library needs cannot be linked beside the one Tauri 2.13 uses. The path can always be typed.
- **A server that has `SCAN` but refuses `MATCH`** is not handled: the search then fails with the server's error. A server that refuses `TYPE`, or `TYPE json`, is: the viewer asks for each key's type itself.
- **One connection, one window.**

Of the server, as they show in the viewer:

- **A DiskDB without `SCAN`** (3.0.0 and earlier) cannot list keys. The viewer says so and still opens a key by its exact name; everything else works. Builds after 3.0.0 have `SCAN`; they report `version:3.0.0` too until the next release, so the viewer goes by what the server answers, not by its version.
- **No `XREVRANGE`**: streams are read oldest first, with a note in the view.
- **DiskDB stores text only**, so the hex view shows control characters at most. Against a Redis server, which the viewer also speaks to, arbitrary bytes work.
- **`DBSIZE` walks every key** on DiskDB. The viewer asks once per scan, for the "of ~N keys" figure, not on a timer.

## Layout

```
viewer/
  index.html, vite.config.ts, tsconfig.json, package.json, pnpm-lock.yaml
  src/                     the window: TypeScript and Preact
    main.tsx, store.ts     start-up; state, scanning, tabs, settings
    store.test.ts          the store against a scripted back end
    api.ts                 typed wrappers for the Rust commands
    mock.ts                invented data for a plain browser, development only
    lib/                   pure logic with unit tests: patterns, formatting,
                           value detection, namespaces and the virtual list
    ui/                    Sidebar, KeyView, ServerPage, Connect, App
    styles.css
  src-tauri/               the Rust side
    Cargo.toml, Cargo.lock, tauri.conf.json, capabilities/main.json, icons/
    src/resp.rs            RESP2 encoder and bounded parser
    src/client.rs          TCP, Unix socket and TLS connection, AUTH, pipelining, timeouts
    src/policy.rs          the command allow-list
    src/session.rs         one connection: reconnecting, scanning, paged reads, edits
    src/blob.rs            binary-safe values between Rust and the window
    src/store.rs           saved connections
    src/error.rs           error kinds shown to the user
    src/lib.rs             the Tauri commands and the macOS menu
    src/selftest.rs        test-only, behind the `selftest` feature
    tests/integration.rs   tests against a real server
    tests/version.rs       the viewer's version numbers agree with the server's
```

## Licence

MIT, as the rest of DiskDB. See [LICENSE](LICENSE).
