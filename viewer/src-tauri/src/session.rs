//! One connection to a server plus everything the UI can ask of it.
//!
//! All commands leave through [`Session::exec`], which applies the
//! read-only policy first and reconnects when the connection has dropped.

use crate::blob::Blob;
use crate::client::{Connection, Endpoint, Timeouts};
use crate::error::{ErrorKind, Result, ViewerError};
use crate::policy::{self, Class};
use crate::resp::Value;
use serde::Serialize;
use std::time::{Duration, Instant};

/// Bytes of one table cell (hash value, list item, stream field) sent to
/// the web view before "show more" is needed.
pub const CELL_LIMIT: usize = 4 * 1024;
/// Bytes of a set or sorted-set member sent to the web view.
pub const MEMBER_LIMIT: usize = 64 * 1024;
/// Largest string value fetched without the user confirming.
pub const STRING_GUARD: u64 = 32 * 1024 * 1024;
/// Most bytes of one value ever handed to the web view in one reply.
pub const MAX_CHUNK: usize = 4 * 1024 * 1024;
/// Most elements of a collection in one page.
pub const MAX_PAGE: u32 = 1000;
/// Most keys in one `key_meta` call.
pub const MAX_META_BATCH: usize = 1000;
/// How long one `scan_page` call keeps asking the server for more.
const SCAN_BUDGET: Duration = Duration::from_millis(250);
/// The largest `COUNT` DiskDB honours in `SCAN`; a larger one means this.
pub const SCAN_COUNT_MAX: usize = 10_000;
/// `COUNT` of a `SCAN` that the server filters (`MATCH`, `TYPE`). `COUNT` is
/// how many keys a call looks at, so a filtered call returns fewer, often
/// none: a large one keeps a sparse search to few round trips.
const SCAN_COUNT_FILTERED: usize = 5000;
/// A type name no server has, to find out whether the server checks them.
const PROBE_TYPE: &[u8] = b"diskdb-viewer-probe";

pub type Cmd = Vec<Vec<u8>>;

fn cmd(parts: &[&[u8]]) -> Cmd {
    parts.iter().map(|p| p.to_vec()).collect()
}

/// What the connected server can do, found out at connect time or on first
/// use.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Caps {
    /// `SCAN` exists, so keys can be listed.
    pub scan: bool,
    /// `SCAN ... TYPE t` exists, so the server filters by type.
    pub scan_type: bool,
    /// `SCAN ... TYPE json` selects JSON documents, as in DiskDB. False for
    /// a server that accepts any type name without knowing it (Redis, where
    /// a JSON document's type has another name): the viewer then finds JSON
    /// documents with `TYPE` itself.
    pub scan_type_json: bool,
    /// `XREVRANGE` exists; `None` until a stream has been read.
    pub xrevrange: Option<bool>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Status {
    pub endpoint: String,
    /// `DiskDB`, `Redis` or the name the server reports.
    pub server: String,
    pub version: String,
    pub ops_per_sec: Option<u64>,
    pub memory_bytes: Option<u64>,
    pub clients: Option<u64>,
    pub editing: bool,
    /// How many times the connection has been re-established.
    pub reconnects: u64,
    pub caps: Caps,
}

#[derive(Debug, Clone, Serialize)]
pub struct ScanPage {
    /// Cursor for the next call; `"0"` when the walk is finished.
    pub cursor: String,
    pub done: bool,
    pub keys: Vec<Blob>,
    /// Keys the server looked at in this call, as far as that is known:
    /// the keys it returned when it filtered nothing, otherwise the `COUNT`
    /// of each call that did not end the walk.
    pub examined: u64,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct KeyMeta {
    /// `string`, `hash`, `list`, `set`, `zset`, `stream`, `json`, or `none`
    /// when the key does not exist.
    #[serde(rename = "type")]
    pub kind: String,
    /// Milliseconds to live; -1 without expiry, -2 when the key is missing.
    pub ttl_ms: i64,
    /// Bytes for a string, elements for a collection; unknown for JSON.
    pub size: Option<u64>,
}

#[derive(Debug, Clone, Serialize)]
pub struct StringValue {
    pub value: Blob,
}

#[derive(Debug, Clone, Serialize)]
pub struct HashEntry {
    pub field: Blob,
    pub value: Blob,
}

#[derive(Debug, Clone, Serialize)]
pub struct HashPage {
    pub len: u64,
    pub cursor: String,
    pub done: bool,
    pub entries: Vec<HashEntry>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ListPage {
    pub len: u64,
    /// Index of the first item returned.
    pub start: u64,
    pub items: Vec<Blob>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SetPage {
    pub len: u64,
    pub cursor: String,
    pub done: bool,
    pub members: Vec<Blob>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ZsetItem {
    /// Zero-based rank in ascending score order.
    pub rank: u64,
    pub member: Blob,
    pub score: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct ZsetPage {
    pub len: u64,
    pub items: Vec<ZsetItem>,
}

#[derive(Debug, Clone, Serialize)]
pub struct StreamEntry {
    pub id: String,
    pub fields: Vec<HashEntry>,
}

#[derive(Debug, Clone, Serialize)]
pub struct StreamPage {
    pub len: u64,
    pub entries: Vec<StreamEntry>,
    /// False when the server has no `XREVRANGE` and the entries come
    /// oldest first instead.
    pub newest_first: bool,
    pub done: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct InfoSection {
    pub name: String,
    pub entries: Vec<(String, String)>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SlowEntry {
    pub id: i64,
    /// Unix time in seconds when the command started.
    pub time: i64,
    pub micros: i64,
    pub command: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct SlowLog {
    pub len: u64,
    pub entries: Vec<SlowEntry>,
}

const KNOWN_TYPES: &[&str] = &["string", "hash", "list", "set", "zset", "stream", "json"];

/// Turns the server's type name into the viewer's.
pub fn normalise_type(name: &str) -> String {
    let lower = name.to_ascii_lowercase();
    if lower.starts_with("rejson") || lower == "json" {
        "json".to_string()
    } else {
        lower
    }
}

/// Parses `INFO` text into sections.
pub fn parse_info(text: &str) -> Vec<InfoSection> {
    let mut sections: Vec<InfoSection> = Vec::new();
    for line in text.lines() {
        let line = line.trim_end_matches('\r').trim();
        if line.is_empty() {
            continue;
        }
        if let Some(title) = line.strip_prefix('#') {
            sections.push(InfoSection { name: title.trim().to_string(), entries: Vec::new() });
        } else if let Some((k, v)) = line.split_once(':') {
            if sections.is_empty() {
                sections.push(InfoSection { name: "General".to_string(), entries: Vec::new() });
            }
            if let Some(s) = sections.last_mut() {
                s.entries.push((k.to_string(), v.to_string()));
            }
        }
    }
    sections
}

fn info_get<'a>(sections: &'a [InfoSection], key: &str) -> Option<&'a str> {
    sections
        .iter()
        .flat_map(|s| s.entries.iter())
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.as_str())
}

/// A stream ID as two numbers, when it has the standard form.
fn parse_stream_id(id: &str) -> Option<(u64, u64)> {
    let (ms, seq) = id.split_once('-')?;
    Some((ms.parse().ok()?, seq.parse().ok()?))
}

/// The ID just below `id`, or `None` when `id` is the lowest possible.
pub fn stream_id_before(id: &str) -> Option<String> {
    let (ms, seq) = parse_stream_id(id)?;
    if seq > 0 {
        Some(format!("{ms}-{}", seq - 1))
    } else if ms > 0 {
        Some(format!("{}-{}", ms - 1, u64::MAX))
    } else {
        None
    }
}

/// The ID just above `id`, or `None` when `id` is the highest possible.
pub fn stream_id_after(id: &str) -> Option<String> {
    let (ms, seq) = parse_stream_id(id)?;
    if seq < u64::MAX {
        Some(format!("{ms}-{}", seq + 1))
    } else if ms < u64::MAX {
        Some(format!("{}-0", ms + 1))
    } else {
        None
    }
}

fn ok(v: Value) -> Result<Value> {
    match v {
        Value::Error(text) => Err(ViewerError::from_server(&text)),
        other => Ok(other),
    }
}

fn expect_array(v: Value, what: &str) -> Result<Vec<Value>> {
    match ok(v)? {
        Value::Array(a) => Ok(a),
        Value::Nil => Ok(Vec::new()),
        other => Err(ViewerError::protocol(format!("Unexpected reply to {what}: {other:?}"))),
    }
}

fn expect_count(v: Value, what: &str) -> Result<u64> {
    let v = ok(v)?;
    v.as_int()
        .and_then(|n| u64::try_from(n).ok())
        .ok_or_else(|| ViewerError::protocol(format!("Unexpected reply to {what}.")))
}

/// Splits the `[cursor, [items...]]` reply of the SCAN family.
fn expect_scan(v: Value, what: &str) -> Result<(String, Vec<Value>)> {
    let mut parts = expect_array(v, what)?;
    if parts.len() != 2 {
        return Err(ViewerError::protocol(format!("Unexpected reply to {what}.")));
    }
    let items = parts.pop().and_then(Value::into_array).unwrap_or_default();
    let cursor = parts
        .pop()
        .and_then(|c| c.as_text())
        .ok_or_else(|| ViewerError::protocol(format!("{what} replied without a cursor.")))?;
    Ok((cursor, items))
}

fn check_cursor(cursor: &str) -> Result<()> {
    // DiskDB's collection cursors can be thousands of digits long.
    if cursor.is_empty() || cursor.len() > 4096 || !cursor.bytes().all(|b| b.is_ascii_digit()) {
        return Err(ViewerError::invalid("Invalid cursor."));
    }
    Ok(())
}

fn page_size(count: u32) -> u32 {
    count.clamp(1, MAX_PAGE)
}

fn bytes_of(v: &Value) -> &[u8] {
    v.as_bytes().unwrap_or_default()
}

fn stream_entries(items: Vec<Value>, limit: usize) -> Vec<StreamEntry> {
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let Some(mut pair) = item.into_array() else { continue };
        if pair.len() != 2 {
            continue;
        }
        let fields = pair.pop().and_then(Value::into_array).unwrap_or_default();
        let id = pair.pop().and_then(|v| v.as_text()).unwrap_or_default();
        let fields = fields
            .chunks(2)
            .filter(|c| c.len() == 2)
            .map(|c| HashEntry {
                field: Blob::limited(bytes_of(&c[0]), limit),
                value: Blob::limited(bytes_of(&c[1]), limit),
            })
            .collect();
        out.push(StreamEntry { id, fields });
    }
    out
}

pub struct Session {
    endpoint: Endpoint,
    password: Option<String>,
    timeouts: Timeouts,
    conn: Option<Connection>,
    editing: bool,
    caps: Caps,
    reconnects: u64,
}

impl Session {
    /// Connects, authenticates and finds out what the server supports. The
    /// session starts read-only.
    pub async fn connect(endpoint: Endpoint, password: Option<String>, timeouts: Timeouts) -> Result<Session> {
        let password = password.filter(|p| !p.is_empty());
        let conn = Connection::connect(&endpoint, password.as_deref(), timeouts).await?;
        let mut s = Session {
            endpoint,
            password,
            timeouts,
            conn: Some(conn),
            editing: false,
            caps: Caps::default(),
            reconnects: 0,
        };
        s.probe().await?;
        Ok(s)
    }

    async fn probe(&mut self) -> Result<()> {
        let replies = self
            .exec(vec![
                cmd(&[b"SCAN", b"0", b"COUNT", b"1"]),
                cmd(&[b"SCAN", b"0", b"COUNT", b"1", b"TYPE", b"string"]),
                cmd(&[b"SCAN", b"0", b"COUNT", b"1", b"TYPE", b"json"]),
                cmd(&[b"SCAN", b"0", b"COUNT", b"1", b"TYPE", PROBE_TYPE]),
            ])
            .await?;
        let ok = |i: usize| !matches!(replies.get(i), Some(Value::Error(_)) | None);
        self.caps.scan = ok(0);
        self.caps.scan_type = self.caps.scan && ok(1);
        // `json` means something only to a server that refuses a name it
        // does not know.
        self.caps.scan_type_json = self.caps.scan_type && ok(2) && !ok(3);
        Ok(())
    }

    pub fn caps(&self) -> &Caps {
        &self.caps
    }

    pub fn editing(&self) -> bool {
        self.editing
    }

    pub fn set_editing(&mut self, on: bool) {
        self.editing = on;
    }

    pub fn is_connected(&self) -> bool {
        self.conn.as_ref().is_some_and(|c| !c.is_broken())
    }

    /// Drops the connection without forgetting how to reconnect. Used by
    /// tests to simulate a lost connection.
    pub fn drop_connection(&mut self) {
        self.conn = None;
    }

    /// The only way a command reaches the server. Every command is checked
    /// against the policy before anything is sent; if one is refused, none
    /// is sent. A read-only batch is retried once on a new connection when
    /// the old one turns out to be gone; a batch with a write is not,
    /// because the write may already have been applied.
    pub async fn exec(&mut self, commands: Vec<Cmd>) -> Result<Vec<Value>> {
        let mut reads_only = true;
        for c in &commands {
            if policy::check(c, self.editing)? == Class::Write {
                reads_only = false;
            }
        }
        let mut attempt = 0;
        loop {
            attempt += 1;
            if !self.is_connected() {
                self.conn = None;
                match Connection::connect(&self.endpoint, self.password.as_deref(), self.timeouts).await {
                    Ok(c) => {
                        self.conn = Some(c);
                        self.reconnects += 1;
                    }
                    Err(e) => {
                        return Err(ViewerError::new(
                            ErrorKind::Disconnected,
                            format!("Not connected. Reconnecting failed: {}", e.message),
                        ));
                    }
                }
            }
            let Some(conn) = self.conn.as_mut() else {
                return Err(ViewerError::new(ErrorKind::Disconnected, "Not connected."));
            };
            match conn.request(&commands).await {
                Ok(v) => return Ok(v),
                Err(e) => {
                    self.conn = None;
                    let retry = reads_only && attempt == 1 && e.kind == ErrorKind::Disconnected;
                    if !retry {
                        if !reads_only && e.is_connection_loss() {
                            return Err(ViewerError::new(
                                e.kind,
                                format!("{} The change may or may not have been applied; refresh to check.", e.message),
                            ));
                        }
                        return Err(e);
                    }
                }
            }
        }
    }

    async fn one(&mut self, c: Cmd) -> Result<Value> {
        let mut replies = self.exec(vec![c]).await?;
        match replies.pop() {
            Some(v) => ok(v),
            None => Err(ViewerError::protocol("No reply.")),
        }
    }

    // ---- server ---------------------------------------------------------

    pub async fn status(&mut self) -> Result<Status> {
        let replies = self
            .exec(vec![
                cmd(&[b"INFO", b"server"]),
                cmd(&[b"INFO", b"stats"]),
                cmd(&[b"INFO", b"memory"]),
                cmd(&[b"INFO", b"clients"]),
            ])
            .await?;
        let mut text = String::new();
        for r in replies {
            if let Some(t) = ok(r)?.as_text() {
                text.push_str(&t);
                text.push_str("\r\n");
            }
        }
        let info = parse_info(&text);
        let num = |k: &str| info_get(&info, k).and_then(|v| v.parse::<u64>().ok());
        let (server, version) = if let Some(v) = info_get(&info, "redis_version") {
            ("Redis".to_string(), v.to_string())
        } else {
            let name = info_get(&info, "server").unwrap_or("server");
            let name = if name.eq_ignore_ascii_case("diskdb") { "DiskDB".to_string() } else { name.to_string() };
            (name, info_get(&info, "version").unwrap_or("?").to_string())
        };
        Ok(Status {
            endpoint: self.endpoint.describe(),
            server,
            version,
            ops_per_sec: num("instantaneous_ops_per_sec"),
            memory_bytes: num("used_memory_rss").or_else(|| num("used_memory")),
            clients: num("connected_clients"),
            editing: self.editing,
            reconnects: self.reconnects,
            caps: self.caps.clone(),
        })
    }

    pub async fn server_info(&mut self) -> Result<Vec<InfoSection>> {
        let v = self.one(cmd(&[b"INFO"])).await?;
        Ok(parse_info(&v.as_text().unwrap_or_default()))
    }

    pub async fn slowlog(&mut self, count: u32) -> Result<SlowLog> {
        let count = count.clamp(1, 128).to_string();
        let mut replies = self
            .exec(vec![cmd(&[b"SLOWLOG", b"LEN"]), cmd(&[b"SLOWLOG", b"GET", count.as_bytes()])])
            .await?;
        let entries_raw = expect_array(replies.pop().unwrap_or(Value::Nil), "SLOWLOG GET")?;
        let len = expect_count(replies.pop().unwrap_or(Value::Nil), "SLOWLOG LEN")?;
        let mut entries = Vec::new();
        for e in entries_raw {
            let Some(parts) = e.into_array() else { continue };
            if parts.len() < 4 {
                continue;
            }
            let args = match &parts[3] {
                Value::Array(a) => a
                    .iter()
                    .map(|v| {
                        let b = bytes_of(v);
                        if crate::blob::is_text(b) {
                            String::from_utf8_lossy(b).into_owned()
                        } else {
                            format!("0x{}", crate::blob::to_hex(&b[..b.len().min(64)]))
                        }
                    })
                    .collect::<Vec<_>>()
                    .join(" "),
                other => other.as_text().unwrap_or_default(),
            };
            entries.push(SlowEntry {
                id: parts[0].as_int().unwrap_or(0),
                time: parts[1].as_int().unwrap_or(0),
                micros: parts[2].as_int().unwrap_or(0),
                command: args,
            });
        }
        Ok(SlowLog { len, entries })
    }

    // ---- keys -----------------------------------------------------------

    /// The exact number of keys (`DBSIZE`).
    pub async fn total_keys(&mut self) -> Result<u64> {
        let v = self.one(cmd(&[b"DBSIZE"])).await?;
        expect_count(v, "DBSIZE")
    }

    /// Continues a `SCAN` walk. Keeps asking the server until `want` keys
    /// are found, the walk ends, or a short time budget is used up, so a
    /// pattern that matches little still makes progress on every call.
    pub async fn scan_page(
        &mut self,
        cursor: &str,
        pattern: Option<&str>,
        type_filter: Option<&str>,
        want: u32,
    ) -> Result<ScanPage> {
        if !self.caps.scan {
            return Err(ViewerError::new(
                ErrorKind::Unsupported,
                "This server version cannot list keys (it has no SCAN command). Upgrade DiskDB.",
            ));
        }
        check_cursor(cursor)?;
        let type_filter = match type_filter.filter(|t| !t.is_empty()) {
            Some(t) if KNOWN_TYPES.contains(&t) => Some(t),
            Some(t) => return Err(ViewerError::invalid(format!("Unknown type '{t}'."))),
            None => None,
        };
        let pattern = pattern.filter(|p| !p.is_empty() && *p != "*");
        let want = want.clamp(1, 5000) as usize;
        let started = Instant::now();
        let mut cursor = cursor.to_string();
        let mut keys: Vec<Blob> = Vec::new();
        let mut examined = 0u64;
        loop {
            let server_type = match type_filter {
                Some("json") => self.caps.scan_type_json,
                Some(_) => self.caps.scan_type,
                None => false,
            };
            let filtered = pattern.is_some() || server_type;
            let per_call = if filtered { SCAN_COUNT_FILTERED } else { want.clamp(100, 1000) }.min(SCAN_COUNT_MAX);
            let mut c = cmd(&[b"SCAN", cursor.as_bytes()]);
            if let Some(p) = pattern {
                c.push(b"MATCH".to_vec());
                c.push(p.as_bytes().to_vec());
            }
            c.push(b"COUNT".to_vec());
            c.push(per_call.to_string().into_bytes());
            if let (Some(t), true) = (type_filter, server_type) {
                c.push(b"TYPE".to_vec());
                c.push(t.as_bytes().to_vec());
            }
            let reply = match self.one(c).await {
                Ok(v) => v,
                Err(e) if e.kind == ErrorKind::Server && e.message.to_ascii_lowercase().contains("invalid cursor") => {
                    return Err(ViewerError::new(
                        ErrorKind::StaleCursor,
                        format!("The server no longer knows the scan position ({}).", e.message),
                    ));
                }
                // The server refuses this TYPE although it took the probe
                // (after reconnecting to another version, say): remember
                // that, and filter here from now on. Only at the start of a
                // walk, where nothing has been filtered by the server yet.
                Err(e) if e.kind == ErrorKind::Server && server_type && cursor == "0" => {
                    if type_filter == Some("json") {
                        self.caps.scan_type_json = false;
                    } else {
                        self.caps.scan_type = false;
                    }
                    continue;
                }
                Err(e) => return Err(e),
            };
            let (next, items) = expect_scan(reply, "SCAN")?;
            examined += if filtered && next != "0" { per_call as u64 } else { items.len() as u64 };
            let names: Vec<Vec<u8>> = items.into_iter().filter_map(Value::into_bytes).collect();
            match type_filter {
                Some(t) if !server_type && !names.is_empty() => {
                    let types = self
                        .exec(names.iter().map(|k| cmd(&[b"TYPE", k])).collect())
                        .await?;
                    for (k, ty) in names.iter().zip(types) {
                        if ty.as_text().map(|s| normalise_type(&s)).as_deref() == Some(t) {
                            keys.push(Blob::full(k));
                        }
                    }
                }
                _ => keys.extend(names.iter().map(|k| Blob::full(k))),
            }
            cursor = next;
            if cursor == "0" || keys.len() >= want || started.elapsed() >= SCAN_BUDGET {
                break;
            }
        }
        let done = cursor == "0";
        Ok(ScanPage { cursor, done, keys, examined })
    }

    /// Type, time to live and size of each key, in two pipelined round
    /// trips whatever the number of keys.
    pub async fn key_meta(&mut self, keys: &[Blob]) -> Result<Vec<KeyMeta>> {
        if keys.len() > MAX_META_BATCH {
            return Err(ViewerError::invalid(format!("At most {MAX_META_BATCH} keys per call.")));
        }
        let names: Vec<Vec<u8>> = keys.iter().map(Blob::to_bytes).collect::<Result<_>>()?;
        if names.is_empty() {
            return Ok(Vec::new());
        }
        let mut first = Vec::with_capacity(names.len() * 2);
        for k in &names {
            first.push(cmd(&[b"TYPE", k]));
            first.push(cmd(&[b"PTTL", k]));
        }
        let replies = self.exec(first).await?;
        let mut metas: Vec<KeyMeta> = replies
            .chunks(2)
            .map(|pair| {
                let kind = pair
                    .first()
                    .and_then(|v| match v {
                        Value::Error(_) => None,
                        v => v.as_text(),
                    })
                    .map(|s| normalise_type(&s))
                    .unwrap_or_else(|| "none".to_string());
                let ttl_ms = pair.get(1).and_then(Value::as_int).unwrap_or(-1);
                let ttl_ms = if kind == "none" { -2 } else { ttl_ms };
                KeyMeta { kind, ttl_ms, size: None }
            })
            .collect();
        let mut second = Vec::new();
        let mut targets = Vec::new();
        for (i, (k, m)) in names.iter().zip(&metas).enumerate() {
            let name: &[u8] = match m.kind.as_str() {
                "string" => b"STRLEN",
                "hash" => b"HLEN",
                "list" => b"LLEN",
                "set" => b"SCARD",
                "zset" => b"ZCARD",
                "stream" => b"XLEN",
                _ => continue,
            };
            second.push(cmd(&[name, k]));
            targets.push(i);
        }
        if !second.is_empty() {
            let sizes = self.exec(second).await?;
            for (i, v) in targets.into_iter().zip(sizes) {
                metas[i].size = v.as_int().and_then(|n| u64::try_from(n).ok());
            }
        }
        Ok(metas)
    }

    // ---- values ---------------------------------------------------------

    /// Reads a string. The server has no ranged read, so the whole value is
    /// fetched; `STRLEN` is asked first and a value above [`STRING_GUARD`]
    /// is refused unless `force` is set. At most `max_bytes` are returned.
    pub async fn read_string(&mut self, key: &Blob, max_bytes: u32, force: bool) -> Result<StringValue> {
        let k = key.to_bytes()?;
        let len = expect_count(self.one(cmd(&[b"STRLEN", &k])).await?, "STRLEN")?;
        if len > STRING_GUARD && !force {
            return Err(ViewerError::new(
                ErrorKind::TooLarge,
                format!(
                    "This value is {len} bytes. The server cannot return part of a string, so all of it would be fetched."
                ),
            ));
        }
        match self.one(cmd(&[b"GET", &k])).await? {
            Value::Nil => Err(ViewerError::new(ErrorKind::Missing, "The key no longer exists.")),
            v => {
                let bytes = v.into_bytes().unwrap_or_default();
                let limit = (max_bytes as usize).clamp(1, MAX_CHUNK);
                Ok(StringValue { value: Blob::limited(&bytes, limit) })
            }
        }
    }

    /// Reads a JSON document. It cannot be paged or measured beforehand.
    pub async fn read_json(&mut self, key: &Blob, max_bytes: u32) -> Result<StringValue> {
        let k = key.to_bytes()?;
        match self.one(cmd(&[b"JSON.GET", &k, b"$"])).await? {
            Value::Nil => Err(ViewerError::new(ErrorKind::Missing, "The key no longer exists.")),
            v => {
                let bytes = v.into_bytes().unwrap_or_default();
                let limit = (max_bytes as usize).clamp(1, MAX_CHUNK);
                Ok(StringValue { value: Blob::limited(&bytes, limit) })
            }
        }
    }

    pub async fn read_hash(&mut self, key: &Blob, cursor: &str, count: u32) -> Result<HashPage> {
        check_cursor(cursor)?;
        let k = key.to_bytes()?;
        let n = page_size(count).to_string();
        let mut replies = self
            .exec(vec![cmd(&[b"HLEN", &k]), cmd(&[b"HSCAN", &k, cursor.as_bytes(), b"COUNT", n.as_bytes()])])
            .await?;
        let (cursor, items) = expect_scan(replies.pop().unwrap_or(Value::Nil), "HSCAN")?;
        let len = expect_count(replies.pop().unwrap_or(Value::Nil), "HLEN")?;
        let entries = items
            .chunks(2)
            .filter(|c| c.len() == 2)
            .map(|c| HashEntry {
                field: Blob::full(bytes_of(&c[0])),
                value: Blob::limited(bytes_of(&c[1]), CELL_LIMIT),
            })
            .collect();
        Ok(HashPage { len, done: cursor == "0", cursor, entries })
    }

    /// The whole value of one hash field (up to [`MAX_CHUNK`]).
    pub async fn read_hash_field(&mut self, key: &Blob, field: &Blob) -> Result<Blob> {
        let k = key.to_bytes()?;
        let f = field.to_bytes()?;
        match self.one(cmd(&[b"HGET", &k, &f])).await? {
            Value::Nil => Err(ViewerError::new(ErrorKind::Missing, "The field no longer exists.")),
            v => Ok(Blob::limited(bytes_of(&v), MAX_CHUNK)),
        }
    }

    pub async fn read_list(&mut self, key: &Blob, start: u64, count: u32) -> Result<ListPage> {
        let k = key.to_bytes()?;
        let start = start.min(i64::MAX as u64 / 2);
        let stop = start + u64::from(page_size(count)) - 1;
        let (a, b) = (start.to_string(), stop.to_string());
        let mut replies = self
            .exec(vec![cmd(&[b"LLEN", &k]), cmd(&[b"LRANGE", &k, a.as_bytes(), b.as_bytes()])])
            .await?;
        let items = expect_array(replies.pop().unwrap_or(Value::Nil), "LRANGE")?;
        let len = expect_count(replies.pop().unwrap_or(Value::Nil), "LLEN")?;
        let items = items.iter().map(|v| Blob::limited(bytes_of(v), CELL_LIMIT)).collect();
        Ok(ListPage { len, start, items })
    }

    /// The whole value of one list item (up to [`MAX_CHUNK`]).
    pub async fn read_list_item(&mut self, key: &Blob, index: u64) -> Result<Blob> {
        let k = key.to_bytes()?;
        let i = index.min(i64::MAX as u64).to_string();
        let items = expect_array(self.one(cmd(&[b"LRANGE", &k, i.as_bytes(), i.as_bytes()])).await?, "LRANGE")?;
        match items.first() {
            Some(v) => Ok(Blob::limited(bytes_of(v), MAX_CHUNK)),
            None => Err(ViewerError::new(ErrorKind::Missing, "The item no longer exists.")),
        }
    }

    pub async fn read_set(&mut self, key: &Blob, cursor: &str, count: u32) -> Result<SetPage> {
        check_cursor(cursor)?;
        let k = key.to_bytes()?;
        let n = page_size(count).to_string();
        let mut replies = self
            .exec(vec![cmd(&[b"SCARD", &k]), cmd(&[b"SSCAN", &k, cursor.as_bytes(), b"COUNT", n.as_bytes()])])
            .await?;
        let (cursor, items) = expect_scan(replies.pop().unwrap_or(Value::Nil), "SSCAN")?;
        let len = expect_count(replies.pop().unwrap_or(Value::Nil), "SCARD")?;
        let members = items.iter().map(|v| Blob::limited(bytes_of(v), MEMBER_LIMIT)).collect();
        Ok(SetPage { len, done: cursor == "0", cursor, members })
    }

    /// A page of a sorted set by position. `offset` counts from the lowest
    /// score, or from the highest when `descending` is set. The server has
    /// no `ZREVRANGE`; descending pages use negative indexes instead.
    pub async fn read_zset(&mut self, key: &Blob, offset: u64, count: u32, descending: bool) -> Result<ZsetPage> {
        let k = key.to_bytes()?;
        let offset = offset.min(i64::MAX as u64 / 4);
        let count = u64::from(page_size(count));
        let len = expect_count(self.one(cmd(&[b"ZCARD", &k])).await?, "ZCARD")?;
        if offset >= len {
            return Ok(ZsetPage { len, items: Vec::new() });
        }
        // Positions in ascending order of the slice wanted.
        let (first, last) = if descending {
            let hi = len - 1 - offset;
            (hi.saturating_sub(count - 1), hi)
        } else {
            (offset, (offset + count - 1).min(len - 1))
        };
        let (a, b) = (first.to_string(), last.to_string());
        let flat = expect_array(
            self.one(cmd(&[b"ZRANGE", &k, a.as_bytes(), b.as_bytes(), b"WITHSCORES"])).await?,
            "ZRANGE",
        )?;
        let mut items: Vec<ZsetItem> = flat
            .chunks(2)
            .filter(|c| c.len() == 2)
            .enumerate()
            .map(|(i, c)| ZsetItem {
                rank: first + i as u64,
                member: Blob::limited(bytes_of(&c[0]), MEMBER_LIMIT),
                score: c[1].as_text().unwrap_or_default(),
            })
            .collect();
        if descending {
            items.reverse();
        }
        Ok(ZsetPage { len, items })
    }

    /// A page of a stream. `edge` is the ID of the last entry already
    /// shown, or `None` for the first page. Newest first when the server
    /// has `XREVRANGE`, oldest first otherwise.
    pub async fn read_stream(&mut self, key: &Blob, edge: Option<&str>, count: u32) -> Result<StreamPage> {
        let k = key.to_bytes()?;
        let count = page_size(count);
        let n = count.to_string();
        let len = expect_count(self.one(cmd(&[b"XLEN", &k])).await?, "XLEN")?;
        let unpageable = || {
            ViewerError::invalid("This stream has an entry ID that is not <ms>-<seq>; paging past it is not possible.")
        };
        if self.caps.xrevrange != Some(false) {
            let end = match edge {
                None => Some("+".to_string()),
                Some(id) => {
                    parse_stream_id(id).ok_or_else(unpageable)?;
                    stream_id_before(id)
                }
            };
            let Some(end) = end else {
                return Ok(StreamPage { len, entries: Vec::new(), newest_first: true, done: true });
            };
            match self.one(cmd(&[b"XREVRANGE", &k, end.as_bytes(), b"-", b"COUNT", n.as_bytes()])).await {
                Ok(v) => {
                    self.caps.xrevrange = Some(true);
                    let entries = stream_entries(expect_array(v, "XREVRANGE")?, CELL_LIMIT);
                    let done = (entries.len() as u32) < count;
                    return Ok(StreamPage { len, entries, newest_first: true, done });
                }
                Err(e) if e.kind == ErrorKind::Unsupported => self.caps.xrevrange = Some(false),
                Err(e) => return Err(e),
            }
            if edge.is_some() {
                // The page before this one was newest first; the caller has
                // to start again now that the order has changed.
                return Err(ViewerError::new(ErrorKind::Unsupported, "XREVRANGE is no longer available; refresh."));
            }
        }
        let start = match edge {
            None => Some("-".to_string()),
            Some(id) => {
                parse_stream_id(id).ok_or_else(unpageable)?;
                stream_id_after(id)
            }
        };
        let Some(start) = start else {
            return Ok(StreamPage { len, entries: Vec::new(), newest_first: false, done: true });
        };
        let v = self.one(cmd(&[b"XRANGE", &k, start.as_bytes(), b"+", b"COUNT", n.as_bytes()])).await?;
        let entries = stream_entries(expect_array(v, "XRANGE")?, CELL_LIMIT);
        let done = (entries.len() as u32) < count;
        Ok(StreamPage { len, entries, newest_first: false, done })
    }

    /// One stream entry with its field values untruncated (up to
    /// [`MAX_CHUNK`] each).
    pub async fn read_stream_entry(&mut self, key: &Blob, id: &str) -> Result<StreamEntry> {
        let k = key.to_bytes()?;
        parse_stream_id(id).ok_or_else(|| ViewerError::invalid("Not a stream ID."))?;
        let v = self.one(cmd(&[b"XRANGE", &k, id.as_bytes(), id.as_bytes(), b"COUNT", b"1"])).await?;
        stream_entries(expect_array(v, "XRANGE")?, MAX_CHUNK)
            .into_iter()
            .next()
            .ok_or_else(|| ViewerError::new(ErrorKind::Missing, "The entry no longer exists."))
    }

    // ---- edits (refused by the policy unless editing is on) -------------

    /// Deletes a key. Replies whether it existed.
    pub async fn delete_key(&mut self, key: &Blob) -> Result<bool> {
        let k = key.to_bytes()?;
        Ok(expect_count(self.one(cmd(&[b"DEL", &k])).await?, "DEL")? > 0)
    }

    /// Gives a key `seconds` to live.
    pub async fn set_expiry(&mut self, key: &Blob, seconds: u64) -> Result<()> {
        if seconds == 0 || seconds > 10 * 365 * 24 * 3600 {
            return Err(ViewerError::invalid("Enter a time to live between 1 second and 10 years."));
        }
        let k = key.to_bytes()?;
        let s = seconds.to_string();
        match expect_count(self.one(cmd(&[b"EXPIRE", &k, s.as_bytes()])).await?, "EXPIRE")? {
            0 => Err(ViewerError::new(ErrorKind::Missing, "The key no longer exists.")),
            _ => Ok(()),
        }
    }

    /// Removes the expiry of a key. Replies whether it had one.
    pub async fn remove_expiry(&mut self, key: &Blob) -> Result<bool> {
        let k = key.to_bytes()?;
        Ok(expect_count(self.one(cmd(&[b"PERSIST", &k])).await?, "PERSIST")? > 0)
    }

    /// Replaces a string value, keeping the key's time to live.
    pub async fn set_string(&mut self, key: &Blob, value: &Blob) -> Result<()> {
        let k = key.to_bytes()?;
        let v = value.to_bytes()?;
        self.one(cmd(&[b"SET", &k, &v, b"KEEPTTL"])).await?;
        Ok(())
    }

    /// Sets one hash field. Replies whether the field is new.
    pub async fn hash_set(&mut self, key: &Blob, field: &Blob, value: &Blob) -> Result<bool> {
        let k = key.to_bytes()?;
        let f = field.to_bytes()?;
        let v = value.to_bytes()?;
        Ok(expect_count(self.one(cmd(&[b"HSET", &k, &f, &v])).await?, "HSET")? > 0)
    }

    /// Removes one hash field. Replies whether it existed.
    pub async fn hash_del(&mut self, key: &Blob, field: &Blob) -> Result<bool> {
        let k = key.to_bytes()?;
        let f = field.to_bytes()?;
        Ok(expect_count(self.one(cmd(&[b"HDEL", &k, &f])).await?, "HDEL")? > 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn info_is_split_into_sections() {
        let text = "# Server\r\nserver:diskdb\r\nversion:3.0.0\r\n\r\n# Stats\r\ninstantaneous_ops_per_sec:12\r\ncmdstat_get:calls=1,usec=2\r\n";
        let s = parse_info(text);
        assert_eq!(s.len(), 2);
        assert_eq!(s[0].name, "Server");
        assert_eq!(s[0].entries[1], ("version".to_string(), "3.0.0".to_string()));
        assert_eq!(s[1].entries[1].1, "calls=1,usec=2");
        assert_eq!(info_get(&s, "instantaneous_ops_per_sec"), Some("12"));
        assert_eq!(parse_info("loose:1\n")[0].name, "General");
        assert!(parse_info("").is_empty());
    }

    #[test]
    fn stream_id_neighbours() {
        assert_eq!(stream_id_before("5-3").as_deref(), Some("5-2"));
        assert_eq!(stream_id_before("5-0").as_deref(), Some("4-18446744073709551615"));
        assert_eq!(stream_id_before("0-0"), None);
        assert_eq!(stream_id_before("abc"), None);
        assert_eq!(stream_id_after("5-3").as_deref(), Some("5-4"));
        assert_eq!(stream_id_after("5-18446744073709551615").as_deref(), Some("6-0"));
        assert_eq!(stream_id_after("18446744073709551615-18446744073709551615"), None);
    }

    #[test]
    fn type_names() {
        assert_eq!(normalise_type("ReJSON-RL"), "json");
        assert_eq!(normalise_type("json"), "json");
        assert_eq!(normalise_type("ZSET"), "zset");
    }

    #[test]
    fn cursors_are_validated() {
        assert!(check_cursor("0").is_ok());
        assert!(check_cursor(&"9".repeat(2467)).is_ok());
        assert!(check_cursor("").is_err());
        assert!(check_cursor("1 MATCH *").is_err());
        assert!(check_cursor("-1").is_err());
        assert!(check_cursor(&"9".repeat(5000)).is_err());
    }

    #[test]
    fn scan_reply_shapes() {
        let good = Value::Array(vec![Value::Bulk(b"17".to_vec()), Value::Array(vec![Value::Bulk(b"k".to_vec())])]);
        let (c, items) = expect_scan(good, "SCAN").unwrap();
        assert_eq!(c, "17");
        assert_eq!(items.len(), 1);
        assert!(expect_scan(Value::Array(vec![Value::Int(1)]), "SCAN").is_err());
        assert!(expect_scan(Value::Int(1), "SCAN").is_err());
        let e = expect_scan(Value::Error("ERR unknown command 'scan'".into()), "SCAN").unwrap_err();
        assert_eq!(e.kind, ErrorKind::Unsupported);
    }
}
