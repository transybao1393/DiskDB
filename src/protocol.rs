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

#[derive(Debug, Clone)]
pub enum Request {
    // String operations
    Get { key: String },
    Set { key: String, value: String },
    Incr { key: String },
    Decr { key: String },
    IncrBy { key: String, delta: i64 },
    DecrBy { key: String, delta: i64 },
    Append { key: String, value: String },
    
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
    
    // Set operations
    SAdd { key: String, members: Vec<String> },
    SRem { key: String, members: Vec<String> },
    SMembers { key: String },
    SIsMember { key: String, member: String },
    SCard { key: String },
    /// `SSCAN key cursor [COUNT n]`: the next members after the cursor, in
    /// ascending order. See [`crate::scan`].
    SScan { key: String, cursor: String, count: Option<usize> },
    
    // Hash operations
    HSet { key: String, field: String, value: String },
    HGet { key: String, field: String },
    HDel { key: String, fields: Vec<String> },
    HGetAll { key: String },
    HExists { key: String, field: String },
    /// `HSCAN key cursor [COUNT n]`: the next fields and values after the
    /// cursor, in ascending field order. See [`crate::scan`].
    HScan { key: String, cursor: String, count: Option<usize> },
    
    // Sorted Set operations
    ZAdd { key: String, members: Vec<(f64, String)> },
    ZRem { key: String, members: Vec<String> },
    ZRange { key: String, start: i64, stop: i64, with_scores: bool },
    ZScore { key: String, member: String },
    ZCard { key: String },
    /// `ZSCAN key cursor [COUNT n]`: the next members and scores after the
    /// cursor, in ascending member order. See [`crate::scan`].
    ZScan { key: String, cursor: String, count: Option<usize> },
    
    // JSON operations
    JsonSet { key: String, path: String, value: String },
    JsonGet { key: String, path: String },
    JsonDel { key: String, path: String },
    
    // Stream operations
    XAdd { key: String, id: String, fields: Vec<(String, String)> },
    XRange { key: String, start: String, end: String, count: Option<usize> },
    XLen { key: String },
    
    // Utility operations
    Type { key: String },
    Del { keys: Vec<String> },
    Exists { keys: Vec<String> },
    Ping,
    Echo { message: String },
    FlushDb,
    Info,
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
        let secret = |password: &Password| {
            if reveal_password { password.expose().to_string() } else { "<redacted>".to_string() }
        };
        fn with(head: &[&str], tail: &[String]) -> Vec<String> {
            head.iter().map(|s| s.to_string()).chain(tail.iter().cloned()).collect()
        }
        fn scan_args(name: &str, key: &str, cursor: &str, count: &Option<usize>) -> Vec<String> {
            let mut args = with(&[name, key, cursor], &[]);
            if let Some(count) = count {
                args.push("COUNT".to_string());
                args.push(count.to_string());
            }
            args
        }
        match self {
            Request::Get { key } => with(&["GET", key], &[]),
            Request::Set { key, value } => with(&["SET", key, value], &[]),
            Request::Del { keys } => with(&["DEL"], keys),
            Request::Exists { keys } => with(&["EXISTS"], keys),
            Request::Type { key } => with(&["TYPE", key], &[]),
            Request::Incr { key } => with(&["INCR", key], &[]),
            Request::Decr { key } => with(&["DECR", key], &[]),
            Request::IncrBy { key, delta } => with(&["INCRBY", key, &delta.to_string()], &[]),
            Request::DecrBy { key, delta } => with(&["DECRBY", key, &delta.to_string()], &[]),
            Request::Append { key, value } => with(&["APPEND", key, value], &[]),
            Request::LPush { key, values } => with(&["LPUSH", key], values),
            Request::RPush { key, values } => with(&["RPUSH", key], values),
            Request::LPop { key, count: None } => with(&["LPOP", key], &[]),
            Request::RPop { key, count: None } => with(&["RPOP", key], &[]),
            Request::LPop { key, count: Some(count) } => with(&["LPOP", key, &count.to_string()], &[]),
            Request::RPop { key, count: Some(count) } => with(&["RPOP", key, &count.to_string()], &[]),
            Request::LRange { key, start, stop } => {
                with(&["LRANGE", key, &start.to_string(), &stop.to_string()], &[])
            }
            Request::LLen { key } => with(&["LLEN", key], &[]),
            Request::SAdd { key, members } => with(&["SADD", key], members),
            Request::SRem { key, members } => with(&["SREM", key], members),
            Request::SMembers { key } => with(&["SMEMBERS", key], &[]),
            Request::SIsMember { key, member } => with(&["SISMEMBER", key, member], &[]),
            Request::SCard { key } => with(&["SCARD", key], &[]),
            Request::HSet { key, field, value } => with(&["HSET", key, field, value], &[]),
            Request::HGet { key, field } => with(&["HGET", key, field], &[]),
            Request::HDel { key, fields } => with(&["HDEL", key], fields),
            Request::HGetAll { key } => with(&["HGETALL", key], &[]),
            Request::HExists { key, field } => with(&["HEXISTS", key, field], &[]),
            Request::ZAdd { key, members } => {
                let pairs: Vec<String> = members.iter()
                    .flat_map(|(score, member)| [score.to_string(), member.clone()])
                    .collect();
                with(&["ZADD", key], &pairs)
            }
            Request::ZRem { key, members } => with(&["ZREM", key], members),
            Request::ZScore { key, member } => with(&["ZSCORE", key, member], &[]),
            Request::ZRange { key, start, stop, with_scores } => {
                let mut args = with(&["ZRANGE", key, &start.to_string(), &stop.to_string()], &[]);
                if *with_scores {
                    args.push("WITHSCORES".to_string());
                }
                args
            }
            Request::ZCard { key } => with(&["ZCARD", key], &[]),
            Request::HScan { key, cursor, count } => scan_args("HSCAN", key, cursor, count),
            Request::SScan { key, cursor, count } => scan_args("SSCAN", key, cursor, count),
            Request::ZScan { key, cursor, count } => scan_args("ZSCAN", key, cursor, count),
            Request::JsonSet { key, path, value } => with(&["JSON.SET", key, path, value], &[]),
            Request::JsonGet { key, path } => with(&["JSON.GET", key, path], &[]),
            Request::JsonDel { key, path } => with(&["JSON.DEL", key, path], &[]),
            Request::XAdd { key, id, fields } => {
                let pairs: Vec<String> = fields.iter()
                    .flat_map(|(field, value)| [field.clone(), value.clone()])
                    .collect();
                with(&["XADD", key, id], &pairs)
            }
            Request::XRange { key, start, end, count } => {
                let mut args = with(&["XRANGE", key, start, end], &[]);
                if let Some(count) = count {
                    args.push("COUNT".to_string());
                    args.push(count.to_string());
                }
                args
            }
            Request::XLen { key } => with(&["XLEN", key], &[]),
            Request::Ping => with(&["PING"], &[]),
            Request::Echo { message } => with(&["ECHO", message], &[]),
            Request::FlushDb => with(&["FLUSHDB"], &[]),
            Request::Info => with(&["INFO"], &[]),
            Request::Backup { name: Some(name) } => with(&["BACKUP", name], &[]),
            Request::Backup { name: None } => with(&["BACKUP"], &[]),
            Request::Auth { username: Some(username), password } => with(&["AUTH", username, &secret(password)], &[]),
            Request::Auth { username: None, password } => with(&["AUTH", &secret(password)], &[]),
            Request::Quit => with(&["QUIT"], &[]),
            Request::Hello { version, auth } => {
                let mut args = with(&["HELLO"], &[]);
                if version.is_some() || auth.is_some() {
                    args.push(version.unwrap_or(2).to_string());
                }
                if let Some((username, password)) = auth {
                    args.extend(["AUTH".to_string(), username.clone(), secret(password)]);
                }
                args
            }
            Request::Select { db } => with(&["SELECT", &db.to_string()], &[]),
            Request::Client { subcommand, args } => with(&["CLIENT", subcommand], args),
            Request::CommandInfo { args } => with(&["COMMAND"], args),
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
            if ["QUIT", "HELLO", "SELECT", "CLIENT", "COMMAND"].iter().any(|known| name.eq_ignore_ascii_case(known)) {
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
    /// The value of `SET`, `APPEND`, `ECHO` and `JSON.SET` is the rest of
    /// the line, re-joined with single spaces.
    pub fn parse_rust(input: &str) -> Result<Self> {
        let parts: Vec<&str> = input.split_whitespace().collect();
        let Some(name) = parts.first() else {
            return Err(DiskDBError::Protocol("Empty command".to_string()));
        };

        let name = name.to_uppercase();
        // How many leading tokens stay separate arguments.
        let separate = match name.as_str() {
            "SET" | "APPEND" => 2,
            "ECHO" => 1,
            "JSON.SET" => 3,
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
        Self::from_args(parts).map_err(|e| match e {
            DiskDBError::InvalidCommand(_) => DiskDBError::Command(format!("ERR unknown command '{}'", name)),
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
                let value = last(&mut parts, 2, "SET")?;
                Ok(Request::Set { 
                    key: take(&mut parts, 1), 
                    value 
                })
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
                if parts.len() != 4 {
                    return Err(DiskDBError::Protocol("HSET requires exactly three arguments".to_string()));
                }
                Ok(Request::HSet {
                    key: take(&mut parts, 1),
                    field: take(&mut parts, 2),
                    value: take(&mut parts, 3),
                })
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
                if parts.len() < 4 || parts.len() > 5 {
                    return Err(DiskDBError::Protocol("ZRANGE requires 3-4 arguments".to_string()));
                }
                let start = parse_integer(&parts[2])
                    .ok_or_else(|| DiskDBError::Protocol("Invalid start index".to_string()))?;
                let stop = parse_integer(&parts[3])
                    .ok_or_else(|| DiskDBError::Protocol("Invalid stop index".to_string()))?;
                let with_scores = match parts.get(4) {
                    None => false,
                    Some(opt) if opt.eq_ignore_ascii_case("WITHSCORES") => true,
                    Some(_) => return Err(DiskDBError::Protocol("ZRANGE only accepts the WITHSCORES option".to_string())),
                };
                Ok(Request::ZRange {
                    key: take(&mut parts, 1),
                    start,
                    stop,
                    with_scores,
                })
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
            
            // Cursor commands: `<name> key cursor [COUNT n]`. The cursor and
            // the count are checked here, so a bad one is a protocol error;
            // the executor checks them again for requests built directly.
            name @ ("HSCAN" | "SSCAN" | "ZSCAN") => {
                use crate::scan;
                if parts.len() < 3 {
                    return Err(DiskDBError::Protocol(format!("{} requires a key, a cursor and an optional COUNT n", name)));
                }
                let mut count = None;
                let mut next = 3;
                while next < parts.len() {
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
                    "HSCAN" => Request::HScan { key, cursor, count },
                    "SSCAN" => Request::SScan { key, cursor, count },
                    _ => Request::ZScan { key, cursor, count },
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
            "INFO" => Ok(Request::Info),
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