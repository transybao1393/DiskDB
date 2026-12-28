//! Client library behind `diskdb-cli`, the terminal client for DiskDB.
//!
//! It has no dependency on the server crate. The pieces are usable on their
//! own, for example from a desktop viewer:
//!
//! - [`resp`]: the RESP2 codec and the reply type [`Value`].
//! - [`conn`]: a blocking [`Client`] over TCP, TLS or a Unix socket, with
//!   `AUTH`, pipelining and reconnection.
//! - [`url`]: `diskdb://`, `diskdbs://` and `unix://` connection URLs.
//! - [`tokenize`]: splitting a typed line into arguments, with quoting.
//! - [`format`]: printing replies for people, for scripts and as JSON.
//! - [`info`]: reading the reply of `INFO`.
//! - [`help`]: the table of the server's commands.
//! - [`glob`]: Redis-style patterns for filtering keys.
//!
//! ```no_run
//! use diskdb_cli::{Client, ConnectOptions, Target, Value};
//!
//! let options = ConnectOptions::new(Target::Tcp { host: "127.0.0.1".into(), port: 6380 });
//! let mut client = Client::connect(options)?;
//! client.command(&["SET", "greeting", "hello world"])?;
//! assert_eq!(client.command(&["GET", "greeting"])?, Value::Bulk(b"hello world".to_vec()));
//! # Ok::<(), diskdb_cli::Error>(())
//! ```

pub mod conn;
pub mod format;
pub mod glob;
pub mod help;
pub mod info;
pub mod resp;
pub mod tokenize;
pub mod url;

pub use conn::{Client, ConnectOptions, Error, Target, TlsOptions};
pub use resp::Value;
