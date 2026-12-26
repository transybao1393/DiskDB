//! The consistency checker of storage format 2.
//!
//! [`verify`] reads every record of a database through one snapshot and
//! reports everything that breaks a rule of the format:
//!
//! 1. Every header decodes, and every inline body obeys its ordering and
//!    uniqueness rules. A JSON value parses.
//! 2. Every per-element header has a directory record holding its
//!    collection ID, and its element records are exactly what the header
//!    describes (for a set or a hash: as many records in part `00` as the
//!    count says, and for a set every value empty).
//! 3. Every directory record points at a per-element header with that
//!    collection ID.
//! 4. Every element record belongs to a collection that a header owns. A
//!    range of element records with no owner is an orphan.
//! 5. No two headers share a collection ID, and every collection ID in use
//!    is below the stored high-water mark.
//! 6. No graveyard record is left, and there is no reserved record this
//!    build does not know.
//!
//! Memory use is proportional to the number of per-element collections, not
//! to the number of elements.
//!
//! # Element records of each type
//!
//! What the element records of a collection must look like depends on its
//! type. Each type's file has an `element_checker` function returning the
//! [`ElementChecker`] for a decoded header body, and [`checker_for`] names
//! them. A type whose per-element encoding this build does not have returns
//! `None`, and a collection of that type is reported as one that cannot be
//! checked.

use super::cid::decode_next_cid;
use super::header::{Encoding, Header, PerElementBody, ValueType};
use super::keys::{self, KeyClass};
use super::{hash, inline, list, set, stream, zset};
use crate::error::Result;
use crate::storage::format::FormatMarker;
use rocksdb::{ReadOptions, DB};
use std::collections::HashMap;

/// What [`verify`] found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CheckReport {
    /// Every violation, in the order it was met. Empty for a consistent
    /// database.
    pub problems: Vec<String>,
    /// Number of header records (user keys).
    pub headers: u64,
    /// Number of headers in the per-element encoding.
    pub per_element_collections: u64,
    /// Number of element records.
    pub elements: u64,
    /// Number of directory records.
    pub directory_records: u64,
    /// The stored collection ID high-water mark, if there is one.
    pub next_cid: Option<u64>,
    /// Every per-element collection a header owns, in ascending order of
    /// collection ID.
    pub collections: Vec<CollectionInfo>,
}

/// One per-element collection, as its header describes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CollectionInfo {
    /// The user key.
    pub key: Vec<u8>,
    pub value_type: ValueType,
    /// The decoded body of the header: the collection ID and the numbers
    /// that describe the elements.
    pub body: PerElementBody,
}

impl CheckReport {
    /// True if nothing is wrong.
    pub fn is_clean(&self) -> bool {
        self.problems.is_empty()
    }
}

/// Checks the element records of one per-element collection. The records
/// are given in key order, each once, and then [`finish`](Self::finish) is
/// called. A problem is described without the key; the caller adds it.
pub(crate) trait ElementChecker {
    /// One element record: its part, its suffix (the key after the part)
    /// and its value.
    fn element(&mut self, part: u8, suffix: &[u8], value: &[u8], problems: &mut Vec<String>);
    /// Called after the last record, also when there was none.
    fn finish(&mut self, problems: &mut Vec<String>);
}

/// The checker for the element records of a collection of `value_type`
/// whose header body is `body`, or `None` if this build cannot check that
/// type's per-element encoding.
pub(crate) fn checker_for(value_type: ValueType, body: &PerElementBody) -> Option<Box<dyn ElementChecker>> {
    match value_type {
        ValueType::List => list::element_checker(body),
        ValueType::Set => set::element_checker(body),
        ValueType::Hash => hash::element_checker(body),
        ValueType::ZSet => zset::element_checker(body),
        ValueType::Stream => stream::element_checker(body),
        ValueType::String | ValueType::Json => None,
    }
}

/// A key as it is shown in a problem: text if it is text, bytes otherwise.
fn show_key(key: &[u8]) -> String {
    match std::str::from_utf8(key) {
        Ok(text) => format!("{:?}", text),
        Err(_) => format!("{:02x?}", key),
    }
}

/// A per-element collection that a header owns.
struct Owner {
    key: Vec<u8>,
    value_type: ValueType,
    body: PerElementBody,
    has_directory: bool,
    checked: bool,
}

/// The element records of one collection ID, while pass 2 reads them.
struct OpenCollection {
    cid: u64,
    /// `None` if no header owns the collection, or its type cannot be
    /// checked.
    checker: Option<Box<dyn ElementChecker>>,
    found: Vec<String>,
    records: u64,
}

/// The last element record of `open` has been read.
fn close(open: Option<OpenCollection>, owners: &mut HashMap<u64, Owner>, problems: &mut Vec<String>) {
    let Some(OpenCollection { cid, checker, mut found, records }) = open else {
        return;
    };
    let Some(owner) = owners.get_mut(&cid) else {
        problems.push(format!("{} orphaned element records of collection {}, which no header owns", records, cid));
        return;
    };
    owner.checked = true;
    if let Some(mut checker) = checker {
        checker.finish(&mut found);
    }
    problems.extend(
        found.into_iter().map(|problem| format!("key {} (collection {}): {}", show_key(&owner.key), cid, problem)),
    );
}

/// Check the body of a raw or inline header.
fn check_plain(key: &[u8], header: &Header<'_>, problems: &mut Vec<String>) {
    let body = header.body;
    let result = match (header.value_type, header.encoding) {
        (ValueType::String, _) => Ok(()),
        (ValueType::Json, _) => {
            if serde_json::from_slice::<serde_json::Value>(body).is_err() {
                problems.push(format!("key {}: the stored JSON does not parse", show_key(key)));
            }
            Ok(())
        }
        (ValueType::List, _) => inline::decode_list(body).map(|_| ()),
        (ValueType::Set, _) => inline::decode_set(body).map(|_| ()),
        (ValueType::Hash, _) => inline::decode_hash(body).map(|_| ()),
        (ValueType::ZSet, _) => inline::decode_zset(body).map(|entries| {
            if !inline::zset_members_are_unique(&entries) {
                problems.push(format!("key {}: a sorted-set member appears more than once", show_key(key)));
            }
        }),
        (ValueType::Stream, _) => inline::decode_stream(body, header.freeform).map(|_| ()),
    };
    if let Err(error) = result {
        problems.push(format!("key {}: the inline body does not decode: {}", show_key(key), error));
    }
}

/// Check every record of the database. Reading fails only on an I/O error;
/// everything wrong with the data is in the report.
pub fn verify(db: &DB) -> Result<CheckReport> {
    let snapshot = db.snapshot();
    let mut report = CheckReport::default();
    let mut problems = Vec::new();
    let scan = || {
        let mut options = ReadOptions::default();
        // These scans cross collection IDs and record kinds.
        options.set_total_order_seek(true);
        snapshot.raw_iterator_opt(options)
    };

    // Pass 1: everything except element records. Headers give the owners;
    // directory, graveyard and unknown records are noted.
    let mut owners: HashMap<u64, Owner> = HashMap::new();
    let mut directory: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    let mut has_marker = false;
    let mut iterator = scan();
    iterator.seek_to_first();
    while let (Some(key), Some(value)) = (iterator.key(), iterator.value()) {
        match keys::classify(key) {
            KeyClass::Element { .. } => {
                // Skip the whole element keyspace; pass 2 reads it.
                iterator.seek(keys::DIRECTORY_PREFIX);
                continue;
            }
            KeyClass::Marker => {
                has_marker = true;
                match FormatMarker::decode(value) {
                    Ok(marker) if marker.min_reader_version >= 2 => {}
                    Ok(marker) => problems.push(format!("the format marker says {}, which is not a format-2 layout", marker)),
                    Err(error) => problems.push(format!("the format marker does not decode: {}", error)),
                }
            }
            KeyClass::NextCid => match decode_next_cid(value) {
                Some(next) => report.next_cid = Some(next),
                None => problems.push(format!("the collection ID high-water mark does not decode: {:02x?}", value)),
            },
            KeyClass::Directory { user_key } => {
                report.directory_records += 1;
                directory.push((user_key.to_vec(), value.to_vec()));
            }
            KeyClass::Graveyard { cid } => {
                problems.push(format!("a graveyard record for collection {} is left after open", cid));
            }
            KeyClass::Unknown => problems.push(format!("unknown reserved record {:02x?}", key)),
            KeyClass::Header => {
                report.headers += 1;
                let header = match Header::decode(value) {
                    Ok(header) => header,
                    Err(error) => {
                        problems.push(format!("key {}: the header does not decode: {}", show_key(key), error));
                        iterator.next();
                        continue;
                    }
                };
                match header.per_element() {
                    Err(error) => {
                        problems.push(format!("key {}: the per-element header does not decode: {}", show_key(key), error));
                    }
                    Ok(None) => {
                        debug_assert!(header.encoding != Encoding::PerElement);
                        check_plain(key, &header, &mut problems);
                    }
                    Ok(Some(body)) => {
                        report.per_element_collections += 1;
                        let owner =
                            Owner { key: key.to_vec(), value_type: header.value_type, body, has_directory: false, checked: false };
                        if let Some(other) = owners.get(&body.cid()) {
                            problems.push(format!(
                                "keys {} and {} share collection ID {}",
                                show_key(&other.key),
                                show_key(key),
                                body.cid()
                            ));
                        } else {
                            owners.insert(body.cid(), owner);
                        }
                    }
                }
            }
        }
        iterator.next();
    }
    iterator.status()?;
    drop(iterator);

    if !has_marker {
        problems.push("the database has no format marker".to_string());
    }

    // Directory records against headers, both ways.
    let cid_of: HashMap<&[u8], u64> = owners.iter().map(|(cid, owner)| (owner.key.as_slice(), *cid)).collect();
    let mut with_directory = Vec::new();
    for (user_key, value) in &directory {
        let stored = <[u8; 8]>::try_from(value.as_slice()).ok().map(u64::from_be_bytes);
        match (stored, cid_of.get(user_key.as_slice())) {
            (None, _) => problems.push(format!(
                "the directory record of key {} does not hold a collection ID: {:02x?}",
                show_key(user_key),
                value
            )),
            (Some(stored), Some(&cid)) if stored == cid => with_directory.push(cid),
            (Some(stored), Some(&cid)) => problems.push(format!(
                "the directory record of key {} names collection {} but its header names {}",
                show_key(user_key),
                stored,
                cid
            )),
            (Some(stored), None) => problems.push(format!(
                "a directory record names collection {} for key {}, which has no per-element header",
                stored,
                show_key(user_key)
            )),
        }
    }
    drop(cid_of);
    for cid in with_directory {
        if let Some(owner) = owners.get_mut(&cid) {
            owner.has_directory = true;
        }
    }
    let high_water = report.next_cid;
    for (cid, owner) in &owners {
        if !owner.has_directory {
            problems.push(format!("key {}: no directory record for its collection {}", show_key(&owner.key), cid));
        }
        match high_water {
            Some(next) if *cid < next => {}
            Some(next) => problems.push(format!(
                "key {}: its collection ID {} is not below the high-water mark {}",
                show_key(&owner.key),
                cid,
                next
            )),
            None => problems.push(format!(
                "key {}: it has collection ID {} but the database has no high-water mark",
                show_key(&owner.key),
                cid
            )),
        }
    }

    // Pass 2: element records, one collection ID at a time.
    let mut iterator = scan();
    iterator.seek(keys::ELEMENT_PREFIX);
    let mut current: Option<OpenCollection> = None;
    while let (Some(key), Some(value)) = (iterator.key(), iterator.value()) {
        let (cid, part, suffix) = match keys::classify(key) {
            KeyClass::Element { cid, part, suffix } => (cid, part, suffix),
            _ if key.starts_with(&keys::ELEMENT_PREFIX) => {
                problems.push(format!("unknown reserved record {:02x?}", key));
                iterator.next();
                continue;
            }
            _ => break,
        };
        report.elements += 1;
        if current.as_ref().map(|open| open.cid) != Some(cid) {
            close(current.take(), &mut owners, &mut problems);
            let checker = owners.get(&cid).and_then(|owner| checker_for(owner.value_type, &owner.body));
            current = Some(OpenCollection { cid, checker, found: Vec::new(), records: 0 });
        }
        if let Some(open) = current.as_mut() {
            open.records += 1;
            if let Some(checker) = open.checker.as_mut() {
                checker.element(part, suffix, value, &mut open.found);
            }
        }
        iterator.next();
    }
    iterator.status()?;
    close(current.take(), &mut owners, &mut problems);
    drop(iterator);

    // Owners whose collection has no element record at all, and owners of
    // a type this build cannot check.
    let mut unchecked: Vec<(&u64, &Owner)> = owners.iter().collect();
    unchecked.sort_by_key(|(cid, _)| **cid);
    for (cid, owner) in unchecked {
        match checker_for(owner.value_type, &owner.body) {
            None => problems.push(format!(
                "key {} (collection {}): a per-element {}, which this build cannot check",
                show_key(&owner.key),
                cid,
                owner.value_type.name()
            )),
            Some(mut checker) if !owner.checked => {
                let mut found = Vec::new();
                checker.finish(&mut found);
                problems.extend(found.into_iter().map(|problem| format!("key {} (collection {}): {}", show_key(&owner.key), cid, problem)));
            }
            Some(_) => {}
        }
    }

    report.collections = owners
        .into_values()
        .map(|owner| CollectionInfo { key: owner.key, value_type: owner.value_type, body: owner.body })
        .collect();
    report.collections.sort_by_key(|collection| collection.body.cid());
    report.problems = problems;
    Ok(report)
}
