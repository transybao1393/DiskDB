use crate::auth::Password;
use crate::error::{DiskDBError, Result};
use std::fmt;

/// Parse a decimal integer by the rule Redis applies to command arguments
/// and to the stored value of a counter: an optional `-`, then digits with
/// no leading zero, the whole of the text, and a value that fits in 64
/// bits. `0` is the only number that starts with `0`; `-0`, `+1`, `01`, the
/// empty string and anything with a space are not integers.
pub fn parse_integer(text: &str) -> Option<i64> {
    let digits = text.strip_prefix('-').unwrap_or(text);
    let canonical = match digits.as_bytes() {
        [b'0'] => digits.len() == text.len(),
        [b'1'..=b'9', rest @ ..] => rest.iter().all(u8::is_ascii_digit),
        _ => false,
    };
    if !canonical {
        return None;
    }
    // What is left is what `i64::from_str` reads; it refuses a value out
    // of range.
    text.parse().ok()
}

/// Parse a sorted-set score as `ZADD` takes it.
///
/// `Ok(None)` if the text is not a number at all. `Err` with
/// [`NOT_A_FLOAT`](crate::data_types::NOT_A_FLOAT) if it is a NaN, or a
/// number too large or too small for a double (`1e400`, `1e-400`), which
/// Redis refuses the same way: only a literal infinity (`inf`, `+inf`,
/// `-inf`, `infinity` in any case) is infinite, and only a literal zero is
/// zero.
pub fn parse_score(text: &str) -> std::result::Result<Option<f64>, DiskDBError> {
    let Ok(score) = text.parse::<f64>() else {
        return Ok(None);
    };
    let not_a_float = || DiskDBError::Command(crate::data_types::NOT_A_FLOAT.to_string());
    if score.is_nan() {
        return Err(not_a_float());
    }
    let unsigned = text.strip_prefix(['+', '-']).unwrap_or(text);
    if score.is_infinite() && !(unsigned.eq_ignore_ascii_case("inf") || unsigned.eq_ignore_ascii_case("infinity")) {
        return Err(not_a_float());
    }
    if score == 0.0 {
        // The digits before the exponent decide whether zero was written.
        let mantissa = unsigned.split(['e', 'E']).next().unwrap_or(unsigned);
        if mantissa.bytes().any(|byte| (b'1'..=b'9').contains(&byte)) {
            return Err(not_a_float());
        }
    }
    Ok(Some(score))
}

/// The text of the error for a `COUNT` of `LPOP` or `RPOP` that is not a
/// non-negative integer, as Redis words it.
pub const POP_COUNT_OUT_OF_RANGE: &str = "ERR value is out of range, must be positive";

/// One end of a score range, as `ZRANGEBYSCORE` and `ZCOUNT` take it: a
/// number, `-inf` or `+inf`, exclusive when written with a leading `(`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ScoreBound {
    pub value: f64,
    /// True if a score equal to `value` is outside the range.
    pub exclusive: bool,
}

impl ScoreBound {
    /// A bound that includes its value.
    pub fn inclusive(value: f64) -> ScoreBound {
        ScoreBound { value, exclusive: false }
    }

    /// A bound that excludes its value.
    pub fn exclusive(value: f64) -> ScoreBound {
        ScoreBound { value, exclusive: true }
    }

    /// Read a bound as a client writes it. `None` for text that is not
    /// one; NaN is not a bound.
    pub fn parse(text: &str) -> Option<ScoreBound> {
        let (number, exclusive) = match text.strip_prefix('(') {
            Some(number) => (number, true),
            None => (text, false),
        };
        match parse_score(number) {
            Ok(Some(value)) => Some(ScoreBound { value, exclusive }),
            _ => None,
        }
    }
}

impl fmt::Display for ScoreBound {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.exclusive {
            f.write_str("(")?;
        }
        write!(f, "{}", self.value)
    }
}

/// The scores between two bounds.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ScoreRange {
    pub min: ScoreBound,
    pub max: ScoreBound,
}

impl ScoreRange {
    /// Every score.
    pub const ALL: ScoreRange = ScoreRange {
        min: ScoreBound { value: f64::NEG_INFINITY, exclusive: false },
        max: ScoreBound { value: f64::INFINITY, exclusive: false },
    };

    /// True if the range starts after `score`: the score is too low.
    pub fn starts_after(&self, score: f64) -> bool {
        score < self.min.value || (self.min.exclusive && score == self.min.value)
    }

    /// True if the range ends before `score`: the score is too high.
    pub fn ends_before(&self, score: f64) -> bool {
        score > self.max.value || (self.max.exclusive && score == self.max.value)
    }

    /// True if `score` is in the range. NaN is in none.
    pub fn contains(&self, score: f64) -> bool {
        !score.is_nan() && !self.starts_after(score) && !self.ends_before(score)
    }
}

/// The `LIMIT offset count` of a range by score, applied to what the range
/// selects. As in Redis: a negative count is no limit, and a negative
/// offset selects nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RangeLimit {
    pub offset: i64,
    pub count: i64,
}

impl RangeLimit {
    /// How many selected elements to step over and how many to return
    /// after them; `None` if nothing is to be returned.
    pub fn window(limit: Option<RangeLimit>) -> Option<(usize, usize)> {
        match limit {
            None => Some((0, usize::MAX)),
            Some(limit) if limit.offset < 0 || limit.count == 0 => None,
            Some(limit) => Some((
                usize::try_from(limit.offset).unwrap_or(usize::MAX),
                usize::try_from(limit.count).unwrap_or(usize::MAX),
            )),
        }
    }
}

/// Error text for a bound of a score range that is not a number.
pub const NOT_A_SCORE_BOUND: &str = "ERR min or max is not a float";
/// Error text of `HINCRBY` on a field whose value is not an integer.
pub const HASH_VALUE_NOT_AN_INTEGER: &str = "ERR hash value is not an integer";
/// Error text of `HINCRBY` when the sum does not fit in 64 bits.
pub const INCREMENT_OVERFLOW: &str = "ERR increment or decrement would overflow";
/// Error text of `ZINCRBY` when the sum is not a number (`inf` plus `-inf`).
pub const SCORE_IS_NAN: &str = "ERR resulting score is not a number (NaN)";
/// Error text of `GETRANGE` when the bytes asked for are not text. Redis
/// returns the bytes; a DiskDB reply is text.
pub const RANGE_SPLITS_A_CHARACTER: &str =
    "ERR the range begins or ends inside a multi-byte UTF-8 character: DiskDB replies with text, not arbitrary bytes";

/// The bytes `start..=end` of `value` as `GETRANGE` counts them: from 0,
/// negative numbers from the end, both ends clamped to the string.
pub fn byte_range(value: &[u8], start: i64, end: i64) -> &[u8] {
    let len = value.len() as i64;
    if len == 0 || (start < 0 && end < 0 && start > end) {
        return &[];
    }
    let start = if start < 0 { (len + start).max(0) } else { start };
    let end = if end < 0 { (len + end).max(0) } else { end.min(len - 1) };
    if start > end {
        return &[];
    }
    &value[start as usize..=end as usize]
}

/// The position from the head of the item `LINDEX` means by `index` in a
/// list of `len` items: from 0, negative numbers from the tail. `None`
/// outside the list.
pub fn list_position(index: i64, len: u64) -> Option<u64> {
    let len = i64::try_from(len).unwrap_or(i64::MAX);
    let position = if index < 0 { len.checked_add(index)? } else { index };
    (0..len).contains(&position).then_some(position as u64)
}

/// The condition of a `SET` with `NX` or `XX`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetCondition {
    /// `NX`: set only if the key does not exist.
    IfAbsent,
    /// `XX`: set only if the key exists.
    IfExists,
}

/// What a `SLOWLOG` command asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlowlogAction {
    /// The newest entries: all of them, or at most `count`.
    Get { count: Option<usize> },
    Len,
    Reset,
}

/// The unit of a time given to an expiry command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimeUnit {
    Seconds,
    Milliseconds,
}

/// A time as an expiry command or option gives it: `EXPIRE key 10` is ten
/// seconds from now, `PEXPIREAT key 1700000000000` a time since 1970.
///
/// It becomes an absolute time in milliseconds only when the command runs,
/// because a relative time counts from the clock of the executor that runs
/// it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExpireTime {
    pub value: i64,
    pub unit: TimeUnit,
    /// True for a time since 1970 (`EXAT`, `PXAT`, `EXPIREAT`,
    /// `PEXPIREAT`), false for a time from now.
    pub absolute: bool,
}

impl ExpireTime {
    /// `value` seconds from now.
    pub const fn seconds(value: i64) -> ExpireTime {
        ExpireTime { value, unit: TimeUnit::Seconds, absolute: false }
    }

    /// `value` milliseconds from now.
    pub const fn millis(value: i64) -> ExpireTime {
        ExpireTime { value, unit: TimeUnit::Milliseconds, absolute: false }
    }

    /// `value` seconds since 1970.
    pub const fn at_seconds(value: i64) -> ExpireTime {
        ExpireTime { value, unit: TimeUnit::Seconds, absolute: true }
    }

    /// `value` milliseconds since 1970.
    pub const fn at_millis(value: i64) -> ExpireTime {
        ExpireTime { value, unit: TimeUnit::Milliseconds, absolute: true }
    }

    /// The option of `SET` and `GETEX` that gives this time.
    pub fn option_name(&self) -> &'static str {
        match (self.unit, self.absolute) {
            (TimeUnit::Seconds, false) => "EX",
            (TimeUnit::Milliseconds, false) => "PX",
            (TimeUnit::Seconds, true) => "EXAT",
            (TimeUnit::Milliseconds, true) => "PXAT",
        }
    }

    /// The command of the `EXPIRE` family that takes this time, in lower
    /// case.
    pub fn expire_command(&self) -> &'static str {
        match (self.unit, self.absolute) {
            (TimeUnit::Seconds, false) => "expire",
            (TimeUnit::Milliseconds, false) => "pexpire",
            (TimeUnit::Seconds, true) => "expireat",
            (TimeUnit::Milliseconds, true) => "pexpireat",
        }
    }

    /// True if the time is one `SET`, `SETEX`, `PSETEX` and `GETEX` take
    /// whatever the clock shows: above zero, and not too many seconds to
    /// count in milliseconds. The parsers refuse the others.
    pub fn is_positive_and_in_range(&self) -> bool {
        self.value > 0 && !(self.unit == TimeUnit::Seconds && self.value > i64::MAX / 1000)
    }

    /// The absolute time in milliseconds since 1970 that the `EXPIRE`
    /// family means by this time at `now_ms`, by Redis's rule: any time is
    /// taken, a negative one and one in the past included (the key is then
    /// deleted), and `None` only for a time too large to count in
    /// milliseconds.
    pub fn resolve(&self, now_ms: u64) -> Option<i64> {
        let millis = match self.unit {
            TimeUnit::Seconds => self.value.checked_mul(1000)?,
            TimeUnit::Milliseconds => self.value,
        };
        if self.absolute {
            Some(millis)
        } else {
            millis.checked_add(i64::try_from(now_ms).unwrap_or(i64::MAX))
        }
    }

    /// The absolute time that `SET`, `SETEX`, `PSETEX` and `GETEX` mean by
    /// this time at `now_ms`: [`ExpireTime::resolve`], and `None` as well
    /// for a time that is not above zero.
    pub fn resolve_positive(&self, now_ms: u64) -> Option<i64> {
        if !self.is_positive_and_in_range() {
            return None;
        }
        self.resolve(now_ms).filter(|at| *at > 0)
    }
}

/// The conditions of the `EXPIRE` family. `NX` goes with no other; `GT`
/// and `LT` do not go together.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ExpireFlags {
    /// `NX`: only if the key has no expiry time.
    pub nx: bool,
    /// `XX`: only if the key has an expiry time.
    pub xx: bool,
    /// `GT`: only if the new time is later than the current one. A key
    /// without an expiry time lives for ever, so nothing is later.
    pub gt: bool,
    /// `LT`: only if the new time is earlier than the current one. Any
    /// time is earlier than none.
    pub lt: bool,
}

impl ExpireFlags {
    /// No condition.
    pub const NONE: ExpireFlags = ExpireFlags { nx: false, xx: false, gt: false, lt: false };

    /// True if a key whose expiry time is `current` (milliseconds since
    /// 1970, `None` for a key that lives for ever) may be given the time
    /// `wanted`.
    pub fn allow(&self, current: Option<u64>, wanted: i64) -> bool {
        let current = current.map(|at| i64::try_from(at).unwrap_or(i64::MAX));
        if self.nx && current.is_some() {
            return false;
        }
        if self.xx && current.is_none() {
            return false;
        }
        if self.gt && !matches!(current, Some(current) if wanted > current) {
            return false;
        }
        if self.lt && matches!(current, Some(current) if wanted >= current) {
            return false;
        }
        true
    }
}

/// What `SET` does to the expiry time of its key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SetExpiry {
    /// No option: the key lives for ever, whatever it had before.
    #[default]
    Clear,
    /// `KEEPTTL`: the key keeps the expiry time it has.
    Keep,
    /// `EX`, `PX`, `EXAT` or `PXAT`.
    At(ExpireTime),
}

/// The option of `GETEX`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GetExpiry {
    /// `PERSIST`: the key lives for ever.
    Persist,
    /// `EX`, `PX`, `EXAT` or `PXAT`.
    At(ExpireTime),
}

/// Which of `TTL`, `PTTL`, `EXPIRETIME` and `PEXPIRETIME` a request is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TtlKind {
    /// `TTL`: seconds left.
    Ttl,
    /// `PTTL`: milliseconds left.
    PTtl,
    /// `EXPIRETIME`: the expiry time in seconds since 1970.
    ExpireTime,
    /// `PEXPIRETIME`: the expiry time in milliseconds since 1970.
    PExpireTime,
}

impl TtlKind {
    /// The command, in upper case.
    pub fn command(&self) -> &'static str {
        match self {
            TtlKind::Ttl => "TTL",
            TtlKind::PTtl => "PTTL",
            TtlKind::ExpireTime => "EXPIRETIME",
            TtlKind::PExpireTime => "PEXPIRETIME",
        }
    }

    /// The reply for a live key whose expiry time is `expiry_ms`, at
    /// `now_ms`: `-1` for a key without one, else the time left or the
    /// time itself, in the command's unit. Seconds are rounded to the
    /// nearest, as Redis rounds them.
    pub fn reply(&self, expiry_ms: Option<u64>, now_ms: u64) -> i64 {
        let Some(expiry_ms) = expiry_ms else {
            return -1;
        };
        let clamp = |value: u64| i64::try_from(value).unwrap_or(i64::MAX);
        let left = expiry_ms.saturating_sub(now_ms);
        match self {
            TtlKind::Ttl => clamp(left.saturating_add(500) / 1000),
            TtlKind::PTtl => clamp(left),
            TtlKind::ExpireTime => clamp(expiry_ms.saturating_add(500) / 1000),
            TtlKind::PExpireTime => clamp(expiry_ms),
        }
    }
}

/// The reply of the `TTL` family for a key that does not exist.
pub const TTL_NO_KEY: i64 = -2;

/// The error for a time that an expiry command or option cannot take, as
/// Redis words it. `command` is the command's name in lower case.
pub fn invalid_expire_time(command: &str) -> DiskDBError {
    DiskDBError::Command(format!("ERR invalid expire time in '{}' command", command))
}

/// The error for an argument that should be an integer, as Redis words it.
pub(crate) const NOT_AN_INTEGER_ARGUMENT: &str = "ERR value is not an integer or out of range";

/// The error for a command given too few or too many arguments, as Redis
/// words it.
fn wrong_arity(command: &str) -> DiskDBError {
    DiskDBError::Command(format!("ERR wrong number of arguments for '{}' command", command.to_ascii_lowercase()))
}

fn syntax_error() -> DiskDBError {
    DiskDBError::Command("ERR syntax error".to_string())
}

/// The error of a command that would give a key an expiry time on a
/// database in storage format 1, which has nowhere to keep one.
pub(crate) fn expiry_needs_format2(command: &str) -> String {
    format!(
        "ERR {} is not supported by this database: key expiry needs storage format 2 and this database is in storage \
         format 1 (`diskdb migrate --to 2` converts it)",
        command.to_ascii_uppercase()
    )
}

/// The time an option of `SET` or `GETEX` carries (`EX 10`), from the
/// option's name and the argument that follows it.
fn option_time(option: &str, value: Option<&String>) -> Result<ExpireTime> {
    let value = value.ok_or_else(syntax_error)?;
    let value = parse_integer(value).ok_or_else(|| DiskDBError::Command(NOT_AN_INTEGER_ARGUMENT.to_string()))?;
    Ok(match option {
        "EX" => ExpireTime::seconds(value),
        "PX" => ExpireTime::millis(value),
        "EXAT" => ExpireTime::at_seconds(value),
        _ => ExpireTime::at_millis(value),
    })
}

#[derive(Debug, Clone)]
pub enum Request {
    // String operations
    Get { key: String },
    Set { key: String, value: String },
    /// `SET key value` with options: `NX` or `XX`, `GET`, and `EX`, `PX`,
    /// `EXAT`, `PXAT` or `KEEPTTL` (RESP only; a line's value is the rest
    /// of the line). The reply is `OK`, or nil when the condition kept the
    /// value from being set; with `get`, the string the key held before,
    /// or nil.
    SetWith { key: String, value: String, condition: Option<SetCondition>, get: bool, expiry: SetExpiry },
    /// `SETEX key seconds value` and `PSETEX key milliseconds value`: set
    /// the key to a string that expires after `time`, which is relative.
    SetEx { key: String, value: String, time: ExpireTime },
    /// `GETEX key [EX s | PX ms | EXAT s | PXAT ms | PERSIST]`: `GET`, and
    /// set or remove the expiry time of the key.
    GetEx { key: String, expiry: Option<GetExpiry> },
    /// `GETDEL key`: `GET`, and delete the key.
    GetDel { key: String },
    /// `SETNX key value`: set only if the key does not exist. 1 or 0.
    SetNx { key: String, value: String },
    /// `STRLEN key`: the length of the string in bytes, 0 for a missing key.
    StrLen { key: String },
    /// `MGET key [key ...]`: the string at each key, nil where the key is
    /// missing or holds another type.
    MGet { keys: Vec<String> },
    /// `MSET key value [key value ...]`: set every key, in one write.
    MSet { pairs: Vec<(String, String)> },
    Incr { key: String },
    Decr { key: String },
    IncrBy { key: String, delta: i64 },
    DecrBy { key: String, delta: i64 },
    Append { key: String, value: String },
    /// `GETRANGE key start end`: the bytes `start..=end` of the string,
    /// negative numbers counting from its end; empty for a missing key.
    GetRange { key: String, start: i64, end: i64 },
    
    // List operations
    LPush { key: String, values: Vec<String> },
    RPush { key: String, values: Vec<String> },
    /// `LPOP key [count]`. Without `count`: the head of the list, or nil.
    /// With it: an array of up to `count` items from the head (empty for a
    /// count of 0), or nil if the key does not exist.
    LPop { key: String, count: Option<usize> },
    /// `RPOP key [count]`: like `LPOP`, from the tail; the items come in
    /// the order they are popped, the last item of the list first.
    RPop { key: String, count: Option<usize> },
    LRange { key: String, start: i64, stop: i64 },
    LLen { key: String },
    /// `LINDEX key index`: the item at `index`, from 0 at the head or from
    /// -1 at the tail; nil outside the list.
    LIndex { key: String, index: i64 },
    /// `LTRIM key start stop`: keep only the items `start..=stop`. A list
    /// that keeps none is deleted.
    LTrim { key: String, start: i64, stop: i64 },
    
    // Set operations
    SAdd { key: String, members: Vec<String> },
    SRem { key: String, members: Vec<String> },
    SMembers { key: String },
    SIsMember { key: String, member: String },
    SCard { key: String },
    /// `SSCAN key cursor [COUNT n]`: the next members after the cursor, in
    /// ascending order. See [`crate::scan`].
    SScan { key: String, cursor: String, count: Option<usize>, pattern: Option<String> },
    
    // Hash operations
    HSet { key: String, field: String, value: String },
    /// `HSET key field value field value [...]`: set several fields in one
    /// write. The reply is the number of fields that were new. The parsers
    /// produce `HSet` for one pair and this for more.
    HSetMany { key: String, pairs: Vec<(String, String)> },
    HGet { key: String, field: String },
    /// `HMGET key field [field ...]`: the value of each field, or nil.
    HMGet { key: String, fields: Vec<String> },
    /// `HLEN key`: the number of fields.
    HLen { key: String },
    HDel { key: String, fields: Vec<String> },
    HGetAll { key: String },
    HExists { key: String, field: String },
    /// `HINCRBY key field increment`: add to the integer in a field, which
    /// counts as 0 if it does not exist. The reply is the new value.
    HIncrBy { key: String, field: String, delta: i64 },
    /// `HKEYS key`: every field, in ascending order.
    HKeys { key: String },
    /// `HVALS key`: every value, in the order of `HKEYS`.
    HVals { key: String },
    /// `HSCAN key cursor [MATCH pattern] [COUNT n]`: the next fields and
    /// values after the cursor, in ascending field order; with a pattern,
    /// those of them whose field matches. See [`crate::scan`].
    HScan { key: String, cursor: String, count: Option<usize>, pattern: Option<String> },
    
    // Sorted Set operations
    ZAdd { key: String, members: Vec<(f64, String)> },
    ZRem { key: String, members: Vec<String> },
    ZRange { key: String, start: i64, stop: i64, with_scores: bool },
    ZScore { key: String, member: String },
    ZCard { key: String },
    /// `ZINCRBY key increment member`: add to the score of a member, which
    /// counts as 0 if it is not one. The reply is the new score.
    ZIncrBy { key: String, delta: f64, member: String },
    /// `ZREVRANGE key start stop [WITHSCORES]`, and `ZRANGE` with `REV`:
    /// `ZRANGE` counted from the highest score.
    ZRevRange { key: String, start: i64, stop: i64, with_scores: bool },
    /// `ZRANGEBYSCORE key min max [WITHSCORES] [LIMIT offset count]`, and
    /// with `rev` `ZREVRANGEBYSCORE key max min ...`: the members whose
    /// score is in `range`, in ascending order, or with `rev` descending.
    ZRangeByScore { key: String, range: ScoreRange, with_scores: bool, limit: Option<RangeLimit>, rev: bool },
    /// `ZCOUNT key min max`: the number of members whose score is in `range`.
    ZCount { key: String, range: ScoreRange },
    /// `ZRANK key member`: the position of the member in `ZRANGE`, from 0;
    /// nil if it is not a member.
    ZRank { key: String, member: String },
    /// `ZSCAN key cursor [MATCH pattern] [COUNT n]`: the next members and
    /// scores after the cursor, in ascending member order; with a pattern,
    /// those of them whose member matches. See [`crate::scan`].
    ZScan { key: String, cursor: String, count: Option<usize>, pattern: Option<String> },
    
    // JSON operations
    JsonSet { key: String, path: String, value: String },
    JsonGet { key: String, path: String },
    JsonDel { key: String, path: String },
    
    // Stream operations
    XAdd { key: String, id: String, fields: Vec<(String, String)> },
    /// `XRANGE`, answered with one flat array: an ID, its fields and
    /// values, then the next ID. What the line protocol and embedded callers
    /// get.
    XRange { key: String, start: String, end: String, count: Option<usize> },
    /// `XRANGE` as a RESP client gets it, in Redis's shape: an array with
    /// one `[id, [field, value, ...]]` array per entry.
    /// [`Request::from_resp_args`] produces this variant.
    XRangeEntries { key: String, start: String, end: String, count: Option<usize> },
    XLen { key: String },
    /// `XREVRANGE key end start [COUNT n]`: `XRANGE` from the greatest ID
    /// down, answered with one flat array.
    XRevRange { key: String, end: String, start: String, count: Option<usize> },
    /// `XREVRANGE` as a RESP client gets it: one `[id, [field, value,
    /// ...]]` array per entry.
    XRevRangeEntries { key: String, end: String, start: String, count: Option<usize> },
    
    // Key expiry
    /// `EXPIRE`, `PEXPIRE`, `EXPIREAT` or `PEXPIREAT key time [NX | XX |
    /// GT | LT]`: give the key an expiry time. 1 if it was set (a time
    /// that has passed deletes the key), 0 if the key does not exist or a
    /// condition did not hold.
    Expire { key: String, time: ExpireTime, flags: ExpireFlags },
    /// `TTL`, `PTTL`, `EXPIRETIME` or `PEXPIRETIME key`: the time left or
    /// the expiry time; -1 for a key without one, -2 for no key.
    Ttl { key: String, kind: TtlKind },
    /// `PERSIST key`: remove the expiry time. 1 if there was one.
    Persist { key: String },

    // Utility operations
    Type { key: String },
    Del { keys: Vec<String> },
    /// `UNLINK key [key ...]`: `DEL` under Redis's other name for it. Here
    /// the two do the same work at the same time: the executor runs an
    /// `UNLINK` as the `DEL` of the same keys.
    Unlink { keys: Vec<String> },
    Exists { keys: Vec<String> },
    Ping,
    Echo { message: String },
    FlushDb,
    /// `INFO`: every section.
    Info,
    /// `INFO section`: one section (`all`, `default` and `everything` give
    /// every section).
    InfoSection { section: String },
    /// `DBSIZE`: the exact number of keys. Walks every key.
    DbSize,
    /// `SCAN cursor [MATCH pattern] [COUNT n] [TYPE type]`: the keys among
    /// the next `count` after the cursor that match. See
    /// [`crate::keyscan`].
    Scan { cursor: u64, pattern: Option<String>, count: Option<usize>, key_type: Option<crate::keyscan::KeyType> },
    /// `KEYS pattern`: every key that matches. Walks every key that can.
    Keys { pattern: String },
    /// `SLOWLOG GET [count]`, `SLOWLOG LEN` or `SLOWLOG RESET`.
    Slowlog { action: SlowlogAction },
    Backup { name: Option<String> },
    /// Authenticate the connection. Handled by the serve loops, never by the
    /// executor. The password is redacted in `Debug` and `to_string`.
    Auth { username: Option<String>, password: Password },

    // Commands that Redis clients send while setting up a connection.
    /// Close the connection after replying. Closing is done by the serve
    /// loops; the executor only answers.
    Quit,
    /// Protocol handshake. Only version 2 is supported. `auth` is a
    /// username and password to authenticate with first, which is handled
    /// by the serve loops like `AUTH`.
    Hello { version: Option<i64>, auth: Option<(String, Password)> },
    /// Select a database. There is only database 0.
    Select { db: i64 },
    /// `CLIENT <subcommand> ...`. Accepted for compatibility; nothing is stored.
    Client { subcommand: String, args: Vec<String> },
    /// `COMMAND ...`. Answers with an empty command table.
    CommandInfo { args: Vec<String> },

    // Transactions. These belong to a connection: the serve loops handle
    // them (see `crate::session`), and the executor refuses them.
    /// `MULTI`: queue the commands that follow instead of running them.
    Multi,
    /// `EXEC`: run the queued commands as one transaction.
    Exec,
    /// `DISCARD`: drop the queued commands.
    Discard,
    /// `WATCH key [key ...]`: make the next `EXEC` of the connection run
    /// nothing if one of the keys is written before it.
    Watch { keys: Vec<String> },
    /// `UNWATCH`: forget the watched keys.
    Unwatch,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Response {
    Ok,
    String(Option<String>),
    Integer(i64),
    Array(Vec<Response>),
    Null,
    Error(String),
}

impl Response {
    /// Parse a response from a string
    pub fn parse(input: &str) -> Result<Self> {
        let trimmed = input.trim();
        
        if trimmed == "OK" {
            Ok(Response::Ok)
        } else if trimmed == "PONG" {
            Ok(Response::String(Some("PONG".to_string())))
        } else if let Some(msg) = trimmed.strip_prefix("ERROR:") {
            Ok(Response::Error(msg.trim().to_string()))
        } else if let Some(value) = trimmed.strip_prefix("STRING:") {
            let value = value.trim();
            if value == "(nil)" {
                Ok(Response::String(None))
            } else {
                Ok(Response::String(Some(value.to_string())))
            }
        } else if let Some(value) = trimmed.strip_prefix("INTEGER:") {
            let value = value.trim().parse::<i64>()
                .map_err(|_| DiskDBError::Protocol("Invalid integer response".to_string()))?;
            Ok(Response::Integer(value))
        } else if trimmed.starts_with("ARRAY:") {
            // Simple array parsing - in production, use proper RESP parser
            Ok(Response::Array(vec![]))
        } else if trimmed == "(nil)" {
            Ok(Response::Null)
        } else {
            // Try to parse as a simple string response
            Ok(Response::String(Some(trimmed.to_string())))
        }
    }
}

/// The count of `LPOP key count` or `RPOP key count`: an integer that is
/// not negative.
pub(crate) fn parse_pop_count(text: &str) -> Result<usize> {
    parse_integer(text)
        .and_then(|count| usize::try_from(count).ok())
        .ok_or_else(|| DiskDBError::Command(POP_COUNT_OUT_OF_RANGE.to_string()))
}

/// The `COUNT` of `XRANGE`: an integer. As in Redis, a negative count is a
/// count of 0, and the reply is then empty.
pub(crate) fn parse_range_count(text: &str) -> Result<usize> {
    let count = parse_integer(text).ok_or_else(|| DiskDBError::Protocol("Invalid count".to_string()))?;
    Ok(usize::try_from(count.max(0)).unwrap_or(usize::MAX))
}

/// Receives the arguments of a request one at a time, command name first.
/// See [`Request::visit_args`].
pub(crate) trait ArgSink {
    /// False once the sink keeps no more text: the arguments that remain
    /// are then reported to [`ArgSink::skipped`] by their number only, so
    /// that a request with a million values is not walked for a sink that
    /// keeps the first few.
    fn wants_text(&self) -> bool {
        true
    }
    /// An argument that is text already.
    fn text(&mut self, arg: &str);
    /// An argument that is a number.
    fn display(&mut self, arg: &dyn fmt::Display) {
        self.text(&arg.to_string());
    }
    /// `count` further arguments that were not passed.
    fn skipped(&mut self, _count: usize) {}
}

impl ArgSink for Vec<String> {
    fn text(&mut self, arg: &str) {
        self.push(arg.to_string());
    }
}

/// The names of the commands, in lower case, as `INFO commandstats` and the
/// metrics endpoint print them. [`Request::command_id`] indexes this table.
pub(crate) const COMMAND_NAMES: [&str; COMMAND_COUNT] = [
    "get", "set", "setnx", "strlen", "mget", "mset", "incr", "decr", "incrby", "decrby", "append",
    "lpush", "rpush", "lpop", "rpop", "lrange", "llen",
    "sadd", "srem", "smembers", "sismember", "scard", "sscan",
    "hset", "hget", "hmget", "hlen", "hdel", "hgetall", "hexists", "hscan",
    "zadd", "zrem", "zrange", "zscore", "zcard", "zscan",
    "json.set", "json.get", "json.del",
    "xadd", "xrange", "xlen",
    "type", "del", "exists", "dbsize", "ping", "echo", "flushdb", "info", "slowlog", "backup", "auth",
    "quit", "hello", "select", "client", "command",
    "setex", "psetex", "getex", "getdel",
    "expire", "pexpire", "expireat", "pexpireat", "ttl", "pttl", "expiretime", "pexpiretime", "persist",
    "multi", "exec", "discard", "watch", "unwatch",
    "scan", "keys",
    "getrange", "lindex", "ltrim", "hincrby", "hkeys", "hvals",
    "zincrby", "zrevrange", "zrangebyscore", "zrevrangebyscore", "zcount", "zrank",
    "xrevrange", "unlink",
];

/// The number of commands in [`COMMAND_NAMES`].
pub(crate) const COMMAND_COUNT: usize = 93;

/// The index of `exec` in [`COMMAND_NAMES`].
pub(crate) const EXEC_COMMAND_ID: usize = 73;

impl Request {
    /// The request as an argument vector, command name first, as a RESP
    /// client sends it. Contains the password of an `AUTH` or `HELLO`
    /// request: never log it.
    pub(crate) fn wire_args(&self) -> Vec<String> {
        self.args(true)
    }

    /// The request as a command line, for display. The password of an `AUTH`
    /// or `HELLO` request is replaced by `<redacted>`.
    pub fn to_string(&self) -> String {
        self.args(false).join(" ")
    }

    fn args(&self, reveal_password: bool) -> Vec<String> {
        let mut args = Vec::new();
        self.visit_args(reveal_password, &mut args);
        args
    }

    /// The command's name in lower case: `get`, `json.set`.
    pub fn command_name(&self) -> &'static str {
        COMMAND_NAMES[self.command_id()]
    }

    /// The index of the command in [`COMMAND_NAMES`]. Requests that are
    /// forms of one command (`SET` with and without options, the two reply
    /// shapes of `XRANGE`) share one.
    pub(crate) fn command_id(&self) -> usize {
        match self {
            Request::Get { .. } => 0,
            Request::Set { .. } | Request::SetWith { .. } => 1,
            Request::SetNx { .. } => 2,
            Request::StrLen { .. } => 3,
            Request::MGet { .. } => 4,
            Request::MSet { .. } => 5,
            Request::Incr { .. } => 6,
            Request::Decr { .. } => 7,
            Request::IncrBy { .. } => 8,
            Request::DecrBy { .. } => 9,
            Request::Append { .. } => 10,
            Request::LPush { .. } => 11,
            Request::RPush { .. } => 12,
            Request::LPop { .. } => 13,
            Request::RPop { .. } => 14,
            Request::LRange { .. } => 15,
            Request::LLen { .. } => 16,
            Request::SAdd { .. } => 17,
            Request::SRem { .. } => 18,
            Request::SMembers { .. } => 19,
            Request::SIsMember { .. } => 20,
            Request::SCard { .. } => 21,
            Request::SScan { .. } => 22,
            Request::HSet { .. } | Request::HSetMany { .. } => 23,
            Request::HGet { .. } => 24,
            Request::HMGet { .. } => 25,
            Request::HLen { .. } => 26,
            Request::HDel { .. } => 27,
            Request::HGetAll { .. } => 28,
            Request::HExists { .. } => 29,
            Request::HScan { .. } => 30,
            Request::ZAdd { .. } => 31,
            Request::ZRem { .. } => 32,
            Request::ZRange { .. } => 33,
            Request::ZScore { .. } => 34,
            Request::ZCard { .. } => 35,
            Request::ZScan { .. } => 36,
            Request::JsonSet { .. } => 37,
            Request::JsonGet { .. } => 38,
            Request::JsonDel { .. } => 39,
            Request::XAdd { .. } => 40,
            Request::XRange { .. } | Request::XRangeEntries { .. } => 41,
            Request::XLen { .. } => 42,
            Request::Type { .. } => 43,
            Request::Del { .. } => 44,
            Request::Exists { .. } => 45,
            Request::DbSize => 46,
            Request::Ping => 47,
            Request::Echo { .. } => 48,
            Request::FlushDb => 49,
            Request::Info | Request::InfoSection { .. } => 50,
            Request::Slowlog { .. } => 51,
            Request::Backup { .. } => 52,
            Request::Auth { .. } => 53,
            Request::Quit => 54,
            Request::Hello { .. } => 55,
            Request::Select { .. } => 56,
            Request::Client { .. } => 57,
            Request::CommandInfo { .. } => 58,
            Request::SetEx { time, .. } => match time.unit {
                TimeUnit::Seconds => 59,
                TimeUnit::Milliseconds => 60,
            },
            Request::GetEx { .. } => 61,
            Request::GetDel { .. } => 62,
            Request::Expire { time, .. } => match (time.unit, time.absolute) {
                (TimeUnit::Seconds, false) => 63,
                (TimeUnit::Milliseconds, false) => 64,
                (TimeUnit::Seconds, true) => 65,
                (TimeUnit::Milliseconds, true) => 66,
            },
            Request::Ttl { kind, .. } => match kind {
                TtlKind::Ttl => 67,
                TtlKind::PTtl => 68,
                TtlKind::ExpireTime => 69,
                TtlKind::PExpireTime => 70,
            },
            Request::Persist { .. } => 71,
            Request::Multi => 72,
            Request::Exec => EXEC_COMMAND_ID,
            Request::Discard => 74,
            Request::Watch { .. } => 75,
            Request::Unwatch => 76,
            Request::Scan { .. } => 77,
            Request::Keys { .. } => 78,
            Request::GetRange { .. } => 79,
            Request::LIndex { .. } => 80,
            Request::LTrim { .. } => 81,
            Request::HIncrBy { .. } => 82,
            Request::HKeys { .. } => 83,
            Request::HVals { .. } => 84,
            Request::ZIncrBy { .. } => 85,
            Request::ZRevRange { .. } => 86,
            Request::ZRangeByScore { rev: false, .. } => 87,
            Request::ZRangeByScore { rev: true, .. } => 88,
            Request::ZCount { .. } => 89,
            Request::ZRank { .. } => 90,
            Request::XRevRange { .. } | Request::XRevRangeEntries { .. } => 91,
            Request::Unlink { .. } => 92,
        }
    }

    /// Pass the arguments of the request to `sink`, command name first, as
    /// a client would write them. Nothing is allocated here; what the sink
    /// does with an argument is its own business. With `reveal_password`
    /// false the password of an `AUTH` or `HELLO` request is replaced by
    /// `<redacted>`.
    pub(crate) fn visit_args(&self, reveal_password: bool, sink: &mut dyn ArgSink) {
        fn put(sink: &mut dyn ArgSink, args: &[&str]) {
            for arg in args {
                sink.text(arg);
            }
        }
        fn all(sink: &mut dyn ArgSink, args: &[String]) {
            for (index, arg) in args.iter().enumerate() {
                if !sink.wants_text() {
                    return sink.skipped(args.len() - index);
                }
                sink.text(arg);
            }
        }
        fn pairs(sink: &mut dyn ArgSink, pairs: &[(String, String)]) {
            for (index, (first, second)) in pairs.iter().enumerate() {
                if !sink.wants_text() {
                    return sink.skipped((pairs.len() - index) * 2);
                }
                sink.text(first);
                sink.text(second);
            }
        }
        fn counted(sink: &mut dyn ArgSink, count: &Option<usize>) {
            if let Some(count) = count {
                sink.text("COUNT");
                sink.display(count);
            }
        }
        let secret = |password: &Password, sink: &mut dyn ArgSink| {
            sink.text(if reveal_password { password.expose() } else { "<redacted>" });
        };
        match self {
            Request::Get { key } => put(sink, &["GET", key]),
            Request::Set { key, value } => put(sink, &["SET", key, value]),
            Request::SetWith { key, value, condition, get, expiry } => {
                put(sink, &["SET", key, value]);
                match expiry {
                    SetExpiry::Clear => {}
                    SetExpiry::Keep => sink.text("KEEPTTL"),
                    SetExpiry::At(time) => {
                        sink.text(time.option_name());
                        sink.display(&time.value);
                    }
                }
                match condition {
                    Some(SetCondition::IfAbsent) => sink.text("NX"),
                    Some(SetCondition::IfExists) => sink.text("XX"),
                    None => {}
                }
                if *get {
                    sink.text("GET");
                }
            }
            Request::SetNx { key, value } => put(sink, &["SETNX", key, value]),
            Request::SetEx { key, value, time } => {
                put(sink, &[if time.unit == TimeUnit::Seconds { "SETEX" } else { "PSETEX" }, key]);
                sink.display(&time.value);
                sink.text(value);
            }
            Request::GetEx { key, expiry } => {
                put(sink, &["GETEX", key]);
                match expiry {
                    None => {}
                    Some(GetExpiry::Persist) => sink.text("PERSIST"),
                    Some(GetExpiry::At(time)) => {
                        sink.text(time.option_name());
                        sink.display(&time.value);
                    }
                }
            }
            Request::GetDel { key } => put(sink, &["GETDEL", key]),
            Request::Expire { key, time, flags } => {
                sink.text(&time.expire_command().to_ascii_uppercase());
                sink.text(key);
                sink.display(&time.value);
                for (set, name) in [(flags.nx, "NX"), (flags.xx, "XX"), (flags.gt, "GT"), (flags.lt, "LT")] {
                    if set {
                        sink.text(name);
                    }
                }
            }
            Request::Ttl { key, kind } => put(sink, &[kind.command(), key]),
            Request::Persist { key } => put(sink, &["PERSIST", key]),
            Request::StrLen { key } => put(sink, &["STRLEN", key]),
            Request::MGet { keys } => {
                sink.text("MGET");
                all(sink, keys);
            }
            Request::MSet { pairs: key_values } => {
                sink.text("MSET");
                pairs(sink, key_values);
            }
            Request::Del { keys } => {
                sink.text("DEL");
                all(sink, keys);
            }
            Request::Exists { keys } => {
                sink.text("EXISTS");
                all(sink, keys);
            }
            Request::Type { key } => put(sink, &["TYPE", key]),
            Request::Incr { key } => put(sink, &["INCR", key]),
            Request::Decr { key } => put(sink, &["DECR", key]),
            Request::IncrBy { key, delta } => {
                put(sink, &["INCRBY", key]);
                sink.display(delta);
            }
            Request::DecrBy { key, delta } => {
                put(sink, &["DECRBY", key]);
                sink.display(delta);
            }
            Request::Append { key, value } => put(sink, &["APPEND", key, value]),
            Request::LPush { key, values } => {
                put(sink, &["LPUSH", key]);
                all(sink, values);
            }
            Request::RPush { key, values } => {
                put(sink, &["RPUSH", key]);
                all(sink, values);
            }
            Request::LPop { key, count } => {
                put(sink, &["LPOP", key]);
                if let Some(count) = count {
                    sink.display(count);
                }
            }
            Request::RPop { key, count } => {
                put(sink, &["RPOP", key]);
                if let Some(count) = count {
                    sink.display(count);
                }
            }
            Request::LRange { key, start, stop } => {
                put(sink, &["LRANGE", key]);
                sink.display(start);
                sink.display(stop);
            }
            Request::LLen { key } => put(sink, &["LLEN", key]),
            Request::SAdd { key, members } => {
                put(sink, &["SADD", key]);
                all(sink, members);
            }
            Request::SRem { key, members } => {
                put(sink, &["SREM", key]);
                all(sink, members);
            }
            Request::SMembers { key } => put(sink, &["SMEMBERS", key]),
            Request::SIsMember { key, member } => put(sink, &["SISMEMBER", key, member]),
            Request::SCard { key } => put(sink, &["SCARD", key]),
            Request::HSet { key, field, value } => put(sink, &["HSET", key, field, value]),
            Request::HSetMany { key, pairs: field_values } => {
                put(sink, &["HSET", key]);
                pairs(sink, field_values);
            }
            Request::HGet { key, field } => put(sink, &["HGET", key, field]),
            Request::HMGet { key, fields } => {
                put(sink, &["HMGET", key]);
                all(sink, fields);
            }
            Request::HLen { key } => put(sink, &["HLEN", key]),
            Request::HDel { key, fields } => {
                put(sink, &["HDEL", key]);
                all(sink, fields);
            }
            Request::HGetAll { key } => put(sink, &["HGETALL", key]),
            Request::HExists { key, field } => put(sink, &["HEXISTS", key, field]),
            Request::ZAdd { key, members } => {
                put(sink, &["ZADD", key]);
                for (index, (score, member)) in members.iter().enumerate() {
                    if !sink.wants_text() {
                        sink.skipped((members.len() - index) * 2);
                        break;
                    }
                    sink.display(score);
                    sink.text(member);
                }
            }
            Request::ZRem { key, members } => {
                put(sink, &["ZREM", key]);
                all(sink, members);
            }
            Request::ZScore { key, member } => put(sink, &["ZSCORE", key, member]),
            Request::ZRange { key, start, stop, with_scores } => {
                put(sink, &["ZRANGE", key]);
                sink.display(start);
                sink.display(stop);
                if *with_scores {
                    sink.text("WITHSCORES");
                }
            }
            Request::ZCard { key } => put(sink, &["ZCARD", key]),
            Request::HScan { key, cursor, count, pattern }
            | Request::SScan { key, cursor, count, pattern }
            | Request::ZScan { key, cursor, count, pattern } => {
                let name = match self {
                    Request::HScan { .. } => "HSCAN",
                    Request::SScan { .. } => "SSCAN",
                    _ => "ZSCAN",
                };
                put(sink, &[name, key, cursor]);
                if let Some(pattern) = pattern {
                    put(sink, &["MATCH", pattern]);
                }
                counted(sink, count);
            }
            Request::JsonSet { key, path, value } => put(sink, &["JSON.SET", key, path, value]),
            Request::JsonGet { key, path } => put(sink, &["JSON.GET", key, path]),
            Request::JsonDel { key, path } => put(sink, &["JSON.DEL", key, path]),
            Request::XAdd { key, id, fields } => {
                put(sink, &["XADD", key, id]);
                pairs(sink, fields);
            }
            Request::XRange { key, start, end, count } | Request::XRangeEntries { key, start, end, count } => {
                put(sink, &["XRANGE", key, start, end]);
                counted(sink, count);
            }
            Request::XLen { key } => put(sink, &["XLEN", key]),
            Request::Ping => sink.text("PING"),
            Request::Echo { message } => put(sink, &["ECHO", message]),
            Request::FlushDb => sink.text("FLUSHDB"),
            Request::Info => sink.text("INFO"),
            Request::InfoSection { section } => put(sink, &["INFO", section]),
            Request::DbSize => sink.text("DBSIZE"),
            Request::Slowlog { action } => {
                sink.text("SLOWLOG");
                match action {
                    SlowlogAction::Get { count } => {
                        sink.text("GET");
                        if let Some(count) = count {
                            sink.display(count);
                        }
                    }
                    SlowlogAction::Len => sink.text("LEN"),
                    SlowlogAction::Reset => sink.text("RESET"),
                }
            }
            Request::Backup { name } => {
                sink.text("BACKUP");
                if let Some(name) = name {
                    sink.text(name);
                }
            }
            Request::Auth { username, password } => {
                sink.text("AUTH");
                if let Some(username) = username {
                    sink.text(username);
                }
                secret(password, sink);
            }
            Request::Quit => sink.text("QUIT"),
            Request::Hello { version, auth } => {
                sink.text("HELLO");
                if version.is_some() || auth.is_some() {
                    sink.display(&version.unwrap_or(2));
                }
                if let Some((username, password)) = auth {
                    put(sink, &["AUTH", username]);
                    secret(password, sink);
                }
            }
            Request::Select { db } => {
                sink.text("SELECT");
                sink.display(db);
            }
            Request::Client { subcommand, args } => {
                put(sink, &["CLIENT", subcommand]);
                all(sink, args);
            }
            Request::CommandInfo { args } => {
                sink.text("COMMAND");
                all(sink, args);
            }
            Request::Multi => sink.text("MULTI"),
            Request::Exec => sink.text("EXEC"),
            Request::Discard => sink.text("DISCARD"),
            Request::Watch { keys } => {
                sink.text("WATCH");
                all(sink, keys);
            }
            Request::Unwatch => sink.text("UNWATCH"),
            Request::Scan { cursor, pattern, count, key_type } => {
                sink.text("SCAN");
                sink.display(cursor);
                if let Some(pattern) = pattern {
                    put(sink, &["MATCH", pattern]);
                }
                counted(sink, count);
                if let Some(key_type) = key_type {
                    put(sink, &["TYPE", key_type.name()]);
                }
            }
            Request::Keys { pattern } => put(sink, &["KEYS", pattern]),
            Request::GetRange { key, start, end } => {
                put(sink, &["GETRANGE", key]);
                sink.display(start);
                sink.display(end);
            }
            Request::LIndex { key, index } => {
                put(sink, &["LINDEX", key]);
                sink.display(index);
            }
            Request::LTrim { key, start, stop } => {
                put(sink, &["LTRIM", key]);
                sink.display(start);
                sink.display(stop);
            }
            Request::HIncrBy { key, field, delta } => {
                put(sink, &["HINCRBY", key, field]);
                sink.display(delta);
            }
            Request::HKeys { key } => put(sink, &["HKEYS", key]),
            Request::HVals { key } => put(sink, &["HVALS", key]),
            Request::ZIncrBy { key, delta, member } => {
                put(sink, &["ZINCRBY", key]);
                sink.display(delta);
                sink.text(member);
            }
            Request::ZRevRange { key, start, stop, with_scores } => {
                put(sink, &["ZREVRANGE", key]);
                sink.display(start);
                sink.display(stop);
                if *with_scores {
                    sink.text("WITHSCORES");
                }
            }
            Request::ZRangeByScore { key, range, with_scores, limit, rev } => {
                put(sink, &[if *rev { "ZREVRANGEBYSCORE" } else { "ZRANGEBYSCORE" }, key]);
                let (first, second) = if *rev { (range.max, range.min) } else { (range.min, range.max) };
                sink.display(&first);
                sink.display(&second);
                if *with_scores {
                    sink.text("WITHSCORES");
                }
                if let Some(limit) = limit {
                    sink.text("LIMIT");
                    sink.display(&limit.offset);
                    sink.display(&limit.count);
                }
            }
            Request::ZCount { key, range } => {
                put(sink, &["ZCOUNT", key]);
                sink.display(&range.min);
                sink.display(&range.max);
            }
            Request::ZRank { key, member } => put(sink, &["ZRANK", key, member]),
            Request::XRevRange { key, end, start, count } | Request::XRevRangeEntries { key, end, start, count } => {
                put(sink, &["XREVRANGE", key, end, start]);
                counted(sink, count);
            }
            Request::Unlink { keys } => {
                sink.text("UNLINK");
                all(sink, keys);
            }
        }
    }
}

impl Request {
    pub fn parse(input: &str) -> Result<Self> {
        // Use C parser if feature is enabled
        #[cfg(feature = "c_parser")]
        {
            // The C parser does not know the connection set-up commands.
            let name = input.split_whitespace().next().unwrap_or("");
            const RUST_ONLY: [&str; 39] = [
                "QUIT", "HELLO", "SELECT", "CLIENT", "COMMAND", "SETEX", "PSETEX", "GETEX", "GETDEL", "EXPIRE",
                "PEXPIRE", "EXPIREAT", "PEXPIREAT", "TTL", "PTTL", "EXPIRETIME", "PEXPIRETIME", "PERSIST",
                "MULTI", "EXEC", "DISCARD", "WATCH", "UNWATCH", "SCAN", "KEYS",
                "GETRANGE", "LINDEX", "LTRIM", "HINCRBY", "HKEYS", "HVALS", "ZINCRBY", "ZREVRANGE", "ZRANGEBYSCORE",
                "ZREVRANGEBYSCORE", "ZCOUNT", "ZRANK", "XREVRANGE", "UNLINK",
            ];
            // `ZRANGE ... REV` is the Rust parser's too: the C parser knows
            // the `WITHSCORES` option only.
            let reversed = name.eq_ignore_ascii_case("ZRANGE")
                && input.split_whitespace().skip(4).any(|option| option.eq_ignore_ascii_case("REV"));
            if reversed || RUST_ONLY.iter().any(|known| name.eq_ignore_ascii_case(known)) {
                return Self::parse_rust(input);
            }
            return crate::ffi::parser::parse_request_fast(input);
        }
        
        // Fall back to Rust parser
        #[cfg(not(feature = "c_parser"))]
        {
            Self::parse_rust(input)
        }
    }
    
    /// Parse a line-protocol request: split it on whitespace and hand the
    /// arguments to [`Request::from_args`].
    ///
    /// The value of `SET`, `SETNX`, `APPEND`, `ECHO` and `JSON.SET` is the
    /// rest of the line, re-joined with single spaces. A line therefore has
    /// no room for the options of `SET` (`NX`, `XX`, `GET`): they would be
    /// part of the value. They are available over RESP.
    pub fn parse_rust(input: &str) -> Result<Self> {
        let parts: Vec<&str> = input.split_whitespace().collect();
        let Some(name) = parts.first() else {
            return Err(DiskDBError::Protocol("Empty command".to_string()));
        };

        let name = name.to_uppercase();
        // How many leading tokens stay separate arguments.
        let separate = match name.as_str() {
            "SET" | "SETNX" | "APPEND" => 2,
            "ECHO" => 1,
            "JSON.SET" | "SETEX" | "PSETEX" => 3,
            // The line protocol has always ignored what follows PING.
            "PING" => return Ok(Request::Ping),
            _ => usize::MAX,
        };
        let mut args: Vec<String> = parts.iter().take(separate).map(|part| part.to_string()).collect();
        if parts.len() > separate {
            args.push(parts[separate..].join(" "));
        }
        Self::from_args(args)
    }

    /// Decode the arguments of a RESP request. Every argument must be valid
    /// UTF-8, because values are stored as text.
    pub fn from_resp_args(args: Vec<Vec<u8>>) -> Result<Self> {
        let mut parts = Vec::with_capacity(args.len());
        for (index, arg) in args.into_iter().enumerate() {
            parts.push(String::from_utf8(arg).map_err(|_| {
                DiskDBError::Command(format!(
                    "ERR argument {} is not valid UTF-8: DiskDB stores text, not arbitrary bytes",
                    index
                ))
            })?);
        }
        let name: String = parts.first().map(|name| name.chars().take(64).collect()).unwrap_or_default();
        let request = Self::from_args(parts).map_err(|e| match e {
            DiskDBError::InvalidCommand(_) => DiskDBError::Command(format!("ERR unknown command '{}'", name)),
            other => other,
        })?;
        Ok(match request {
            // A RESP client gets the entries in Redis's nested shape.
            Request::XRange { key, start, end, count } => Request::XRangeEntries { key, start, end, count },
            Request::XRevRange { key, end, start, count } => Request::XRevRangeEntries { key, end, start, count },
            other => other,
        })
    }

    /// Build a request from its arguments, command name first. Both
    /// protocols end up here. The command name is case-insensitive; every
    /// other argument is taken exactly as given, so it may be empty or
    /// contain spaces and line breaks.
    pub fn from_args(mut parts: Vec<String>) -> Result<Self> {
        fn take(parts: &mut [String], index: usize) -> String {
            std::mem::take(&mut parts[index])
        }
        /// The argument at `index`, which must be the last one.
        fn last(parts: &mut [String], index: usize, command: &str) -> Result<String> {
            if parts.len() != index + 1 {
                return Err(DiskDBError::Protocol(format!(
                    "{} takes exactly {} argument{}; options are not supported",
                    command,
                    index,
                    if index == 1 { "" } else { "s" }
                )));
            }
            Ok(take(parts, index))
        }

        if parts.is_empty() {
            return Err(DiskDBError::Protocol("Empty command".to_string()));
        }
        
        match parts[0].to_uppercase().as_str() {
            // String operations
            "GET" => {
                if parts.len() != 2 {
                    return Err(DiskDBError::Protocol("GET requires exactly one argument".to_string()));
                }
                Ok(Request::Get { key: take(&mut parts, 1) })
            }
            "SET" => {
                if parts.len() < 3 {
                    return Err(DiskDBError::Protocol("SET requires at least two arguments".to_string()));
                }
                if parts.len() == 3 {
                    return Ok(Request::Set { key: take(&mut parts, 1), value: take(&mut parts, 2) });
                }
                // Options. Only a RESP request gets here with any: the
                // value of a line is the rest of the line. As in Redis, the
                // syntax of all of them is checked before the value of any.
                let mut condition = None;
                let mut get = false;
                let mut keep = false;
                let mut time: Option<(String, Option<String>)> = None;
                let mut next = 3;
                while next < parts.len() {
                    let option = parts[next].to_ascii_uppercase();
                    next += 1;
                    let wanted = match option.as_str() {
                        "NX" => SetCondition::IfAbsent,
                        "XX" => SetCondition::IfExists,
                        "GET" => {
                            get = true;
                            continue;
                        }
                        "KEEPTTL" => {
                            keep = true;
                            continue;
                        }
                        "EX" | "PX" | "EXAT" | "PXAT" => {
                            if time.as_ref().is_some_and(|(chosen, _)| *chosen != option) {
                                return Err(syntax_error());
                            }
                            time = Some((option, parts.get(next).cloned()));
                            next += 1;
                            continue;
                        }
                        _ => return Err(syntax_error()),
                    };
                    if condition.is_some_and(|chosen| chosen != wanted) {
                        return Err(syntax_error());
                    }
                    condition = Some(wanted);
                }
                let expiry = match (time, keep) {
                    (Some(_), true) => return Err(syntax_error()),
                    (Some((option, value)), false) => {
                        let time = option_time(&option, value.as_ref())?;
                        if !time.is_positive_and_in_range() {
                            return Err(invalid_expire_time("set"));
                        }
                        SetExpiry::At(time)
                    }
                    (None, true) => SetExpiry::Keep,
                    (None, false) => SetExpiry::Clear,
                };
                Ok(Request::SetWith { key: take(&mut parts, 1), value: take(&mut parts, 2), condition, get, expiry })
            }
            name @ ("SETEX" | "PSETEX") => {
                if parts.len() != 4 {
                    return Err(wrong_arity(name));
                }
                let value = parse_integer(&parts[2])
                    .ok_or_else(|| DiskDBError::Command(NOT_AN_INTEGER_ARGUMENT.to_string()))?;
                let time = if name == "SETEX" { ExpireTime::seconds(value) } else { ExpireTime::millis(value) };
                if !time.is_positive_and_in_range() {
                    return Err(invalid_expire_time(&name.to_ascii_lowercase()));
                }
                Ok(Request::SetEx { key: take(&mut parts, 1), value: take(&mut parts, 3), time })
            }
            "GETEX" => {
                if parts.len() < 2 {
                    return Err(wrong_arity("getex"));
                }
                let expiry = match parts.get(2).map(|option| option.to_ascii_uppercase()).as_deref() {
                    None => None,
                    Some("PERSIST") if parts.len() == 3 => Some(GetExpiry::Persist),
                    Some(option @ ("EX" | "PX" | "EXAT" | "PXAT")) if parts.len() <= 4 => {
                        let time = option_time(option, parts.get(3))?;
                        if !time.is_positive_and_in_range() {
                            return Err(invalid_expire_time("getex"));
                        }
                        Some(GetExpiry::At(time))
                    }
                    Some(_) => return Err(syntax_error()),
                };
                Ok(Request::GetEx { key: take(&mut parts, 1), expiry })
            }
            "GETDEL" => {
                if parts.len() != 2 {
                    return Err(wrong_arity("getdel"));
                }
                Ok(Request::GetDel { key: take(&mut parts, 1) })
            }
            name @ ("EXPIRE" | "PEXPIRE" | "EXPIREAT" | "PEXPIREAT") => {
                if parts.len() < 3 {
                    return Err(wrong_arity(name));
                }
                let mut flags = ExpireFlags::NONE;
                for option in &parts[3..] {
                    match option.to_ascii_uppercase().as_str() {
                        "NX" => flags.nx = true,
                        "XX" => flags.xx = true,
                        "GT" => flags.gt = true,
                        "LT" => flags.lt = true,
                        _ => return Err(DiskDBError::Command(format!("ERR Unsupported option {}", option))),
                    }
                }
                if flags.nx && (flags.xx || flags.gt || flags.lt) {
                    return Err(DiskDBError::Command(
                        "ERR NX and XX, GT or LT options at the same time are not compatible".to_string(),
                    ));
                }
                if flags.gt && flags.lt {
                    return Err(DiskDBError::Command(
                        "ERR GT and LT options at the same time are not compatible".to_string(),
                    ));
                }
                let value = parse_integer(&parts[2])
                    .ok_or_else(|| DiskDBError::Command(NOT_AN_INTEGER_ARGUMENT.to_string()))?;
                let time = match name {
                    "EXPIRE" => ExpireTime::seconds(value),
                    "PEXPIRE" => ExpireTime::millis(value),
                    "EXPIREAT" => ExpireTime::at_seconds(value),
                    _ => ExpireTime::at_millis(value),
                };
                Ok(Request::Expire { key: take(&mut parts, 1), time, flags })
            }
            name @ ("TTL" | "PTTL" | "EXPIRETIME" | "PEXPIRETIME") => {
                if parts.len() != 2 {
                    return Err(wrong_arity(name));
                }
                let kind = match name {
                    "TTL" => TtlKind::Ttl,
                    "PTTL" => TtlKind::PTtl,
                    "EXPIRETIME" => TtlKind::ExpireTime,
                    _ => TtlKind::PExpireTime,
                };
                Ok(Request::Ttl { key: take(&mut parts, 1), kind })
            }
            "PERSIST" => {
                if parts.len() != 2 {
                    return Err(wrong_arity("persist"));
                }
                Ok(Request::Persist { key: take(&mut parts, 1) })
            }
            "SETNX" => {
                if parts.len() < 3 {
                    return Err(DiskDBError::Protocol("SETNX requires exactly two arguments".to_string()));
                }
                let value = last(&mut parts, 2, "SETNX")?;
                Ok(Request::SetNx { key: take(&mut parts, 1), value })
            }
            "STRLEN" => {
                if parts.len() != 2 {
                    return Err(DiskDBError::Protocol("STRLEN requires exactly one argument".to_string()));
                }
                Ok(Request::StrLen { key: take(&mut parts, 1) })
            }
            "MGET" => {
                if parts.len() < 2 {
                    return Err(DiskDBError::Protocol("MGET requires at least one key".to_string()));
                }
                Ok(Request::MGet { keys: parts.drain(1..).collect() })
            }
            "MSET" => {
                if parts.len() < 3 || !(parts.len() - 1).is_multiple_of(2) {
                    return Err(DiskDBError::Protocol("MSET requires key/value pairs".to_string()));
                }
                let mut pairs = Vec::with_capacity((parts.len() - 1) / 2);
                let mut rest = parts.drain(1..);
                while let (Some(key), Some(value)) = (rest.next(), rest.next()) {
                    pairs.push((key, value));
                }
                Ok(Request::MSet { pairs })
            }
            "INCR" => {
                if parts.len() != 2 {
                    return Err(DiskDBError::Protocol("INCR requires exactly one argument".to_string()));
                }
                Ok(Request::Incr { key: take(&mut parts, 1) })
            }
            "DECR" => {
                if parts.len() != 2 {
                    return Err(DiskDBError::Protocol("DECR requires exactly one argument".to_string()));
                }
                Ok(Request::Decr { key: take(&mut parts, 1) })
            }
            "INCRBY" => {
                if parts.len() != 3 {
                    return Err(DiskDBError::Protocol("INCRBY requires exactly two arguments".to_string()));
                }
                let delta = parse_integer(&parts[2])
                    .ok_or_else(|| DiskDBError::Protocol("Invalid integer".to_string()))?;
                Ok(Request::IncrBy { key: take(&mut parts, 1), delta })
            }
            "DECRBY" => {
                if parts.len() != 3 {
                    return Err(DiskDBError::Protocol("DECRBY requires exactly two arguments".to_string()));
                }
                let delta = parse_integer(&parts[2])
                    .ok_or_else(|| DiskDBError::Protocol("Invalid integer".to_string()))?;
                Ok(Request::DecrBy { key: take(&mut parts, 1), delta })
            }
            "APPEND" => {
                if parts.len() < 3 {
                    return Err(DiskDBError::Protocol("APPEND requires at least two arguments".to_string()));
                }
                let value = last(&mut parts, 2, "APPEND")?;
                Ok(Request::Append { key: take(&mut parts, 1), value })
            }
            
            // List operations
            "LPUSH" => {
                if parts.len() < 3 {
                    return Err(DiskDBError::Protocol("LPUSH requires at least two arguments".to_string()));
                }
                Ok(Request::LPush {
                    key: take(&mut parts, 1),
                    values: parts.drain(2..).collect(),
                })
            }
            "RPUSH" => {
                if parts.len() < 3 {
                    return Err(DiskDBError::Protocol("RPUSH requires at least two arguments".to_string()));
                }
                Ok(Request::RPush {
                    key: take(&mut parts, 1),
                    values: parts.drain(2..).collect(),
                })
            }
            name @ ("LPOP" | "RPOP") => {
                if parts.len() != 2 && parts.len() != 3 {
                    return Err(DiskDBError::Protocol(format!("{} requires a key and an optional count", name)));
                }
                let count = match parts.get(2) {
                    None => None,
                    Some(count) => Some(parse_pop_count(count)?),
                };
                let key = take(&mut parts, 1);
                Ok(if name == "LPOP" { Request::LPop { key, count } } else { Request::RPop { key, count } })
            }
            "LRANGE" => {
                if parts.len() != 4 {
                    return Err(DiskDBError::Protocol("LRANGE requires exactly three arguments".to_string()));
                }
                let start = parse_integer(&parts[2])
                    .ok_or_else(|| DiskDBError::Protocol("Invalid start index".to_string()))?;
                let stop = parse_integer(&parts[3])
                    .ok_or_else(|| DiskDBError::Protocol("Invalid stop index".to_string()))?;
                Ok(Request::LRange { 
                    key: take(&mut parts, 1), 
                    start, 
                    stop 
                })
            }
            "LLEN" => {
                if parts.len() != 2 {
                    return Err(DiskDBError::Protocol("LLEN requires exactly one argument".to_string()));
                }
                Ok(Request::LLen { key: take(&mut parts, 1) })
            }
            
            // Set operations
            "SADD" => {
                if parts.len() < 3 {
                    return Err(DiskDBError::Protocol("SADD requires at least two arguments".to_string()));
                }
                Ok(Request::SAdd {
                    key: take(&mut parts, 1),
                    members: parts.drain(2..).collect(),
                })
            }
            "SREM" => {
                if parts.len() < 3 {
                    return Err(DiskDBError::Protocol("SREM requires at least two arguments".to_string()));
                }
                Ok(Request::SRem {
                    key: take(&mut parts, 1),
                    members: parts.drain(2..).collect(),
                })
            }
            "SMEMBERS" => {
                if parts.len() != 2 {
                    return Err(DiskDBError::Protocol("SMEMBERS requires exactly one argument".to_string()));
                }
                Ok(Request::SMembers { key: take(&mut parts, 1) })
            }
            "SISMEMBER" => {
                if parts.len() != 3 {
                    return Err(DiskDBError::Protocol("SISMEMBER requires exactly two arguments".to_string()));
                }
                Ok(Request::SIsMember {
                    key: take(&mut parts, 1),
                    member: take(&mut parts, 2),
                })
            }
            "SCARD" => {
                if parts.len() != 2 {
                    return Err(DiskDBError::Protocol("SCARD requires exactly one argument".to_string()));
                }
                Ok(Request::SCard { key: take(&mut parts, 1) })
            }
            
            // Hash operations
            "HSET" => {
                if parts.len() < 4 || !(parts.len() - 2).is_multiple_of(2) {
                    return Err(DiskDBError::Protocol("HSET requires a key and field/value pairs".to_string()));
                }
                if parts.len() == 4 {
                    return Ok(Request::HSet {
                        key: take(&mut parts, 1),
                        field: take(&mut parts, 2),
                        value: take(&mut parts, 3),
                    });
                }
                let key = take(&mut parts, 1);
                let mut pairs = Vec::with_capacity((parts.len() - 2) / 2);
                let mut rest = parts.drain(2..);
                while let (Some(field), Some(value)) = (rest.next(), rest.next()) {
                    pairs.push((field, value));
                }
                Ok(Request::HSetMany { key, pairs })
            }
            "HMGET" => {
                if parts.len() < 3 {
                    return Err(DiskDBError::Protocol("HMGET requires a key and at least one field".to_string()));
                }
                Ok(Request::HMGet { key: take(&mut parts, 1), fields: parts.drain(2..).collect() })
            }
            "HLEN" => {
                if parts.len() != 2 {
                    return Err(DiskDBError::Protocol("HLEN requires exactly one argument".to_string()));
                }
                Ok(Request::HLen { key: take(&mut parts, 1) })
            }
            "HGET" => {
                if parts.len() != 3 {
                    return Err(DiskDBError::Protocol("HGET requires exactly two arguments".to_string()));
                }
                Ok(Request::HGet {
                    key: take(&mut parts, 1),
                    field: take(&mut parts, 2),
                })
            }
            "HDEL" => {
                if parts.len() < 3 {
                    return Err(DiskDBError::Protocol("HDEL requires at least two arguments".to_string()));
                }
                Ok(Request::HDel {
                    key: take(&mut parts, 1),
                    fields: parts.drain(2..).collect(),
                })
            }
            "HGETALL" => {
                if parts.len() != 2 {
                    return Err(DiskDBError::Protocol("HGETALL requires exactly one argument".to_string()));
                }
                Ok(Request::HGetAll { key: take(&mut parts, 1) })
            }
            "HEXISTS" => {
                if parts.len() != 3 {
                    return Err(DiskDBError::Protocol("HEXISTS requires exactly two arguments".to_string()));
                }
                Ok(Request::HExists {
                    key: take(&mut parts, 1),
                    field: take(&mut parts, 2),
                })
            }
            
            // Sorted Set operations
            "ZADD" => {
                if parts.len() < 4 || !(parts.len() - 2).is_multiple_of(2) {
                    return Err(DiskDBError::Protocol("ZADD requires key and score/member pairs".to_string()));
                }
                let mut members = Vec::new();
                for i in (2..parts.len()).step_by(2) {
                    let score = parse_score(&parts[i])?
                        .ok_or_else(|| DiskDBError::Protocol("Invalid score".to_string()))?;
                    let member = take(&mut parts, i + 1);
                    members.push((score, member));
                }
                Ok(Request::ZAdd {
                    key: take(&mut parts, 1),
                    members,
                })
            }
            "ZREM" => {
                if parts.len() < 3 {
                    return Err(DiskDBError::Protocol("ZREM requires at least two arguments".to_string()));
                }
                Ok(Request::ZRem {
                    key: take(&mut parts, 1),
                    members: parts.drain(2..).collect(),
                })
            }
            "ZRANGE" => {
                if parts.len() < 4 || parts.len() > 6 {
                    return Err(DiskDBError::Protocol("ZRANGE requires 3-5 arguments".to_string()));
                }
                let start = parse_integer(&parts[2])
                    .ok_or_else(|| DiskDBError::Protocol("Invalid start index".to_string()))?;
                let stop = parse_integer(&parts[3])
                    .ok_or_else(|| DiskDBError::Protocol("Invalid stop index".to_string()))?;
                let (mut with_scores, mut rev) = (false, false);
                for option in &parts[4..] {
                    if option.eq_ignore_ascii_case("WITHSCORES") {
                        with_scores = true;
                    } else if option.eq_ignore_ascii_case("REV") {
                        rev = true;
                    } else {
                        return Err(DiskDBError::Protocol(
                            "ZRANGE only accepts the WITHSCORES and REV options".to_string(),
                        ));
                    }
                }
                let key = take(&mut parts, 1);
                Ok(if rev {
                    Request::ZRevRange { key, start, stop, with_scores }
                } else {
                    Request::ZRange { key, start, stop, with_scores }
                })
            }
            "ZREVRANGE" => {
                if parts.len() < 4 || parts.len() > 5 {
                    return Err(wrong_arity("zrevrange"));
                }
                let integer = |text: &String| {
                    parse_integer(text).ok_or_else(|| DiskDBError::Command(NOT_AN_INTEGER_ARGUMENT.to_string()))
                };
                let (start, stop) = (integer(&parts[2])?, integer(&parts[3])?);
                let with_scores = match parts.get(4) {
                    None => false,
                    Some(option) if option.eq_ignore_ascii_case("WITHSCORES") => true,
                    Some(_) => return Err(syntax_error()),
                };
                Ok(Request::ZRevRange { key: take(&mut parts, 1), start, stop, with_scores })
            }
            name @ ("ZRANGEBYSCORE" | "ZREVRANGEBYSCORE") => {
                if parts.len() < 4 {
                    return Err(wrong_arity(name));
                }
                let rev = name == "ZREVRANGEBYSCORE";
                let bound = |text: &String| {
                    ScoreBound::parse(text).ok_or_else(|| DiskDBError::Command(NOT_A_SCORE_BOUND.to_string()))
                };
                let (first, second) = (bound(&parts[2])?, bound(&parts[3])?);
                let range = if rev { ScoreRange { min: second, max: first } } else { ScoreRange { min: first, max: second } };
                let mut with_scores = false;
                let mut limit = None;
                let mut next = 4;
                while next < parts.len() {
                    if parts[next].eq_ignore_ascii_case("WITHSCORES") {
                        with_scores = true;
                        next += 1;
                    } else if parts[next].eq_ignore_ascii_case("LIMIT") && next + 2 < parts.len() {
                        let integer = |text: &String| {
                            parse_integer(text).ok_or_else(|| DiskDBError::Command(NOT_AN_INTEGER_ARGUMENT.to_string()))
                        };
                        limit = Some(RangeLimit { offset: integer(&parts[next + 1])?, count: integer(&parts[next + 2])? });
                        next += 3;
                    } else {
                        return Err(syntax_error());
                    }
                }
                Ok(Request::ZRangeByScore { key: take(&mut parts, 1), range, with_scores, limit, rev })
            }
            "ZCOUNT" => {
                if parts.len() != 4 {
                    return Err(wrong_arity("zcount"));
                }
                let bound = |text: &String| {
                    ScoreBound::parse(text).ok_or_else(|| DiskDBError::Command(NOT_A_SCORE_BOUND.to_string()))
                };
                let range = ScoreRange { min: bound(&parts[2])?, max: bound(&parts[3])? };
                Ok(Request::ZCount { key: take(&mut parts, 1), range })
            }
            "ZRANK" => {
                if parts.len() != 3 {
                    return Err(wrong_arity("zrank"));
                }
                Ok(Request::ZRank { key: take(&mut parts, 1), member: take(&mut parts, 2) })
            }
            "ZINCRBY" => {
                if parts.len() != 4 {
                    return Err(wrong_arity("zincrby"));
                }
                let delta = match parse_score(&parts[2]) {
                    Ok(Some(delta)) => delta,
                    _ => return Err(DiskDBError::Command(crate::data_types::NOT_A_FLOAT.to_string())),
                };
                Ok(Request::ZIncrBy { key: take(&mut parts, 1), delta, member: take(&mut parts, 3) })
            }
            "HINCRBY" => {
                if parts.len() != 4 {
                    return Err(wrong_arity("hincrby"));
                }
                let delta = parse_integer(&parts[3])
                    .ok_or_else(|| DiskDBError::Command(NOT_AN_INTEGER_ARGUMENT.to_string()))?;
                Ok(Request::HIncrBy { key: take(&mut parts, 1), field: take(&mut parts, 2), delta })
            }
            name @ ("HKEYS" | "HVALS") => {
                if parts.len() != 2 {
                    return Err(wrong_arity(name));
                }
                let key = take(&mut parts, 1);
                Ok(if name == "HKEYS" { Request::HKeys { key } } else { Request::HVals { key } })
            }
            "GETRANGE" => {
                if parts.len() != 4 {
                    return Err(wrong_arity("getrange"));
                }
                let integer = |text: &String| {
                    parse_integer(text).ok_or_else(|| DiskDBError::Command(NOT_AN_INTEGER_ARGUMENT.to_string()))
                };
                let (start, end) = (integer(&parts[2])?, integer(&parts[3])?);
                Ok(Request::GetRange { key: take(&mut parts, 1), start, end })
            }
            "LINDEX" => {
                if parts.len() != 3 {
                    return Err(wrong_arity("lindex"));
                }
                let index = parse_integer(&parts[2])
                    .ok_or_else(|| DiskDBError::Command(NOT_AN_INTEGER_ARGUMENT.to_string()))?;
                Ok(Request::LIndex { key: take(&mut parts, 1), index })
            }
            "LTRIM" => {
                if parts.len() != 4 {
                    return Err(wrong_arity("ltrim"));
                }
                let integer = |text: &String| {
                    parse_integer(text).ok_or_else(|| DiskDBError::Command(NOT_AN_INTEGER_ARGUMENT.to_string()))
                };
                let (start, stop) = (integer(&parts[2])?, integer(&parts[3])?);
                Ok(Request::LTrim { key: take(&mut parts, 1), start, stop })
            }
            "XREVRANGE" => {
                let count = match parts.len() {
                    4 => None,
                    6 if parts[4].eq_ignore_ascii_case("COUNT") => Some(parse_range_count(&parts[5])?),
                    4..=6 => return Err(syntax_error()),
                    _ => return Err(wrong_arity("xrevrange")),
                };
                Ok(Request::XRevRange {
                    key: take(&mut parts, 1),
                    end: take(&mut parts, 2),
                    start: take(&mut parts, 3),
                    count,
                })
            }
            "UNLINK" => {
                if parts.len() < 2 {
                    return Err(wrong_arity("unlink"));
                }
                Ok(Request::Unlink { keys: parts.drain(1..).collect() })
            }
            "ZSCORE" => {
                if parts.len() != 3 {
                    return Err(DiskDBError::Protocol("ZSCORE requires exactly two arguments".to_string()));
                }
                Ok(Request::ZScore {
                    key: take(&mut parts, 1),
                    member: take(&mut parts, 2),
                })
            }
            "ZCARD" => {
                if parts.len() != 2 {
                    return Err(DiskDBError::Protocol("ZCARD requires exactly one argument".to_string()));
                }
                Ok(Request::ZCard { key: take(&mut parts, 1) })
            }
            
            // Cursor commands: `<name> key cursor [MATCH pattern] [COUNT n]`.
            // The cursor and the count are checked here, so a bad one is a
            // protocol error; the executor checks them again for requests
            // built directly.
            name @ ("HSCAN" | "SSCAN" | "ZSCAN") => {
                use crate::scan;
                if parts.len() < 3 {
                    return Err(DiskDBError::Protocol(format!(
                        "{} requires a key, a cursor and optionally MATCH pattern and COUNT n",
                        name
                    )));
                }
                let mut count = None;
                let mut pattern = None;
                let mut next = 3;
                while next < parts.len() {
                    if parts[next].eq_ignore_ascii_case("MATCH") {
                        if next + 1 >= parts.len() {
                            return Err(DiskDBError::Protocol(format!("{} MATCH requires a pattern", name)));
                        }
                        pattern = Some(take(&mut parts, next + 1));
                        next += 2;
                        continue;
                    }
                    if !parts[next].eq_ignore_ascii_case("COUNT") {
                        return Err(DiskDBError::Protocol(scan::unsupported_option(name, &parts[next])));
                    }
                    let Some(value) = parts.get(next + 1) else {
                        return Err(DiskDBError::Protocol(format!("{} COUNT requires a number", name)));
                    };
                    count = Some(parse_integer(value)
                        .and_then(|count| usize::try_from(count).ok())
                        .ok_or_else(|| DiskDBError::Protocol(scan::INVALID_COUNT.to_string()))?);
                    next += 2;
                }
                scan::arguments(&parts[2], count).map_err(|message| DiskDBError::Protocol(message.to_string()))?;
                let key = take(&mut parts, 1);
                let cursor = take(&mut parts, 2);
                Ok(match name {
                    "HSCAN" => Request::HScan { key, cursor, count, pattern },
                    "SSCAN" => Request::SScan { key, cursor, count, pattern },
                    _ => Request::ZScan { key, cursor, count, pattern },
                })
            }

            // JSON operations
            "JSON.SET" => {
                if parts.len() < 4 {
                    return Err(DiskDBError::Protocol("JSON.SET requires at least three arguments".to_string()));
                }
                let value = last(&mut parts, 3, "JSON.SET")?;
                Ok(Request::JsonSet {
                    key: take(&mut parts, 1),
                    path: take(&mut parts, 2),
                    value,
                })
            }
            "JSON.GET" => {
                if parts.len() != 3 {
                    return Err(DiskDBError::Protocol("JSON.GET requires exactly two arguments".to_string()));
                }
                Ok(Request::JsonGet {
                    key: take(&mut parts, 1),
                    path: take(&mut parts, 2),
                })
            }
            "JSON.DEL" => {
                if parts.len() != 3 {
                    return Err(DiskDBError::Protocol("JSON.DEL requires exactly two arguments".to_string()));
                }
                Ok(Request::JsonDel {
                    key: take(&mut parts, 1),
                    path: take(&mut parts, 2),
                })
            }
            
            // Stream operations
            "XADD" => {
                if parts.len() < 5 || !(parts.len() - 3).is_multiple_of(2) {
                    return Err(DiskDBError::Protocol("XADD requires key, id, and field/value pairs".to_string()));
                }
                let id = take(&mut parts, 2);
                let mut fields = Vec::new();
                for i in (3..parts.len()).step_by(2) {
                    if i + 1 < parts.len() {
                        fields.push((take(&mut parts, i), take(&mut parts, i + 1)));
                    }
                }
                Ok(Request::XAdd {
                    key: take(&mut parts, 1),
                    id,
                    fields,
                })
            }
            "XRANGE" => {
                let count = match parts.len() {
                    4 => None,
                    6 if parts[4].eq_ignore_ascii_case("COUNT") => {
                        Some(parse_range_count(&parts[5])?)
                    }
                    _ => return Err(DiskDBError::Protocol("XRANGE requires key, start, end and an optional COUNT n".to_string())),
                };

                Ok(Request::XRange {
                    key: take(&mut parts, 1),
                    start: take(&mut parts, 2),
                    end: take(&mut parts, 3),
                    count,
                })
            }
            "XLEN" => {
                if parts.len() != 2 {
                    return Err(DiskDBError::Protocol("XLEN requires exactly one argument".to_string()));
                }
                Ok(Request::XLen { key: take(&mut parts, 1) })
            }
            
            // Utility operations
            "TYPE" => {
                if parts.len() != 2 {
                    return Err(DiskDBError::Protocol("TYPE requires exactly one argument".to_string()));
                }
                Ok(Request::Type { key: take(&mut parts, 1) })
            }
            "DEL" => {
                if parts.len() < 2 {
                    return Err(DiskDBError::Protocol("DEL requires at least one argument".to_string()));
                }
                Ok(Request::Del {
                    keys: parts.drain(1..).collect(),
                })
            }
            "EXISTS" => {
                if parts.len() < 2 {
                    return Err(DiskDBError::Protocol("EXISTS requires at least one argument".to_string()));
                }
                Ok(Request::Exists {
                    keys: parts.drain(1..).collect(),
                })
            }
            "PING" => match parts.len() {
                1 => Ok(Request::Ping),
                // PING with a message echoes it.
                2 => Ok(Request::Echo { message: take(&mut parts, 1) }),
                _ => Err(DiskDBError::Protocol("PING takes at most one argument".to_string())),
            },
            "ECHO" => {
                if parts.len() < 2 {
                    return Err(DiskDBError::Protocol("ECHO requires a message".to_string()));
                }
                Ok(Request::Echo { message: last(&mut parts, 1, "ECHO")? })
            }
            "FLUSHDB" => Ok(Request::FlushDb),
            "INFO" => match parts.len() {
                1 => Ok(Request::Info),
                2 => Ok(Request::InfoSection { section: take(&mut parts, 1) }),
                _ => Err(DiskDBError::Protocol("INFO takes at most one section".to_string())),
            },
            "DBSIZE" => {
                if parts.len() != 1 {
                    return Err(DiskDBError::Protocol("DBSIZE takes no arguments".to_string()));
                }
                Ok(Request::DbSize)
            }
            "SLOWLOG" => {
                let subcommand = parts.get(1).map(|name| name.to_ascii_uppercase());
                let action = match (subcommand.as_deref(), parts.len()) {
                    // As in Redis, the ten newest unless a count is given.
                    (Some("GET"), 2) => SlowlogAction::Get { count: Some(10) },
                    // As in Redis, a negative count means every entry.
                    (Some("GET"), 3) => match parse_integer(&parts[2]) {
                        Some(count) if count < 0 => SlowlogAction::Get { count: None },
                        Some(count) => SlowlogAction::Get { count: Some(usize::try_from(count).unwrap_or(usize::MAX)) },
                        None => return Err(DiskDBError::Protocol("Invalid count".to_string())),
                    },
                    (Some("LEN"), 2) => SlowlogAction::Len,
                    (Some("RESET"), 2) => SlowlogAction::Reset,
                    _ => {
                        return Err(DiskDBError::Protocol(
                            "SLOWLOG requires GET [count], LEN or RESET".to_string(),
                        ))
                    }
                };
                Ok(Request::Slowlog { action })
            }
            "BACKUP" => {
                if parts.len() > 2 {
                    return Err(DiskDBError::Protocol("BACKUP takes at most one argument".to_string()));
                }
                Ok(Request::Backup { name: parts.get(1).map(|s| s.to_string()) })
            }
            "AUTH" => match parts.len() {
                2 => Ok(Request::Auth { username: None, password: Password::new(take(&mut parts, 1)) }),
                3 => Ok(Request::Auth {
                    username: Some(take(&mut parts, 1)),
                    password: Password::new(take(&mut parts, 2)),
                }),
                _ => Err(DiskDBError::Protocol(
                    "AUTH requires a password, or a username and a password".to_string(),
                )),
            },

            // Connection set-up commands
            "QUIT" => Ok(Request::Quit),
            "HELLO" => {
                let version = match parts.get(1) {
                    None => None,
                    Some(version) => Some(parse_integer(version).ok_or_else(|| {
                        DiskDBError::Protocol("HELLO protocol version is not an integer".to_string())
                    })?),
                };
                let mut auth = None;
                let mut next = 2;
                while next < parts.len() {
                    let option = parts[next].to_ascii_uppercase();
                    match option.as_str() {
                        "AUTH" if next + 2 < parts.len() => {
                            auth = Some((take(&mut parts, next + 1), Password::new(take(&mut parts, next + 2))));
                            next += 3;
                        }
                        // The name is accepted and not stored.
                        "SETNAME" if next + 1 < parts.len() => next += 2,
                        _ => return Err(DiskDBError::Protocol("Syntax error in HELLO".to_string())),
                    }
                }
                Ok(Request::Hello { version, auth })
            }
            "SELECT" => {
                if parts.len() != 2 {
                    return Err(DiskDBError::Protocol("SELECT requires exactly one argument".to_string()));
                }
                let db = parse_integer(&parts[1])
                    .ok_or_else(|| DiskDBError::Protocol("Invalid DB index".to_string()))?;
                Ok(Request::Select { db })
            }
            "CLIENT" => {
                if parts.len() < 2 {
                    return Err(DiskDBError::Protocol("CLIENT requires a subcommand".to_string()));
                }
                Ok(Request::Client {
                    subcommand: parts[1].to_ascii_uppercase(),
                    args: parts.drain(2..).collect(),
                })
            }
            "COMMAND" => Ok(Request::CommandInfo { args: parts.drain(1..).collect() }),

            // Key enumeration. See `crate::keyscan`.
            "SCAN" => {
                use crate::keyscan;
                if parts.len() < 2 {
                    return Err(wrong_arity("scan"));
                }
                let cursor = keyscan::parse_cursor(&parts[1])
                    .ok_or_else(|| DiskDBError::Command(keyscan::INVALID_CURSOR.to_string()))?;
                let (mut pattern, mut count, mut key_type) = (None, None, None);
                let mut next = 2;
                // As in Redis, an option given twice has its last value.
                while next < parts.len() {
                    let option = parts[next].to_ascii_uppercase();
                    if next + 1 >= parts.len() {
                        return Err(syntax_error());
                    }
                    match option.as_str() {
                        "MATCH" => pattern = Some(take(&mut parts, next + 1)),
                        "COUNT" => {
                            let wanted = parse_integer(&parts[next + 1])
                                .ok_or_else(|| DiskDBError::Command(NOT_AN_INTEGER_ARGUMENT.to_string()))?;
                            if wanted < 1 {
                                return Err(syntax_error());
                            }
                            count = Some(usize::try_from(wanted).unwrap_or(usize::MAX));
                        }
                        "TYPE" => {
                            let name = &parts[next + 1];
                            key_type = Some(
                                keyscan::KeyType::from_name(name)
                                    .ok_or_else(|| DiskDBError::Command(keyscan::unknown_type(name)))?,
                            );
                        }
                        _ => return Err(syntax_error()),
                    }
                    next += 2;
                }
                Ok(Request::Scan { cursor, pattern, count, key_type })
            }
            "KEYS" => {
                if parts.len() != 2 {
                    return Err(wrong_arity("keys"));
                }
                Ok(Request::Keys { pattern: take(&mut parts, 1) })
            }

            // Transactions
            "MULTI" | "EXEC" | "DISCARD" | "UNWATCH" => {
                if parts.len() != 1 {
                    return Err(wrong_arity(&parts[0]));
                }
                Ok(match parts[0].to_ascii_uppercase().as_str() {
                    "MULTI" => Request::Multi,
                    "EXEC" => Request::Exec,
                    "DISCARD" => Request::Discard,
                    _ => Request::Unwatch,
                })
            }
            "WATCH" => {
                if parts.len() < 2 {
                    return Err(wrong_arity("watch"));
                }
                Ok(Request::Watch { keys: parts.drain(1..).collect() })
            }

            cmd => Err(DiskDBError::InvalidCommand(cmd.to_string())),
        }
    }
}

impl fmt::Display for Response {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Response::Ok => writeln!(f, "OK"),
            Response::String(Some(val)) => writeln!(f, "{}", val),
            Response::String(None) => writeln!(f, "(nil)"),
            Response::Integer(val) => writeln!(f, "{}", val),
            Response::Array(arr) => {
                if arr.is_empty() {
                    writeln!(f, "(empty array)")
                } else {
                    // Every item already ends with a newline of its own.
                    for item in arr {
                        write!(f, "{}", item)?;
                    }
                    Ok(())
                }
            }
            Response::Null => writeln!(f, "(nil)"),
            Response::Error(msg) => writeln!(f, "ERROR: {}", msg),
        }
    }
}