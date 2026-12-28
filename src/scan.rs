//! The rules of the cursor commands `HSCAN`, `SSCAN` and `ZSCAN`, shared by
//! both parsers and both storage formats.
//!
//! # The walk
//!
//! A scan visits the fields of a hash, or the members of a set or sorted
//! set, in ascending byte order of the field or member. A call returns the
//! first `COUNT` elements strictly after the cursor's position (those of
//! them that match, when the call has a `MATCH` pattern) and the
//! cursor to continue from, or `0` when nothing lies after the last element
//! it returned.
//!
//! # The cursor
//!
//! A cursor is an unsigned decimal integer. `0` starts a walk and, as a
//! reply, ends it. Any other cursor names the last field or member that was
//! returned: it is the number whose big-endian bytes are `01` followed by
//! the bytes of that member. After `bob` (`62 6f 62`) the cursor is
//! `0x01626f62` = `23228258`; after the empty member it is `1`.
//!
//! The server keeps nothing between calls. A cursor is a place in the order
//! of all possible members, so it means the same thing after a restart, on
//! another key, and whatever was added or removed meanwhile:
//!
//! - an element that is in the collection from the first call of a walk to
//!   the last is returned exactly once;
//! - an element added or removed during the walk is returned once or not at
//!   all;
//! - no element is returned twice, and every walk ends, because each call
//!   continues strictly after the last element of the one before.
//!
//! The price is the size of the number: it is as long as the member it
//! names (about 2.41 decimal digits per byte). It fits in 64 bits only for
//! members of up to seven bytes. Clients that keep the cursor as text or as
//! an integer of any size (Python's `int`) are unaffected; a client that
//! parses it into a 64-bit integer fails on longer members.
//!
//! # `MATCH`
//!
//! With `MATCH pattern` a call walks over the same `COUNT` elements and
//! replies with the same cursor as without, and returns those of the
//! elements whose field or member matches the glob pattern
//! ([`crate::glob`]). As in Redis, `COUNT` is then the number of elements
//! a call looks at, not the number it returns: a call may return fewer,
//! also none, without being the last.
//!
//! To keep the number bounded, a call never ends on a member longer than
//! [`MAX_CURSOR_MEMBER_BYTES`]: it goes on, past `COUNT`, to the next
//! member that is short enough, or to the end. A cursor is therefore at most
//! [`MAX_CURSOR_DIGITS`] digits long, and `COUNT` bounds the elements of a
//! call except across a run of such long members.

use crate::protocol::Response;

/// `COUNT` when the command does not give one.
pub const DEFAULT_COUNT: usize = 10;
/// The largest `COUNT` accepted.
pub const MAX_COUNT: usize = 10_000;
/// The longest field or member a cursor may name. A call does not end on a
/// longer one.
pub const MAX_CURSOR_MEMBER_BYTES: usize = 1024;
/// The most digits a cursor can have: those of `2 * 256^1024 - 1`.
pub const MAX_CURSOR_DIGITS: usize = 2467;
/// The cursor that starts a walk and that ends one.
pub const FINISHED: &str = "0";

/// The message of the error for a cursor that is not `0` and names no member.
pub const INVALID_CURSOR: &str = "Invalid cursor";
/// The message of the error for a `COUNT` outside `1..=MAX_COUNT`.
pub const INVALID_COUNT: &str = "Invalid count";

/// Where a call starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Position {
    /// At the first element.
    Start,
    /// At the first element strictly greater than these bytes.
    After(Vec<u8>),
}

const CHUNK_DIGITS: usize = 9;
const CHUNK: u64 = 1_000_000_000;

/// The decimal digits of the number whose big-endian bytes are `bytes`,
/// which must not be zero.
fn to_decimal(bytes: &[u8]) -> String {
    // Limbs of 32 bits, most significant first.
    let mut limbs: Vec<u32> = Vec::with_capacity(bytes.len() / 4 + 1);
    let head = bytes.len() % 4;
    if head > 0 {
        limbs.push(bytes[..head].iter().fold(0, |limb, &byte| (limb << 8) | u32::from(byte)));
    }
    for word in bytes[head..].chunks_exact(4) {
        limbs.push(u32::from_be_bytes([word[0], word[1], word[2], word[3]]));
    }
    // Divide by 10^9 until nothing is left; the remainders are the digits,
    // nine at a time, least significant first.
    let mut chunks: Vec<u32> = Vec::with_capacity(limbs.len() * 10 / 9 + 1);
    let mut first = 0;
    while first < limbs.len() {
        let mut remainder = 0u64;
        for limb in &mut limbs[first..] {
            let value = (remainder << 32) | u64::from(*limb);
            *limb = (value / CHUNK) as u32;
            remainder = value % CHUNK;
        }
        chunks.push(remainder as u32);
        while first < limbs.len() && limbs[first] == 0 {
            first += 1;
        }
    }
    let mut text = String::with_capacity(chunks.len() * CHUNK_DIGITS);
    let mut chunks = chunks.into_iter().rev();
    if let Some(top) = chunks.next() {
        text.push_str(&top.to_string());
    }
    for chunk in chunks {
        text.push_str(&format!("{:09}", chunk));
    }
    text
}

/// The big-endian bytes, without leading zeros, of the number written as
/// the ASCII digits `digits`.
fn from_decimal(digits: &[u8]) -> Vec<u8> {
    // Limbs of 32 bits, least significant first.
    let mut limbs: Vec<u32> = Vec::with_capacity(digits.len() / CHUNK_DIGITS + 1);
    for chunk in digits.chunks(CHUNK_DIGITS) {
        let mut carry = chunk.iter().fold(0u64, |value, &digit| value * 10 + u64::from(digit - b'0'));
        let scale = 10u64.pow(chunk.len() as u32);
        for limb in &mut limbs {
            let value = u64::from(*limb) * scale + carry;
            *limb = value as u32;
            carry = value >> 32;
        }
        if carry > 0 {
            limbs.push(carry as u32);
        }
    }
    let bytes: Vec<u8> = limbs.iter().rev().flat_map(|limb| limb.to_be_bytes()).collect();
    let zeros = bytes.iter().take_while(|&&byte| byte == 0).count();
    bytes[zeros..].to_vec()
}

/// The cursor that continues a walk strictly after `member`.
///
/// `member` should be at most [`MAX_CURSOR_MEMBER_BYTES`] long: the cursor
/// of a longer one is refused by [`Position::parse`].
pub fn cursor_after(member: &[u8]) -> String {
    let mut bytes = Vec::with_capacity(member.len() + 1);
    bytes.push(1);
    bytes.extend_from_slice(member);
    to_decimal(&bytes)
}

impl Position {
    /// The position a cursor names, or `None` if it is not a cursor: not
    /// `0`, and not the canonical decimal form (digits only, no sign, no
    /// leading zero) of a number that is `01` followed by at most
    /// [`MAX_CURSOR_MEMBER_BYTES`] bytes.
    pub fn parse(cursor: &str) -> Option<Position> {
        if cursor == FINISHED {
            return Some(Position::Start);
        }
        let digits = cursor.as_bytes();
        if digits.is_empty()
            || digits.len() > MAX_CURSOR_DIGITS
            || digits[0] == b'0'
            || !digits.iter().all(u8::is_ascii_digit)
        {
            return None;
        }
        let bytes = from_decimal(digits);
        match bytes.split_first() {
            Some((1, member)) if member.len() <= MAX_CURSOR_MEMBER_BYTES => Some(Position::After(member.to_vec())),
            _ => None,
        }
    }
}

/// Check the cursor and the `COUNT` of a scan command, in that order.
/// Returns where the call starts and how many elements it is to return, or
/// the message of the error ([`INVALID_CURSOR`], [`INVALID_COUNT`]).
pub fn arguments(cursor: &str, count: Option<usize>) -> std::result::Result<(Position, usize), &'static str> {
    let position = Position::parse(cursor).ok_or(INVALID_CURSOR)?;
    match count.unwrap_or(DEFAULT_COUNT) {
        count @ 1..=MAX_COUNT => Ok((position, count)),
        _ => Err(INVALID_COUNT),
    }
}

/// The message of the error for an option a scan command does not have
/// (`NOVALUES`, `NOSCORES`). Such an option is refused, not ignored: a
/// client that asks for one and gets the ordinary reply would be wrong
/// without knowing.
pub fn unsupported_option(command: &str, option: &str) -> String {
    let shown: String = option.chars().take(32).collect();
    format!("{} does not support the {} option; only MATCH and COUNT are supported", command, shown)
}

/// True if a call with the `MATCH` pattern `pattern` returns the field or
/// member `member`: there is no pattern, or it matches ([`crate::glob`]).
pub fn wanted(pattern: Option<&str>, member: &[u8]) -> bool {
    pattern.map_or(true, |pattern| crate::glob::matches(pattern.as_bytes(), member))
}

/// Decides where a call ends, one element at a time. Both the slice form
/// ([`page`]) and a scan over element records use it, so that every engine
/// ends its calls at the same elements.
#[derive(Debug, Clone, Copy)]
pub struct Paging {
    count: usize,
    taken: usize,
    last_len: usize,
}

impl Paging {
    pub fn new(count: usize) -> Paging {
        Paging { count, taken: 0, last_len: 0 }
    }

    /// True while the call takes the next element, if there is one: it has
    /// fewer than `COUNT`, or the last one it took is too long to be named
    /// by a cursor.
    pub fn wants_more(&self) -> bool {
        self.taken < self.count || self.last_len > MAX_CURSOR_MEMBER_BYTES
    }

    /// Record that the call took a field or member of `member_len` bytes.
    pub fn took(&mut self, member_len: usize) {
        self.taken += 1;
        self.last_len = member_len;
    }
}

/// One call's share of `sorted`, a whole collection in ascending order of
/// `member`, and the cursor to reply with.
pub fn page<'a, T>(
    sorted: &'a [T],
    member: impl Fn(&T) -> &[u8],
    position: &Position,
    count: usize,
) -> (&'a [T], String) {
    let start = match position {
        Position::Start => 0,
        Position::After(after) => sorted.partition_point(|element| member(element) <= after.as_slice()),
    };
    let mut paging = Paging::new(count);
    let mut end = start;
    while end < sorted.len() && paging.wants_more() {
        paging.took(member(&sorted[end]).len());
        end += 1;
    }
    let cursor = if end < sorted.len() && end > start {
        cursor_after(member(&sorted[end - 1]))
    } else {
        FINISHED.to_string()
    };
    (&sorted[start..end], cursor)
}

/// The reply of a scan command: the cursor as a bulk string, then the
/// elements in an array of their own, as Redis clients expect.
pub fn reply(cursor: String, elements: Vec<Response>) -> Response {
    Response::Array(vec![Response::String(Some(cursor)), Response::Array(elements)])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursors_are_the_decimal_form_of_one_then_the_member() {
        assert_eq!(cursor_after(b""), "1");
        assert_eq!(cursor_after(b"bob"), "23228258");
        assert_eq!(cursor_after(b"bob"), 0x0162_6f62_u64.to_string());
        assert_eq!(cursor_after(b"\0"), "256");
        assert_eq!(cursor_after(b"\0\0"), "65536");
        assert_eq!(cursor_after(&[0xff; 7]), 0x01ff_ffff_ffff_ffff_u64.to_string());
        // Eight bytes no longer fit in 64 bits.
        assert_eq!(cursor_after(&[0; 8]), "18446744073709551616");
        assert_eq!(cursor_after(&[0xff; 8]), "36893488147419103231");
        assert_eq!(cursor_after(b"member-00000042"), 0x016d_656d_6265_722d_3030_3030_3030_3432_u128.to_string());
    }

    #[test]
    fn every_member_round_trips_and_nothing_else_parses() {
        assert_eq!(Position::parse("0"), Some(Position::Start));
        let mut state = 0x9E37_79B9_7F4A_7C15_u64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let mut members: Vec<Vec<u8>> = vec![vec![], vec![0], vec![0, 0, 0, 0], vec![0xff; 9], vec![0; 9], vec![1]];
        for len in (0..80).chain([255, 256, 257, 1000, 1023, 1024]) {
            members.push((0..len).map(|_| next() as u8).collect());
            members.push(vec![0xff; len]);
            members.push(vec![0; len]);
        }
        for member in members {
            let cursor = cursor_after(&member);
            assert!(cursor.len() <= MAX_CURSOR_DIGITS);
            assert_eq!(Position::parse(&cursor), Some(Position::After(member.clone())), "{:?}", member);
        }
        assert_eq!(cursor_after(&[0xff; MAX_CURSOR_MEMBER_BYTES]).len(), MAX_CURSOR_DIGITS);
        // A member that is too long has a cursor, which is refused.
        assert_eq!(Position::parse(&cursor_after(&[0; MAX_CURSOR_MEMBER_BYTES + 1])), None);
        assert_eq!(Position::parse(&"9".repeat(MAX_CURSOR_DIGITS)), None);
        assert_eq!(Position::parse(&"9".repeat(MAX_CURSOR_DIGITS + 1)), None);
        assert_eq!(Position::parse(&"9".repeat(1_000_000)), None);
        for bad in [
            "", "00", "01", "+1", "-1", " 1", "1 ", "1a", "0x1", "1626f62", "١", "1.0", "1e3",
            // The first byte is not 01.
            "2", "9", "255", "512", "65535", "131072", "18446744073709551615",
        ] {
            assert_eq!(Position::parse(bad), None, "{:?}", bad);
        }
        for (good, member) in [("1", &b""[..]), ("256", b"\0"), ("511", b"\xff"), ("65536", b"\0\0"), ("131071", b"\xff\xff")] {
            assert_eq!(Position::parse(good), Some(Position::After(member.to_vec())), "{:?}", good);
        }
    }

    #[test]
    fn cursors_order_as_their_members_do_when_the_lengths_are_equal() {
        // Not relied on by anything; documents that the number is not an
        // ordering of members of different lengths.
        assert!(cursor_after(b"a").len() < cursor_after(b"aa").len());
        assert!(cursor_after(b"b").parse::<u64>().unwrap() < cursor_after(b"aa").parse::<u64>().unwrap());
    }

    #[test]
    fn arguments_are_checked_cursor_first() {
        assert_eq!(arguments("0", None), Ok((Position::Start, DEFAULT_COUNT)));
        assert_eq!(arguments("1", Some(1)), Ok((Position::After(vec![]), 1)));
        assert_eq!(arguments("0", Some(MAX_COUNT)), Ok((Position::Start, MAX_COUNT)));
        assert_eq!(arguments("0", Some(0)), Err(INVALID_COUNT));
        assert_eq!(arguments("0", Some(MAX_COUNT + 1)), Err(INVALID_COUNT));
        assert_eq!(arguments("0", Some(usize::MAX)), Err(INVALID_COUNT));
        assert_eq!(arguments("x", Some(0)), Err(INVALID_CURSOR));
    }

    #[test]
    fn a_page_is_the_next_count_elements_and_never_ends_on_a_long_member() {
        let long_a = "a".repeat(MAX_CURSOR_MEMBER_BYTES + 1);
        let long_b = "b".repeat(MAX_CURSOR_MEMBER_BYTES + 1);
        let just = "c".repeat(MAX_CURSOR_MEMBER_BYTES);
        let sorted: Vec<&str> = vec!["", "a", long_a.as_str(), "b", long_b.as_str(), just.as_str(), "d"];
        fn member<'a>(element: &'a &str) -> &'a [u8] {
            element.as_bytes()
        }
        let after = |name: &str| Position::After(name.as_bytes().to_vec());

        let (elements, cursor) = page(&sorted, member, &Position::Start, 2);
        assert_eq!((elements, cursor.as_str()), (&sorted[0..2], cursor_after(b"a").as_str()));
        // The third element is too long to end on: the call takes one more.
        let (elements, cursor) = page(&sorted, member, &Position::Start, 3);
        assert_eq!((elements, cursor.as_str()), (&sorted[0..4], cursor_after(b"b").as_str()));
        let (elements, cursor) = page(&sorted, member, &after("a"), 1);
        assert_eq!((elements, cursor.as_str()), (&sorted[2..4], cursor_after(b"b").as_str()));
        // A member of exactly the limit ends a call.
        let (elements, cursor) = page(&sorted, member, &after("b"), 1);
        assert_eq!((elements, cursor.as_str()), (&sorted[4..6], cursor_after(just.as_bytes()).as_str()));
        // The end of the collection is cursor 0, however it is reached.
        let (elements, cursor) = page(&sorted, member, &after(&just), 1);
        assert_eq!((elements, cursor.as_str()), (&sorted[6..7], "0"));
        let (elements, cursor) = page(&sorted, member, &Position::Start, 7);
        assert_eq!((elements, cursor.as_str()), (&sorted[..], "0"));
        let (elements, cursor) = page(&sorted, member, &Position::Start, 100);
        assert_eq!((elements, cursor.as_str()), (&sorted[..], "0"));
        let (elements, cursor) = page(&sorted, member, &after("d"), 5);
        assert_eq!((elements, cursor.as_str()), (&sorted[7..], "0"));
        let (elements, cursor) = page(&sorted, member, &after("zzz"), 5);
        assert_eq!((elements, cursor.as_str()), (&sorted[7..], "0"));
        // A position between two elements, and one before them all.
        let (elements, cursor) = page(&sorted, member, &after("aa"), 1);
        assert_eq!((elements, cursor.as_str()), (&sorted[2..4], cursor_after(b"b").as_str()));
        let (elements, cursor) = page(&sorted, member, &after(""), 1);
        assert_eq!((elements, cursor.as_str()), (&sorted[1..2], cursor_after(b"a").as_str()));
        // A collection that ends with long members is finished in one call.
        let tail: Vec<&str> = vec!["a", long_a.as_str(), long_b.as_str()];
        let (elements, cursor) = page(&tail, member, &after("a"), 1);
        assert_eq!((elements, cursor.as_str()), (&tail[1..], "0"));
        let empty: Vec<&str> = Vec::new();
        assert_eq!(page(&empty, member, &Position::Start, 1), (&empty[..], "0".to_string()));
    }

    #[test]
    fn an_unknown_option_is_refused_by_name() {
        assert_eq!(
            unsupported_option("SSCAN", "NOVALUES"),
            "SSCAN does not support the NOVALUES option; only MATCH and COUNT are supported"
        );
        assert_eq!(
            unsupported_option("ZSCAN", &"x".repeat(100)).len(),
            "ZSCAN does not support the  option; only MATCH and COUNT are supported".len() + 32
        );
    }

    #[test]
    fn a_pattern_filters_and_no_pattern_does_not() {
        assert!(wanted(None, b"anything"));
        assert!(wanted(Some("a*"), b"abc"));
        assert!(!wanted(Some("a*"), b"bc"));
        assert!(wanted(Some("*"), b""));
    }
}
