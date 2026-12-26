//! JSON commands: `JSON.SET`, `JSON.GET`, `JSON.DEL`.
//!
//! A JSON value is stored as its compact text, exactly as `serde_json`
//! writes it, after the header's fixed part. Only the root paths `$` and
//! `.` are supported.

use super::header::{begin_record, Encoding, ValueType};
use super::{bulk, write_outcome, Change, Outcome, State, V2Engine};
use crate::error::{DiskDBError, Result};
use crate::protocol::Response;

const COMPLEX_PATH: &str = "Complex JSON paths not yet implemented";

fn is_root(path: &str) -> bool {
    path == "$" || path == "."
}

impl V2Engine {
    /// The checks come in this order: the value must parse, the key must
    /// hold JSON or nothing, the path must be the root.
    pub(super) fn json_set(&self, key: &str, path: &str, value: &str, now: u64) -> Result<Outcome> {
        let value: serde_json::Value =
            serde_json::from_str(value).map_err(|e| DiskDBError::Protocol(format!("Invalid JSON: {}", e)))?;
        let record = self.read(key)?;
        let state = State::of(key, record.as_deref(), now)?;
        let (existing, stale) = state.typed_for_write(key, ValueType::Json)?;
        if !is_root(path) {
            return Err(DiskDBError::Command(COMPLEX_PATH.to_string()));
        }
        let text = value.to_string();
        let expiry_ms = existing.and_then(|existing| existing.expiry_ms);
        let mut record = begin_record(ValueType::Json, Encoding::Raw, false, expiry_ms, text.len());
        record.extend_from_slice(text.as_bytes());
        Ok(write_outcome(key, stale, Response::Ok, Change::Put(record)))
    }

    /// A missing key is nil whatever the path; on a present key the type
    /// check comes before the path check.
    pub(super) fn json_get(&self, key: &str, path: &str, now: u64) -> Result<Outcome> {
        let record = self.read(key)?;
        let state = State::of(key, record.as_deref(), now)?;
        let Some(existing) = state.typed(key, ValueType::Json)? else {
            return Ok(Outcome::reply(Response::Null));
        };
        if !is_root(path) {
            return Ok(Outcome::reply(Response::Error(COMPLEX_PATH.to_string())));
        }
        Ok(Outcome::reply(bulk(key, existing.body)?))
    }

    /// The path check comes first, before the key is read.
    pub(super) fn json_del(&self, key: &str, path: &str, now: u64) -> Result<Outcome> {
        if !is_root(path) {
            return Ok(Outcome::reply(Response::Error(COMPLEX_PATH.to_string())));
        }
        let record = self.read(key)?;
        let state = State::of(key, record.as_deref(), now)?;
        let (existing, stale) = state.typed_for_write(key, ValueType::Json)?;
        Ok(match existing {
            Some(_) => write_outcome(key, stale, Response::Integer(1), Change::Delete),
            None => write_outcome(key, stale, Response::Integer(0), Change::None),
        })
    }
}
