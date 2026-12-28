//! The optional metrics endpoint: `GET /metrics` over plain HTTP, answered
//! in the Prometheus text format, on its own port (`DISKDB_METRICS_PORT`).
//!
//! It serves [`Metrics::prometheus`](crate::metrics::Metrics::prometheus):
//! counters, sizes and command names. It asks for no password, which is why
//! it must never serve a key, a value or the slow log, and it speaks plain
//! HTTP whatever `DISKDB_USE_TLS` says. The HTTP it speaks is the least a
//! scraper needs: one request per connection, `GET` or `HEAD`, no bodies.

use crate::commands::CommandExecutor;
use crate::config::Config;
use crate::listener::Listeners;
use crate::metrics::ServerInfo;
use crate::sweeper::{Sweeper, SweeperSettings};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;
use tokio::task::{JoinHandle, JoinSet};

/// Most bytes of a request that are read. A request line and the headers
/// of a scraper fit many times over.
const MAX_REQUEST_BYTES: usize = 8 * 1024;
/// How long a client has to send its request, and to take the reply.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
/// Most requests served at once; further connections wait their turn.
const MAX_CONCURRENT_REQUESTS: usize = 16;
/// How long, and how much, is read and discarded after the reply.
const LINGER_TIMEOUT: Duration = Duration::from_secs(1);
const MAX_DISCARDED_BYTES: usize = 64 * 1024;

/// What a serving server reports and runs beside its client connections:
/// the metrics endpoint, and the sweeper that removes expired keys.
/// Dropping it stops both.
pub(crate) struct Observation {
    endpoint: Option<JoinHandle<()>>,
    sweeper: Option<Sweeper>,
}

impl Observation {
    /// Called by a server when it starts serving: tell the executor's
    /// metrics what the server listens on, apply the slow-log threshold of
    /// `config`, and serve the metrics endpoint if `listeners` has one.
    pub(crate) fn start(config: &Config, executor: &Arc<CommandExecutor>, listeners: &mut Listeners) -> Observation {
        let metrics = executor.metrics();
        metrics.set_slowlog_threshold(Duration::from_millis(config.slowlog_ms));
        executor.scan_cursors().set_capacity(config.scan_cursors);
        executor.set_keys_limit(config.keys_limit);
        metrics.set_server_info(ServerInfo {
            tcp_addr: listeners.tcp_addr(),
            unix_socket: listeners.unix_path().map(|path| path.to_path_buf()),
            max_connections: config.max_connections,
            tls: config.use_tls,
            metrics_addr: listeners.metrics_addr(),
        });
        let endpoint = listeners.take_metrics().map(|listener| tokio::spawn(serve(listener, executor.clone())));
        // Only a database that can hold expiry times has anything to sweep.
        let sweeper = match executor.storage().command_engine() {
            Some(_) => Sweeper::start(executor.clone(), SweeperSettings::from(config)),
            None => None,
        };
        Observation { endpoint, sweeper }
    }

    /// Stop the metrics endpoint and wait until it has let go of the
    /// executor, and with it of the storage.
    pub(crate) async fn stop(mut self) {
        // Before the storage is flushed and closed: the sweep in progress
        // finishes, and no other begins.
        if let Some(sweeper) = self.sweeper.take() {
            sweeper.stop().await;
        }
        if let Some(endpoint) = self.endpoint.take() {
            endpoint.abort();
            let _ = endpoint.await;
        }
    }
}

impl Drop for Observation {
    fn drop(&mut self) {
        if let Some(endpoint) = &self.endpoint {
            endpoint.abort();
        }
    }
}

/// Accept and answer until the task is aborted. The requests in progress
/// are aborted with it: they live in a set this future owns.
async fn serve(listener: TcpListener, executor: Arc<CommandExecutor>) {
    let limit = Arc::new(Semaphore::new(MAX_CONCURRENT_REQUESTS));
    let mut requests = JoinSet::new();
    loop {
        let accepted = tokio::select! {
            // Reap finished requests so the set does not grow.
            Some(_) = requests.join_next(), if !requests.is_empty() => continue,
            accepted = listener.accept() => accepted,
        };
        let stream = match accepted {
            Ok((stream, _)) => stream,
            Err(e) => {
                log::error!("Failed to accept a metrics connection: {}", e);
                // Out of file descriptors, most likely: do not spin.
                tokio::time::sleep(Duration::from_millis(100)).await;
                continue;
            }
        };
        let executor = executor.clone();
        let limit = limit.clone();
        requests.spawn(async move {
            let Ok(_turn) = limit.acquire().await else {
                return;
            };
            // A client that is slow, or gone, is not waited for.
            let _ = tokio::time::timeout(REQUEST_TIMEOUT, answer(stream, &executor)).await;
        });
    }
}

/// What a request asks for, as far as this endpoint tells requests apart.
#[derive(Debug, PartialEq, Eq)]
enum Asked {
    /// `GET /metrics`, or `HEAD /metrics` with `head` set.
    Metrics { head: bool },
    NotFound,
    MethodNotAllowed,
    BadRequest,
}

/// Read the first line of an HTTP request: `GET /metrics HTTP/1.1`.
fn parse_request_line(line: &str) -> Asked {
    let mut parts = line.split(' ');
    let (Some(method), Some(target), Some(version), None) = (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Asked::BadRequest;
    };
    if !version.starts_with("HTTP/1.") {
        return Asked::BadRequest;
    }
    let head = match method {
        "GET" => false,
        "HEAD" => true,
        _ => return Asked::MethodNotAllowed,
    };
    // A scraper may add a query; it changes nothing.
    match target.split('?').next() {
        Some("/metrics") => Asked::Metrics { head },
        _ => Asked::NotFound,
    }
}

async fn answer(mut stream: TcpStream, executor: &CommandExecutor) -> std::io::Result<()> {
    // Read up to the end of the headers. Only the first line matters, but a
    // reply sent before the request was read can be lost with the reset
    // that closing an unread socket causes.
    let mut request = Vec::with_capacity(512);
    let mut chunk = [0u8; 1024];
    let complete = loop {
        if request.windows(4).any(|window| window == b"\r\n\r\n") {
            break true;
        }
        if request.len() >= MAX_REQUEST_BYTES {
            break false;
        }
        match stream.read(&mut chunk).await? {
            0 => break false,
            read => request.extend_from_slice(&chunk[..read]),
        }
    };
    let asked = match (complete, request.split(|byte| *byte == b'\r').next().map(std::str::from_utf8)) {
        (true, Some(Ok(line))) => parse_request_line(line),
        _ => Asked::BadRequest,
    };
    let (status, content_type, body, head) = match asked {
        Asked::Metrics { head } => {
            let body = executor.metrics().prometheus(&executor.storage().stats());
            ("200 OK", "text/plain; version=0.0.4; charset=utf-8", body, head)
        }
        Asked::NotFound => ("404 Not Found", "text/plain; charset=utf-8", "Not found. The metrics are at /metrics\n".to_string(), false),
        Asked::MethodNotAllowed => {
            ("405 Method Not Allowed", "text/plain; charset=utf-8", "Only GET and HEAD are supported\n".to_string(), false)
        }
        Asked::BadRequest => ("400 Bad Request", "text/plain; charset=utf-8", "Bad request\n".to_string(), false),
    };
    let allow = if status.starts_with("405") { "Allow: GET, HEAD\r\n" } else { "" };
    let mut reply = format!(
        "HTTP/1.1 {}\r\nContent-Type: {}\r\nContent-Length: {}\r\n{}Connection: close\r\n\r\n",
        status,
        content_type,
        body.len(),
        allow
    );
    if !head {
        reply.push_str(&body);
    }
    stream.write_all(reply.as_bytes()).await?;
    stream.shutdown().await?;
    // Closing with request bytes still unread would reset the connection,
    // and the client could lose the reply. Discard what it still sends,
    // within limits.
    let mut discarded = 0;
    let _ = tokio::time::timeout(LINGER_TIMEOUT, async {
        let mut chunk = [0u8; 1024];
        while discarded < MAX_DISCARDED_BYTES {
            match stream.read(&mut chunk).await {
                Ok(0) | Err(_) => break,
                Ok(read) => discarded += read,
            }
        }
    })
    .await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_get_and_head_of_the_metrics_path_are_served() {
        assert_eq!(parse_request_line("GET /metrics HTTP/1.1"), Asked::Metrics { head: false });
        assert_eq!(parse_request_line("GET /metrics?x=1 HTTP/1.0"), Asked::Metrics { head: false });
        assert_eq!(parse_request_line("HEAD /metrics HTTP/1.1"), Asked::Metrics { head: true });
        assert_eq!(parse_request_line("GET / HTTP/1.1"), Asked::NotFound);
        assert_eq!(parse_request_line("GET /metrics/ HTTP/1.1"), Asked::NotFound);
        assert_eq!(parse_request_line("GET /metricsx HTTP/1.1"), Asked::NotFound);
        assert_eq!(parse_request_line("POST /metrics HTTP/1.1"), Asked::MethodNotAllowed);
        assert_eq!(parse_request_line("GET /metrics"), Asked::BadRequest);
        assert_eq!(parse_request_line("GET /metrics HTTP/1.1 extra"), Asked::BadRequest);
        assert_eq!(parse_request_line("GET /metrics SPDY/3"), Asked::BadRequest);
        assert_eq!(parse_request_line("PING"), Asked::BadRequest);
        assert_eq!(parse_request_line(""), Asked::BadRequest);
    }
}
