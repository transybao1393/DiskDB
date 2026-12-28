//! Cursor commands: `HSCAN`, `SSCAN`, `ZSCAN`.
//!
//! The rules (the order of a walk, what a cursor is, where a call ends) are
//! in [`crate::scan`], and are the same for storage format 1.
//!
//! | Encoding | How a call finds its elements |
//! |---|---|
//! | inline hash, set | The entries are stored in ascending order: a binary search for the cursor's position, then a slice. |
//! | inline sorted set | The entries are stored in score order: they are sorted by member first (an inline collection is small). |
//! | per-element | One iterator over part `00`, whose keys are the fields or members in ascending order: a seek to the smallest key after the cursor's member, then one step per element returned and one more to learn whether anything follows. For a sorted set these are the primary records, whose values are the scores. |
//!
//! With `MATCH`, the elements a call finds this way are filtered by the
//! pattern before they are returned; the cursor is the same with and
//! without.
//!
//! A call on a per-element collection therefore reads `COUNT` + 1 records
//! however large the collection is. It uses nothing of the header but the
//! collection ID, so it needs no snapshot: the iterator is one consistent
//! view of the elements.

use super::header::{CountedBody, ValueType};
use super::keys::PART_MAIN;
use super::zset::{primary_score, score_text};
use super::{bulk, inline, keys, Outcome, State, Stored, V2Engine};
use crate::error::{DiskDBError, Result};
use crate::scan::{self, Paging, Position};

impl V2Engine {
    /// `HSCAN`, `SSCAN` or `ZSCAN`, for `wanted` a hash, a set or a sorted
    /// set.
    pub(super) fn scan_collection(
        &self,
        key: &str,
        cursor: &str,
        count: Option<usize>,
        pattern: Option<&str>,
        wanted: ValueType,
        now: u64,
    ) -> Result<Outcome> {
        // The executor has checked both already; a request that reaches the
        // engine some other way gets the same error.
        let (position, count) =
            scan::arguments(cursor, count).map_err(|message| DiskDBError::Protocol(message.to_string()))?;
        let record = self.read(key)?;
        let state = State::of(key, record.as_deref(), now)?;
        let mut elements = Vec::new();
        let next = match state.stored::<CountedBody>(key, wanted)? {
            None => scan::FINISHED.to_string(),
            Some(Stored::Inline(existing)) => match wanted {
                ValueType::Hash => {
                    let pairs = inline::decode_hash(existing.body).map_err(|e| keys::corrupt(key, e))?;
                    let (page, next) = scan::page(&pairs, |pair| pair.0, &position, count);
                    for (field, value) in page {
                        if !scan::wanted(pattern, field) {
                            continue;
                        }
                        elements.push(bulk(key, field)?);
                        elements.push(bulk(key, value)?);
                    }
                    next
                }
                ValueType::ZSet => {
                    let mut entries = inline::decode_zset(existing.body).map_err(|e| keys::corrupt(key, e))?;
                    entries.sort_unstable_by(|a, b| a.1.cmp(b.1));
                    let (page, next) = scan::page(&entries, |entry| entry.1, &position, count);
                    for (score8, member) in page {
                        if !scan::wanted(pattern, member) {
                            continue;
                        }
                        elements.push(bulk(key, member)?);
                        elements.push(score_text(key, *score8)?);
                    }
                    next
                }
                _ => {
                    let members = inline::decode_set(existing.body).map_err(|e| keys::corrupt(key, e))?;
                    let (page, next) = scan::page(&members, |member| member, &position, count);
                    for member in page {
                        if scan::wanted(pattern, member) {
                            elements.push(bulk(key, member)?);
                        }
                    }
                    next
                }
            },
            Some(Stored::PerElement { body, .. }) => {
                let mut records = self.scan(body.cid, PART_MAIN);
                match &position {
                    Position::Start => records.first(),
                    Position::After(member) => {
                        // The smallest suffix strictly greater than `member`.
                        let mut suffix = Vec::with_capacity(member.len() + 1);
                        suffix.extend_from_slice(member);
                        suffix.push(0);
                        records.seek(&suffix);
                    }
                }
                let mut paging = Paging::new(count);
                let mut last: Vec<u8> = Vec::new();
                loop {
                    let Some((member, value)) = records.current()? else {
                        break scan::FINISHED.to_string();
                    };
                    if !paging.wants_more() {
                        // Something follows the last element taken.
                        break scan::cursor_after(&last);
                    }
                    if scan::wanted(pattern, member) {
                        elements.push(bulk(key, member)?);
                        match wanted {
                            ValueType::Hash => elements.push(bulk(key, value)?),
                            ValueType::ZSet => {
                                let score8 =
                                    primary_score(value).map_err(|reason| keys::corrupt_content(key, reason))?;
                                elements.push(score_text(key, score8)?);
                            }
                            _ => {}
                        }
                    }
                    paging.took(member.len());
                    last.clear();
                    last.extend_from_slice(member);
                    records.next();
                }
            }
        };
        Ok(Outcome::reply(scan::reply(next, elements)))
    }
}

#[cfg(test)]
mod tests {
    use crate::config::SyncMode;
    use crate::protocol::{Request, Response};
    use crate::storage::rocksdb_storage::{RocksDBStorage, StorageOptions};
    use tempfile::TempDir;

    /// A reply whose last record lies at the very end of its part must not
    /// read into the next part or the next collection: a sorted set's index
    /// records (part `01`) directly follow its primary records.
    #[tokio::test]
    async fn a_scan_stops_at_the_end_of_the_primary_records() {
        let dir = TempDir::new().unwrap();
        let options = StorageOptions {
            sync_mode: SyncMode::No,
            new_database_format: 2,
            inline_max_entries: 0,
            ..StorageOptions::default()
        };
        let storage = RocksDBStorage::with_options(dir.path(), &options).unwrap();
        let engine = storage.v2_engine().expect("a format-2 database");
        let run = |line: &str| {
            let outcome = engine.plan(Request::parse(line).unwrap(), 0).unwrap();
            if let Some(batch) = outcome.batch {
                engine.db.write(batch).unwrap();
            }
            outcome.reply
        };
        // Two sorted sets and a set with adjacent collection IDs.
        run("ZADD a 1 x 2 y");
        run("ZADD b 3 x 4 z");
        run("SADD c x w");
        let text = |value: &str| Response::String(Some(value.to_string()));
        let page = |cursor: &str, items: &[&str]| {
            Response::Array(vec![text(cursor), Response::Array(items.iter().map(|item| text(item)).collect())])
        };
        assert_eq!(run("ZSCAN a 0"), page("0", &["x", "1", "y", "2"]));
        assert_eq!(run("ZSCAN a 0 COUNT 1"), page(&crate::scan::cursor_after(b"x"), &["x", "1"]));
        assert_eq!(run(&format!("ZSCAN a {} COUNT 1", crate::scan::cursor_after(b"x"))), page("0", &["y", "2"]));
        assert_eq!(run(&format!("ZSCAN a {}", crate::scan::cursor_after(b"y"))), page("0", &[]));
        assert_eq!(run(&format!("ZSCAN a {}", crate::scan::cursor_after(&[0xff; 64]))), page("0", &[]));
        assert_eq!(run("ZSCAN b 0"), page("0", &["x", "3", "z", "4"]));
        assert_eq!(run("SSCAN c 0"), page("0", &["w", "x"]));
        assert_eq!(run(&format!("SSCAN c {}", crate::scan::cursor_after(b"x"))), page("0", &[]));
    }
}
