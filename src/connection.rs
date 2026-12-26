use crate::commands::CommandExecutor;
use crate::config::ConnectionLimits;
use crate::error::{DiskDBError, Result};
use crate::protocol::{Request, Response};
use log::{error, info};
use std::sync::Arc;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::time::timeout;
use tokio_native_tls::TlsStream;

pub enum Connection {
    Plain(TcpStream),
    Tls(TlsStream<TcpStream>),
}

impl Connection {
    pub async fn handle(
        self,
        executor: Arc<CommandExecutor>,
        addr: String,
        limits: ConnectionLimits,
    ) -> Result<()> {
        info!("New connection from: {}", addr);

        match self {
            Connection::Plain(stream) => {
                let (reader, writer) = stream.into_split();
                Self::serve(reader, writer, &executor, limits).await;
            }
            Connection::Tls(stream) => {
                let (reader, writer) = tokio::io::split(stream);
                Self::serve(reader, writer, &executor, limits).await;
            }
        }

        info!("Connection closed: {}", addr);
        Ok(())
    }

    /// Read one command per line, execute it and write the reply, until the
    /// peer disconnects, goes idle for too long, sends an over-long line or an
    /// I/O error occurs.
    async fn serve<R, W>(reader: R, mut writer: W, executor: &CommandExecutor, limits: ConnectionLimits)
    where
        R: AsyncRead + Unpin,
        W: AsyncWrite + Unpin,
    {
        let mut reader = BufReader::new(reader);
        let mut line = Vec::new();

        loop {
            let read = read_line_limited(&mut reader, &mut line, limits.max_line_bytes);
            let read = match limits.idle_timeout {
                Some(idle) => match timeout(idle, read).await {
                    Ok(read) => read,
                    Err(_) => {
                        info!("Closing idle connection");
                        break;
                    }
                },
                None => read.await,
            };

            let response = match read {
                Ok(LineRead::Eof) => break,
                Ok(LineRead::TooLong) => {
                    // The rest of the line is unread, so the stream cannot be
                    // resynchronised: report the error and close.
                    let _ = writer.write_all(line_too_long(limits.max_line_bytes).to_string().as_bytes()).await;
                    close_after_error(&mut reader, &mut writer).await;
                    break;
                }
                Ok(LineRead::Line) => match execute_line(&line, executor).await {
                    Some(response) => response,
                    None => continue,
                },
                Err(e) => {
                    error!("Failed to read from stream: {}", e);
                    break;
                }
            };

            if let Err(e) = writer.write_all(response.to_string().as_bytes()).await {
                error!("Failed to write response: {}", e);
                break;
            }
        }
    }
}

/// Outcome of reading one request line.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum LineRead {
    /// The peer closed the connection and no data was pending.
    Eof,
    /// A line is in the buffer, including its newline if one was sent.
    Line,
    /// The line is longer than the limit. The buffer contents are unspecified.
    TooLong,
}

/// Read one line into `buf`, giving up as soon as it grows past `max_bytes`
/// (not counting the line terminator) so a client cannot make the server
/// buffer an unbounded amount of data.
pub(crate) async fn read_line_limited<R>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    max_bytes: usize,
) -> std::io::Result<LineRead>
where
    R: AsyncBufRead + Unpin,
{
    buf.clear();
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            return Ok(if buf.is_empty() { LineRead::Eof } else { LineRead::Line });
        }

        match available.iter().position(|&b| b == b'\n') {
            Some(newline) => {
                // Allow for a "\r" before the newline.
                let content = &available[..newline];
                let content_len = buf.len() + content.len()
                    - usize::from(content.last() == Some(&b'\r'));
                let too_long = content_len > max_bytes;
                if !too_long {
                    buf.extend_from_slice(&available[..=newline]);
                }
                reader.consume(newline + 1);
                return Ok(if too_long { LineRead::TooLong } else { LineRead::Line });
            }
            None => {
                let len = available.len();
                // One spare byte for a "\r" that may precede the newline.
                if buf.len() + len > max_bytes + 1 {
                    reader.consume(len);
                    return Ok(LineRead::TooLong);
                }
                buf.extend_from_slice(available);
                reader.consume(len);
            }
        }
    }
}

/// Close a connection whose client may still be sending.
///
/// Closing a socket that has unread input makes the kernel reset the
/// connection, which can discard a reply the client has not read yet. So
/// finish our side, then discard what the client already sent (bounded in
/// both time and size) before the caller drops the connection.
pub(crate) async fn close_after_error<R, W>(reader: &mut R, writer: &mut W)
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    const MAX_DISCARD: usize = 1024 * 1024;
    const MAX_WAIT: std::time::Duration = std::time::Duration::from_millis(500);

    let _ = writer.shutdown().await;
    let _ = timeout(MAX_WAIT, async {
        let mut discarded = 0;
        while discarded < MAX_DISCARD {
            match reader.fill_buf().await {
                Ok(available) if !available.is_empty() => {
                    let len = available.len();
                    reader.consume(len);
                    discarded += len;
                }
                _ => break,
            }
        }
    })
    .await;
}

pub(crate) fn line_too_long(max_bytes: usize) -> Response {
    Response::Error(format!("Protocol error: line exceeds {} bytes", max_bytes))
}

/// Decode a raw request line. `None` means the line was blank.
pub(crate) fn parse_line(line: &[u8]) -> Option<Result<Request>> {
    match std::str::from_utf8(line) {
        Ok(text) if text.trim().is_empty() => None,
        Ok(text) => Some(Request::parse(text)),
        Err(_) => Some(Err(DiskDBError::Protocol("request is not valid UTF-8".to_string()))),
    }
}

/// Parse and execute one request line. `None` means the line was blank.
async fn execute_line(line: &[u8], executor: &CommandExecutor) -> Option<Response> {
    Some(match parse_line(line)? {
        Ok(request) => match executor.execute(request).await {
            Ok(response) => response,
            Err(e) => Response::Error(e.to_string()),
        },
        Err(e) => Response::Error(e.to_string()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Read every line from `input` through a reader with a tiny internal
    /// buffer, so lines span several `fill_buf` calls.
    async fn read_all(input: &[u8], max: usize) -> Vec<(LineRead, Vec<u8>)> {
        let mut reader = BufReader::with_capacity(4, input);
        let mut buf = Vec::new();
        let mut out = Vec::new();
        loop {
            let read = read_line_limited(&mut reader, &mut buf, max).await.unwrap();
            let done = read != LineRead::Line;
            out.push((read, buf.clone()));
            if done {
                return out;
            }
        }
    }

    #[tokio::test]
    async fn reads_lines_and_reports_eof() {
        let lines = read_all(b"PING\nGET key\n", 100).await;
        assert_eq!(lines.len(), 3);
        assert_eq!(lines[0], (LineRead::Line, b"PING\n".to_vec()));
        assert_eq!(lines[1], (LineRead::Line, b"GET key\n".to_vec()));
        assert_eq!(lines[2].0, LineRead::Eof);
    }

    #[tokio::test]
    async fn final_line_without_newline_is_returned() {
        let lines = read_all(b"PING", 100).await;
        assert_eq!(lines[0], (LineRead::Line, b"PING".to_vec()));
        assert_eq!(lines[1].0, LineRead::Eof);
    }

    #[tokio::test]
    async fn line_at_the_limit_is_accepted_with_either_terminator() {
        assert_eq!(read_all(b"12345678\n", 8).await[0], (LineRead::Line, b"12345678\n".to_vec()));
        assert_eq!(read_all(b"12345678\r\n", 8).await[0], (LineRead::Line, b"12345678\r\n".to_vec()));
    }

    #[tokio::test]
    async fn line_over_the_limit_is_rejected() {
        assert_eq!(read_all(b"123456789\n", 8).await[0].0, LineRead::TooLong);
        assert_eq!(read_all(b"123456789\r\n", 8).await[0].0, LineRead::TooLong);
        // No newline at all: rejected without waiting for the rest.
        assert_eq!(read_all(&[b'x'; 1000], 8).await[0].0, LineRead::TooLong);
    }

    #[test]
    fn blank_and_invalid_lines() {
        assert!(parse_line(b"  \r\n").is_none());
        assert!(matches!(parse_line(b"PING\n"), Some(Ok(Request::Ping))));
        assert!(matches!(parse_line(&[b'G', 0xff, b'\n']), Some(Err(_))));
    }
}
