//! The helper modes: `--scan`, `--stat`, `--latency`, `--info`, `--slowlog`.
//! Each is built on ordinary commands.

use crate::output::{OutputMode, Printer};
use crate::{catch_ctrl_c, fail, interrupted, Failure, Outcome};
use diskdb_cli::format::{human_bytes, json_bytes, quote_bytes, utc_timestamp};
use diskdb_cli::info::{parse_pairs, Info};
use diskdb_cli::{glob, Client, Value};
use serde_json::{json, Map, Value as Json};
use std::io::Write;
use std::time::{Duration, Instant};

/// An error reply to a helper's own command ends the helper.
fn expect_ok(reply: Value, command: &str) -> Outcome<Value> {
    match reply {
        Value::Error(message) => {
            crate::session::explain_error(&message, false);
            fail(format!("{command} failed: {message}"))
        }
        other => Ok(other),
    }
}

/// Sleep, waking early on Ctrl-C.
fn pause(duration: Duration) {
    let end = Instant::now() + duration;
    while !interrupted() {
        let left = end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        std::thread::sleep(left.min(Duration::from_millis(50)));
    }
}

// ---------------------------------------------------------------- --scan

pub struct ScanOptions {
    pub pattern: Option<String>,
    pub key_type: Option<String>,
    pub long: bool,
    pub count: u32,
}

/// A key as one line of text: as it is when that is unambiguous, quoted when
/// it holds control characters, quotes at the edges or bytes that are not
/// UTF-8.
fn display_key(key: &[u8]) -> String {
    match std::str::from_utf8(key) {
        Ok(text)
            if !text.is_empty()
                && !text.chars().any(|c| c.is_control() || c == ' ')
                && !text.starts_with('"') =>
        {
            text.to_string()
        }
        _ => quote_bytes(key),
    }
}

/// What the server said to a `SCAN` that the walk cannot go on from.
fn is_invalid_cursor(message: &str) -> bool {
    message.to_ascii_lowercase().contains("invalid cursor")
}

/// List keys with `SCAN`, one batch per round trip, never holding more than
/// a batch in memory. The pattern goes to the server as `MATCH` and the type
/// as `TYPE`; a server that refuses one of them gets the walk without it and
/// the filter is applied here instead.
pub fn scan(
    client: &mut Client,
    options: &ScanOptions,
    printer: &Printer,
    out: &mut dyn Write,
) -> Outcome<bool> {
    catch_ctrl_c();
    let wanted_type = options.key_type.as_ref().map(|t| t.to_ascii_lowercase());
    // Until the server refuses them, both filters are the server's work.
    let mut server_match = options.pattern.is_some();
    let mut server_type = wanted_type.is_some();
    let count = options.count.to_string();
    let mut cursor: Vec<u8> = b"0".to_vec();
    let mut header_printed = false;
    let mut printed = 0u64;

    while !interrupted() {
        let reply = loop {
            let mut request: Vec<&[u8]> = vec![b"SCAN", &cursor];
            if let (true, Some(pattern)) = (server_match, &options.pattern) {
                request.extend([b"MATCH".as_slice(), pattern.as_bytes()]);
            }
            request.extend([b"COUNT".as_slice(), count.as_bytes()]);
            if let (true, Some(wanted)) = (server_type, &wanted_type) {
                request.extend([b"TYPE".as_slice(), wanted.as_bytes()]);
            }
            let reply = client.command(&request)?;
            let Value::Error(message) = &reply else {
                break reply;
            };
            let lower = message.to_ascii_lowercase();
            if lower.contains("unknown command") {
                return fail(format!(
                    "this server has no SCAN command, so its keys cannot be listed ({message})\n  \
                     hint: DiskDB 3.0.0 has no command that lists keys; later versions have SCAN \
                     and KEYS. The elements of one key can be walked with HSCAN, SSCAN or ZSCAN, \
                     and DBSIZE counts the keys."
                ));
            }
            if is_invalid_cursor(message) {
                if cursor == b"0" {
                    return fail(format!("SCAN failed: {message}"));
                }
                // Starting again here would print every key a second time.
                return fail(format!(
                    "the server no longer knows the cursor of this listing, so it stops here, \
                     incomplete, after {printed} key{} ({message})\n  \
                     hint: a cursor is lost when the server restarts, or when it goes unused \
                     while many other listings run (DISKDB_SCAN_CURSORS). Run the command again \
                     for a complete listing.",
                    if printed == 1 { "" } else { "s" }
                ));
            }
            // A type name the server does not have is the user's mistake, not
            // a missing option: filtering here would print nothing and succeed.
            if lower.contains("unknown type name") {
                return fail(format!("SCAN failed: {message}"));
            }
            // An option can only be refused on the first call: the later ones
            // send what that one sent. Older servers lack TYPE before MATCH.
            // NOAUTH, LOADING and the like are not about the options.
            if cursor != b"0" || !message.starts_with("ERR") {
                break reply;
            }
            if server_type {
                server_type = false;
                eprintln!(
                    "note: the server refused SCAN with TYPE ({message}); filtering by type in \
                     the client instead"
                );
                continue;
            }
            if server_match {
                server_match = false;
                eprintln!(
                    "note: the server refused SCAN with MATCH ({message}); filtering by pattern \
                     in the client instead"
                );
                continue;
            }
            break reply;
        };
        // What is left to do here: the type of each key for --long, and for
        // a type filter the server did not apply.
        let filter_type = wanted_type.as_ref().filter(|_| !server_type);
        let need_type = options.long || filter_type.is_some();
        let reply = expect_ok(reply, "SCAN")?;
        let (next, keys) = match reply.as_array() {
            Some([next, Value::Array(keys)]) => match next.as_bytes() {
                Some(next) => (next.to_vec(), keys),
                None => match next {
                    Value::Integer(n) => (n.to_string().into_bytes(), keys),
                    _ => return fail("unexpected reply to SCAN: the cursor is not a string"),
                },
            },
            _ => return fail("unexpected reply to SCAN: expected [cursor, [key, ...]]"),
        };

        let matching: Vec<&[u8]> = keys
            .iter()
            .filter_map(Value::as_bytes)
            .filter(|key| {
                server_match
                    || options
                        .pattern
                        .as_ref()
                        .is_none_or(|p| glob::matches(p.as_bytes(), key))
            })
            .collect();

        // TYPE (and TTL) of the whole batch in one round trip.
        let mut details: Vec<(String, Option<i64>)> = Vec::new();
        if need_type && !matching.is_empty() {
            for key in &matching {
                client.queue(&[b"TYPE".as_slice(), key]);
                if options.long {
                    client.queue(&[b"TTL".as_slice(), key]);
                }
            }
            client.flush()?;
            for _ in &matching {
                let key_type = expect_ok(client.read_reply()?, "TYPE")?
                    .to_text()
                    .unwrap_or_default();
                let ttl = if options.long {
                    expect_ok(client.read_reply()?, "TTL")?.as_integer()
                } else {
                    None
                };
                details.push((key_type, ttl));
            }
        }

        for (index, key) in matching.iter().enumerate() {
            let (key_type, ttl) = details.get(index).cloned().unwrap_or_default();
            if need_type {
                // Deleted or expired between SCAN and TYPE.
                if key_type == "none" {
                    continue;
                }
                if filter_type.is_some_and(|wanted| *wanted != key_type) {
                    continue;
                }
            }
            printed += 1;
            // -1: no expiry time. -2: gone meanwhile.
            let ttl = ttl.filter(|&seconds| seconds >= 0);
            match printer.mode {
                OutputMode::Json => {
                    let line = if options.long {
                        json!({ "key": json_bytes(key), "type": key_type, "ttl": ttl })
                    } else {
                        json_bytes(key)
                    };
                    writeln!(out, "{line}")?;
                }
                OutputMode::Raw => {
                    if options.long {
                        let ttl = ttl.map_or("-1".to_string(), |s| s.to_string());
                        write!(out, "{key_type}\t{ttl}\t")?;
                    }
                    out.write_all(key)?;
                    out.write_all(b"\n")?;
                }
                OutputMode::Human => {
                    if options.long {
                        if !header_printed {
                            let header = format!("{:<7} {:>10}  {}", "TYPE", "TTL", "KEY");
                            writeln!(out, "{}", printer.style().bold(&header))?;
                            header_printed = true;
                        }
                        let ttl = ttl.map_or("-".to_string(), |s| format!("{s}s"));
                        writeln!(out, "{key_type:<7} {ttl:>10}  {}", display_key(key))?;
                    } else {
                        writeln!(out, "{}", display_key(key))?;
                    }
                }
            }
        }
        out.flush()?;

        if next == b"0" {
            break;
        }
        if next == cursor {
            return fail("SCAN returned the cursor it was given: stopping instead of looping");
        }
        cursor = next;
    }
    Ok(true)
}

// ---------------------------------------------------------------- --stat

/// The local time of day, `HH:MM:SS`.
fn clock() -> String {
    #[cfg(unix)]
    {
        // SAFETY: `time` accepts a null pointer, and `localtime_r` writes only
        // into the zeroed `tm` it is given.
        let tm = unsafe {
            let now = libc::time(std::ptr::null_mut());
            let mut tm: libc::tm = std::mem::zeroed();
            libc::localtime_r(&now, &mut tm);
            tm
        };
        format!("{:02}:{:02}:{:02}", tm.tm_hour, tm.tm_min, tm.tm_sec)
    }
    #[cfg(not(unix))]
    {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs() as i64);
        utc_timestamp(now)[11..].to_string()
    }
}

fn fetch_info(client: &mut Client, section: &str) -> Outcome<Info> {
    let reply = if section.is_empty() {
        client.command(&["INFO"])?
    } else {
        client.command(&["INFO", section])?
    };
    let reply = expect_ok(reply, "INFO")?;
    match reply.to_text() {
        Some(text) => Ok(Info::parse(&text)),
        None => fail("unexpected reply to INFO: not a string"),
    }
}

/// One line of server statistics per interval.
pub fn stat(
    client: &mut Client,
    interval: Duration,
    samples: Option<u64>,
    exact_keys: bool,
    printer: &Printer,
    out: &mut dyn Write,
) -> Outcome<bool> {
    catch_ctrl_c();
    let style = printer.style();
    let keys_title = if exact_keys { "keys" } else { "~records" };
    // (commands processed, error replies, expired keys, when)
    let mut previous: Option<(u64, u64, u64, Instant)> = None;
    let mut lines = 0u64;

    while !interrupted() && samples.is_none_or(|limit| lines < limit) {
        let info = fetch_info(client, "")?;
        let now = Instant::now();
        let keys = if exact_keys {
            expect_ok(client.command(&["DBSIZE"])?, "DBSIZE")?
                .as_integer()
                .map(|n| n as u64)
        } else {
            info.get_u64("rocksdb_estimated_keys")
        };
        // Our own commands per sample: INFO, and DBSIZE when asked for.
        let own = 1 + u64::from(exact_keys);
        let total = info.get_u64("total_commands_processed").unwrap_or(0);
        let errors = info.get_u64("total_error_replies").unwrap_or(0);
        let expired = info.get_u64("expired_keys").unwrap_or(0);
        let clients = info.get_u64("connected_clients").unwrap_or(0);
        let rss = info.get_u64("used_memory_rss").unwrap_or(0);
        let p99 = info.get_u64("latency_p99_usec");

        let (ops, new_errors, new_expired) = match previous {
            Some((last_total, last_errors, last_expired, at)) => {
                let elapsed = now.duration_since(at).as_secs_f64().max(0.001);
                let commands = total.saturating_sub(last_total).saturating_sub(own);
                (
                    Some(commands as f64 / elapsed),
                    errors.saturating_sub(last_errors),
                    expired.saturating_sub(last_expired),
                )
            }
            None => (None, 0, 0),
        };
        previous = Some((total, errors, expired, now));

        match printer.mode {
            OutputMode::Json => {
                let line = json!({
                    "time": clock(),
                    "ops_per_sec": ops.map(|v| (v * 10.0).round() / 10.0),
                    "used_memory_rss": rss,
                    "connected_clients": clients,
                    (if exact_keys { "keys" } else { "estimated_records" }): keys,
                    "expired_keys": expired,
                    "expired_keys_delta": new_expired,
                    "total_commands_processed": total,
                    "error_replies_delta": new_errors,
                    "latency_p99_usec": p99,
                });
                writeln!(out, "{line}")?;
            }
            _ => {
                if lines.is_multiple_of(20) {
                    let header = format!(
                        "{:<8} {:>9} {:>9} {:>8} {:>11} {:>9} {:>7} {:>9}",
                        "time",
                        "ops/s",
                        "rss",
                        "clients",
                        keys_title,
                        "expired",
                        "errors",
                        "p99(us)"
                    );
                    writeln!(out, "{}", style.bold(&header))?;
                }
                let ops = ops.map_or("-".to_string(), |v| format!("{v:.0}"));
                let keys = keys.map_or("-".to_string(), |v| v.to_string());
                let p99 = p99.map_or("-".to_string(), |v| v.to_string());
                let expired = if new_expired > 0 {
                    format!("{expired}(+{new_expired})")
                } else {
                    expired.to_string()
                };
                writeln!(
                    out,
                    "{:<8} {ops:>9} {:>9} {clients:>8} {keys:>11} {expired:>9} {new_errors:>7} {p99:>9}",
                    clock(),
                    human_bytes(rss),
                )?;
            }
        }
        out.flush()?;
        lines += 1;
        if samples.is_none_or(|limit| lines < limit) {
            pause(interval);
        }
    }
    Ok(true)
}

// ---------------------------------------------------------------- --latency

/// Round-trip times in microseconds: the most recent `capacity` samples for
/// the percentile, and exact minimum, maximum and mean over all of them.
struct Samples {
    recent: Vec<u32>,
    next: usize,
    count: u64,
    sum: u64,
    min: u32,
    max: u32,
}

impl Samples {
    const CAPACITY: usize = 100_000;

    fn new() -> Samples {
        Samples {
            recent: Vec::new(),
            next: 0,
            count: 0,
            sum: 0,
            min: u32::MAX,
            max: 0,
        }
    }

    fn add(&mut self, micros: u32) {
        if self.recent.len() < Self::CAPACITY {
            self.recent.push(micros);
        } else {
            self.recent[self.next] = micros;
            self.next = (self.next + 1) % Self::CAPACITY;
        }
        self.count += 1;
        self.sum += u64::from(micros);
        self.min = self.min.min(micros);
        self.max = self.max.max(micros);
    }

    fn p99(&self) -> u32 {
        let mut sorted = self.recent.clone();
        sorted.sort_unstable();
        match sorted.len() {
            0 => 0,
            len => sorted[((len * 99).div_ceil(100)).clamp(1, len) - 1],
        }
    }

    fn mean(&self) -> f64 {
        if self.count == 0 {
            0.0
        } else {
            self.sum as f64 / self.count as f64
        }
    }
}

fn millis(micros: f64) -> String {
    format!("{:.3}", micros / 1000.0)
}

/// `PING` about a hundred times a second and report the round-trip time.
pub fn latency(
    client: &mut Client,
    interval: Duration,
    limit: Option<u64>,
    printer: &Printer,
    out: &mut dyn Write,
) -> Outcome<bool> {
    use std::io::IsTerminal;
    catch_ctrl_c();
    let rewrite = printer.mode == OutputMode::Human && std::io::stdout().is_terminal();
    let mut samples = Samples::new();
    let mut last_report = Instant::now();

    let report = |samples: &Samples, out: &mut dyn Write, last: bool| -> Outcome<()> {
        if samples.count == 0 {
            return Ok(());
        }
        if printer.mode == OutputMode::Json {
            let line = json!({
                "samples": samples.count,
                "min_ms": samples.min as f64 / 1000.0,
                "avg_ms": (samples.mean()).round() / 1000.0,
                "max_ms": samples.max as f64 / 1000.0,
                "p99_ms": samples.p99() as f64 / 1000.0,
            });
            writeln!(out, "{line}")?;
        } else {
            let line = format!(
                "min: {} ms, avg: {} ms, max: {} ms, p99: {} ms ({} samples)",
                millis(samples.min as f64),
                millis(samples.mean()),
                millis(samples.max as f64),
                millis(samples.p99() as f64),
                samples.count
            );
            if rewrite {
                write!(out, "\r\x1b[K{line}")?;
                if last {
                    writeln!(out)?;
                }
            } else {
                writeln!(out, "{line}")?;
            }
        }
        out.flush()?;
        Ok(())
    };

    while !interrupted() && limit.is_none_or(|limit| samples.count < limit) {
        let start = Instant::now();
        expect_ok(client.command(&["PING"])?, "PING")?;
        let micros = start.elapsed().as_micros().min(u128::from(u32::MAX)) as u32;
        samples.add(micros);
        if last_report.elapsed() >= interval {
            report(&samples, out, false)?;
            last_report = Instant::now();
        }
        if limit.is_none_or(|limit| samples.count < limit) {
            pause(Duration::from_millis(10));
        }
    }
    // The last line is the summary over every sample.
    report(&samples, out, true)?;
    Ok(true)
}

// ---------------------------------------------------------------- --info

fn json_scalar(value: &str) -> Json {
    // Numbers as numbers, unless they would not read back the same ("007").
    if let Ok(n) = value.parse::<i64>() {
        if n.to_string() == value {
            return json!(n);
        }
    }
    if value.contains('.') && !value.ends_with('.') && !value.starts_with('.') {
        if let Ok(f) = value.parse::<f64>() {
            if f.is_finite()
                && value
                    .bytes()
                    .all(|b| b.is_ascii_digit() || b == b'.' || b == b'-')
            {
                return json!(f);
            }
        }
    }
    Json::String(value.to_string())
}

/// `INFO`, aligned; the command statistics as a table.
pub fn info(
    client: &mut Client,
    section: &str,
    printer: &Printer,
    out: &mut dyn Write,
) -> Outcome<bool> {
    let reply = if section.is_empty() {
        client.command(&["INFO"])?
    } else {
        client.command(&["INFO", section])?
    };
    let reply = expect_ok(reply, "INFO")?;
    let text = reply
        .to_text()
        .ok_or_else(|| Failure("unexpected reply to INFO".to_string()))?;
    let info = Info::parse(&text);
    if info.is_empty() {
        let all = fetch_info(client, "")?;
        let names: Vec<_> = all
            .sections
            .iter()
            .map(|s| s.name.to_ascii_lowercase())
            .collect();
        return fail(format!(
            "INFO has no section '{section}'. Sections: {}",
            names.join(", ")
        ));
    }

    match printer.mode {
        OutputMode::Raw => out.write_all(text.as_bytes())?,
        OutputMode::Json => {
            let mut root = Map::new();
            for section in &info.sections {
                let mut fields = Map::new();
                for (name, value) in &section.fields {
                    if let Some(command) = name.strip_prefix("cmdstat_") {
                        let stats: Map<String, Json> = parse_pairs(value)
                            .into_iter()
                            .map(|(k, v)| (k.to_string(), json_scalar(v)))
                            .collect();
                        fields.insert(command.to_string(), Json::Object(stats));
                    } else {
                        fields.insert(name.clone(), json_scalar(value));
                    }
                }
                root.insert(section.name.to_ascii_lowercase(), Json::Object(fields));
            }
            writeln!(out, "{}", Json::Object(root))?;
        }
        OutputMode::Human => {
            let style = printer.style();
            for (index, section) in info.sections.iter().enumerate() {
                if index > 0 {
                    writeln!(out)?;
                }
                writeln!(
                    out,
                    "{}",
                    style.bold(&style.cyan(&format!("# {}", section.name)))
                )?;
                let stats: Vec<_> = section
                    .fields
                    .iter()
                    .filter_map(|(name, value)| Some((name.strip_prefix("cmdstat_")?, value)))
                    .collect();
                if !stats.is_empty() && stats.len() == section.fields.len() {
                    let header = format!(
                        "{:<14} {:>10} {:>12} {:>12} {:>8}",
                        "command", "calls", "usec", "usec/call", "failed"
                    );
                    writeln!(out, "{}", style.dim(&header))?;
                    for (command, value) in stats {
                        let pairs = parse_pairs(value);
                        let get = |name: &str| {
                            pairs
                                .iter()
                                .find(|(k, _)| *k == name)
                                .map_or("-", |(_, v)| *v)
                        };
                        writeln!(
                            out,
                            "{:<14} {:>10} {:>12} {:>12} {:>8}",
                            command.to_ascii_uppercase(),
                            get("calls"),
                            get("usec"),
                            get("usec_per_call"),
                            get("failed_calls")
                        )?;
                    }
                    continue;
                }
                let width = section
                    .fields
                    .iter()
                    .map(|(name, _)| name.len())
                    .max()
                    .unwrap_or(0);
                for (name, value) in &section.fields {
                    writeln!(out, "{name:<width$}  {value}")?;
                }
            }
        }
    }
    Ok(true)
}

// ---------------------------------------------------------------- --slowlog

/// An argument as it would be typed: bare when simple, quoted otherwise.
fn display_arg(arg: &[u8]) -> String {
    match std::str::from_utf8(arg) {
        Ok(text)
            if !text.is_empty()
                && !text
                    .chars()
                    .any(|c| c.is_control() || c == ' ' || c == '"' || c == '\'') =>
        {
            text.to_string()
        }
        _ => quote_bytes(arg),
    }
}

fn duration_text(micros: i64) -> String {
    if micros >= 1_000_000 {
        format!("{:.2} s", micros as f64 / 1e6)
    } else {
        format!("{:.3} ms", micros as f64 / 1e3)
    }
}

/// `SLOWLOG GET` as a table, newest first.
pub fn slowlog(
    client: &mut Client,
    count: i64,
    printer: &Printer,
    out: &mut dyn Write,
) -> Outcome<bool> {
    let count_text = count.to_string();
    let reply = expect_ok(
        client.command(&["SLOWLOG", "GET", &count_text])?,
        "SLOWLOG GET",
    )?;
    if printer.mode == OutputMode::Raw {
        printer.print(out, &reply)?;
        return Ok(true);
    }
    let entries = reply.as_array().unwrap_or(&[]);

    struct Entry {
        id: i64,
        time: i64,
        micros: i64,
        args: Vec<Vec<u8>>,
    }
    let entries: Vec<Entry> = entries
        .iter()
        .filter_map(|entry| {
            let fields = entry.as_array()?;
            Some(Entry {
                id: fields.first()?.as_integer()?,
                time: fields.get(1)?.as_integer()?,
                micros: fields.get(2)?.as_integer()?,
                args: fields
                    .get(3)?
                    .as_array()?
                    .iter()
                    .filter_map(|arg| arg.as_bytes().map(<[u8]>::to_vec))
                    .collect(),
            })
        })
        .collect();

    if printer.mode == OutputMode::Json {
        let list: Vec<Json> = entries
            .iter()
            .map(|e| {
                json!({
                    "id": e.id,
                    "time": e.time,
                    "duration_usec": e.micros,
                    "command": e.args.iter().map(|a| json_bytes(a)).collect::<Vec<_>>(),
                })
            })
            .collect();
        writeln!(out, "{}", Json::Array(list))?;
        return Ok(true);
    }

    let style = printer.style();
    if entries.is_empty() {
        let threshold = fetch_info(client, "stats")
            .ok()
            .and_then(|info| info.get("slowlog_threshold_ms").map(str::to_string));
        match threshold.as_deref() {
            Some("0") => writeln!(out, "The slow log is off (DISKDB_SLOWLOG_MS=0).")?,
            Some(ms) => writeln!(
                out,
                "The slow log is empty: no command has taken {ms} ms or more (DISKDB_SLOWLOG_MS)."
            )?,
            None => writeln!(out, "The slow log is empty.")?,
        }
        return Ok(true);
    }
    let header = format!(
        "{:>6}  {:<19}  {:>12}  {}",
        "ID", "TIME (UTC)", "DURATION", "COMMAND"
    );
    writeln!(out, "{}", style.bold(&header))?;
    for entry in &entries {
        let command: Vec<String> = entry.args.iter().map(|a| display_arg(a)).collect();
        writeln!(
            out,
            "{:>6}  {:<19}  {:>12}  {}",
            entry.id,
            utc_timestamp(entry.time),
            duration_text(entry.micros),
            command.join(" ")
        )?;
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_are_shown_bare_or_quoted() {
        assert_eq!(display_key(b"user:1000"), "user:1000");
        assert_eq!(display_key("khóa".as_bytes()), "khóa");
        assert_eq!(display_key(b"two words"), "\"two words\"");
        assert_eq!(display_key(b"line\nbreak"), "\"line\\nbreak\"");
        assert_eq!(display_key(b"\xff"), "\"\\xff\"");
        assert_eq!(display_key(b""), "\"\"");
    }

    #[test]
    fn percentile_and_mean() {
        let mut samples = Samples::new();
        for micros in 1..=100 {
            samples.add(micros);
        }
        assert_eq!((samples.min, samples.max, samples.count), (1, 100, 100));
        assert_eq!(samples.p99(), 99);
        assert!((samples.mean() - 50.5).abs() < 1e-9);

        let mut one = Samples::new();
        one.add(7);
        assert_eq!(one.p99(), 7);
        assert_eq!(Samples::new().p99(), 0);
    }

    #[test]
    fn the_sample_window_is_bounded() {
        let mut samples = Samples::new();
        for _ in 0..(Samples::CAPACITY + 10) {
            samples.add(5);
        }
        assert_eq!(samples.recent.len(), Samples::CAPACITY);
        assert_eq!(samples.count, Samples::CAPACITY as u64 + 10);
    }

    #[test]
    fn info_values_become_json_numbers_only_when_exact() {
        assert_eq!(json_scalar("42"), json!(42));
        assert_eq!(json_scalar("-1"), json!(-1));
        assert_eq!(json_scalar("40.25"), json!(40.25));
        assert_eq!(json_scalar("007"), json!("007"));
        assert_eq!(json_scalar("3.0.0"), json!("3.0.0"));
        assert_eq!(json_scalar("14.92M"), json!("14.92M"));
        assert_eq!(json_scalar("127.0.0.1"), json!("127.0.0.1"));
        assert_eq!(json_scalar(""), json!(""));
    }

    #[test]
    fn slowlog_arguments_and_durations() {
        assert_eq!(display_arg(b"SADD"), "SADD");
        assert_eq!(display_arg(b"a b"), "\"a b\"");
        assert_eq!(duration_text(50_898), "50.898 ms");
        assert_eq!(duration_text(2_500_000), "2.50 s");
    }
}
