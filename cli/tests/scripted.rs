//! End-to-end tests of `diskdb-cli` against a scripted RESP server, for what
//! a real DiskDB cannot be made to show on demand: a `SCAN` whose options are
//! refused or whose cursor is lost, strings
//! that are not UTF-8, slow-log entries, malformed replies, silence.
//!
//! These need no server binary.

mod common;

use common::{array, bulk, MockServer, Reply};
use serde_json::{json, Value as Json};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

fn text(arg: &[u8]) -> String {
    String::from_utf8_lossy(arg).into_owned()
}

/// Keys of a pretend database: name, type, time to live.
const KEYS: [(&str, &str, i64); 7] = [
    ("user:1", "string", -1),
    ("user:2", "hash", 120),
    ("user:30", "string", -1),
    ("jobs", "list", -1),
    ("two words", "string", 5),
    ("session:a", "string", 3600),
    ("tags", "set", -1),
];

/// The keys in the order a DiskDB server returns them: ascending bytes.
const SORTED: [&str; 7] = [
    "jobs",
    "session:a",
    "tags",
    "\"two words\"",
    "user:1",
    "user:2",
    "user:30",
];

/// Which of `SCAN`'s options a scripted server takes.
#[derive(Clone, Copy, PartialEq)]
enum Options {
    /// `MATCH`, `COUNT` and `TYPE`, as DiskDB after 3.0.0.
    All,
    /// `MATCH` and `COUNT`, as Redis before 6.0.
    NoType,
    /// `COUNT` only.
    CountOnly,
}

/// Every `SCAN` request a scripted server received, as text.
type Seen = Arc<Mutex<Vec<String>>>;

/// A server whose `SCAN` follows DiskDB's contract: keys in ascending byte
/// order, `COUNT` keys looked at per call (so a filtered page can be empty
/// with a cursor that is not 0), cursors that are large numbers the server
/// drew and remembers, `ERR invalid cursor` for any other, and an error for
/// a type name it does not have. `forget_after` makes it forget its cursors
/// after that many calls, as a restart would.
fn scan_server_with(options: Options, forget_after: Option<usize>) -> (MockServer, Seen) {
    let seen: Seen = Arc::default();
    let log = seen.clone();
    // cursor -> index of the next key to look at
    let cursors: Mutex<HashMap<String, usize>> = Mutex::default();
    let mut sorted = KEYS;
    sorted.sort_by_key(|(name, _, _)| name.as_bytes());
    let server = MockServer::start(move |args| {
        let name = text(&args[0]).to_ascii_uppercase();
        let lookup = |key: &[u8]| KEYS.iter().find(|(name, _, _)| name.as_bytes() == key);
        let error = |message: &str| Reply::Bytes(format!("-{message}\r\n").into_bytes());
        match name.as_str() {
            "SCAN" => {
                let calls = {
                    let mut log = log.lock().unwrap();
                    log.push(args.iter().map(|a| text(a)).collect::<Vec<_>>().join(" "));
                    log.len()
                };
                let (mut pattern, mut count, mut kind) = (None, 10usize, None);
                for pair in args[2..].chunks(2) {
                    let [option, value] = pair else {
                        return error("ERR syntax error");
                    };
                    match text(option).to_ascii_uppercase().as_str() {
                        "MATCH" if options != Options::CountOnly => pattern = Some(value.clone()),
                        "TYPE" if options == Options::All => kind = Some(text(value)),
                        "COUNT" => match text(value).parse::<usize>() {
                            Ok(n) if n >= 1 => count = n.min(10_000),
                            _ => return error("ERR syntax error"),
                        },
                        _ => return error("ERR syntax error"),
                    }
                }
                if let Some(kind) = &kind {
                    let known = ["string", "list", "set", "zset", "hash", "stream", "json"];
                    if !known.contains(&kind.as_str()) {
                        return error(&format!(
                            "ERR unknown type name '{kind}': SCAN TYPE takes string, list, set, \
                             zset, hash, stream or json"
                        ));
                    }
                }
                let mut cursors = cursors.lock().unwrap();
                if forget_after.is_some_and(|limit| calls > limit) {
                    cursors.clear();
                }
                let cursor = text(&args[1]);
                let start = match cursor.as_str() {
                    "0" => 0,
                    other => match cursors.remove(other) {
                        Some(index) => index,
                        None => {
                            return error(
                                "ERR invalid cursor: the server does not know this cursor; \
                                 start again from cursor 0",
                            )
                        }
                    },
                };
                let end = (start + count).min(sorted.len());
                let next = if end == sorted.len() {
                    "0".to_string()
                } else {
                    // Below 2^63, and nothing a client could compute.
                    let next = (6_854_984_986_747_464_750u64 - 7919 * end as u64).to_string();
                    cursors.insert(next.clone(), end);
                    next
                };
                let keys: Vec<_> = sorted[start..end]
                    .iter()
                    .filter(|(key, _, _)| {
                        pattern
                            .as_ref()
                            .is_none_or(|p| diskdb_cli::glob::matches(p, key.as_bytes()))
                    })
                    .filter(|(_, key_kind, _)| kind.as_ref().is_none_or(|k| k == key_kind))
                    .map(|(k, _, _)| bulk(k.as_bytes()))
                    .collect();
                Reply::Bytes(array(&[bulk(next.as_bytes()), array(&keys)]))
            }
            "TYPE" => {
                let kind = lookup(&args[1]).map_or("none", |(_, kind, _)| kind);
                Reply::Bytes(format!("+{kind}\r\n").into_bytes())
            }
            "TTL" => {
                let ttl = lookup(&args[1]).map_or(-2, |(_, _, ttl)| *ttl);
                Reply::Bytes(format!(":{ttl}\r\n").into_bytes())
            }
            _ => error("ERR unknown command"),
        }
    });
    (server, seen)
}

fn scan_server() -> MockServer {
    scan_server_with(Options::All, None).0
}

#[test]
fn scan_walks_every_batch() {
    let server = scan_server();
    // Batches of 1000 (the default), 3 and 1 give the same keys in the same
    // order.
    for count in [None, Some("3"), Some("1")] {
        let mut args = vec!["--scan"];
        if let Some(count) = count {
            args.extend(["--count", count]);
        }
        let out = server.run(&args).ok();
        assert_eq!(out.lines(), SORTED, "--count {count:?}");
    }
    // --raw prints the key bytes as they are.
    let out = server.run(&["--scan", "--raw"]).ok();
    assert_eq!(out.lines()[3], "two words");
}

#[test]
fn scan_sends_the_pattern_and_the_type_to_the_server() {
    let (server, seen) = scan_server_with(Options::All, None);
    let sent = |seen: &Seen| std::mem::take(&mut *seen.lock().unwrap());

    let out = server.run(&["--scan"]).ok();
    assert_eq!(out.lines().len(), 7);
    assert_eq!(sent(&seen), ["SCAN 0 COUNT 1000"]);

    // COUNT is keys looked at: with 2 a page, some pages come back empty
    // with a cursor that is not 0, and the walk goes on.
    let out = server
        .run(&["--scan", "--pattern", "user:*", "--count", "2"])
        .ok();
    assert_eq!(out.lines(), ["user:1", "user:2", "user:30"]);
    assert_eq!(out.stderr, "");
    let requests = sent(&seen);
    assert_eq!(requests.len(), 4);
    assert_eq!(requests[0], "SCAN 0 MATCH user:* COUNT 2");
    assert!(requests[1..]
        .iter()
        .all(|r| r.ends_with(" MATCH user:* COUNT 2")));

    let out = server.run(&["--scan", "--pattern", "user:?"]).ok();
    assert_eq!(out.lines(), ["user:1", "user:2"]);
    sent(&seen);

    let out = server
        .run(&["--scan", "--type", "string", "--count", "2"])
        .ok();
    assert_eq!(
        out.lines(),
        ["session:a", "\"two words\"", "user:1", "user:30"]
    );
    assert_eq!(sent(&seen)[0], "SCAN 0 COUNT 2 TYPE string");

    // The type is sent in lower case, whatever was typed.
    let out = server
        .run(&["--scan", "--type", "HASH", "--pattern", "*:*"])
        .ok();
    assert_eq!(out.lines(), ["user:2"]);
    assert_eq!(sent(&seen), ["SCAN 0 MATCH *:* COUNT 1000 TYPE hash"]);

    let out = server.run(&["--scan", "--pattern", "nothing*"]).ok();
    assert_eq!(out.stdout, "");

    // With the type filtered by the server, a plain listing asks for no
    // TYPE of its own: one request in all.
    let out = server.run(&["--scan", "--type", "set"]).ok();
    assert_eq!(out.lines(), ["tags"]);
}

#[test]
fn scan_reports_a_type_name_the_server_does_not_have() {
    let server = scan_server();
    let out = server.run(&["--scan", "--type", "strnig"]).expect_code(1);
    assert_eq!(out.stdout, "");
    assert!(
        out.stderr.contains("unknown type name 'strnig'"),
        "{}",
        out.stderr
    );
    assert!(!out.stderr.contains("filtering"), "{}", out.stderr);
}

#[test]
fn scan_filters_here_when_the_server_refuses_an_option() {
    // No TYPE: the pattern still goes to the server, the type is checked here.
    let (server, seen) = scan_server_with(Options::NoType, None);
    let out = server
        .run(&["--scan", "--type", "string", "--pattern", "user:*"])
        .ok();
    assert_eq!(out.lines(), ["user:1", "user:30"]);
    assert!(
        out.stderr.contains("refused SCAN with TYPE") && !out.stderr.contains("with MATCH"),
        "{}",
        out.stderr
    );
    assert_eq!(
        *seen.lock().unwrap(),
        [
            "SCAN 0 MATCH user:* COUNT 1000 TYPE string",
            "SCAN 0 MATCH user:* COUNT 1000"
        ]
    );

    // Neither: both filters are applied here, over several pages.
    let (server, seen) = scan_server_with(Options::CountOnly, None);
    let out = server
        .run(&[
            "--scan",
            "--type",
            "string",
            "--pattern",
            "user:*",
            "--count",
            "3",
        ])
        .ok();
    assert_eq!(out.lines(), ["user:1", "user:30"]);
    assert!(
        out.stderr.contains("refused SCAN with TYPE")
            && out.stderr.contains("refused SCAN with MATCH"),
        "{}",
        out.stderr
    );
    let requests = seen.lock().unwrap().clone();
    assert_eq!(requests[2], "SCAN 0 COUNT 3");
    assert_eq!(requests.len(), 5);

    let out = server.run(&["--scan", "--pattern", "*s*"]).ok();
    assert_eq!(
        out.lines(),
        [
            "jobs",
            "session:a",
            "tags",
            "\"two words\"",
            "user:1",
            "user:2",
            "user:30"
        ]
    );
    let out = server.run(&["--scan", "--pattern", "t*"]).ok();
    assert_eq!(out.lines(), ["tags", "\"two words\""]);
}

#[test]
fn scan_stops_with_a_clear_error_when_the_cursor_is_lost() {
    // The server forgets its cursors after the second call, as a restart does.
    let (server, seen) = scan_server_with(Options::All, Some(2));
    let out = server.run(&["--scan", "--count", "2"]).expect_code(1);
    // What was listed before stays, and nothing is listed twice.
    assert_eq!(out.lines(), &SORTED[..4]);
    assert!(
        out.stderr
            .contains("the server no longer knows the cursor of this listing"),
        "{}",
        out.stderr
    );
    assert!(
        out.stderr.contains("incomplete, after 4 keys"),
        "{}",
        out.stderr
    );
    assert!(
        out.stderr.contains("Run the command again"),
        "{}",
        out.stderr
    );
    // No silent restart: the third call was the last.
    assert_eq!(seen.lock().unwrap().len(), 3);
}

#[test]
fn scan_long_adds_type_and_ttl() {
    let server = scan_server();
    let out = server.run(&["--scan", "--long", "--count", "4"]).ok();
    let rows: Vec<Vec<&str>> = out
        .lines()
        .iter()
        .map(|l| l.split_whitespace().collect())
        .collect();
    assert_eq!(rows[0], ["TYPE", "TTL", "KEY"]);
    assert_eq!(rows[1], ["list", "-", "jobs"]);
    assert_eq!(rows[2], ["string", "3600s", "session:a"]);
    assert_eq!(rows[4], ["string", "5s", "\"two", "words\""]);
    assert_eq!(rows[6], ["hash", "120s", "user:2"]);
    assert_eq!(rows.len(), 8, "one header for the whole listing");

    let out = server
        .run(&["--scan", "--long", "--raw", "--type", "set"])
        .ok();
    assert_eq!(out.stdout, "set\t-1\ttags\n");

    let out = server
        .run(&["--scan", "--long", "--json", "--pattern", "*s*"])
        .ok();
    let rows: Vec<Json> = out
        .lines()
        .iter()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(
        rows,
        [
            json!({"key": "jobs", "type": "list", "ttl": null}),
            json!({"key": "session:a", "type": "string", "ttl": 3600}),
            json!({"key": "tags", "type": "set", "ttl": null}),
            json!({"key": "two words", "type": "string", "ttl": 5}),
            json!({"key": "user:1", "type": "string", "ttl": null}),
            json!({"key": "user:2", "type": "hash", "ttl": 120}),
            json!({"key": "user:30", "type": "string", "ttl": null}),
        ]
    );
    let out = server.run(&["--scan", "--json", "--pattern", "jobs"]).ok();
    assert_eq!(out.stdout, "\"jobs\"\n");
}

#[test]
fn scan_stops_on_a_cursor_that_does_not_move() {
    let server = MockServer::start(|_| Reply::Bytes(array(&[bulk(b"7"), array(&[bulk(b"k")])])));
    let out = server.run(&["--scan"]).expect_code(1);
    assert!(
        out.stderr.contains("stopping instead of looping"),
        "{}",
        out.stderr
    );
    // First call with cursor 0 gave "k", second with 7 gave "k" and 7 again.
    assert_eq!(out.stdout, "k\nk\n");
}

#[test]
fn scan_explains_a_reply_it_does_not_understand() {
    let server = MockServer::start(|_| Reply::Bytes(b"+OK\r\n".to_vec()));
    let out = server.run(&["--scan"]).expect_code(1);
    assert!(
        out.stderr.contains("unexpected reply to SCAN"),
        "{}",
        out.stderr
    );
}

#[test]
fn scan_against_a_server_without_it() {
    let server = MockServer::start(|_| Reply::Bytes(b"-ERR unknown command 'SCAN'\r\n".to_vec()));
    let out = server
        .run(&["--scan", "--pattern", "a*", "--type", "hash"])
        .expect_code(1);
    assert_eq!(out.stdout, "");
    assert!(
        out.stderr.contains("this server has no SCAN command"),
        "{}",
        out.stderr
    );
    assert!(!out.stderr.contains("filtering"), "{}", out.stderr);
}

#[test]
fn strings_that_are_not_utf8() {
    let server = MockServer::start(|args| match text(&args[0]).as_str() {
        "GET" => Reply::Bytes(bulk(b"ok\xff\x00\xfe")),
        _ => Reply::Bytes(array(&[
            bulk(b"\xff"),
            bulk("thế".as_bytes()),
            b"$-1\r\n".to_vec(),
        ])),
    });
    // The terminal format escapes the bytes.
    assert_eq!(
        server.run(&["--no-raw", "GET", "k"]).ok().stdout,
        "\"ok\\xff\\x00\\xfe\"\n"
    );
    // --raw passes them through untouched.
    assert_eq!(
        server.run(&["--raw", "GET", "k"]).ok().stdout_bytes,
        b"ok\xff\x00\xfe\n"
    );
    // JSON stays valid: base64 for what is not text.
    let out = server.run(&["--json", "GET", "k"]).ok();
    let value: Json = serde_json::from_str(&out.stdout).unwrap();
    assert_eq!(value, json!({"base64": "b2v/AP4="}));
    let out = server.run(&["--json", "LRANGE", "k", "0", "-1"]).ok();
    let value: Json = serde_json::from_str(&out.stdout).unwrap();
    assert_eq!(value, json!([{"base64": "/w=="}, "thế", null]));
}

#[test]
fn arguments_arrive_byte_for_byte() {
    // The server echoes what it received, as an array.
    let server = MockServer::start(|args| {
        Reply::Bytes(array(&args.iter().map(|a| bulk(a)).collect::<Vec<_>>()))
    });
    let out = server
        .run(&["--json", "SET", "", "a b", "-1", "--raw", "x\ny"])
        .ok();
    let value: Json = serde_json::from_str(&out.stdout).unwrap();
    assert_eq!(value, json!(["SET", "", "a b", "-1", "--raw", "x\ny"]));

    // Escapes typed at the prompt or in a script become the bytes they name.
    let out = common::run(
        common::cli().args(["-p", &server.port.to_string(), "--json"]),
        Some(b"SET \"\\x00\\xff\" 'single \"quoted\"' \"tab\\there\"\n"),
    )
    .ok();
    let value: Json = serde_json::from_str(&out.stdout).unwrap();
    assert_eq!(
        value,
        json!(["SET", {"base64": "AP8="}, "single \"quoted\"", "tab\there"])
    );
}

#[test]
fn slowlog_table() {
    let entry = |id: i64, time: i64, micros: i64, args: &[&[u8]]| {
        array(&[
            format!(":{id}\r\n").into_bytes(),
            format!(":{time}\r\n").into_bytes(),
            format!(":{micros}\r\n").into_bytes(),
            array(&args.iter().map(|a| bulk(a)).collect::<Vec<_>>()),
            bulk(b""),
            bulk(b""),
        ])
    };
    let log = array(&[
        entry(12, 1_798_329_599, 2_500_000, &[b"DBSIZE"]),
        entry(
            11,
            951_782_400,
            50_898,
            &[
                b"SADD",
                b"huge",
                b"two words",
                b"... (299994 more arguments)",
            ],
        ),
    ]);
    let server = MockServer::start(move |args| {
        assert_eq!(text(&args[0]), "SLOWLOG");
        assert_eq!(text(&args[2]), "25");
        Reply::Bytes(log.clone())
    });

    let out = server.run(&["--slowlog", "25"]).ok();
    let lines = out.lines();
    assert_eq!(lines.len(), 3);
    assert_eq!(
        lines[0].split_whitespace().collect::<Vec<_>>(),
        ["ID", "TIME", "(UTC)", "DURATION", "COMMAND"]
    );
    assert_eq!(
        lines[1].trim(),
        "12  2026-12-26 23:59:59        2.50 s  DBSIZE"
    );
    assert_eq!(
        lines[2].trim(),
        "11  2000-02-29 00:00:00     50.898 ms  SADD huge \"two words\" \"... (299994 more arguments)\""
    );

    let out = server.run(&["--json", "--slowlog", "25"]).ok();
    let value: Json = serde_json::from_str(&out.stdout).unwrap();
    assert_eq!(
        value[0],
        json!({"id": 12, "time": 1_798_329_599i64, "duration_usec": 2_500_000, "command": ["DBSIZE"]})
    );
    assert_eq!(value[1]["command"][2], json!("two words"));
}

#[test]
fn malformed_replies_are_errors_not_panics() {
    let cases: [(&[u8], &str); 8] = [
        (b"PONG\r\n", "unexpected reply type byte 'P'"),
        (
            b"HTTP/1.1 400 Bad Request\r\n\r\n",
            "unexpected reply type byte 'H'",
        ),
        (b"$abc\r\n", "invalid bulk length"),
        (b"$-5\r\n", "bulk length -5 is out of range"),
        (b"*99999999999999999999\r\n", "invalid array length"),
        (b"$3\r\nabcdef\r\n", "not followed by CR LF"),
        (b":12a\r\n", "invalid integer"),
        (b"\x00\xff\xfe\r\n", "unexpected reply type byte"),
    ];
    for (bytes, expected) in cases {
        let server = MockServer::start(move |_| Reply::BytesThenClose(bytes.to_vec()));
        let out = server.run(&["PING"]).expect_code(1);
        assert_eq!(out.stdout, "", "{bytes:?}");
        assert!(!out.stderr.contains("panicked"), "{}", out.stderr);
        assert!(
            out.stderr.contains("not valid RESP"),
            "{bytes:?}: {}",
            out.stderr
        );
        assert!(out.stderr.contains(expected), "{bytes:?}: {}", out.stderr);
    }
}

#[test]
fn a_reply_cut_short_is_an_error() {
    for bytes in [&b"$100\r\nonly this"[..], b"*3\r\n:1\r\n", b"+OK", b""] {
        let server = MockServer::start(move |_| Reply::BytesThenClose(bytes.to_vec()));
        let out = server.run(&["GET", "k"]).expect_code(1);
        assert_eq!(out.stdout, "");
        assert!(
            out.stderr.contains("the server closed the connection"),
            "{bytes:?}: {}",
            out.stderr
        );
    }
}

#[test]
fn a_huge_declared_length_does_not_exhaust_memory() {
    // 512 MiB announced, a few bytes sent, then the connection ends.
    let server = MockServer::start(|_| Reply::BytesThenClose(b"$536870912\r\nabc".to_vec()));
    let out = server.run(&["GET", "k"]).expect_code(1);
    assert!(
        out.stderr.contains("the server closed the connection"),
        "{}",
        out.stderr
    );
    // More than the client accepts at all.
    let server = MockServer::start(|_| Reply::BytesThenClose(b"$99999999999\r\n".to_vec()));
    let out = server.run(&["GET", "k"]).expect_code(1);
    assert!(out.stderr.contains("out of range"), "{}", out.stderr);
}

#[test]
fn a_server_that_never_answers_times_out() {
    let server = MockServer::start(|_| Reply::Silence);
    let started = std::time::Instant::now();
    let out = server.run(&["--timeout", "0.5", "PING"]).expect_code(1);
    assert!(
        out.stderr.contains("timed out waiting for the server"),
        "{}",
        out.stderr
    );
    assert!(out.stderr.contains("--timeout"), "{}", out.stderr);
    // It waited for the timeout, and did not hang (no upper bound that a
    // loaded machine could miss by a little).
    assert!(started.elapsed() >= std::time::Duration::from_millis(400));
    assert!(started.elapsed() < std::time::Duration::from_secs(60));
}

#[test]
fn something_that_is_not_a_database_is_reported_as_such() {
    let server = MockServer::greeting(b"SSH-2.0-OpenSSH_9.6\r\n");
    let out = server.run(&["PING"]).expect_code(1);
    assert!(out.stderr.contains("not valid RESP"), "{}", out.stderr);
    assert!(
        out.stderr
            .contains("check that the address is a DiskDB server"),
        "{}",
        out.stderr
    );
}

#[test]
fn a_connection_lost_mid_command_is_not_retried() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    let incr_calls = Arc::new(AtomicUsize::new(0));
    let seen = incr_calls.clone();
    // The first INCR is received, and the connection dies before the reply.
    let server = MockServer::start(move |args| match text(&args[0]).as_str() {
        "INCR" => {
            if seen.fetch_add(1, Ordering::SeqCst) == 0 {
                Reply::BytesThenClose(Vec::new())
            } else {
                Reply::Bytes(b":2\r\n".to_vec())
            }
        }
        _ => Reply::Bytes(b"+PONG\r\n".to_vec()),
    });
    let out = common::run(
        common::cli().args(["-p", &server.port.to_string(), "--repl", "--no-raw"]),
        Some(b"INCR n\nPING\n"),
    )
    .expect_code(1);
    assert!(
        out.stderr.contains("The command was not sent again"),
        "{}",
        out.stderr
    );
    assert!(out.stderr.contains("(reconnected to"), "{}", out.stderr);
    // The prompt went on with the next command on a new connection.
    assert!(out.stdout.ends_with("PING\nPONG\n"), "{}", out.stdout);
    assert_eq!(
        incr_calls.load(Ordering::SeqCst),
        1,
        "INCR must reach the server once"
    );
}

#[test]
fn error_replies_inside_arrays_are_shown_in_place() {
    // As EXEC does when one queued command fails.
    let server = MockServer::start(|_| {
        Reply::Bytes(array(&[
            b"+OK\r\n".to_vec(),
            b"-WRONGTYPE no\r\n".to_vec(),
            b":3\r\n".to_vec(),
        ]))
    });
    let out = server.run(&["--no-raw", "EXEC"]).ok();
    assert_eq!(
        out.stdout,
        "1) OK\n2) (error) WRONGTYPE no\n3) (integer) 3\n"
    );
    let out = server.run(&["--json", "EXEC"]).ok();
    assert_eq!(out.stdout, "[\"OK\",{\"error\":\"WRONGTYPE no\"},3]\n");
}
