//! Shared by the integration tests: starting a real DiskDB server, a small
//! scripted RESP server, and running the `diskdb-cli` binary.

#![allow(dead_code)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicU16, AtomicU32, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// The built `diskdb-cli`.
pub const CLI: &str = env!("CARGO_BIN_EXE_diskdb-cli");

/// The tests take their ports from 6700 to 6749.
const FIRST_PORT: u16 = 6700;
const LAST_PORT: u16 = 6749;
static NEXT_PORT: AtomicU16 = AtomicU16::new(FIRST_PORT);
static NEXT_DIR: AtomicU32 = AtomicU32::new(0);

/// A port in the tests' range that nothing listens on right now.
pub fn free_port() -> u16 {
    for _ in 0..200 {
        let candidate = NEXT_PORT.fetch_add(1, Ordering::SeqCst);
        let port = FIRST_PORT + (candidate - FIRST_PORT) % (LAST_PORT - FIRST_PORT + 1);
        if TcpListener::bind(("127.0.0.1", port)).is_ok() {
            return port;
        }
    }
    panic!("no free port between {FIRST_PORT} and {LAST_PORT}");
}

/// The server binary to test against: `$DISKDB_SERVER_BIN`, else the server
/// built in the parent directory. `None` when there is none.
pub fn server_binary() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("DISKDB_SERVER_BIN").filter(|v| !v.is_empty()) {
        let path = PathBuf::from(path);
        return path.is_file().then_some(path);
    }
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
    ["target/release/diskdb", "target/debug/diskdb"]
        .iter()
        .map(|relative| root.join(relative))
        .find(|path| path.is_file())
}

/// A new, empty directory for one test: under `$DISKDB_CLI_TEST_DIR`, else
/// under Cargo's temporary directory for this crate.
pub fn scratch_dir(label: &str) -> PathBuf {
    let base = std::env::var_os("DISKDB_CLI_TEST_DIR")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_TARGET_TMPDIR")));
    let dir = base.join(format!(
        "t{}-{}-{label}",
        std::process::id(),
        NEXT_DIR.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create the test directory");
    dir
}

/// A running DiskDB server, stopped when dropped.
pub struct Server {
    child: Option<Child>,
    pub port: u16,
    pub dir: PathBuf,
    binary: PathBuf,
    env: Vec<(String, String)>,
}

impl Server {
    /// Start a server with extra environment variables, or return `None`
    /// (after saying why) when there is no server binary to test against.
    pub fn start_with(label: &str, env: &[(&str, &str)]) -> Option<Server> {
        let Some(binary) = server_binary() else {
            eprintln!(
                "SKIPPED: no DiskDB server binary. Build the server (`cargo build --release` in \
                 the repository root) or set DISKDB_SERVER_BIN to one."
            );
            return None;
        };
        let dir = scratch_dir(label);
        let mut server = Server {
            child: None,
            port: 0,
            dir,
            binary,
            env: env
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect(),
        };
        // Another process may take the port between the check and the
        // server's own bind: try the next one.
        let mut last_error = String::new();
        for _ in 0..10 {
            server.port = free_port();
            match server.spawn() {
                Ok(()) => return Some(server),
                Err(e) => last_error = e,
            }
        }
        panic!("the server did not start: {last_error}");
    }

    pub fn start(label: &str) -> Option<Server> {
        Server::start_with(label, &[])
    }

    fn spawn(&mut self) -> Result<(), String> {
        let log = std::fs::File::create(self.dir.join("server.log")).expect("create the log");
        let mut command = Command::new(&self.binary);
        command
            .env_clear()
            .env("DISKDB_PORT", self.port.to_string())
            .env("DISKDB_PATH", self.dir.join("db"))
            .env("DISKDB_BACKUP_PATH", self.dir.join("backups"))
            .envs(self.env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(log);
        let mut child = command.spawn().expect("start the DiskDB server");

        // The server prints `listening tcp <address>` once it accepts. If it
        // exits instead, its output ends and the wait is over at once.
        let stdout = child.stdout.take().expect("the server's standard output");
        let (ready, is_ready) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines().map_while(Result::ok) {
                if line.starts_with("listening tcp") {
                    let _ = ready.send(());
                }
            }
        });
        if is_ready.recv_timeout(Duration::from_secs(60)).is_err() {
            let _ = child.kill();
            let _ = child.wait();
            let log = std::fs::read_to_string(self.dir.join("server.log")).unwrap_or_default();
            return Err(format!(
                "no `listening tcp` line for port {}:\n{log}",
                self.port
            ));
        }
        self.child = Some(child);
        Ok(())
    }

    /// Stop the server (SIGTERM, so it flushes) and wait for it to exit.
    pub fn stop(&mut self) {
        if let Some(mut child) = self.child.take() {
            // SAFETY: the pid is our own child, which has not been waited for.
            unsafe {
                libc::kill(child.id() as libc::pid_t, libc::SIGTERM);
            }
            let deadline = Instant::now() + Duration::from_secs(30);
            loop {
                match child.try_wait() {
                    Ok(Some(_)) => break,
                    Ok(None) if Instant::now() < deadline => {
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    _ => {
                        let _ = child.kill();
                        let _ = child.wait();
                        break;
                    }
                }
            }
        }
    }

    /// Stop the server and start it again on the same port and data.
    pub fn restart(&mut self) {
        self.stop();
        // The same port is needed again; give a lingering socket time to go.
        let mut last_error = String::new();
        for _ in 0..50 {
            match self.spawn() {
                Ok(()) => return,
                Err(e) => last_error = e,
            }
            std::thread::sleep(Duration::from_millis(200));
        }
        panic!("the server did not start again: {last_error}");
    }

    /// `diskdb-cli -p <port>` with a clean environment.
    pub fn cli(&self) -> Command {
        let mut command = cli();
        command.arg("-p").arg(self.port.to_string());
        command
    }

    /// Run `diskdb-cli -p <port> <args>` and wait for it.
    pub fn run(&self, args: &[&str]) -> Run {
        run(self.cli().args(args), None)
    }

    /// The same, with text on standard input.
    pub fn run_with_input(&self, args: &[&str], input: &str) -> Run {
        run(self.cli().args(args), Some(input.as_bytes()))
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// `diskdb-cli` with an environment that holds nothing of the caller's: no
/// password, no history file, no colour settings.
pub fn cli() -> Command {
    let mut command = Command::new(CLI);
    command
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("DISKDB_CLI_HISTFILE", "");
    command
}

/// What one run of the client printed and how it ended.
pub struct Run {
    pub stdout: String,
    pub stderr: String,
    pub stdout_bytes: Vec<u8>,
    pub code: i32,
}

impl Run {
    pub fn lines(&self) -> Vec<&str> {
        self.stdout.lines().collect()
    }

    /// Assert the exit status, with the output in the failure message.
    #[track_caller]
    pub fn expect_code(self, code: i32) -> Run {
        assert_eq!(
            self.code, code,
            "exit status; stdout:\n{}\nstderr:\n{}",
            self.stdout, self.stderr
        );
        self
    }

    #[track_caller]
    pub fn ok(self) -> Run {
        self.expect_code(0)
    }
}

/// Run a prepared command to its end, optionally feeding standard input.
pub fn run(command: &mut Command, input: Option<&[u8]>) -> Run {
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    command.stdin(if input.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    });
    let mut child = command.spawn().expect("start diskdb-cli");
    if let Some(input) = input {
        let mut stdin = child.stdin.take().expect("standard input");
        let input = input.to_vec();
        // On a thread, so a client that stops reading cannot block the test.
        std::thread::spawn(move || {
            let _ = stdin.write_all(&input);
        });
    }
    let output: Output = child.wait_with_output().expect("wait for diskdb-cli");
    Run {
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        stdout_bytes: output.stdout,
        code: output.status.code().unwrap_or(-1),
    }
}

/// What a scripted server does with one request.
pub enum Reply {
    /// Send these bytes.
    Bytes(Vec<u8>),
    /// Send these bytes, then close the connection.
    BytesThenClose(Vec<u8>),
    /// Send nothing and keep the connection open.
    Silence,
}

/// A tiny TCP server that answers each RESP request with whatever the
/// handler returns. It stands in for server behaviour that a real DiskDB
/// cannot be made to show: binary replies, malformed replies, a `SCAN`.
pub struct MockServer {
    pub port: u16,
}

impl MockServer {
    pub fn start<F>(handler: F) -> MockServer
    where
        F: Fn(&[Vec<u8>]) -> Reply + Send + Sync + 'static,
    {
        let (listener, port) = loop {
            let port = free_port();
            if let Ok(listener) = TcpListener::bind(("127.0.0.1", port)) {
                break (listener, port);
            }
        };
        let handler = std::sync::Arc::new(handler);
        std::thread::spawn(move || {
            for stream in listener.incoming().map_while(Result::ok) {
                let handler = handler.clone();
                std::thread::spawn(move || serve(stream, &*handler));
            }
        });
        MockServer { port }
    }

    /// A server that sends fixed bytes to whoever connects, before any
    /// request, and then closes.
    pub fn greeting(bytes: &'static [u8]) -> MockServer {
        let (listener, port) = loop {
            let port = free_port();
            if let Ok(listener) = TcpListener::bind(("127.0.0.1", port)) {
                break (listener, port);
            }
        };
        std::thread::spawn(move || {
            for mut stream in listener.incoming().map_while(Result::ok) {
                let _ = stream.write_all(bytes);
                // Read until the client goes away, so it sees our bytes first.
                let mut sink = [0u8; 1024];
                let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
                let _ = stream.read(&mut sink);
            }
        });
        MockServer { port }
    }

    pub fn run(&self, args: &[&str]) -> Run {
        run(cli().arg("-p").arg(self.port.to_string()).args(args), None)
    }
}

fn serve(stream: TcpStream, handler: &(dyn Fn(&[Vec<u8>]) -> Reply + Send + Sync)) {
    let mut writer = match stream.try_clone() {
        Ok(writer) => writer,
        Err(_) => return,
    };
    let mut reader = BufReader::new(stream);
    while let Ok(request) = diskdb_cli::resp::read_value(&mut reader) {
        let args: Vec<Vec<u8>> = match request.as_array() {
            Some(items) => items
                .iter()
                .filter_map(|i| i.as_bytes().map(<[u8]>::to_vec))
                .collect(),
            None => return,
        };
        match handler(&args) {
            Reply::Bytes(bytes) => {
                if writer.write_all(&bytes).is_err() {
                    return;
                }
            }
            Reply::BytesThenClose(bytes) => {
                let _ = writer.write_all(&bytes);
                return;
            }
            Reply::Silence => {}
        }
    }
}

/// Encode a bulk string.
pub fn bulk(bytes: &[u8]) -> Vec<u8> {
    let mut out = format!("${}\r\n", bytes.len()).into_bytes();
    out.extend_from_slice(bytes);
    out.extend_from_slice(b"\r\n");
    out
}

/// Encode an array of already encoded elements.
pub fn array(items: &[Vec<u8>]) -> Vec<u8> {
    let mut out = format!("*{}\r\n", items.len()).into_bytes();
    items.iter().for_each(|item| out.extend_from_slice(item));
    out
}

/// True when the `openssl` command-line tool can be run.
pub fn have_openssl() -> bool {
    Command::new("openssl")
        .arg("version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}
