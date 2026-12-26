//! Finding, before anything is written, every key a migration cannot carry
//! over.
//!
//! [`RefusalChecker`] is a sink for the first pass over the source. It
//! keeps nothing of a key but a few numbers, so it runs in constant memory
//! per key whatever the key holds; the size a key would have as one
//! format-1 value is computed by adding up lengths, not by building it.

use super::v1_writer::DEFAULT_MAX_V1_VALUE_BYTES;
use super::{show_key, Element, ExportSink, KeyInfo, Problem};
use crate::error::Result;
use crate::storage::v2::header::ValueType;
use std::fmt;

/// Why a key cannot be migrated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RefusalReason {
    /// The source record does not decode.
    Corrupt(String),
    /// A record in the reserved namespace (keys starting with a NUL byte)
    /// that the source format does not define.
    ReservedKey,
    /// To format 2: a sorted set holds this many NaN scores, which format
    /// 2 cannot store. `member` is the first such member.
    NanScore { members: u64, first_member: Vec<u8> },
    /// To format 1: the key has an expiry time, which format 1 cannot
    /// represent.
    Expiry { expiry_ms: u64 },
    /// To format 1: the named part of the key is not valid UTF-8, and
    /// format 1 stores text.
    NotUtf8 { what: &'static str },
    /// To format 1: stored as one value the key would be larger than the
    /// limit.
    TooLarge { bytes: u64, limit: u64 },
}

impl fmt::Display for RefusalReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RefusalReason::Corrupt(reason) => write!(f, "the record does not decode: {}", reason),
            RefusalReason::ReservedKey => {
                write!(f, "a record in the reserved namespace (keys starting with a NUL byte) that is not one of DiskDB's own")
            }
            RefusalReason::NanScore { members, first_member } => write!(
                f,
                "{} sorted-set member(s) have a NaN score, which storage format 2 cannot store (first: {})",
                members,
                show_key(first_member)
            ),
            RefusalReason::Expiry { expiry_ms } => {
                write!(f, "the key has an expiry time ({} ms since the Unix epoch), which storage format 1 cannot represent", expiry_ms)
            }
            RefusalReason::NotUtf8 { what } => write!(f, "{} is not valid UTF-8, and storage format 1 stores text", what),
            RefusalReason::TooLarge { bytes, limit } => write!(
                f,
                "as one storage format 1 value the key would be {} bytes, more than the limit of {} (--max-v1-value-bytes)",
                bytes, limit
            ),
        }
    }
}

/// One key a migration refuses, with every reason found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refusal {
    pub key: Vec<u8>,
    pub reasons: Vec<RefusalReason>,
}

impl fmt::Display for Refusal {
    /// One line: the key as a quoted string, a tab, the reasons.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}\t", show_key(&self.key))?;
        for (index, reason) in self.reasons.iter().enumerate() {
            if index > 0 {
                write!(f, "; ")?;
            }
            write!(f, "{}", reason)?;
        }
        Ok(())
    }
}

/// A sink that decides, key by key, whether the target format can hold what
/// it is shown, and collects the keys it cannot.
pub struct RefusalChecker {
    target_format: u32,
    max_v1_value_bytes: u64,
    refusals: Vec<Refusal>,
    key: Vec<u8>,
    reasons: Vec<RefusalReason>,
    /// Size of the key's value in format 1, so far.
    v1_bytes: u64,
    nan_members: u64,
    first_nan_member: Vec<u8>,
    /// Sum, over all keys, of key and element bytes: a rough measure of
    /// how much data the destination will hold.
    logical_bytes: u64,
}

impl RefusalChecker {
    /// A checker for a migration to `target_format` (1 or 2).
    pub fn new(target_format: u32, max_v1_value_bytes: u64) -> RefusalChecker {
        RefusalChecker {
            target_format,
            max_v1_value_bytes,
            refusals: Vec::new(),
            key: Vec::new(),
            reasons: Vec::new(),
            v1_bytes: 0,
            nan_members: 0,
            first_nan_member: Vec::new(),
            logical_bytes: 0,
        }
    }

    /// A checker with the default size limit.
    pub fn for_target(target_format: u32) -> RefusalChecker {
        RefusalChecker::new(target_format, DEFAULT_MAX_V1_VALUE_BYTES)
    }

    /// The keys refused so far, in the order the reader delivered them
    /// (ascending key order).
    pub fn refusals(&self) -> &[Refusal] {
        &self.refusals
    }

    pub fn into_refusals(self) -> Vec<Refusal> {
        self.refusals
    }

    /// Bytes of keys and elements seen so far.
    pub fn logical_bytes(&self) -> u64 {
        self.logical_bytes
    }

    fn not_utf8(&mut self, bytes: &[u8], what: &'static str) {
        if std::str::from_utf8(bytes).is_err() && !self.reasons.iter().any(|reason| *reason == RefusalReason::NotUtf8 { what }) {
            self.reasons.push(RefusalReason::NotUtf8 { what });
        }
    }

    /// Account for one format-1 string.
    fn text(&mut self, bytes: &[u8], what: &'static str) {
        self.v1_bytes = self.v1_bytes.saturating_add(8 + bytes.len() as u64);
        self.logical_bytes = self.logical_bytes.saturating_add(bytes.len() as u64);
        if self.target_format == 1 {
            self.not_utf8(bytes, what);
        }
    }
}

impl ExportSink for RefusalChecker {
    fn begin_key(&mut self, info: &KeyInfo<'_>) -> Result<()> {
        self.key.clear();
        self.key.extend_from_slice(info.key);
        self.reasons.clear();
        self.nan_members = 0;
        self.first_nan_member.clear();
        self.logical_bytes = self.logical_bytes.saturating_add(info.key.len() as u64);
        // The variant tag, and the entry count of a collection.
        self.v1_bytes = if info.value_type.is_raw() { 4 } else { 12 };
        if info.key.first() == Some(&0) {
            self.reasons.push(RefusalReason::ReservedKey);
        }
        if self.target_format == 1 {
            self.not_utf8(info.key, "the key");
            if let Some(expiry_ms) = info.expiry_ms {
                self.reasons.push(RefusalReason::Expiry { expiry_ms });
            }
        }
        Ok(())
    }

    fn element(&mut self, element: &Element<'_>) -> Result<()> {
        match element {
            Element::Scalar(bytes) => self.text(bytes, "the value"),
            Element::ListItem(bytes) => self.text(bytes, "a list item"),
            Element::SetMember(bytes) => self.text(bytes, "a set member"),
            Element::HashField { field, value } => {
                self.text(field, "a hash field");
                self.text(value, "a hash value");
            }
            Element::ZsetMember { member, score } => {
                self.text(member, "a sorted-set member");
                self.v1_bytes = self.v1_bytes.saturating_add(8);
                if score.is_nan() && self.target_format == 2 {
                    if self.nan_members == 0 {
                        self.first_nan_member = member.to_vec();
                    }
                    self.nan_members += 1;
                }
            }
            Element::StreamEntry { id, fields } => {
                self.text(id, "a stream entry ID");
                // The entry's time and its field count.
                self.v1_bytes = self.v1_bytes.saturating_add(12 + 8);
                for (field, value) in fields.iter() {
                    self.text(field, "a stream entry field");
                    self.text(value, "a stream entry value");
                }
            }
        }
        Ok(())
    }

    fn end_key(&mut self) -> Result<()> {
        if self.nan_members > 0 {
            self.reasons.push(RefusalReason::NanScore {
                members: self.nan_members,
                first_member: std::mem::take(&mut self.first_nan_member),
            });
        }
        if self.target_format == 1 && self.v1_bytes > self.max_v1_value_bytes {
            self.reasons.push(RefusalReason::TooLarge { bytes: self.v1_bytes, limit: self.max_v1_value_bytes });
        }
        if !self.reasons.is_empty() {
            self.refusals.push(Refusal { key: self.key.clone(), reasons: std::mem::take(&mut self.reasons) });
        }
        Ok(())
    }

    fn problem(&mut self, key: &[u8], problem: &Problem) -> Result<()> {
        let reason = match problem {
            Problem::Corrupt(reason) => RefusalReason::Corrupt(reason.clone()),
            Problem::ReservedKey => RefusalReason::ReservedKey,
        };
        self.refusals.push(Refusal { key: key.to_vec(), reasons: vec![reason] });
        Ok(())
    }
}

/// The size, in bytes, of the format-1 value a key with these elements
/// has. Exposed so that tests can hold [`RefusalChecker`]'s arithmetic
/// against bincode.
pub fn v1_value_len(value_type: ValueType, elements: &[Element<'_>]) -> u64 {
    let mut checker = RefusalChecker::new(1, u64::MAX);
    let info = KeyInfo { key: b"", value_type, expiry_ms: None, len: elements.len() as u64, stream_strict: false };
    // The checker never fails.
    let _ = checker.begin_key(&info);
    for element in elements {
        let _ = checker.element(element);
    }
    checker.v1_bytes
}
