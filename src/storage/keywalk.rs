//! The walk over the user keys of a RocksDB database that `SCAN` and `KEYS`
//! are answered from. The rules are in [`crate::keyscan`].
//!
//! User keys are stored under their own bytes, in order, in both storage
//! formats; everything else is in the reserved namespace (keys that begin
//! with a NUL byte), which the walk steps over with one seek, however many
//! element records of large collections lie there. Only the record of each
//! user key is read: in format 2 that is the key's header, whose first
//! bytes give the type and the expiry time, and in format 1 the whole
//! value, of which the first four bytes are looked at (the type tag).
//!
//! A pattern that begins with literal bytes (`user:*`) narrows the walk to
//! the keys that begin with them: it starts with a seek to the prefix and
//! ends at the first key that does not have it. A pattern without any
//! wildcard names one key, and the walk looks at one.

use crate::error::Result;
use crate::glob;
use crate::keyscan::{KeyPage, KeyType, KeyWalk};
use crate::storage::format;
use crate::storage::v2::header::{Header, ValueType};
use rocksdb::{ReadOptions, DB};

/// The type of a format-1 value: the variant index bincode writes first,
/// as four little-endian bytes, in the order of `DataType`'s variants.
fn format1_type(value: &[u8]) -> Option<KeyType> {
    let tag = u32::from_le_bytes(value.get(..4)?.try_into().ok()?);
    KeyType::ALL.get(usize::try_from(tag).ok()?).copied()
}

fn format2_type(value_type: ValueType) -> KeyType {
    match value_type {
        ValueType::String => KeyType::String,
        ValueType::List => KeyType::List,
        ValueType::Set => KeyType::Set,
        ValueType::Hash => KeyType::Hash,
        ValueType::ZSet => KeyType::ZSet,
        ValueType::Json => KeyType::Json,
        ValueType::Stream => KeyType::Stream,
    }
}

/// One step of a walk over the user keys of `db`, a database in storage
/// format 2 if `format2` and in format 1 otherwise.
///
/// A key is looked at, and counted in [`KeyPage::examined`], when its
/// record is read. It is returned if it matches the pattern, has the type
/// asked for, has not expired at `walk.now_ms`, and is valid UTF-8 (a key
/// that is not cannot be named by any command). A record that does not
/// decode is stepped over; the consistency checker reports it.
///
/// Nothing is locked: the step reads through one iterator, which sees the
/// database as of the moment it was made.
pub(crate) fn walk_keys(db: &DB, format2: bool, walk: &KeyWalk) -> Result<KeyPage> {
    let prefix = match &walk.pattern {
        Some(pattern) => glob::literal_prefix(pattern),
        None => glob::LiteralPrefix { bytes: Vec::new(), exact: false },
    };
    // Keys of every prefix are wanted: the database may be open with a
    // prefix extractor.
    let mut options = ReadOptions::default();
    options.set_total_order_seek(true);
    // The walk must not push what the commands use out of the block cache.
    options.fill_cache(false);
    let mut iterator = db.raw_iterator_opt(options);
    match &walk.after {
        // The walk has been inside, or past, the keys with the prefix.
        Some(after) if after.as_slice() >= prefix.bytes.as_slice() => {
            iterator.seek(after);
            if iterator.key() == Some(after.as_slice()) {
                iterator.next();
            }
        }
        _ if prefix.bytes.is_empty() => iterator.seek_to_first(),
        _ => iterator.seek(&prefix.bytes),
    }

    let mut page = KeyPage::default();
    let mut bytes = 0usize;
    let mut last: Vec<u8> = Vec::new();
    while let Some(key) = iterator.key() {
        if format::is_reserved_key(key) {
            // Step over the whole reserved namespace at once. Only the
            // empty key sorts before it.
            iterator.seek([format::RESERVED_KEY_PREFIX + 1]);
            continue;
        }
        if !key.starts_with(&prefix.bytes) {
            // Past the last key that can match: the walk is finished.
            return Ok(page);
        }
        if page.examined >= walk.budget as u64 {
            // More keys follow: the next step begins after the last key
            // this one looked at.
            page.next = Some(last);
            return Ok(page);
        }
        page.examined += 1;
        let matches = match &walk.pattern {
            Some(pattern) => glob::matches(pattern, key),
            None => true,
        };
        if matches {
            let key_type = match (format2, iterator.value()) {
                (true, Some(record)) => match Header::decode(record) {
                    Ok(header) if !header.is_expired(walk.now_ms) => Some(format2_type(header.value_type)),
                    _ => None,
                },
                (false, Some(value)) => format1_type(value),
                (_, None) => None,
            };
            let wanted = match (key_type, walk.key_type) {
                (None, _) => false,
                (Some(_), None) => true,
                (Some(found), Some(asked)) => found == asked,
            };
            if wanted {
                if let Ok(name) = std::str::from_utf8(key) {
                    bytes = bytes.saturating_add(name.len());
                    if page.keys.len() >= walk.limit || bytes > walk.limit_bytes {
                        page.over_limit = true;
                        return Ok(page);
                    }
                    page.keys.push(name.to_string());
                }
            }
        }
        if prefix.exact {
            // The pattern names one key, and this was it or the first
            // key after where it would be.
            return Ok(page);
        }
        last.clear();
        last.extend_from_slice(key);
        iterator.next();
    }
    iterator.status()?;
    Ok(page)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::SyncMode;
    use crate::keyscan::MAX_COUNT;
    use crate::protocol::Request;
    use crate::storage::rocksdb_storage::{RocksDBStorage, StorageOptions};
    use crate::storage::Storage;
    use std::sync::Arc;
    use tempfile::TempDir;

    fn open(format: u32) -> (TempDir, Arc<RocksDBStorage>) {
        let dir = TempDir::new().unwrap();
        let options = StorageOptions {
            sync_mode: SyncMode::No,
            new_database_format: format,
            // Every collection of more than two entries has element
            // records of its own.
            inline_max_entries: 2,
            ..StorageOptions::default()
        };
        let storage = Arc::new(RocksDBStorage::with_options(dir.path(), &options).unwrap());
        (dir, storage)
    }

    async fn fill(storage: &Arc<RocksDBStorage>, lines: &[&str]) {
        let executor = crate::commands::CommandExecutor::new(storage.clone());
        for line in lines {
            let reply = executor.execute(Request::parse(line).unwrap()).await.unwrap();
            assert!(!matches!(reply, crate::protocol::Response::Error(_)), "{}: {:?}", line, reply);
        }
    }

    fn walk(pattern: Option<&str>, key_type: Option<KeyType>, after: Option<&str>, budget: usize) -> KeyWalk {
        KeyWalk {
            after: after.map(|key| key.as_bytes().to_vec()),
            pattern: pattern.map(|pattern| pattern.as_bytes().to_vec()),
            key_type,
            budget,
            limit: usize::MAX,
            limit_bytes: usize::MAX,
            now_ms: 0,
        }
    }

    /// The prefix of a pattern bounds the keys a walk looks at, in both
    /// formats: `examined` counts the keys under the prefix and no others.
    #[tokio::test]
    async fn a_literal_prefix_bounds_the_keys_looked_at() {
        for format in [1, 2] {
            let (_dir, storage) = open(format);
            let mut lines: Vec<String> = Vec::new();
            for index in 0..300 {
                lines.push(format!("SET a:{:03} v", index));
                lines.push(format!("SET user:{:03} v", index));
                lines.push(format!("SET z:{:03} v", index));
            }
            lines.push("SET user v".to_string());
            lines.push("SADD user:set a b c d e".to_string());
            lines.push("SET userx v".to_string());
            let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
            fill(&storage, &lines).await;

            let all = storage.key_page(walk(None, None, None, usize::MAX)).await.unwrap();
            assert_eq!((all.keys.len(), all.examined, all.next.clone()), (903, 903, None), "format {}", format);

            let page = storage.key_page(walk(Some("user:*"), None, None, usize::MAX)).await.unwrap();
            assert_eq!((page.keys.len(), page.examined, page.next.clone()), (301, 301, None), "format {}", format);
            assert!(page.keys.iter().all(|key| key.starts_with("user:")));

            // In steps: the same keys, and never a key outside the prefix.
            let (mut keys, mut examined, mut after, mut calls) = (Vec::new(), 0, None::<Vec<u8>>, 0);
            loop {
                let mut step = walk(Some("user:*"), None, None, 7);
                step.after = after;
                let page = storage.key_page(step).await.unwrap();
                assert!(page.examined <= 7);
                keys.extend(page.keys);
                examined += page.examined;
                calls += 1;
                after = page.next;
                if after.is_none() {
                    break;
                }
            }
            assert_eq!((keys.len(), examined, calls), (301, 301, 43), "format {}", format);

            // A suffix after the prefix filters; it does not widen the walk.
            let page = storage.key_page(walk(Some("user:*7"), None, None, usize::MAX)).await.unwrap();
            assert_eq!((page.keys.len(), page.examined), (30, 301), "format {}", format);
            // A type filter looks at the same keys.
            let page = storage.key_page(walk(Some("user:*"), Some(KeyType::Set), None, usize::MAX)).await.unwrap();
            assert_eq!((page.keys, page.examined), (vec!["user:set".to_string()], 301), "format {}", format);
            // A pattern without a wildcard looks at one key, there or not.
            let page = storage.key_page(walk(Some("user:150"), None, None, usize::MAX)).await.unwrap();
            assert_eq!((page.keys, page.examined, page.next), (vec!["user:150".to_string()], 1, None));
            let page = storage.key_page(walk(Some("user:15"), None, None, usize::MAX)).await.unwrap();
            assert_eq!((page.keys.len(), page.examined, page.next), (0, 1, None));
            let page = storage.key_page(walk(Some("zzz"), None, None, usize::MAX)).await.unwrap();
            assert_eq!((page.keys.len(), page.examined, page.next), (0, 0, None));
            // A prefix no key has: nothing is looked at.
            let page = storage.key_page(walk(Some("nobody:*"), None, None, usize::MAX)).await.unwrap();
            assert_eq!((page.keys.len(), page.examined, page.next), (0, 0, None));
            // A walk that has passed the prefix is finished, and one that
            // has not yet reached it begins at it.
            let page = storage.key_page(walk(Some("user:*"), None, Some("z:000"), 10)).await.unwrap();
            assert_eq!((page.keys.len(), page.examined, page.next), (0, 0, None));
            let page = storage.key_page(walk(Some("user:*"), None, Some("a:100"), 5)).await.unwrap();
            assert_eq!(page.keys, ["user:000", "user:001", "user:002", "user:003", "user:004"]);
            assert_eq!((page.examined, page.next), (5, Some(b"user:004".to_vec())));
            // A pattern that could only match reserved keys matches none.
            let page = storage.key_page(walk(Some("\0*"), None, None, usize::MAX)).await.unwrap();
            assert_eq!((page.keys.len(), page.examined, page.next), (0, 0, None));
            // Without a literal start every key is looked at.
            let page = storage.key_page(walk(Some("*:150"), None, None, usize::MAX)).await.unwrap();
            assert_eq!((page.keys.len(), page.examined), (3, 903), "format {}", format);
        }
    }

    /// The budget of a step is a number of keys looked at, and the limits
    /// are numbers of keys and bytes returned.
    #[tokio::test]
    async fn budget_and_limits() {
        let (_dir, storage) = open(2);
        let lines: Vec<String> = (0..50).map(|index| format!("SET k{:02} v", index)).collect();
        let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
        fill(&storage, &lines).await;
        let page = storage.key_page(walk(Some("nothing*"), None, None, 10)).await.unwrap();
        assert_eq!((page.keys.len(), page.examined, page.next, page.over_limit), (0, 0, None, false));
        let page = storage.key_page(walk(Some("*nothing"), None, None, 10)).await.unwrap();
        assert_eq!((page.keys.len(), page.examined, page.next, page.over_limit), (0, 10, Some(b"k09".to_vec()), false));
        // The step that looks at the last key sees that nothing follows
        // and ends the walk: no empty call comes after it.
        let page = storage.key_page(walk(None, None, None, 50)).await.unwrap();
        assert_eq!((page.keys.len(), page.examined, page.next.clone()), (50, 50, None));
        let page = storage.key_page(walk(None, None, Some("k48"), 1)).await.unwrap();
        assert_eq!((page.keys, page.examined, page.next), (vec!["k49".to_string()], 1, None));

        let mut limited = walk(None, None, None, usize::MAX);
        limited.limit = 50;
        assert!(!storage.key_page(limited.clone()).await.unwrap().over_limit);
        limited.limit = 49;
        let page = storage.key_page(limited.clone()).await.unwrap();
        assert!(page.over_limit && page.keys.len() == 49);
        limited.limit = usize::MAX;
        limited.limit_bytes = 150;
        assert!(!storage.key_page(limited.clone()).await.unwrap().over_limit);
        limited.limit_bytes = 149;
        assert!(storage.key_page(limited).await.unwrap().over_limit);
        assert_eq!(KeyWalk::scan(None, None, None, usize::MAX, 0).budget, MAX_COUNT);
        assert_eq!(KeyWalk::scan(None, None, None, 0, 0).budget, 1);
    }
}
