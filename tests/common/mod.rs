//! Helpers shared by the tests that run the real `diskdb` binary.
#![allow(dead_code)]

pub mod wire;

use std::io::{BufRead, BufReader, Read};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::Child;
use std::sync::mpsc;
use std::time::Duration;

/// What the server reported on stdout after binding its listeners.
#[derive(Debug, Default)]
pub struct Listening {
    pub tcp: Option<SocketAddr>,
    pub unix: Option<PathBuf>,
    /// The metrics endpoint, reported when `DISKDB_METRICS_PORT` is set.
    pub metrics: Option<SocketAddr>,
}

/// Read `count` `listening ...` lines from the stdout of a server started
/// with `stdout(Stdio::piped())`.
///
/// This is how a test learns the port of a server started with
/// `DISKDB_PORT=0`: the port is chosen by the operating system when the
/// server binds, so no other process can be handed the same one.
///
/// Panics, with the exit status and whatever the child wrote to a piped
/// stderr, if the child exits or `deadline` passes first.
pub fn wait_for_listeners(child: &mut Child, count: usize, deadline: Duration) -> Listening {
    let stdout = child.stdout.take().expect("the server must be started with a piped stdout");
    let (sender, receiver) = mpsc::channel();
    // The thread ends when the child closes its stdout, at the latest when
    // it exits.
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            match line {
                // Keep reading after the receiver is gone, so the child
                // never writes to a closed pipe.
                Ok(line) => drop(sender.send(line)),
                Err(_) => break,
            }
        }
    });

    let mut listening = Listening::default();
    for seen in 0..count {
        let line = match receiver.recv_timeout(deadline) {
            Ok(line) => line,
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                let status = child.wait().expect("cannot wait for the server");
                let mut stderr = String::new();
                if let Some(mut pipe) = child.stderr.take() {
                    let _ = pipe.read_to_string(&mut stderr);
                }
                panic!(
                    "server exited ({}) after reporting {} of {} listeners; stderr: {}",
                    status, seen, count, stderr
                );
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let _ = child.kill();
                panic!("server reported {} of {} listeners within {:?}", seen, count, deadline);
            }
        };
        if let Some(addr) = line.strip_prefix("listening tcp ") {
            listening.tcp = Some(addr.parse().unwrap_or_else(|e| panic!("bad address in {:?}: {}", line, e)));
        } else if let Some(path) = line.strip_prefix("listening unix ") {
            listening.unix = Some(PathBuf::from(path));
        } else if let Some(addr) = line.strip_prefix("listening metrics ") {
            listening.metrics = Some(addr.parse().unwrap_or_else(|e| panic!("bad address in {:?}: {}", line, e)));
        } else {
            panic!("unexpected line on the server's stdout: {:?}", line);
        }
    }
    listening
}

/// The TCP port of a server started with `DISKDB_PORT=0` and no Unix socket.
pub fn wait_for_tcp_port(child: &mut Child, deadline: Duration) -> u16 {
    wait_for_listeners(child, 1, deadline)
        .tcp
        .expect("the server did not report a TCP listener")
        .port()
}
