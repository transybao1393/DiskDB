use crate::commands::CommandExecutor;
use crate::error::Result;
use crate::protocol::{Request, Response};
use log::{error, info};
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio_native_tls::TlsStream;

pub enum Connection {
    Plain(TcpStream),
    Tls(TlsStream<TcpStream>),
}

impl Connection {
    pub async fn handle(self, executor: Arc<CommandExecutor>, addr: String) -> Result<()> {
        info!("New connection from: {}", addr);

        match self {
            Connection::Plain(stream) => {
                let (reader, writer) = stream.into_split();
                Self::serve(reader, writer, &executor).await;
            }
            Connection::Tls(stream) => {
                let (reader, writer) = tokio::io::split(stream);
                Self::serve(reader, writer, &executor).await;
            }
        }

        info!("Connection closed: {}", addr);
        Ok(())
    }

    /// Read one command per line, execute it and write the reply, until the
    /// peer disconnects or an I/O error occurs.
    async fn serve<R, W>(reader: R, mut writer: W, executor: &CommandExecutor)
    where
        R: AsyncRead + Unpin,
        W: AsyncWrite + Unpin,
    {
        let mut reader = BufReader::new(reader);
        let mut line = String::new();

        loop {
            line.clear();
            match reader.read_line(&mut line).await {
                Ok(0) => break, // Connection closed
                Ok(_) => {
                    if line.trim().is_empty() {
                        continue;
                    }

                    let response = match Request::parse(&line) {
                        Ok(request) => match executor.execute(request).await {
                            Ok(resp) => resp,
                            Err(e) => Response::Error(e.to_string()),
                        },
                        Err(e) => Response::Error(e.to_string()),
                    };

                    if let Err(e) = writer.write_all(response.to_string().as_bytes()).await {
                        error!("Failed to write response: {}", e);
                        break;
                    }
                }
                Err(e) => {
                    error!("Failed to read from stream: {}", e);
                    break;
                }
            }
        }
    }
}
