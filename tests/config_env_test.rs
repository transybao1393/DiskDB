//! The `DISKDB_*` settings that are numbers or switches: a value that is
//! not one stops the server at startup with exit status 2 and a message
//! naming the variable and the value, instead of being ignored. An ignored
//! `DISKDB_PORT=99999` used to leave the server listening on 6380.

mod common;

use std::io::Read;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};
use tempfile::TempDir;

const DEADLINE: Duration = Duration::from_secs(60);

/// Every `DISKDB_*` variable the test process may have inherited is
/// removed, so only the settings under test apply.
fn server(dir: &TempDir, settings: &[(&str, &str)]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_diskdb"));
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("DISKDB_") {
            command.env_remove(name);
        }
    }
    command
        .env("DISKDB_PATH", dir.path().join("db"))
        .env("DISKDB_PORT", "0")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (name, value) in settings {
        command.env(name, value);
    }
    command
}

fn wait_for_exit(child: &mut Child) -> std::process::ExitStatus {
    let start = Instant::now();
    loop {
        if let Some(status) = child.try_wait().unwrap() {
            return status;
        }
        if start.elapsed() > DEADLINE {
            let _ = child.kill();
            panic!("the server was still running after {:?}: the setting was accepted", DEADLINE);
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Start the server with one invalid setting and check how it refuses.
fn assert_refused(name: &str, value: &str) {
    let dir = TempDir::new().unwrap();
    let mut child = server(&dir, &[(name, value)]).spawn().unwrap();
    let status = wait_for_exit(&mut child);
    let mut stderr = String::new();
    child.stderr.take().unwrap().read_to_string(&mut stderr).unwrap();
    let mut stdout = String::new();
    child.stdout.take().unwrap().read_to_string(&mut stdout).unwrap();

    assert_eq!(status.code(), Some(2), "{}={:?}: expected exit status 2, got {}; stderr: {}", name, value, status, stderr);
    assert!(stderr.contains(name), "{}={:?}: stderr does not name the variable: {:?}", name, value, stderr);
    assert!(
        stderr.contains(&format!("'{}'", value)),
        "{}={:?}: stderr does not show the value: {:?}",
        name,
        value,
        stderr
    );
    assert!(!stdout.contains("listening"), "{}={:?}: the server listened anyway: {:?}", name, value, stdout);
    // The settings are checked before the database is opened.
    assert!(!dir.path().join("db").exists(), "{}={:?}: a database was created", name, value);
}

/// Start the server with valid settings, check that it listens, stop it.
fn assert_accepted(settings: &[(&str, &str)]) -> u16 {
    let dir = TempDir::new().unwrap();
    let mut child = server(&dir, settings).spawn().unwrap();
    let port = common::wait_for_tcp_port(&mut child, DEADLINE);
    let _ = child.kill();
    let _ = child.wait();
    port
}

#[test]
fn an_invalid_port_is_refused() {
    // 99999 and "abc" used to be ignored: the server listened on 6380.
    for value in ["99999", "65536", "abc", "-1", "6380x", "63 80", "1.5", "0x1F90"] {
        assert_refused("DISKDB_PORT", value);
    }
}

#[test]
fn an_invalid_connection_limit_is_refused() {
    for value in ["-1", "0", "many", "1e3", "99999999999999999999999999"] {
        assert_refused("DISKDB_MAX_CONNECTIONS", value);
    }
}

#[test]
fn an_invalid_idle_timeout_is_refused() {
    for value in ["x", "-5", "2s", "1.5"] {
        assert_refused("DISKDB_IDLE_TIMEOUT", value);
    }
}

#[test]
fn an_invalid_shutdown_timeout_is_refused() {
    for value in ["soon", "-1", "5s"] {
        assert_refused("DISKDB_SHUTDOWN_TIMEOUT", value);
    }
}

#[test]
fn an_invalid_cache_size_is_refused() {
    for value in ["big", "-64", "64MB"] {
        assert_refused("DISKDB_CACHE_MB", value);
    }
}

#[test]
fn an_invalid_line_limit_is_refused() {
    for value in ["0", "-1", "1M", "none"] {
        assert_refused("DISKDB_MAX_LINE_BYTES", value);
    }
}

#[test]
fn an_invalid_request_limit_is_refused() {
    for value in ["0", "-1", "64MiB", "none"] {
        assert_refused("DISKDB_MAX_REQUEST_BYTES", value);
    }
}

#[test]
fn an_invalid_tls_switch_is_refused() {
    // "enable" used to mean "off" without a word: the server then spoke
    // clear text.
    for value in ["enable", "2", "tls"] {
        assert_refused("DISKDB_USE_TLS", value);
    }
}

#[test]
fn an_invalid_slow_log_threshold_is_refused() {
    for value in ["fast", "-1", "10ms", "1.5", "99999999999999999999999999"] {
        assert_refused("DISKDB_SLOWLOG_MS", value);
    }
}

#[test]
fn an_invalid_metrics_port_is_refused() {
    for value in ["99999", "65536", "abc", "-1", "9100x", "on"] {
        assert_refused("DISKDB_METRICS_PORT", value);
    }
}

/// The metrics endpoint may not be asked for on the server's own port.
#[test]
fn a_metrics_port_equal_to_the_port_is_refused() {
    let dir = TempDir::new().unwrap();
    let mut child = server(&dir, &[("DISKDB_PORT", "6399"), ("DISKDB_METRICS_PORT", "6399")]).spawn().unwrap();
    let status = wait_for_exit(&mut child);
    let mut stderr = String::new();
    child.stderr.take().unwrap().read_to_string(&mut stderr).unwrap();
    assert_eq!(status.code(), Some(2), "stderr: {}", stderr);
    assert!(stderr.contains("DISKDB_METRICS_PORT") && stderr.contains("6399"), "{:?}", stderr);
    assert!(!dir.path().join("db").exists(), "a database was created");
}

/// Send `request` to `addr` and return all the server sends before it
/// closes the connection.
#[test]
fn invalid_sweeper_settings_are_refused() {
    for name in [
        "DISKDB_EXPIRE_SWEEP_INTERVAL_MS",
        "DISKDB_EXPIRE_SWEEP_BUDGET",
        "DISKDB_EXPIRE_CLOCK_JUMP_MS",
        "DISKDB_EXPIRE_CLOCK_HOLD_SECS",
    ] {
        for value in ["soon", "-1", "1.5", "10ms", "99999999999999999999999"] {
            assert_refused(name, value);
        }
    }
    // A clock guard that allows no difference at all would refuse every tick.
    assert_refused("DISKDB_EXPIRE_CLOCK_JUMP_MS", "0");
}

#[test]
fn valid_sweeper_settings_are_accepted() {
    assert_accepted(&[
        ("DISKDB_EXPIRE_SWEEP_INTERVAL_MS", "0"),
        ("DISKDB_EXPIRE_SWEEP_BUDGET", "0"),
        ("DISKDB_EXPIRE_CLOCK_JUMP_MS", "1"),
        ("DISKDB_EXPIRE_CLOCK_HOLD_SECS", "0"),
    ]);
    assert_accepted(&[
        ("DISKDB_EXPIRE_SWEEP_INTERVAL_MS", " 250 "),
        ("DISKDB_EXPIRE_SWEEP_BUDGET", "5000"),
        ("DISKDB_EXPIRE_CLOCK_JUMP_MS", "60000"),
        ("DISKDB_EXPIRE_CLOCK_HOLD_SECS", "3600"),
    ]);
    assert_accepted(&[("DISKDB_EXPIRE_SWEEP_INTERVAL_MS", ""), ("DISKDB_EXPIRE_SWEEP_BUDGET", "")]);
}

fn exchange(addr: std::net::SocketAddr, request: &str, read_until_close: bool) -> String {
    use std::io::Write;
    let mut stream = std::net::TcpStream::connect(addr).unwrap();
    stream.set_read_timeout(Some(DEADLINE)).unwrap();
    stream.write_all(request.as_bytes()).unwrap();
    let mut reply = Vec::new();
    if read_until_close {
        stream.read_to_end(&mut reply).unwrap();
    } else {
        let mut chunk = [0u8; 4096];
        while !reply.ends_with(b"\n") {
            let read = stream.read(&mut chunk).unwrap();
            assert!(read > 0, "the server closed the connection");
            reply.extend_from_slice(&chunk[..read]);
        }
    }
    String::from_utf8(reply).unwrap()
}

/// The binary with both settings: it reports the metrics endpoint with the
/// other listeners, serves it, and applies the slow-log threshold.
#[test]
fn the_metrics_port_and_the_slow_log_threshold_are_applied() {
    let dir = TempDir::new().unwrap();
    let mut child = server(&dir, &[("DISKDB_METRICS_PORT", "0"), ("DISKDB_SLOWLOG_MS", " 250 ")]).spawn().unwrap();
    let listening = common::wait_for_listeners(&mut child, 2, DEADLINE);
    let tcp = listening.tcp.expect("no TCP listener was reported");
    let metrics = listening.metrics.expect("no metrics endpoint was reported");
    assert!(metrics.ip().is_loopback() && metrics.port() != 0 && metrics.port() != tcp.port(), "{}", metrics);

    assert_eq!(exchange(tcp, "SET key value\n", false), "OK\n");
    let info = exchange(tcp, "*2\r\n$4\r\nINFO\r\n$5\r\nstats\r\n", false);
    assert!(info.contains("slowlog_threshold_ms:250\r\n"), "{:?}", info);
    let scraped = exchange(metrics, "GET /metrics HTTP/1.1\r\nHost: localhost\r\n\r\n", true);
    assert!(scraped.starts_with("HTTP/1.1 200 OK\r\n"), "{:?}", scraped);
    assert!(scraped.contains("diskdb_command_calls_total{cmd=\"set\"} 1\n"), "{}", scraped);
    assert!(scraped.contains("diskdb_slowlog_threshold_seconds 0.250000\n"), "{}", scraped);

    let _ = child.kill();
    let _ = child.wait();
}

/// Without `DISKDB_METRICS_PORT` there is no endpoint: one listener only.
#[test]
fn there_is_no_metrics_endpoint_unless_asked_for() {
    let dir = TempDir::new().unwrap();
    let mut child = server(&dir, &[("DISKDB_METRICS_PORT", ""), ("DISKDB_SLOWLOG_MS", "0")]).spawn().unwrap();
    let listening = common::wait_for_listeners(&mut child, 1, DEADLINE);
    let tcp = listening.tcp.unwrap();
    assert!(listening.metrics.is_none());
    let info = exchange(tcp, "*1\r\n$4\r\nINFO\r\n", false);
    assert!(info.contains("metrics_port:0\r\n") && info.contains("slowlog_threshold_ms:0\r\n"), "{:?}", info);
    let _ = child.kill();
    let _ = child.wait();
}

/// `DISKDB_AUTH_TIMEOUT` is a whole number of seconds; 0 sets no deadline.
#[test]
fn an_invalid_authentication_timeout_is_refused() {
    for value in ["-1", "10s", "soon", "1.5", "99999999999999999999999"] {
        assert_refused("DISKDB_AUTH_TIMEOUT", value);
    }
    assert_accepted(&[("DISKDB_AUTH_TIMEOUT", "0"), ("DISKDB_PASSWORD", "sesame")]);
    assert_accepted(&[("DISKDB_AUTH_TIMEOUT", " 30 ")]);
    assert_accepted(&[("DISKDB_AUTH_TIMEOUT", "")]);
    // Too many seconds to add to a point in time: no deadline, no panic.
    assert_accepted(&[("DISKDB_AUTH_TIMEOUT", "18446744073709551615"), ("DISKDB_PASSWORD", "sesame")]);
}

#[test]
fn an_invalid_transaction_limit_is_refused() {
    for value in ["0", "-1", "1k", "none"] {
        assert_refused("DISKDB_MAX_TRANSACTION_COMMANDS", value);
    }
}

#[test]
fn invalid_key_listing_limits_are_refused() {
    for name in ["DISKDB_SCAN_CURSORS", "DISKDB_KEYS_LIMIT"] {
        for value in ["0", "-1", "1k", "many", "1.5", "99999999999999999999999"] {
            assert_refused(name, value);
        }
    }
    assert_accepted(&[("DISKDB_SCAN_CURSORS", "1"), ("DISKDB_KEYS_LIMIT", "1")]);
    assert_accepted(&[("DISKDB_SCAN_CURSORS", " 100000 "), ("DISKDB_KEYS_LIMIT", "50000000")]);
    assert_accepted(&[("DISKDB_SCAN_CURSORS", ""), ("DISKDB_KEYS_LIMIT", "")]);
}

#[test]
fn empty_values_count_as_unset() {
    assert_accepted(&[
        ("DISKDB_MAX_CONNECTIONS", ""),
        ("DISKDB_IDLE_TIMEOUT", ""),
        ("DISKDB_SHUTDOWN_TIMEOUT", " "),
        ("DISKDB_CACHE_MB", ""),
        ("DISKDB_MAX_LINE_BYTES", ""),
        ("DISKDB_MAX_REQUEST_BYTES", ""),
        ("DISKDB_MAX_TRANSACTION_COMMANDS", ""),
        ("DISKDB_USE_TLS", ""),
        ("DISKDB_BACKUP_PATH", ""),
        ("DISKDB_CERT_PATH", ""),
        ("DISKDB_KEY_PATH", ""),
    ]);
}

#[test]
fn valid_values_are_accepted() {
    assert_accepted(&[
        ("DISKDB_MAX_CONNECTIONS", "1"),
        ("DISKDB_IDLE_TIMEOUT", "0"),
        ("DISKDB_SHUTDOWN_TIMEOUT", "0"),
        ("DISKDB_CACHE_MB", "8"),
        ("DISKDB_MAX_LINE_BYTES", " 1024 "),
        ("DISKDB_MAX_REQUEST_BYTES", "4096"),
        ("DISKDB_MAX_TRANSACTION_COMMANDS", "1"),
        ("DISKDB_USE_TLS", "false"),
    ]);
    assert_accepted(&[("DISKDB_USE_TLS", "off"), ("DISKDB_IDLE_TIMEOUT", "30")]);
}

/// A port given as a number is the port listened on.
#[test]
fn the_configured_port_is_the_one_listened_on() {
    // Find a free port, then ask for exactly that one.
    let free = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap().local_addr().unwrap().port();
    let wanted = free.to_string();
    assert_eq!(assert_accepted(&[("DISKDB_PORT", &wanted)]), free);
}
