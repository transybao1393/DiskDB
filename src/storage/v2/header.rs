//! The header record of storage format 2: the value stored under a user key.
//!
//! ```text
//! kind (1)  flags (1)  [expiry_ms (8, big-endian) if HAS_EXPIRY]  body
//! ```
//!
//! `kind` is `(type << 4) | encoding`.
//!
//! The body of a raw value is its bytes, the body of an inline collection is
//! the collection (see [`inline`](super::inline)), and the body of a
//! per-element collection is a [`PerElementBody`]: the collection ID its
//! element records are stored under, and the numbers that describe them.
//!
//! | `kind` | Per-element body |
//! |---|---|
//! | `22` list | `cid u64be, head u64be, tail u64be` |
//! | `32` set, `42` hash, `52` sorted set | `cid u64be, varint count` |
//! | `72` stream | `cid u64be, varint count, last_ms u64be, last_seq u64be` |

use super::codec::{put_u64be, put_varint, DecodeError, Reader};
use super::keys::is_valid_cid;

/// The type of a value. The numbers are the high half of `kind`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum ValueType {
    String = 1,
    List = 2,
    Set = 3,
    Hash = 4,
    ZSet = 5,
    Json = 6,
    Stream = 7,
}

impl ValueType {
    /// The name `TYPE` replies with.
    pub fn name(self) -> &'static str {
        match self {
            ValueType::String => "string",
            ValueType::List => "list",
            ValueType::Set => "set",
            ValueType::Hash => "hash",
            ValueType::ZSet => "zset",
            ValueType::Json => "json",
            ValueType::Stream => "stream",
        }
    }

    fn from_nibble(nibble: u8) -> Option<ValueType> {
        Some(match nibble {
            1 => ValueType::String,
            2 => ValueType::List,
            3 => ValueType::Set,
            4 => ValueType::Hash,
            5 => ValueType::ZSet,
            6 => ValueType::Json,
            7 => ValueType::Stream,
            _ => return None,
        })
    }

    /// True for the types stored as raw bytes (strings and JSON); the others
    /// are collections.
    pub fn is_raw(self) -> bool {
        matches!(self, ValueType::String | ValueType::Json)
    }
}

/// How a value's body is laid out. The numbers are the low half of `kind`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Encoding {
    /// The body is the value's bytes. Strings and JSON only.
    Raw = 0,
    /// The body holds the whole collection.
    Inline = 1,
    /// The body is a [`PerElementBody`]; the collection's elements are
    /// records of their own.
    PerElement = 2,
}

/// `flags` bit 0: an 8-byte expiry time follows the flags.
pub const FLAG_HAS_EXPIRY: u8 = 0b0000_0001;
/// `flags` bit 1: an inline stream whose IDs are not all strict-canonical
/// and increasing.
pub const FLAG_FREEFORM: u8 = 0b0000_0010;
const KNOWN_FLAGS: u8 = FLAG_HAS_EXPIRY | FLAG_FREEFORM;

/// The `kind` byte for a type and encoding.
pub const fn kind(value_type: ValueType, encoding: Encoding) -> u8 {
    ((value_type as u8) << 4) | encoding as u8
}

/// A decoded header. `body` borrows from the record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Header<'a> {
    pub value_type: ValueType,
    pub encoding: Encoding,
    /// The `FREEFORM` flag. Only ever set on an inline stream.
    pub freeform: bool,
    /// Absolute expiry time in milliseconds since the Unix epoch.
    pub expiry_ms: Option<u64>,
    /// Everything after the fixed part.
    pub body: &'a [u8],
}

impl<'a> Header<'a> {
    /// Decode the fixed part of a header record. The body is not looked at.
    pub fn decode(record: &'a [u8]) -> Result<Header<'a>, DecodeError> {
        let mut reader = Reader::new(record);
        let kind_byte = reader.u8().map_err(|_| DecodeError::new("the record is empty", 0))?;
        let value_type =
            ValueType::from_nibble(kind_byte >> 4).ok_or(DecodeError::new("unknown value type in the kind byte", 0))?;
        let encoding = match (kind_byte & 0x0f, value_type.is_raw()) {
            (0, true) => Encoding::Raw,
            (1, false) => Encoding::Inline,
            (2, false) => Encoding::PerElement,
            _ => return Err(DecodeError::new("unknown encoding in the kind byte", 0)),
        };
        let flags = reader.u8().map_err(|_| DecodeError::new("the record ends before the flags", 1))?;
        if flags & !KNOWN_FLAGS != 0 {
            return Err(DecodeError::new("unknown flag bits are set", 1));
        }
        let freeform = flags & FLAG_FREEFORM != 0;
        if freeform && !(value_type == ValueType::Stream && encoding == Encoding::Inline) {
            return Err(DecodeError::new("FREEFORM is set on something other than an inline stream", 1));
        }
        let expiry_ms = if flags & FLAG_HAS_EXPIRY != 0 {
            Some(reader.u64be().map_err(|_| DecodeError::new("the record ends inside the expiry time", 2))?)
        } else {
            None
        };
        Ok(Header { value_type, encoding, freeform, expiry_ms, body: reader.rest() })
    }

    /// The `kind` byte of this header.
    pub fn kind(&self) -> u8 {
        kind(self.value_type, self.encoding)
    }

    /// Number of bytes before the body.
    pub fn fixed_len(&self) -> usize {
        if self.expiry_ms.is_some() {
            10
        } else {
            2
        }
    }

    /// True if the value has an expiry time that `now_ms` has reached.
    pub fn is_expired(&self, now_ms: u64) -> bool {
        matches!(self.expiry_ms, Some(expiry_ms) if expiry_ms <= now_ms)
    }

    /// The body of a per-element header, decoded and checked. `Ok(None)` for
    /// a raw or inline value.
    pub fn per_element(&self) -> Result<Option<PerElementBody>, DecodeError> {
        match self.encoding {
            Encoding::Raw | Encoding::Inline => Ok(None),
            Encoding::PerElement => PerElementBody::decode(self.value_type, self.body)
                .map(Some)
                .map_err(|e| DecodeError::new(e.reason, e.offset + self.fixed_len())),
        }
    }
}

/// The body of a per-element set, hash or sorted set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CountedBody {
    /// The collection ID. Never 0 and never `u64::MAX`.
    pub cid: u64,
    /// Number of members or fields. At least 1.
    pub count: u64,
}

/// The body of a per-element list. Items occupy positions `head..tail`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ListBody {
    pub cid: u64,
    /// Position of the first item.
    pub head: u64,
    /// One past the position of the last item. Greater than `head`.
    pub tail: u64,
}

/// The body of a per-element stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamBody {
    pub cid: u64,
    /// Number of entries. At least 1.
    pub count: u64,
    /// The ID of the last entry.
    pub last_ms: u64,
    pub last_seq: u64,
}

/// The body of a per-element header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PerElementBody {
    /// A set, hash or sorted set.
    Counted(CountedBody),
    List(ListBody),
    Stream(StreamBody),
}

impl PerElementBody {
    /// Decode the body of a per-element header of type `value_type`. Every
    /// rule is checked: the collection ID is usable, a count is at least 1,
    /// a list's `tail` is above its `head`, and nothing follows the body.
    pub fn decode(value_type: ValueType, body: &[u8]) -> Result<PerElementBody, DecodeError> {
        let mut reader = Reader::new(body);
        let cid = reader.u64be().map_err(|_| DecodeError::new("the record ends inside the collection ID", 0))?;
        if !is_valid_cid(cid) {
            return Err(DecodeError::new("the collection ID is not one that can be allocated", 0));
        }
        let count = |reader: &mut Reader<'_>| -> Result<u64, DecodeError> {
            let at = reader.position();
            let count = reader.varint()?;
            if count == 0 {
                return Err(DecodeError::new("a per-element collection has no elements", at));
            }
            Ok(count)
        };
        let decoded = match value_type {
            ValueType::Set | ValueType::Hash | ValueType::ZSet => {
                PerElementBody::Counted(CountedBody { cid, count: count(&mut reader)? })
            }
            ValueType::List => {
                let head = reader.u64be()?;
                let at = reader.position();
                let tail = reader.u64be()?;
                if tail <= head {
                    return Err(DecodeError::new("a per-element list has no items", at));
                }
                PerElementBody::List(ListBody { cid, head, tail })
            }
            ValueType::Stream => {
                let count = count(&mut reader)?;
                PerElementBody::Stream(StreamBody { cid, count, last_ms: reader.u64be()?, last_seq: reader.u64be()? })
            }
            ValueType::String | ValueType::Json => {
                return Err(DecodeError::new("a raw value has no per-element body", 0));
            }
        };
        reader.finish()?;
        Ok(decoded)
    }

    /// The collection ID.
    pub fn cid(&self) -> u64 {
        match self {
            PerElementBody::Counted(body) => body.cid,
            PerElementBody::List(body) => body.cid,
            PerElementBody::Stream(body) => body.cid,
        }
    }

    /// Append the encoded body to `out`.
    pub fn encode(&self, out: &mut Vec<u8>) {
        put_u64be(out, self.cid());
        match self {
            PerElementBody::Counted(body) => put_varint(out, body.count),
            PerElementBody::List(body) => {
                put_u64be(out, body.head);
                put_u64be(out, body.tail);
            }
            PerElementBody::Stream(body) => {
                put_varint(out, body.count);
                put_u64be(out, body.last_ms);
                put_u64be(out, body.last_seq);
            }
        }
    }
}

/// A complete per-element header record of type `value_type`.
pub fn per_element_record(value_type: ValueType, expiry_ms: Option<u64>, body: &PerElementBody) -> Vec<u8> {
    let mut record = begin_record(value_type, Encoding::PerElement, false, expiry_ms, 34);
    body.encode(&mut record);
    record
}

/// Start a header record: `kind`, `flags` and the expiry time if there is
/// one. The caller appends the body.
pub fn begin_record(
    value_type: ValueType,
    encoding: Encoding,
    freeform: bool,
    expiry_ms: Option<u64>,
    body_capacity: usize,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(10 + body_capacity);
    out.push(kind(value_type, encoding));
    let mut flags = 0;
    if expiry_ms.is_some() {
        flags |= FLAG_HAS_EXPIRY;
    }
    if freeform {
        flags |= FLAG_FREEFORM;
    }
    out.push(flags);
    if let Some(expiry_ms) = expiry_ms {
        put_u64be(&mut out, expiry_ms);
    }
    out
}
