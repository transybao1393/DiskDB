//! End-to-end tests: the built `diskdb-cli` binary against a real DiskDB
//! server.
//!
//! The server binary is `$DISKDB_SERVER_BIN`, else the one built in the
//! parent directory (`../target/release/diskdb`, then `../target/debug/diskdb`).
//! Without one, every test here prints `SKIPPED` and passes.

mod common;

use common::{cli, have_openssl, run, scratch_dir, Server};
use serde_json::{json, Value as Json};
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

/// Start a server, or leave the test when there is no binary.
macro_rules! server {
    ($label:expr) => {
        match Server::start($label) {
            Some(server) => server,
            None => return,
        }
    };
    ($label:expr, $env:expr) => {
        match Server::start_with($label, $env) {
            Some(server) => server,
            None => return,
        }
    };
}

fn parse_json(text: &str) -> Json {
    serde_json::from_str(text).unwrap_or_else(|e| panic!("not JSON ({e}): {text:?}"))
}

// ------------------------------------------------------------ one-shot

#[test]
fn strings() {
    let s = server!("strings");
    let human = |args: &[&str]| {
        let mut all = vec!["--no-raw"];
        all.extend_from_slice(args);
        s.run(&all).ok().stdout
    };
    assert_eq!(human(&["PING"]), "PONG\n");
    assert_eq!(human(&["SET", "greeting", "hello world"]), "OK\n");
    assert_eq!(human(&["GET", "greeting"]), "\"hello world\"\n");
    assert_eq!(human(&["GET", "missing"]), "(nil)\n");
    assert_eq!(
        human(&["SET", "note", "two  spaces\nand a \"quote\""]),
        "OK\n"
    );
    assert_eq!(
        human(&["GET", "note"]),
        "\"two  spaces\\nand a \\\"quote\\\"\"\n"
    );
    assert_eq!(human(&["STRLEN", "greeting"]), "(integer) 11\n");
    assert_eq!(human(&["APPEND", "greeting", "!"]), "(integer) 12\n");
    assert_eq!(human(&["INCR", "n"]), "(integer) 1\n");
    assert_eq!(human(&["INCRBY", "n", "41"]), "(integer) 42\n");
    assert_eq!(human(&["DECRBY", "n", "50"]), "(integer) -8\n");
    assert_eq!(human(&["MSET", "a", "1", "b", "2"]), "OK\n");
    assert_eq!(
        human(&["MGET", "a", "missing", "b"]),
        "1) \"1\"\n2) (nil)\n3) \"2\"\n"
    );
    assert_eq!(human(&["SETNX", "a", "9"]), "(integer) 0\n");
    assert_eq!(human(&["SET", "a", "3", "XX", "GET"]), "\"1\"\n");
    assert_eq!(human(&["GETDEL", "a"]), "\"3\"\n");
    assert_eq!(human(&["EXISTS", "a", "b"]), "(integer) 1\n");
    assert_eq!(human(&["SET", "tiếng", "việt"]), "OK\n");
    assert_eq!(human(&["GET", "tiếng"]), "\"việt\"\n");
    assert_eq!(human(&["ECHO", ""]), "\"\"\n");

    // Raw is the default when the output is not a terminal, as here.
    assert_eq!(s.run(&["GET", "greeting"]).ok().stdout, "hello world!\n");
    assert_eq!(
        s.run(&["GET", "note"]).ok().stdout,
        "two  spaces\nand a \"quote\"\n"
    );
    assert_eq!(s.run(&["--raw", "GET", "missing"]).ok().stdout, "\n");
    assert_eq!(s.run(&["STRLEN", "greeting"]).ok().stdout, "12\n");
}

#[test]
fn lists_sets_hashes_and_sorted_sets() {
    let s = server!("collections");
    let human = |args: &[&str]| {
        let mut all = vec!["--no-raw"];
        all.extend_from_slice(args);
        s.run(&all).ok().stdout
    };
    // Lists. An index of -1 must reach the server, not be read as an option.
    assert_eq!(
        human(&["RPUSH", "jobs", "email", "invoice", "two words"]),
        "(integer) 3\n"
    );
    assert_eq!(
        human(&["LRANGE", "jobs", "0", "-1"]),
        "1) \"email\"\n2) \"invoice\"\n3) \"two words\"\n"
    );
    assert_eq!(human(&["LPOP", "jobs"]), "\"email\"\n");
    assert_eq!(
        human(&["RPOP", "jobs", "5"]),
        "1) \"two words\"\n2) \"invoice\"\n"
    );
    assert_eq!(human(&["LLEN", "jobs"]), "(integer) 0\n");
    assert_eq!(human(&["LRANGE", "jobs", "0", "-1"]), "(empty array)\n");
    assert_eq!(human(&["LPOP", "jobs", "2"]), "(nil)\n");

    // Sets.
    assert_eq!(
        human(&["SADD", "tags", "rust", "db", "rust"]),
        "(integer) 2\n"
    );
    assert_eq!(human(&["SISMEMBER", "tags", "rust"]), "(integer) 1\n");
    assert_eq!(human(&["SMEMBERS", "tags"]), "1) \"db\"\n2) \"rust\"\n");
    assert_eq!(human(&["SCARD", "tags"]), "(integer) 2\n");
    assert_eq!(
        human(&["SSCAN", "tags", "0"]),
        "1) \"0\"\n2) 1) \"db\"\n   2) \"rust\"\n"
    );
    assert_eq!(human(&["SREM", "tags", "db"]), "(integer) 1\n");

    // Hashes.
    assert_eq!(
        human(&["HSET", "user:1", "name", "Ada", "city", "London"]),
        "(integer) 2\n"
    );
    assert_eq!(human(&["HGET", "user:1", "name"]), "\"Ada\"\n");
    assert_eq!(
        human(&["HMGET", "user:1", "city", "nope"]),
        "1) \"London\"\n2) (nil)\n"
    );
    assert_eq!(
        human(&["HGETALL", "user:1"]),
        "1) \"city\"\n2) \"London\"\n3) \"name\"\n4) \"Ada\"\n"
    );
    assert_eq!(human(&["HEXISTS", "user:1", "name"]), "(integer) 1\n");
    assert_eq!(human(&["HLEN", "user:1"]), "(integer) 2\n");
    assert_eq!(human(&["HDEL", "user:1", "city"]), "(integer) 1\n");

    // Sorted sets, with a negative score.
    assert_eq!(
        human(&["ZADD", "scores", "-1.5", "low", "3200", "grace"]),
        "(integer) 2\n"
    );
    assert_eq!(human(&["ZSCORE", "scores", "low"]), "\"-1.5\"\n");
    assert_eq!(
        human(&["ZRANGE", "scores", "0", "-1", "WITHSCORES"]),
        "1) \"low\"\n2) \"-1.5\"\n3) \"grace\"\n4) \"3200\"\n"
    );
    assert_eq!(human(&["ZCARD", "scores"]), "(integer) 2\n");
    assert_eq!(human(&["ZREM", "scores", "low"]), "(integer) 1\n");

    // Raw: one element per line.
    assert_eq!(s.run(&["HGETALL", "user:1"]).ok().stdout, "name\nAda\n");

    assert_eq!(human(&["TYPE", "tags"]), "set\n");
    assert_eq!(human(&["TYPE", "user:1"]), "hash\n");
    assert_eq!(human(&["TYPE", "scores"]), "zset\n");
    assert_eq!(human(&["DEL", "tags", "user:1", "nope"]), "(integer) 2\n");
}

#[test]
fn json_documents_and_streams() {
    let s = server!("json-streams");
    let human = |args: &[&str]| {
        let mut all = vec!["--no-raw"];
        all.extend_from_slice(args);
        s.run(&all).ok().stdout
    };
    assert_eq!(
        human(&["JSON.SET", "doc", "$", r#"{"city": "London", "n": [1, 2]}"#]),
        "OK\n"
    );
    let stored = s.run(&["JSON.GET", "doc", "$"]).ok().stdout;
    assert_eq!(parse_json(&stored), json!({"city": "London", "n": [1, 2]}));
    assert_eq!(human(&["TYPE", "doc"]), "json\n");

    assert_eq!(
        human(&["XADD", "events", "5-1", "action", "login", "user", "ada"]),
        "\"5-1\"\n"
    );
    assert_eq!(
        human(&["XADD", "events", "7", "action", "logout"]),
        "\"7-0\"\n"
    );
    assert_eq!(human(&["XLEN", "events"]), "(integer) 2\n");
    // Three levels of nesting, lined up as redis-cli does.
    assert_eq!(
        human(&["XRANGE", "events", "-", "+"]),
        "1) 1) \"5-1\"\n   2) 1) \"action\"\n      2) \"login\"\n      3) \"user\"\n      4) \"ada\"\n\
         2) 1) \"7-0\"\n   2) 1) \"action\"\n      2) \"logout\"\n"
    );
    assert_eq!(human(&["TYPE", "events"]), "stream\n");
}

#[test]
fn expiry_and_transactions_in_one_shot() {
    let s = server!("expiry");
    let human = |args: &[&str]| {
        let mut all = vec!["--no-raw"];
        all.extend_from_slice(args);
        s.run(&all).ok().stdout
    };
    assert_eq!(human(&["SET", "session", "x", "EX", "1000"]), "OK\n");
    let ttl: i64 = s
        .run(&["TTL", "session"])
        .ok()
        .stdout
        .trim()
        .parse()
        .unwrap();
    assert!((1..=1000).contains(&ttl), "ttl {ttl}");
    assert_eq!(human(&["PERSIST", "session"]), "(integer) 1\n");
    assert_eq!(human(&["TTL", "session"]), "(integer) -1\n");
    assert_eq!(human(&["TTL", "missing"]), "(integer) -2\n");
    assert_eq!(human(&["EXPIRE", "session", "0"]), "(integer) 1\n");
    assert_eq!(human(&["EXISTS", "session"]), "(integer) 0\n");
    // Each one-shot command is its own connection, so EXEC has no MULTI.
    let exec = s.run(&["EXEC"]).expect_code(1);
    assert!(
        exec.stdout.contains("EXEC without MULTI"),
        "{}",
        exec.stdout
    );
}

#[test]
fn exit_status_and_error_messages() {
    let s = server!("exit");
    s.run(&["PING"]).expect_code(0);

    // An error reply: printed, status 1.
    s.run(&["SET", "k", "text"]).ok();
    let wrong = s.run(&["--no-raw", "LPUSH", "k", "x"]).expect_code(1);
    assert!(
        wrong.stdout.starts_with("(error) WRONGTYPE"),
        "{}",
        wrong.stdout
    );
    let unknown = s.run(&["NOSUCH"]).expect_code(1);
    assert!(
        unknown.stdout.contains("unknown command"),
        "{}",
        unknown.stdout
    );

    // Nothing listens there: status 1, and the message says what to check.
    let port = common::free_port().to_string();
    let refused = run(cli().args(["-p", &port, "PING"]), None).expect_code(1);
    assert!(refused.stdout.is_empty());
    assert!(
        refused
            .stderr
            .contains(&format!("could not connect to DiskDB at 127.0.0.1:{port}")),
        "{}",
        refused.stderr
    );
    assert!(
        refused.stderr.contains("hint: is the server running"),
        "{}",
        refused.stderr
    );

    // Bad command lines are status 2, from the option parser.
    run(cli().args(["--no-such-option"]), None).expect_code(2);
    run(cli().args(["-p", "notaport", "PING"]), None).expect_code(2);
    run(cli().args(["--raw", "--json", "PING"]), None).expect_code(2);
    // Options that contradict each other, found by the client itself.
    let both = run(cli().args(["-u", "diskdb://h:1", "-p", "2", "PING"]), None).expect_code(1);
    assert!(
        both.stderr.contains("--url cannot be combined"),
        "{}",
        both.stderr
    );
    let bad_url = run(cli().args(["-u", "http://h", "PING"]), None).expect_code(1);
    assert!(
        bad_url.stderr.contains("unknown scheme 'http'"),
        "{}",
        bad_url.stderr
    );
}

#[test]
fn version_and_help_need_no_server() {
    let version = run(cli().arg("--version"), None).ok();
    assert_eq!(
        version.stdout,
        format!("diskdb-cli {}\n", env!("CARGO_PKG_VERSION"))
    );

    let help = run(cli().arg("--help"), None).ok();
    for expected in [
        "--host",
        "--socket",
        "--askpass",
        "--insecure",
        "UNSAFE",
        "--scan",
        "--latency",
    ] {
        assert!(help.stdout.contains(expected), "--help lacks {expected}");
    }

    let listing = run(cli().arg("help"), None).ok();
    assert!(listing.stdout.contains("@transaction") && listing.stdout.contains("PEXPIRETIME"));
    let one = run(cli().args(["help", "watch"]), None).ok();
    assert!(one.stdout.contains("WATCH key [key ...]"), "{}", one.stdout);
    let keys = run(cli().args(["help", "KEYS"]), None).ok();
    assert!(keys.stdout.contains("KEYS pattern"), "{}", keys.stdout);
    run(cli().args(["help", "NOSUCHCOMMAND"]), None).expect_code(1);
}

// ------------------------------------------------------------ standard input

#[test]
fn commands_from_standard_input() {
    let s = server!("stdin");
    let script = "SET k \"a b\"\n\nGET k\r\nRPUSH l 'x y' \"line\\nbreak\" \"\\x41\"\nLRANGE l 0 -1\nINCR n\n";
    let out = s.run_with_input(&["--no-raw"], script).ok();
    assert_eq!(
        out.stdout,
        "OK\n\"a b\"\n(integer) 3\n1) \"x y\"\n2) \"line\\nbreak\"\n3) \"A\"\n(integer) 1\n"
    );

    // An error reply does not stop the rest, and makes the status 1.
    let out = s
        .run_with_input(&[], "INCR n\nLPUSH n x\nINCR n\n")
        .expect_code(1);
    assert_eq!(out.lines().len(), 3);
    assert_eq!(out.lines()[0], "2");
    assert!(out.lines()[1].starts_with("WRONGTYPE"));
    assert_eq!(out.lines()[2], "3");

    // A line that cannot be split is reported with its number and skipped.
    let out = s
        .run_with_input(&[], "INCR n\nSET k \"open\nINCR n\n")
        .expect_code(1);
    assert_eq!(out.stdout, "4\n5\n");
    assert!(
        out.stderr.contains("line 2: unbalanced quotes"),
        "{}",
        out.stderr
    );

    // `quit` ends the input early.
    let out = s.run_with_input(&[], "INCR n\nquit\nINCR n\n").ok();
    assert_eq!(out.stdout, "6\n");

    // Empty input is not an error.
    assert_eq!(s.run_with_input(&[], "").ok().stdout, "");
}

#[test]
fn a_long_script_is_pipelined_in_order() {
    let s = server!("pipeline");
    let mut script = String::new();
    for i in 0..5000 {
        script.push_str(&format!("RPUSH big item-{i}\n"));
    }
    // Large replies in between, so requests and replies both fill buffers.
    for _ in 0..40 {
        script.push_str("LRANGE big 0 -1\n");
    }
    script.push_str("LLEN big\n");
    let out = s.run_with_input(&[], &script).ok();
    let lines = out.lines();
    assert_eq!(lines.len(), 5000 + 40 * 5000 + 1);
    for (i, line) in lines[..5000].iter().enumerate() {
        assert_eq!(*line, (i + 1).to_string());
    }
    assert_eq!(lines[5000], "item-0");
    assert_eq!(*lines.last().unwrap(), "5000");
}

#[test]
fn a_transaction_from_standard_input() {
    let s = server!("stdin-tx");
    let out = s
        .run_with_input(
            &["--no-raw"],
            "MULTI\nSET stock 5\nDECRBY stock 1\nEXEC\nGET stock\n",
        )
        .ok();
    assert_eq!(
        out.stdout,
        "OK\nQUEUED\nQUEUED\n1) OK\n2) (integer) 4\n\"4\"\n"
    );
}

#[test]
fn the_last_argument_from_standard_input() {
    let s = server!("dash-x");
    s.run_with_input(
        &["-x", "SET", "page"],
        "<h1>two  spaces</h1>\nsecond line\n",
    )
    .ok();
    // One trailing newline is dropped, everything else is kept.
    assert_eq!(
        s.run(&["GET", "page"]).ok().stdout,
        "<h1>two  spaces</h1>\nsecond line\n"
    );
    assert_eq!(s.run(&["STRLEN", "page"]).ok().stdout, "32\n");
    s.run_with_input(&["-x", "RPUSH", "l", "first"], "second")
        .ok();
    assert_eq!(
        s.run(&["LRANGE", "l", "0", "-1"]).ok().stdout,
        "first\nsecond\n"
    );
    let missing = run(cli().args(["-x"]), Some(b"data")).expect_code(1);
    assert!(
        missing.stderr.contains("-x needs a command"),
        "{}",
        missing.stderr
    );
}

// ------------------------------------------------------------ JSON output

#[test]
fn json_output() {
    let s = server!("json-out");
    let json_of = |args: &[&str]| {
        let mut all = vec!["--json"];
        all.extend_from_slice(args);
        let out = s.run(&all);
        assert_eq!(
            out.stdout.lines().count(),
            1,
            "one line per reply: {:?}",
            out.stdout
        );
        (parse_json(&out.stdout), out.code)
    };
    assert_eq!(json_of(&["PING"]), (json!("PONG"), 0));
    assert_eq!(
        json_of(&["SET", "k", "line\nbreak \"q\" \u{1}"]),
        (json!("OK"), 0)
    );
    assert_eq!(
        json_of(&["GET", "k"]),
        (json!("line\nbreak \"q\" \u{1}"), 0)
    );
    assert_eq!(json_of(&["GET", "missing"]), (Json::Null, 0));
    assert_eq!(json_of(&["INCRBY", "n", "-7"]), (json!(-7), 0));
    assert_eq!(json_of(&["RPUSH", "l", "a", "b"]), (json!(2), 0));
    assert_eq!(json_of(&["LRANGE", "l", "0", "-1"]), (json!(["a", "b"]), 0));
    assert_eq!(json_of(&["LRANGE", "none", "0", "-1"]), (json!([]), 0));
    assert_eq!(json_of(&["MGET", "n", "missing"]), (json!(["-7", null]), 0));
    assert_eq!(json_of(&["XADD", "st", "1-1", "f", "v"]), (json!("1-1"), 0));
    assert_eq!(
        json_of(&["XRANGE", "st", "-", "+"]),
        (json!([["1-1", ["f", "v"]]]), 0)
    );
    let (error, code) = json_of(&["LPUSH", "k", "x"]);
    assert_eq!(code, 1);
    assert!(error["error"].as_str().unwrap().starts_with("WRONGTYPE"));

    // From standard input: one JSON line per reply.
    let out = s
        .run_with_input(&["--json"], "GET n\nLLEN l\nGET missing\n")
        .ok();
    let values: Vec<Json> = out.lines().iter().map(|line| parse_json(line)).collect();
    assert_eq!(values, [json!("-7"), json!(2), Json::Null]);
}

// ------------------------------------------------------------ helpers

#[test]
fn scan_against_the_server() {
    let s = server!("scan");
    s.run_with_input(
        &[],
        "SET user:1 a\nSET user:2 b\nRPUSH jobs x\nSET session z EX 500\nHSET user:3 f v\n\
         SADD tags t\nZADD board 1 m\nXADD events * f v\nJSON.SET doc $ {\"a\":1}\n",
    )
    .ok();
    let out = s.run(&["--scan"]);
    if out.code != 0 {
        // This server has no SCAN (true of DiskDB 3.0.0): the client must
        // say so, and how to go on, instead of printing a bare error.
        assert_eq!(out.code, 1);
        assert_eq!(out.stdout, "");
        assert!(
            out.stderr.contains("this server has no SCAN command"),
            "{}",
            out.stderr
        );
        assert!(
            out.stderr.contains("HSCAN, SSCAN or ZSCAN"),
            "{}",
            out.stderr
        );
        // The same with filters: no attempt to go on without them.
        let out = s
            .run(&["--scan", "--pattern", "user:*", "--type", "hash"])
            .expect_code(1);
        assert!(
            out.stderr.contains("this server has no SCAN command")
                && !out.stderr.contains("filtering"),
            "{}",
            out.stderr
        );
        eprintln!("NOTE: the server has no SCAN; --scan was tested against a scripted server only");
        return;
    }
    // Keys come in ascending byte order, each once.
    let all = [
        "board", "doc", "events", "jobs", "session", "tags", "user:1", "user:2", "user:3",
    ];
    assert_eq!(out.lines(), all);
    assert_eq!(s.run(&["--scan", "--count", "1"]).ok().lines(), all);
    assert_eq!(s.run(&["--scan", "--count", "10000"]).ok().lines(), all);

    // The server filters: nothing on standard error says the client did.
    let out = s
        .run(&["--scan", "--pattern", "user:*", "--count", "1"])
        .ok();
    assert_eq!(out.lines(), ["user:1", "user:2", "user:3"]);
    assert_eq!(out.stderr, "");
    let out = s.run(&["--scan", "--pattern", "user:[12]"]).ok();
    assert_eq!(out.lines(), ["user:1", "user:2"]);
    assert_eq!(s.run(&["--scan", "--pattern", "USER:*"]).ok().stdout, "");

    for (kind, keys) in [
        ("string", &["session", "user:1", "user:2"][..]),
        ("list", &["jobs"]),
        ("set", &["tags"]),
        ("zset", &["board"]),
        ("hash", &["user:3"]),
        ("stream", &["events"]),
        ("json", &["doc"]),
    ] {
        let out = s.run(&["--scan", "--type", kind, "--count", "2"]).ok();
        assert_eq!(out.lines(), keys, "--type {kind}");
        assert_eq!(out.stderr, "", "--type {kind}");
    }
    let out = s
        .run(&["--scan", "--type", "HASH", "--pattern", "user:*"])
        .ok();
    assert_eq!(out.lines(), ["user:3"]);

    // A type the server does not have is an error, not an empty listing.
    let out = s.run(&["--scan", "--type", "strnig"]).expect_code(1);
    assert_eq!(out.stdout, "");
    assert!(out.stderr.contains("unknown type name"), "{}", out.stderr);

    let out = s
        .run(&["--scan", "--long", "--json", "--pattern", "s*"])
        .ok();
    let row = parse_json(out.stdout.trim());
    assert_eq!(
        (&row["key"], &row["type"]),
        (&json!("session"), &json!("string"))
    );
    assert!(row["ttl"]
        .as_i64()
        .is_some_and(|ttl| (1..=500).contains(&ttl)));

    let out = s.run(&["--scan", "--long", "--type", "json"]).ok();
    let rows: Vec<Vec<&str>> = out
        .lines()
        .iter()
        .map(|l| l.split_whitespace().collect())
        .collect();
    assert_eq!(rows, [vec!["TYPE", "TTL", "KEY"], vec!["json", "-", "doc"]]);
}

#[test]
fn scan_lists_many_keys_once_each_in_order() {
    let s = server!("scan-many");
    if s.run(&["SCAN", "0"]).code != 0 {
        eprintln!("NOTE: the server has no SCAN; skipped");
        return;
    }
    // 2,500 keys in three namespaces, loaded through the client itself.
    let mut script = String::new();
    for i in 0..2500 {
        let namespace = ["user", "order", "cache"][i % 3];
        script.push_str(&format!("SET {namespace}:{i:05} v\n"));
    }
    s.run_with_input(&[], &script).ok();

    // More keys than one page of the default COUNT, and than one of 7.
    for count in ["1000", "7"] {
        let out = s.run(&["--scan", "--count", count]).ok();
        let keys = out.lines();
        assert_eq!(keys.len(), 2500, "--count {count}");
        assert!(
            keys.windows(2).all(|pair| pair[0] < pair[1]),
            "in order, no key twice"
        );
    }
    let out = s
        .run(&["--scan", "--pattern", "user:*", "--count", "50"])
        .ok();
    assert_eq!(out.lines().len(), 834);
    assert!(out.lines().iter().all(|key| key.starts_with("user:")));
    let out = s.run(&["--scan", "--pattern", "*:0000?"]).ok();
    assert_eq!(out.lines().len(), 10);
    assert_eq!(s.run(&["--scan", "--type", "list"]).ok().stdout, "");

    // KEYS gives the same answer as the walk.
    let keys = s.run(&["--raw", "KEYS", "order:*"]).ok();
    let scan = s.run(&["--scan", "--pattern", "order:*"]).ok();
    assert_eq!(keys.stdout, scan.stdout);
}

#[test]
fn info_helper() {
    let s = server!("info");
    s.run(&["SET", "k", "v"]).ok();

    let all = s.run(&["--info"]).ok();
    for expected in [
        "# Server",
        "# Stats",
        "# Storage",
        "connected_clients",
        "version",
    ] {
        assert!(
            all.stdout.contains(expected),
            "--info lacks {expected}:\n{}",
            all.stdout
        );
    }
    // Aligned: name, spaces, value; no colon form left.
    let port_line = all
        .stdout
        .lines()
        .find(|l| l.starts_with("tcp_port"))
        .unwrap();
    assert_eq!(
        port_line.split_whitespace().collect::<Vec<_>>(),
        ["tcp_port", &s.port.to_string()]
    );
    assert!(
        !all.stdout.contains('\x1b'),
        "no colour when the output is not a terminal"
    );

    let stats = s.run(&["--info", "stats"]).ok();
    assert!(stats.stdout.starts_with("# Stats\n"), "{}", stats.stdout);
    assert!(!stats.stdout.contains("# Server"));

    let table = s.run(&["--info", "commandstats"]).ok();
    let set_row = table
        .stdout
        .lines()
        .find(|l| l.starts_with("SET "))
        .expect("a SET row");
    assert_eq!(set_row.split_whitespace().nth(1), Some("1"), "{set_row}");

    let raw = s.run(&["--raw", "--info", "server"]).ok();
    assert!(
        raw.stdout.contains(&format!("tcp_port:{}\r\n", s.port)),
        "{}",
        raw.stdout
    );

    let json = parse_json(&s.run(&["--json", "--info"]).ok().stdout);
    assert_eq!(json["server"]["tcp_port"], json!(s.port));
    assert_eq!(json["server"]["server"], json!("diskdb"));
    assert!(json["server"]["version"].is_string());
    assert_eq!(json["commandstats"]["set"]["calls"], json!(1));

    let missing = s.run(&["--info", "nosuch"]).expect_code(1);
    assert!(
        missing.stderr.contains("INFO has no section 'nosuch'"),
        "{}",
        missing.stderr
    );
    assert!(
        missing.stderr.contains("commandstats"),
        "{}",
        missing.stderr
    );
}

#[test]
fn stat_and_latency_helpers() {
    let s = server!("stat");
    let stat = s.run(&["--stat", "-i", "0.2", "--samples", "3"]).ok();
    let lines = stat.lines();
    assert_eq!(lines.len(), 4, "a header and three lines:\n{}", stat.stdout);
    for title in ["time", "ops/s", "rss", "clients", "expired"] {
        assert!(lines[0].contains(title), "{}", lines[0]);
    }
    let first: Vec<_> = lines[1].split_whitespace().collect();
    assert_eq!(first.len(), 8, "{}", lines[1]);
    assert_eq!(first[1], "-", "no rate before the second sample");
    assert_eq!(first[3], "1", "one client: this one");
    let second: Vec<_> = lines[2].split_whitespace().collect();
    assert_eq!(second[1], "0", "the client's own INFO is not counted");

    let exact = s.run(&["--stat", "--exact-keys", "--samples", "1"]).ok();
    assert!(exact.lines()[0].contains(" keys "), "{}", exact.stdout);

    let json = s
        .run(&["--json", "--stat", "-i", "0.1", "--samples", "2"])
        .ok();
    let rows: Vec<Json> = json.lines().iter().map(|l| parse_json(l)).collect();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["ops_per_sec"], Json::Null);
    assert_eq!(rows[1]["connected_clients"], json!(1));
    assert!(rows[1]["used_memory_rss"].as_u64().unwrap() > 0);

    let latency = s.run(&["--latency", "--samples", "25"]).ok();
    let last = *latency.lines().last().unwrap();
    assert!(
        last.starts_with("min: ") && last.ends_with("(25 samples)"),
        "{last}"
    );

    let json = parse_json(
        s.run(&["--json", "--latency", "--samples", "5"])
            .ok()
            .stdout
            .trim(),
    );
    assert_eq!(json["samples"], json!(5));
    let (min, max) = (
        json["min_ms"].as_f64().unwrap(),
        json["max_ms"].as_f64().unwrap(),
    );
    assert!(min > 0.0 && min <= json["p99_ms"].as_f64().unwrap() && min <= max);

    let both = s.run(&["--stat", "--latency"]).expect_code(1);
    assert!(both.stderr.contains("use only one of"), "{}", both.stderr);
    let with_command = s.run(&["--stat", "PING"]).expect_code(1);
    assert!(
        with_command.stderr.contains("do not take a command"),
        "{}",
        with_command.stderr
    );
}

#[test]
fn slowlog_helper_on_an_empty_log() {
    let s = server!("slowlog");
    let out = s.run(&["--slowlog"]).ok();
    assert!(
        out.stdout.contains("The slow log is empty"),
        "{}",
        out.stdout
    );
    assert_eq!(
        parse_json(&s.run(&["--json", "--slowlog", "-1"]).ok().stdout),
        json!([])
    );

    let off = server!("slowlog-off", &[("DISKDB_SLOWLOG_MS", "0")]);
    let out = off.run(&["--slowlog"]).ok();
    assert!(out.stdout.contains("The slow log is off"), "{}", out.stdout);
}

// ------------------------------------------------------------ transports

#[test]
fn unix_socket() {
    let dir = scratch_dir("sock");
    let socket = dir.join("d.sock");
    if socket.as_os_str().len() > 80 {
        eprintln!(
            "SKIPPED: {} is too long for a Unix socket path; set DISKDB_CLI_TEST_DIR to a short directory",
            socket.display()
        );
        return;
    }
    let socket_text = socket.to_str().unwrap().to_string();
    let s = server!("unix", &[("DISKDB_UNIX_SOCKET", socket_text.as_str())]);

    let out = run(
        cli().args(["-s", &socket_text, "--no-raw", "SET", "via", "socket"]),
        None,
    )
    .ok();
    assert_eq!(out.stdout, "OK\n");
    // The same database over TCP.
    assert_eq!(s.run(&["GET", "via"]).ok().stdout, "socket\n");
    let url = format!("unix://{socket_text}");
    assert_eq!(
        run(cli().args(["-u", &url, "GET", "via"]), None)
            .ok()
            .stdout,
        "socket\n"
    );
    // The prompt names the socket.
    let repl = run(
        cli().args(["-s", &socket_text, "--repl", "--no-raw"]),
        Some(b"PING\n"),
    )
    .ok();
    assert_eq!(repl.stdout, format!("{socket_text}> PING\nPONG\n"));

    let tls = run(cli().args(["-s", &socket_text, "--tls", "PING"]), None).expect_code(1);
    assert!(
        tls.stderr.contains("TLS cannot be used with a Unix socket"),
        "{}",
        tls.stderr
    );

    let missing = dir.join("none.sock");
    let out = run(cli().args(["-s", missing.to_str().unwrap(), "PING"]), None).expect_code(1);
    assert!(out.stderr.contains("could not connect"), "{}", out.stderr);
    assert!(
        out.stderr.contains("the socket file does not exist"),
        "{}",
        out.stderr
    );
    drop(s);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn password() {
    const PASSWORD: &str = "s3cret-Pass_word";
    let s = server!("password", &[("DISKDB_PASSWORD", PASSWORD)]);
    let never_printed = |out: &common::Run| {
        assert!(
            !out.stdout.contains(PASSWORD),
            "the password is in the output"
        );
        assert!(
            !out.stderr.contains(PASSWORD),
            "the password is in the errors"
        );
    };

    // No password: the reply is the server's error, and a hint says what to do.
    let out = s.run(&["PING"]).expect_code(1);
    assert!(out.stdout.starts_with("NOAUTH"), "{}", out.stdout);
    assert!(out.stderr.contains("--askpass"), "{}", out.stderr);

    // From the environment.
    let out = run(
        s.cli()
            .env("DISKDB_CLI_PASSWORD", PASSWORD)
            .args(["SET", "k", "v"]),
        None,
    )
    .ok();
    assert_eq!(out.stdout, "OK\n");
    never_printed(&out);

    // From a file, with and without a trailing newline.
    let file = s.dir.join("password.txt");
    for content in [format!("{PASSWORD}\n"), PASSWORD.to_string()] {
        std::fs::write(&file, content).unwrap();
        std::fs::set_permissions(&file, std::os::unix::fs::PermissionsExt::from_mode(0o600))
            .unwrap();
        let out = s
            .run(&["--password-file", file.to_str().unwrap(), "GET", "k"])
            .ok();
        assert_eq!(out.stdout, "v\n");
        assert_eq!(out.stderr, "");
    }
    // A password file that others can read gets a warning, and still works.
    std::fs::set_permissions(&file, std::os::unix::fs::PermissionsExt::from_mode(0o644)).unwrap();
    let out = s
        .run(&["--password-file", file.to_str().unwrap(), "GET", "k"])
        .ok();
    assert!(
        out.stderr.contains("readable by other users"),
        "{}",
        out.stderr
    );

    // In a URL: works, with a warning about shell history.
    let url = format!("diskdb://:{PASSWORD}@127.0.0.1:{}", s.port);
    let out = run(cli().args(["-u", &url, "GET", "k"]), None).ok();
    assert_eq!(out.stdout, "v\n");
    assert!(out.stderr.contains("shell history"), "{}", out.stderr);
    assert!(!out.stderr.contains(PASSWORD));

    // A wrong password: status 1, a clear message, nothing run.
    let out = run(
        s.cli()
            .env("DISKDB_CLI_PASSWORD", "wrong")
            .args(["SET", "k", "changed"]),
        None,
    )
    .expect_code(1);
    assert!(
        out.stderr.contains("authentication failed"),
        "{}",
        out.stderr
    );
    assert!(
        out.stderr.contains("the password is wrong"),
        "{}",
        out.stderr
    );
    assert!(!out.stderr.contains("wrong\n  hint") || !out.stderr.contains(" wrong "));

    // Missing or empty password files are explained.
    let out = s
        .run(&["--password-file", "/nonexistent/pw", "PING"])
        .expect_code(1);
    assert!(
        out.stderr.contains("cannot read --password-file"),
        "{}",
        out.stderr
    );

    // --askpass needs a terminal; without one it says what to use instead.
    let mut askpass = s.cli();
    askpass.args(["--askpass", "PING"]);
    // SAFETY: setsid only detaches the child from our controlling terminal,
    // so that the hidden prompt has no terminal to open.
    unsafe {
        use std::os::unix::process::CommandExt;
        askpass.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let out = run(&mut askpass, None).expect_code(1);
    assert!(out.stderr.contains("--password-file"), "{}", out.stderr);

    // AUTH typed in the prompt is echoed without its password, and the
    // connection is authenticated from then on.
    let script = format!("PING\nAUTH {PASSWORD}\nGET k\n");
    let out = s.run_with_input(&["--repl", "--no-raw"], &script);
    never_printed(&out);
    let prompt = format!("127.0.0.1:{}> ", s.port);
    assert_eq!(
        out.stdout,
        format!(
            "{prompt}PING\n(error) NOAUTH Authentication required.\n{prompt}AUTH (hidden)\nOK\n{prompt}GET k\n\"v\"\n"
        )
    );

    // With a server that has no password, sending one is refused clearly.
    let open = server!("no-password");
    let out = run(open.cli().env("DISKDB_CLI_PASSWORD", "x").arg("PING"), None).expect_code(1);
    assert!(
        out.stderr.contains("the server has no password set"),
        "{}",
        out.stderr
    );
}

#[test]
fn tls() {
    if !have_openssl() {
        eprintln!(
            "SKIPPED: the TLS test needs the `openssl` command-line tool to make a certificate"
        );
        return;
    }
    let dir = scratch_dir("tls-cert");
    let path = |name: &str| dir.join(name).to_str().unwrap().to_string();
    let openssl = |args: &[&str]| {
        let output = Command::new("openssl")
            .args(args)
            .output()
            .expect("run openssl");
        assert!(
            output.status.success(),
            "openssl {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    let (cert, raw_key, key) = (path("cert.pem"), path("key.raw.pem"), path("key.pem"));
    openssl(&[
        "req",
        "-x509",
        "-newkey",
        "rsa:2048",
        "-nodes",
        "-days",
        "30",
        "-subj",
        "/CN=localhost",
        "-addext",
        "subjectAltName=DNS:localhost,IP:127.0.0.1",
        "-addext",
        "extendedKeyUsage=serverAuth",
        "-keyout",
        &raw_key,
        "-out",
        &cert,
    ]);
    // The server reads PKCS#8 keys.
    openssl(&["pkcs8", "-topk8", "-nocrypt", "-in", &raw_key, "-out", &key]);

    let s = server!(
        "tls",
        &[
            ("DISKDB_USE_TLS", "true"),
            ("DISKDB_CERT_PATH", cert.as_str()),
            ("DISKDB_KEY_PATH", key.as_str())
        ]
    );
    let port = s.port.to_string();

    // Verified against the certificate we were given.
    let out = run(
        cli().args([
            "-h",
            "localhost",
            "-p",
            &port,
            "--tls",
            "--cacert",
            &cert,
            "--no-raw",
            "SET",
            "k",
            "over tls",
        ]),
        None,
    )
    .ok();
    assert_eq!(out.stdout, "OK\n");
    assert_eq!(out.stderr, "");
    let out = run(
        cli().args(["-p", &port, "--tls", "--cacert", &cert, "GET", "k"]),
        None,
    )
    .ok();
    assert_eq!(out.stdout, "over tls\n");

    // A diskdbs:// URL turns TLS on.
    let url = format!("diskdbs://localhost:{port}");
    let out = run(
        cli().args(["-u", &url, "--cacert", &cert, "GET", "k"]),
        None,
    )
    .ok();
    assert_eq!(out.stdout, "over tls\n");

    // Several commands on one TLS connection.
    let out = run(
        cli().args(["-p", &port, "--tls", "--cacert", &cert]),
        Some(b"INCR n\nINCR n\nGET k\n"),
    )
    .ok();
    assert_eq!(out.stdout, "1\n2\nover tls\n");

    // The prompt reconnects over TLS after the server restarts.
    let mut s = s;
    let mut command = cli();
    command.args([
        "-p", &port, "--tls", "--cacert", &cert, "--repl", "--no-raw",
    ]);
    let mut client = LiveClient::start(command);
    client.send("GET k");
    client.line();
    assert_eq!(client.line(), "\"over tls\"");
    client.send("PING");
    client.line();
    assert_eq!(client.line(), "PONG");
    assert!(
        client.stderr.try_recv().is_err(),
        "no reconnect while the connection is fine"
    );
    s.restart();
    client.send("GET k");
    client.line();
    assert_eq!(client.line(), "\"over tls\"");
    assert!(client.error_line().contains("reconnected"));
    assert_eq!(client.finish(), 0);

    // Without the certificate the self-signed server is not trusted.
    let out = run(cli().args(["-p", &port, "--tls", "GET", "k"]), None).expect_code(1);
    assert_eq!(out.stdout, "");
    assert!(out.stderr.contains("TLS handshake with"), "{}", out.stderr);
    assert!(out.stderr.contains("--cacert"), "{}", out.stderr);

    // --insecure connects anyway, and says loudly what it gave up.
    let out = run(
        cli().args(["-p", &port, "--tls", "--insecure", "GET", "k"]),
        None,
    )
    .ok();
    assert_eq!(out.stdout, "over tls\n");
    assert!(out.stderr.contains("NOT verified"), "{}", out.stderr);

    // Plain text to a TLS port fails with a message, not a hang or a panic.
    let out = run(cli().args(["-p", &port, "--timeout", "2", "PING"]), None).expect_code(1);
    assert!(!out.stderr.contains("panicked"), "{}", out.stderr);
    assert!(out.stderr.contains("--tls"), "{}", out.stderr);

    // --cacert without TLS is a mistake worth pointing out.
    let out = run(cli().args(["-p", &port, "--cacert", &cert, "PING"]), None).expect_code(1);
    assert!(
        out.stderr.contains("only apply with --tls"),
        "{}",
        out.stderr
    );
    let out = run(
        cli().args(["-p", &port, "--tls", "--cacert", "/nonexistent.pem", "PING"]),
        None,
    )
    .expect_code(1);
    assert!(
        out.stderr.contains("cannot read --cacert"),
        "{}",
        out.stderr
    );

    drop(s);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn tls_client_against_a_plain_server_fails_cleanly() {
    let s = server!("tls-vs-plain");
    let out = s
        .run(&["--tls", "--connect-timeout", "5", "PING"])
        .expect_code(1);
    assert!(out.stderr.contains("TLS handshake with"), "{}", out.stderr);
    assert!(out.stderr.contains("drop --tls"), "{}", out.stderr);
}

// ------------------------------------------------------------ the prompt

#[test]
fn prompt_loop_from_a_pipe() {
    let s = server!("repl");
    let prompt = format!("127.0.0.1:{}> ", s.port);
    let tx = format!("127.0.0.1:{}(TX)> ", s.port);
    let script =
        "SET k \"a b\"\nGET k\n\nMULTI\nINCR n\nINCR n\nEXEC\nMULTI\nSET x 1\nDISCARD\nGET x\n\
                  help persist\nSET k \"open\nLPUSH k v\nquit\nGET never\n";
    let out = s
        .run_with_input(&["--repl", "--no-raw"], script)
        .expect_code(1);
    let expected = format!(
        "{prompt}SET k \"a b\"\nOK\n\
         {prompt}GET k\n\"a b\"\n\
         {prompt}\n\
         {prompt}MULTI\nOK\n\
         {tx}INCR n\nQUEUED\n\
         {tx}INCR n\nQUEUED\n\
         {tx}EXEC\n1) (integer) 1\n2) (integer) 2\n\
         {prompt}MULTI\nOK\n\
         {tx}SET x 1\nQUEUED\n\
         {tx}DISCARD\nOK\n\
         {prompt}GET x\n(nil)\n\
         {prompt}help persist\n\n  PERSIST key\n  summary: Remove a key's expiry time; replies 1 if there was one\n  group: expiry\n\n\
         {prompt}SET k \"open\n\
         {prompt}LPUSH k v\n(error) WRONGTYPE Operation against a key holding the wrong kind of value\n\
         {prompt}quit\n"
    );
    assert_eq!(out.stdout, expected);
    assert!(
        out.stderr
            .contains("Invalid argument(s): unbalanced quotes"),
        "{}",
        out.stderr
    );

    // Without an error reply the status is 0.
    s.run_with_input(&["--repl"], "PING\nexit\n").ok();
}

/// A client whose prompt loop is fed line by line, so that things can happen
/// to the server between two commands.
struct LiveClient {
    child: std::process::Child,
    stdin: Option<std::process::ChildStdin>,
    stdout: mpsc::Receiver<String>,
    stderr: mpsc::Receiver<String>,
}

impl LiveClient {
    fn start(mut command: Command) -> LiveClient {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("start diskdb-cli");
        fn lines(reader: impl std::io::Read + Send + 'static) -> mpsc::Receiver<String> {
            let (sender, receiver) = mpsc::channel();
            std::thread::spawn(move || {
                for line in BufReader::new(reader).lines().map_while(Result::ok) {
                    if sender.send(line).is_err() {
                        break;
                    }
                }
            });
            receiver
        }
        LiveClient {
            stdin: child.stdin.take(),
            stdout: lines(child.stdout.take().unwrap()),
            stderr: lines(child.stderr.take().unwrap()),
            child,
        }
    }

    fn send(&mut self, line: &str) {
        let stdin = self.stdin.as_mut().unwrap();
        writeln!(stdin, "{line}").unwrap();
        stdin.flush().unwrap();
    }

    /// The next line of standard output; a generous wait, no timing assumed.
    fn line(&self) -> String {
        self.stdout
            .recv_timeout(Duration::from_secs(60))
            .expect("a line from diskdb-cli")
    }

    fn error_line(&self) -> String {
        self.stderr
            .recv_timeout(Duration::from_secs(60))
            .expect("an error line from diskdb-cli")
    }

    fn finish(mut self) -> i32 {
        drop(self.stdin.take());
        self.child.wait().unwrap().code().unwrap_or(-1)
    }
}

#[test]
fn reconnects_after_a_server_restart() {
    let mut s = server!("reconnect");
    let prompt = format!("127.0.0.1:{}> ", s.port);
    let mut command = s.cli();
    command.args(["--repl", "--no-raw"]);
    let mut client = LiveClient::start(command);

    client.send("SET kept \"before the restart\"");
    assert_eq!(
        client.line(),
        format!("{prompt}SET kept \"before the restart\"")
    );
    assert_eq!(client.line(), "OK");

    // A transaction is open when the server goes away.
    client.send("MULTI");
    assert_eq!(client.line(), format!("{prompt}MULTI"));
    assert_eq!(client.line(), "OK");

    s.restart();

    // The next command finds the connection closed, reconnects and runs.
    client.send("GET kept");
    assert_eq!(client.line(), format!("127.0.0.1:{}(TX)> GET kept", s.port));
    assert_eq!(client.line(), "\"before the restart\"");
    assert!(client.error_line().contains("reconnected"));
    assert!(client.error_line().contains("start again with MULTI"));

    // The transaction did not survive, and the prompt knows.
    client.send("INCR n");
    assert_eq!(client.line(), format!("{prompt}INCR n"));
    assert_eq!(client.line(), "(integer) 1");

    // While the server is down a command fails with an explanation, and the
    // prompt goes on; once the server is back, so does the work.
    s.stop();
    client.send("INCR n");
    assert!(client.line().ends_with("INCR n"));
    let error = client.error_line();
    assert!(error.contains("could not connect to DiskDB"), "{error}");
    s.restart();
    // The hint line of the failed attempt comes first on standard error.
    client.send("INCR n");
    assert_eq!(
        client.line(),
        format!("127.0.0.1:{} (not connected)> INCR n", s.port)
    );
    assert_eq!(client.line(), "(integer) 2");

    assert_eq!(client.finish(), 1, "one command failed, so the status is 1");
}

#[test]
fn reconnect_authenticates_again() {
    const PASSWORD: &str = "again-and-again";
    let mut s = server!("reconnect-auth", &[("DISKDB_PASSWORD", PASSWORD)]);
    let mut command = s.cli();
    command.args(["--repl", "--no-raw"]);
    let mut client = LiveClient::start(command);

    // The password typed in the prompt is used again after a reconnect.
    client.send(&format!("AUTH {PASSWORD}"));
    assert!(client.line().ends_with("AUTH (hidden)"));
    assert_eq!(client.line(), "OK");
    client.send("SET k v");
    client.line();
    assert_eq!(client.line(), "OK");

    s.restart();
    client.send("GET k");
    client.line();
    assert_eq!(client.line(), "\"v\"");
    assert_eq!(client.finish(), 0);
}
