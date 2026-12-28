//! Printing replies: for people, for scripts (`--raw`) and as JSON.

use crate::resp::Value;
use serde_json::{json, Value as Json};

/// ANSI colours, or none.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Style {
    pub color: bool,
}

impl Style {
    pub const PLAIN: Style = Style { color: false };
    pub const COLOR: Style = Style { color: true };

    fn paint(self, code: &str, text: &str) -> String {
        if self.color {
            format!("\x1b[{code}m{text}\x1b[0m")
        } else {
            text.to_string()
        }
    }

    pub fn red(self, text: &str) -> String {
        self.paint("31", text)
    }
    pub fn green(self, text: &str) -> String {
        self.paint("32", text)
    }
    pub fn yellow(self, text: &str) -> String {
        self.paint("33", text)
    }
    pub fn cyan(self, text: &str) -> String {
        self.paint("36", text)
    }
    pub fn bold(self, text: &str) -> String {
        self.paint("1", text)
    }
    pub fn dim(self, text: &str) -> String {
        self.paint("2", text)
    }
}

/// Put `bytes` in double quotes so that any value is shown on one line and
/// can be typed back: `"` and `\` are escaped, control characters become
/// `\n`, `\r`, `\t`, `\a`, `\b` or `\xHH`, and bytes that are not valid UTF-8
/// become `\xHH`. Printable text, in any script, is shown as it is.
pub fn quote_bytes(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() + 2);
    out.push('"');
    for chunk in bytes.utf8_chunks() {
        for ch in chunk.valid().chars() {
            match ch {
                '"' => out.push_str("\\\""),
                '\\' => out.push_str("\\\\"),
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                '\u{07}' => out.push_str("\\a"),
                '\u{08}' => out.push_str("\\b"),
                c if c.is_control() => {
                    let mut utf8 = [0u8; 4];
                    for byte in c.encode_utf8(&mut utf8).bytes() {
                        out.push_str(&format!("\\x{byte:02x}"));
                    }
                }
                c => out.push(c),
            }
        }
        for byte in chunk.invalid() {
            out.push_str(&format!("\\x{byte:02x}"));
        }
    }
    out.push('"');
    out
}

/// The format of `redis-cli` on a terminal: `(integer) 3`, `(nil)`,
/// `(error) ...`, quoted strings and numbered, nested arrays. Ends in a
/// newline.
pub fn human(value: &Value, style: Style) -> String {
    let mut out = String::new();
    human_into(&mut out, value, style, 0);
    out
}

fn human_into(out: &mut String, value: &Value, style: Style, indent: usize) {
    match value {
        Value::Simple(text) => out.push_str(text),
        Value::Error(message) => {
            out.push_str(&style.red(&format!("(error) {message}")));
        }
        Value::Integer(n) => {
            out.push_str(&style.dim("(integer)"));
            out.push(' ');
            out.push_str(&style.yellow(&n.to_string()));
        }
        Value::Bulk(bytes) => out.push_str(&style.green(&quote_bytes(bytes))),
        Value::Nil => out.push_str(&style.dim("(nil)")),
        Value::Array(items) if items.is_empty() => out.push_str(&style.dim("(empty array)")),
        Value::Array(items) => {
            let width = items.len().to_string().len();
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push_str(&" ".repeat(indent));
                }
                out.push_str(&style.dim(&format!("{:>width$})", index + 1)));
                out.push(' ');
                human_into(out, item, style, indent + width + 2);
            }
            return;
        }
    }
    out.push('\n');
}

/// The format for scripts: the bytes of a string as they are, an integer in
/// decimal, an empty line for nil, the text of an error, and the elements of
/// an array one per line (nested arrays are flattened). Every item ends in a
/// newline.
pub fn raw(value: &Value) -> Vec<u8> {
    let mut out = Vec::new();
    raw_into(&mut out, value);
    out
}

fn raw_into(out: &mut Vec<u8>, value: &Value) {
    match value {
        Value::Simple(text) | Value::Error(text) => out.extend_from_slice(text.as_bytes()),
        Value::Integer(n) => out.extend_from_slice(n.to_string().as_bytes()),
        Value::Bulk(bytes) => out.extend_from_slice(bytes),
        Value::Nil => {}
        Value::Array(items) => {
            items.iter().for_each(|item| raw_into(out, item));
            return;
        }
    }
    out.push(b'\n');
}

/// Standard base64 with padding (RFC 4648, section 4).
pub fn base64(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let n = (chunk[0] as u32) << 16
            | (*chunk.get(1).unwrap_or(&0) as u32) << 8
            | *chunk.get(2).unwrap_or(&0) as u32;
        out.push(ALPHABET[(n >> 18) as usize & 63] as char);
        out.push(ALPHABET[(n >> 12) as usize & 63] as char);
        out.push(if chunk.len() > 1 {
            ALPHABET[(n >> 6) as usize & 63] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            ALPHABET[n as usize & 63] as char
        } else {
            '='
        });
    }
    out
}

/// A string as JSON: text when it is valid UTF-8, else `{"base64": "..."}`.
pub fn json_bytes(bytes: &[u8]) -> Json {
    match std::str::from_utf8(bytes) {
        Ok(text) => Json::String(text.to_string()),
        Err(_) => json!({ "base64": base64(bytes) }),
    }
}

/// A reply as a JSON value.
///
/// | Reply | JSON |
/// |---|---|
/// | status (`+OK`) | string |
/// | string, valid UTF-8 | string |
/// | string, other bytes | `{"base64": "<standard base64, padded>"}` |
/// | integer | number |
/// | nil | `null` |
/// | array | array |
/// | error | `{"error": "<message>"}` |
pub fn to_json(value: &Value) -> Json {
    match value {
        Value::Simple(text) => Json::String(text.clone()),
        Value::Error(message) => json!({ "error": message }),
        Value::Integer(n) => json!(n),
        Value::Bulk(bytes) => json_bytes(bytes),
        Value::Nil => Json::Null,
        Value::Array(items) => Json::Array(items.iter().map(to_json).collect()),
    }
}

/// A reply as one line of JSON, ending in a newline.
pub fn json_line(value: &Value) -> String {
    let mut line = to_json(value).to_string();
    line.push('\n');
    line
}

/// A byte count for people: `14.92M`, `512B`.
pub fn human_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "K", "M", "G", "T"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes}B")
    } else {
        format!("{value:.2}{}", UNITS[unit])
    }
}

/// A Unix time in seconds as `YYYY-MM-DD HH:MM:SS` in UTC.
pub fn utc_timestamp(unix_seconds: i64) -> String {
    let days = unix_seconds.div_euclid(86_400);
    let second_of_day = unix_seconds.rem_euclid(86_400);
    // Days since 1970-01-01 to a civil date (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let day_of_era = z.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 {
        month_index + 3
    } else {
        month_index - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02}:{:02}",
        second_of_day / 3600,
        second_of_day % 3600 / 60,
        second_of_day % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bulk(text: &str) -> Value {
        Value::Bulk(text.as_bytes().to_vec())
    }

    #[test]
    fn quotes_strings_so_they_fit_on_one_line() {
        assert_eq!(quote_bytes(b"hello world"), r#""hello world""#);
        assert_eq!(quote_bytes(b""), r#""""#);
        assert_eq!(quote_bytes(b"a\"b\\c"), r#""a\"b\\c""#);
        assert_eq!(quote_bytes(b"l1\nl2\r\t\x07\x08"), r#""l1\nl2\r\t\a\b""#);
        assert_eq!(quote_bytes(b"\x00\x1b\x7f"), r#""\x00\x1b\x7f""#);
        assert_eq!(quote_bytes(b"ok\xff\xfeok"), r#""ok\xff\xfeok""#);
        assert_eq!(quote_bytes("thế giới".as_bytes()), "\"thế giới\"");
        // A C1 control character is escaped byte by byte.
        assert_eq!(quote_bytes("\u{85}".as_bytes()), r#""\xc2\x85""#);
    }

    #[test]
    fn human_scalars() {
        let plain = Style::PLAIN;
        assert_eq!(human(&Value::Simple("OK".into()), plain), "OK\n");
        assert_eq!(human(&Value::Integer(3), plain), "(integer) 3\n");
        assert_eq!(human(&Value::Integer(-2), plain), "(integer) -2\n");
        assert_eq!(human(&Value::Nil, plain), "(nil)\n");
        assert_eq!(human(&bulk("a b"), plain), "\"a b\"\n");
        assert_eq!(
            human(&Value::Error("WRONGTYPE no".into()), plain),
            "(error) WRONGTYPE no\n"
        );
        assert_eq!(human(&Value::Array(vec![]), plain), "(empty array)\n");
    }

    #[test]
    fn human_arrays_are_numbered_and_nested() {
        let value = Value::Array(vec![
            bulk("0"),
            Value::Array(vec![bulk("a"), Value::Integer(1), Value::Array(vec![])]),
            Value::Nil,
        ]);
        assert_eq!(
            human(&value, Style::PLAIN),
            "1) \"0\"\n2) 1) \"a\"\n   2) (integer) 1\n   3) (empty array)\n3) (nil)\n"
        );
    }

    #[test]
    fn human_array_numbers_are_right_aligned() {
        let value = Value::Array((1..=10).map(Value::Integer).collect());
        let text = human(&value, Style::PLAIN);
        let lines: Vec<_> = text.lines().collect();
        assert_eq!(lines[0], " 1) (integer) 1");
        assert_eq!(lines[9], "10) (integer) 10");

        let nested = Value::Array(vec![Value::Array((1..=10).map(Value::Integer).collect())]);
        let text = human(&nested, Style::PLAIN);
        let lines: Vec<_> = text.lines().collect();
        assert_eq!(lines[0], "1)  1) (integer) 1");
        assert_eq!(lines[1], "    2) (integer) 2");
        assert_eq!(lines[9], "   10) (integer) 10");
    }

    #[test]
    fn colour_is_only_added_when_asked() {
        let error = Value::Error("ERR x".into());
        assert!(!human(&error, Style::PLAIN).contains('\x1b'));
        assert_eq!(
            human(&error, Style::COLOR),
            "\x1b[31m(error) ERR x\x1b[0m\n"
        );
    }

    #[test]
    fn raw_output() {
        assert_eq!(raw(&Value::Simple("OK".into())), b"OK\n");
        assert_eq!(raw(&Value::Integer(7)), b"7\n");
        assert_eq!(raw(&Value::Nil), b"\n");
        assert_eq!(raw(&Value::Error("ERR x".into())), b"ERR x\n");
        assert_eq!(raw(&Value::Bulk(b"a\nb\xff".to_vec())), b"a\nb\xff\n");
        assert_eq!(raw(&Value::Array(vec![])), b"");
        let nested = Value::Array(vec![
            bulk("id"),
            Value::Array(vec![bulk("f"), Value::Nil, Value::Integer(2)]),
        ]);
        assert_eq!(raw(&nested), b"id\nf\n\n2\n");
    }

    #[test]
    fn base64_matches_the_rfc_vectors() {
        let vectors = [
            ("", ""),
            ("f", "Zg=="),
            ("fo", "Zm8="),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg=="),
            ("fooba", "Zm9vYmE="),
            ("foobar", "Zm9vYmFy"),
        ];
        for (input, expected) in vectors {
            assert_eq!(base64(input.as_bytes()), expected);
        }
        assert_eq!(base64(&[0xff, 0xfe, 0xfd]), "//79");
    }

    #[test]
    fn json_for_every_type() {
        assert_eq!(json_line(&Value::Simple("OK".into())), "\"OK\"\n");
        assert_eq!(json_line(&Value::Integer(-5)), "-5\n");
        assert_eq!(json_line(&Value::Nil), "null\n");
        assert_eq!(json_line(&bulk("a \"q\"\n")), "\"a \\\"q\\\"\\n\"\n");
        assert_eq!(json_line(&bulk("thế")), "\"thế\"\n");
        assert_eq!(
            json_line(&Value::Bulk(vec![0xff, 0x00])),
            "{\"base64\":\"/wA=\"}\n"
        );
        assert_eq!(
            json_line(&Value::Error("ERR x".into())),
            "{\"error\":\"ERR x\"}\n"
        );
        assert_eq!(
            json_line(&Value::Array(vec![
                bulk("a"),
                Value::Array(vec![]),
                Value::Nil
            ])),
            "[\"a\",[],null]\n"
        );
    }

    #[test]
    fn json_output_always_parses() {
        let tricky = Value::Array(vec![
            Value::Bulk((0u8..=255).collect()),
            bulk("\u{0}\u{1f}\u{2028}\\"),
            Value::Integer(i64::MIN),
            Value::Simple("a\"b".into()),
        ]);
        let parsed: Json = serde_json::from_str(&json_line(&tricky)).unwrap();
        assert_eq!(parsed[1], Json::String("\u{0}\u{1f}\u{2028}\\".into()));
        assert_eq!(parsed[2], json!(i64::MIN));
    }

    #[test]
    fn byte_counts() {
        assert_eq!(human_bytes(0), "0B");
        assert_eq!(human_bytes(1023), "1023B");
        assert_eq!(human_bytes(1024), "1.00K");
        assert_eq!(human_bytes(15_646_720), "14.92M");
        assert_eq!(human_bytes(3 * 1024 * 1024 * 1024), "3.00G");
    }

    #[test]
    fn timestamps() {
        assert_eq!(utc_timestamp(0), "1970-01-01 00:00:00");
        assert_eq!(utc_timestamp(951_782_400), "2000-02-29 00:00:00");
        assert_eq!(utc_timestamp(1_798_329_599), "2026-12-26 23:59:59");
        assert_eq!(utc_timestamp(-1), "1969-12-31 23:59:59");
    }
}
