//! Connection URLs.
//!
//! ```text
//! diskdb://[[user]:password@]host[:port][/0]     plain TCP
//! diskdbs://[[user]:password@]host[:port][/0]    TLS
//! unix:///absolute/path/to/socket                Unix socket
//! ```
//!
//! `redis://` and `rediss://` are accepted as other spellings of the first
//! two. The password may be percent-encoded. The only username DiskDB knows
//! is `default`, and the only database is `0`.

use std::fmt;
use std::path::PathBuf;

/// The default TCP port of a DiskDB server.
pub const DEFAULT_PORT: u16 = 6380;

/// Where a URL points.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UrlTarget {
    Tcp { host: String, port: u16 },
    Unix(PathBuf),
}

/// A parsed connection URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedUrl {
    pub target: UrlTarget,
    pub tls: bool,
    pub password: Option<String>,
}

/// Why a URL was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UrlError(pub String);

impl fmt::Display for UrlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid URL: {}", self.0)
    }
}

impl std::error::Error for UrlError {}

fn err<T>(message: impl Into<String>) -> Result<T, UrlError> {
    Err(UrlError(message.into()))
}

fn percent_decode(text: &str) -> Result<String, UrlError> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let pair = bytes
                .get(i + 1..i + 3)
                .and_then(|p| std::str::from_utf8(p).ok())
                .and_then(|p| u8::from_str_radix(p, 16).ok());
            match pair {
                Some(byte) => out.push(byte),
                None => return err("a '%' must be followed by two hexadecimal digits"),
            }
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).or_else(|_| err("percent-encoded text is not valid UTF-8"))
}

/// Parse a connection URL.
pub fn parse_url(url: &str) -> Result<ParsedUrl, UrlError> {
    let Some((scheme, rest)) = url.split_once("://") else {
        return err(
            "expected diskdb://host:port, diskdbs://host:port (TLS) or unix:///path/to/socket",
        );
    };
    let tls = match scheme.to_ascii_lowercase().as_str() {
        "diskdb" | "redis" => false,
        "diskdbs" | "rediss" => true,
        "unix" => {
            if !rest.starts_with('/') {
                return err("a unix URL needs an absolute path: unix:///path/to/socket");
            }
            let path = rest.split(['?', '#']).next().unwrap_or(rest);
            return Ok(ParsedUrl {
                target: UrlTarget::Unix(PathBuf::from(percent_decode(path)?)),
                tls: false,
                password: None,
            });
        }
        other => {
            return err(format!(
                "unknown scheme '{other}': use diskdb://, diskdbs:// (TLS) or unix://"
            ))
        }
    };

    let rest = rest.split(['?', '#']).next().unwrap_or(rest);
    let (authority, path) = match rest.find('/') {
        Some(slash) => (&rest[..slash], &rest[slash + 1..]),
        None => (rest, ""),
    };
    if !(path.is_empty() || path == "0") {
        return err(format!(
            "database '{path}' does not exist: DiskDB has one database, 0"
        ));
    }

    let (userinfo, hostport) = match authority.rfind('@') {
        Some(at) => (Some(&authority[..at]), &authority[at + 1..]),
        None => (None, authority),
    };
    let password = match userinfo {
        None => None,
        Some(info) => {
            let (user, password) = match info.split_once(':') {
                Some((user, password)) => (user, password),
                None => ("", info),
            };
            let user = percent_decode(user)?;
            if !(user.is_empty() || user == "default") {
                return err(format!(
                    "unknown user '{user}': DiskDB has one user, 'default'"
                ));
            }
            let password = percent_decode(password)?;
            (!password.is_empty()).then_some(password)
        }
    };

    let (host, port_text) = if let Some(bracketed) = hostport.strip_prefix('[') {
        let Some((host, after)) = bracketed.split_once(']') else {
            return err("an IPv6 address must be closed with ']'");
        };
        match after.strip_prefix(':') {
            Some(port) => (host, Some(port)),
            None if after.is_empty() => (host, None),
            None => return err("unexpected text after the IPv6 address"),
        }
    } else {
        match hostport.rsplit_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (hostport, None),
        }
    };
    let host = if host.is_empty() { "127.0.0.1" } else { host };
    let port = match port_text {
        None | Some("") => DEFAULT_PORT,
        Some(text) => match text.parse::<u16>() {
            Ok(port) if port != 0 => port,
            _ => return err(format!("'{text}' is not a port number from 1 to 65535")),
        },
    };

    Ok(ParsedUrl {
        target: UrlTarget::Tcp {
            host: host.to_string(),
            port,
        },
        tls,
        password,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tcp(host: &str, port: u16) -> UrlTarget {
        UrlTarget::Tcp {
            host: host.into(),
            port,
        }
    }

    #[test]
    fn parses_plain_urls() {
        let url = parse_url("diskdb://db.example:7000").unwrap();
        assert_eq!(url.target, tcp("db.example", 7000));
        assert!(!url.tls);
        assert_eq!(url.password, None);

        assert_eq!(
            parse_url("diskdb://localhost").unwrap().target,
            tcp("localhost", 6380)
        );
        assert_eq!(
            parse_url("diskdb://").unwrap().target,
            tcp("127.0.0.1", 6380)
        );
        assert_eq!(
            parse_url("diskdb://:7001").unwrap().target,
            tcp("127.0.0.1", 7001)
        );
        assert_eq!(parse_url("DiskDB://h:1/0").unwrap().target, tcp("h", 1));
        assert_eq!(parse_url("redis://h").unwrap().target, tcp("h", 6380));
    }

    #[test]
    fn parses_tls_urls() {
        assert!(parse_url("diskdbs://h:6390").unwrap().tls);
        assert!(parse_url("rediss://h").unwrap().tls);
    }

    #[test]
    fn parses_passwords() {
        assert_eq!(
            parse_url("diskdb://:s3cret@h:1")
                .unwrap()
                .password
                .as_deref(),
            Some("s3cret")
        );
        assert_eq!(
            parse_url("diskdb://default:pw@h")
                .unwrap()
                .password
                .as_deref(),
            Some("pw")
        );
        assert_eq!(
            parse_url("diskdb://pw@h").unwrap().password.as_deref(),
            Some("pw")
        );
        assert_eq!(
            parse_url("diskdb://:p%40ss%3Aw%2Frd@h")
                .unwrap()
                .password
                .as_deref(),
            Some("p@ss:w/rd")
        );
        // An '@' in the password: the last '@' separates the host.
        let url = parse_url("diskdb://:a@b@h:9").unwrap();
        assert_eq!(
            (url.password.as_deref(), url.target),
            (Some("a@b"), tcp("h", 9))
        );
        assert_eq!(parse_url("diskdb://:@h").unwrap().password, None);
    }

    #[test]
    fn parses_ipv6() {
        assert_eq!(
            parse_url("diskdb://[::1]:7000").unwrap().target,
            tcp("::1", 7000)
        );
        assert_eq!(
            parse_url("diskdb://[::1]").unwrap().target,
            tcp("::1", 6380)
        );
    }

    #[test]
    fn parses_unix_urls() {
        let url = parse_url("unix:///run/diskdb/diskdb.sock").unwrap();
        assert_eq!(
            url.target,
            UrlTarget::Unix("/run/diskdb/diskdb.sock".into())
        );
        assert!(!url.tls);
        assert_eq!(
            parse_url("unix:///tmp/my%20dir/s.sock").unwrap().target,
            UrlTarget::Unix("/tmp/my dir/s.sock".into())
        );
    }

    #[test]
    fn refuses_what_it_cannot_honour() {
        for bad in [
            "localhost:6380",
            "http://h:1",
            "diskdb://h:port",
            "diskdb://h:0",
            "diskdb://h:70000",
            "diskdb://h/1",
            "diskdb://alice:pw@h",
            "diskdb://:%zz@h",
            "diskdb://[::1",
            "diskdb://[::1]x",
            "unix://relative/path",
        ] {
            assert!(parse_url(bad).is_err(), "{bad} should be refused");
        }
    }
}
