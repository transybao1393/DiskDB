//! Commands that are not about one type: `TYPE`, `DEL`, `EXISTS`, and the
//! commands that touch no key at all.

use super::changes::{Changes, Leftover};
use super::{keys, Outcome, State, V2Engine};
use crate::error::Result;
use crate::protocol::{Request, Response};

impl V2Engine {
    pub(super) fn type_of(&self, key: &str, now: u64) -> Result<Outcome> {
        let record = self.read(key)?;
        let state = State::of(key, record.as_deref(), now)?;
        let name = state.live_type().map_or("none", |value_type| value_type.name());
        Ok(Outcome::reply(Response::String(Some(name.to_string()))))
    }

    /// `DEL`: the number of keys that held a live value. An expired value is
    /// removed without being counted. A request that names a reserved key
    /// does nothing. Everything goes in one batch: each header, and for a
    /// per-element collection (of any type) its directory record and a
    /// range delete of its elements.
    pub(super) fn del(&self, keys: &[String], now: u64) -> Result<Outcome> {
        for key in keys {
            keys::check_user_key(key)?;
        }
        let mut changes = Changes::new();
        let mut deleted = 0;
        for key in keys {
            let record = self.read(key)?;
            let state = State::of(key, record.as_deref(), now)?;
            match state.replaced(key)? {
                Leftover::None => continue,
                Leftover::Plain => {}
                Leftover::PerElement(cid) => changes.teardown(key, cid),
            }
            changes.delete_header(key);
            if state.live_type().is_some() {
                deleted += 1;
            }
        }
        Ok(changes.into_outcome(Response::Integer(deleted)))
    }

    /// `EXISTS`: the number of arguments naming a key with a live value. A
    /// key named twice counts twice.
    pub(super) fn exists(&self, keys: &[String], now: u64) -> Result<Outcome> {
        for key in keys {
            keys::check_user_key(key)?;
        }
        let mut count = 0;
        for key in keys {
            let record = self.read(key)?;
            if State::of(key, record.as_deref(), now)?.live_type().is_some() {
                count += 1;
            }
        }
        Ok(Outcome::reply(Response::Integer(count)))
    }
}

/// The reply to a request that names no key. These are the replies the
/// executor's built-in code gives for a format-1 database; the differential
/// test holds the two together.
pub(super) fn keyless_reply(request: Request) -> Response {
    let text = |value: &str| Response::String(Some(value.to_string()));
    match request {
        Request::Ping => text("PONG"),
        Request::Echo { message } => Response::String(Some(message)),
        Request::FlushDb => Response::Error("FLUSHDB not implemented for safety".to_string()),
        Request::Info => text("# Server\nversion:0.1.0\n# Storage\nengine:rocksdb"),
        // Authentication is per connection and is decided by the serve
        // loops. A request that gets here came from embedded use.
        Request::Auth { .. } => Response::Error(crate::auth::NOT_A_CONNECTION.to_string()),
        Request::Quit => Response::Ok,
        Request::Hello { version: Some(version), .. } if version != 2 => {
            Response::Error(crate::auth::NOPROTO.to_string())
        }
        Request::Hello { auth: Some(_), .. } => Response::Error(crate::auth::NOT_A_CONNECTION.to_string()),
        Request::Hello { .. } => Response::Array(vec![
            text("server"),
            text("diskdb"),
            text("version"),
            text(env!("CARGO_PKG_VERSION")),
            text("proto"),
            Response::Integer(2),
            text("id"),
            Response::Integer(0),
            text("mode"),
            text("standalone"),
            text("role"),
            text("master"),
            text("modules"),
            Response::Array(vec![]),
        ]),
        Request::Select { db: 0 } => Response::Ok,
        Request::Select { .. } => Response::Error("ERR DB index is out of range".to_string()),
        Request::Client { subcommand, .. } => match subcommand.as_str() {
            "SETNAME" | "SETINFO" => Response::Ok,
            "GETNAME" => Response::Null,
            "ID" => Response::Integer(0),
            _ => Response::Error(format!("ERR unknown CLIENT subcommand '{}'", subcommand)),
        },
        Request::CommandInfo { args } => match args.first().map(|arg| arg.to_ascii_uppercase()).as_deref() {
            Some("COUNT") => Response::Integer(0),
            _ => Response::Array(vec![]),
        },
        // Every request that names a key is dispatched before this function
        // is reached.
        other => Response::Error(format!("Internal error: {:?} was not dispatched to a key command", other)),
    }
}
