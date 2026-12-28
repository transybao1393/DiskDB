//! Which commands the viewer may send.
//!
//! Every command passes through [`check`] immediately before it is written
//! to the socket. Two closed lists exist: commands that only read, which
//! are always allowed, and the few commands that change data, which are
//! allowed only while editing has been switched on. Anything on neither
//! list is refused whatever the switch says, so a mistake elsewhere in the
//! back end (or a compromised web view) cannot make the viewer send
//! `FLUSHDB`, `BACKUP`, `SLOWLOG RESET` or anything else it was never meant
//! to send.

use crate::error::{ErrorKind, Result, ViewerError};

/// Commands that never change data or server state.
const READ_COMMANDS: &[&str] = &[
    "PING",
    "INFO",
    "DBSIZE",
    "SCAN",
    "TYPE",
    "EXISTS",
    "TTL",
    "PTTL",
    "GET",
    "STRLEN",
    "HGET",
    "HLEN",
    "HSCAN",
    "LRANGE",
    "LLEN",
    "SCARD",
    "SSCAN",
    "ZRANGE",
    "ZCARD",
    "XRANGE",
    "XREVRANGE",
    "XLEN",
    "JSON.GET",
];

/// `SLOWLOG` reads with these subcommands; `SLOWLOG RESET` clears the log
/// and is on neither list.
const SLOWLOG_READ_SUBCOMMANDS: &[&str] = &["GET", "LEN"];

/// Commands that change data: allowed only while editing is on.
const WRITE_COMMANDS: &[&str] = &["DEL", "EXPIRE", "PERSIST", "SET", "HSET", "HDEL"];

/// What kind of command a request is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Class {
    Read,
    Write,
}

/// Classifies a command, or `None` when the viewer never sends it.
pub fn classify<A: AsRef<[u8]>>(args: &[A]) -> Option<Class> {
    let name = std::str::from_utf8(args.first()?.as_ref()).ok()?.to_ascii_uppercase();
    if name == "SLOWLOG" {
        let sub = std::str::from_utf8(args.get(1)?.as_ref()).ok()?.to_ascii_uppercase();
        return SLOWLOG_READ_SUBCOMMANDS.contains(&sub.as_str()).then_some(Class::Read);
    }
    if READ_COMMANDS.contains(&name.as_str()) {
        Some(Class::Read)
    } else if WRITE_COMMANDS.contains(&name.as_str()) {
        Some(Class::Write)
    } else {
        None
    }
}

/// Refuses a command that is not allowed in the current mode.
pub fn check<A: AsRef<[u8]>>(args: &[A], editing: bool) -> Result<Class> {
    let shown = args
        .first()
        .map(|a| String::from_utf8_lossy(a.as_ref()).to_ascii_uppercase())
        .unwrap_or_default();
    match classify(args) {
        Some(Class::Read) => Ok(Class::Read),
        Some(Class::Write) if editing => Ok(Class::Write),
        Some(Class::Write) => Err(ViewerError::new(
            ErrorKind::ReadOnly,
            format!("{shown} changes data and the viewer is read-only. Turn on editing to allow it."),
        )),
        None => Err(ViewerError::new(
            ErrorKind::ReadOnly,
            format!("The viewer does not send the command '{shown}'."),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cmd(s: &str) -> Vec<Vec<u8>> {
        s.split(' ').map(|p| p.as_bytes().to_vec()).collect()
    }

    #[test]
    fn reads_are_allowed_in_both_modes() {
        for c in [
            "PING", "INFO server", "DBSIZE", "SCAN 0 MATCH * COUNT 10", "TYPE k", "EXISTS k",
            "TTL k", "PTTL k", "GET k", "STRLEN k", "HGET k f", "HLEN k", "HSCAN k 0 COUNT 5",
            "LRANGE k 0 9", "LLEN k", "SCARD k", "SSCAN k 0", "ZRANGE k 0 9 WITHSCORES",
            "ZCARD k", "XRANGE k - + COUNT 5", "XREVRANGE k + - COUNT 5", "XLEN k",
            "JSON.GET k $", "SLOWLOG GET 10", "SLOWLOG LEN", "get k", "slowlog get", "json.get k $",
        ] {
            assert_eq!(check(&cmd(c), false).unwrap(), Class::Read, "{c}");
            assert_eq!(check(&cmd(c), true).unwrap(), Class::Read, "{c}");
        }
    }

    #[test]
    fn writes_need_editing() {
        for c in ["DEL k", "EXPIRE k 10", "PERSIST k", "SET k v", "HSET k f v", "HDEL k f", "del k", "hSet k f v"] {
            let e = check(&cmd(c), false).unwrap_err();
            assert_eq!(e.kind, ErrorKind::ReadOnly, "{c}");
            assert_eq!(check(&cmd(c), true).unwrap(), Class::Write, "{c}");
        }
    }

    #[test]
    fn everything_else_is_refused_even_when_editing() {
        for c in [
            "FLUSHDB", "FLUSHALL", "BACKUP", "BACKUP x", "SLOWLOG RESET", "SLOWLOG", "SLOWLOG HELP",
            "CONFIG SET a b", "SHUTDOWN", "EVAL x 0", "KEYS *", "LPUSH k v", "RPUSH k v", "SADD k v",
            "ZADD k 1 v", "XADD k * f v", "JSON.SET k $ 1", "JSON.DEL k", "MSET a b", "APPEND k v",
            "INCR k", "GETDEL k", "GETEX k EX 1", "LPOP k", "RPOP k", "SREM k v", "ZREM k v",
            "MULTI", "EXEC", "WATCH k", "RENAME a b", "PEXPIRE k 1", "EXPIREAT k 1", "AUTH x",
            "HELLO 3", "SELECT 1", "QUIT", "CLIENT KILL", "DEBUG SLEEP 1", "MONITOR", "SUBSCRIBE c",
            "ZRANGESTORE d s 0 1", "SORT k STORE d", "HGETALL k", "SMEMBERS k", "",
        ] {
            for editing in [false, true] {
                let e = check(&cmd(c), editing).unwrap_err();
                assert_eq!(e.kind, ErrorKind::ReadOnly, "{c} editing={editing}");
            }
        }
        let empty: Vec<Vec<u8>> = Vec::new();
        assert!(check(&empty, true).is_err());
        // A name that is not UTF-8 is refused, not guessed at.
        assert!(check(&[vec![0xff, 0xfe]], true).is_err());
    }

    #[test]
    fn the_command_name_is_matched_whole() {
        for c in ["GETX k", "GE", " GET k", "GET\0 k", "SETRANGE k 0 v", "DELX k"] {
            assert!(check(&cmd(c), true).is_err(), "{c}");
        }
    }
}
