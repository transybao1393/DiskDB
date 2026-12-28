//! Reading the reply of `INFO`: `# Section` titles and `name:value` lines.

/// One `# Section` of an `INFO` reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Section {
    pub name: String,
    pub fields: Vec<(String, String)>,
}

/// A parsed `INFO` reply, in the order the server sent it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Info {
    pub sections: Vec<Section>,
}

impl Info {
    /// Parse the text of an `INFO` reply. Lines that are neither a title nor
    /// `name:value` are skipped; fields before any title go into a section
    /// with an empty name.
    pub fn parse(text: &str) -> Info {
        let mut sections: Vec<Section> = Vec::new();
        for line in text.lines() {
            let line = line.trim_end_matches('\r');
            if let Some(title) = line.strip_prefix('#') {
                sections.push(Section {
                    name: title.trim().to_string(),
                    fields: Vec::new(),
                });
            } else if let Some((name, value)) = line.split_once(':') {
                if sections.is_empty() {
                    sections.push(Section {
                        name: String::new(),
                        fields: Vec::new(),
                    });
                }
                if let Some(section) = sections.last_mut() {
                    section.fields.push((name.to_string(), value.to_string()));
                }
            }
        }
        Info { sections }
    }

    /// The first field with this name, in any section.
    pub fn get(&self, name: &str) -> Option<&str> {
        self.sections
            .iter()
            .flat_map(|s| s.fields.iter())
            .find(|(field, _)| field == name)
            .map(|(_, value)| value.as_str())
    }

    /// A field as an unsigned number.
    pub fn get_u64(&self, name: &str) -> Option<u64> {
        self.get(name)?.parse().ok()
    }

    pub fn is_empty(&self) -> bool {
        self.sections.iter().all(|s| s.fields.is_empty())
    }
}

/// Split a `cmdstat_` value such as `calls=3,usec=120,usec_per_call=40.00`.
pub fn parse_pairs(value: &str) -> Vec<(&str, &str)> {
    value
        .split(',')
        .filter_map(|pair| pair.split_once('='))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "# Server\r\nserver:diskdb\r\nversion:3.0.0\r\n\r\n# Stats\r\n\
        total_commands_processed:42\r\nunix_socket:/a:b\r\n\r\n# Commandstats\r\n\
        cmdstat_set:calls=3,usec=120,usec_per_call=40.00,rejected_calls=0,failed_calls=1\r\n";

    #[test]
    fn parses_sections_and_fields() {
        let info = Info::parse(SAMPLE);
        let names: Vec<_> = info.sections.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["Server", "Stats", "Commandstats"]);
        assert_eq!(info.get("version"), Some("3.0.0"));
        assert_eq!(info.get_u64("total_commands_processed"), Some(42));
        // Only the first colon separates the name.
        assert_eq!(info.get("unix_socket"), Some("/a:b"));
        assert_eq!(info.get("missing"), None);
        assert!(!info.is_empty());
    }

    #[test]
    fn parses_command_statistics() {
        let info = Info::parse(SAMPLE);
        let pairs = parse_pairs(info.get("cmdstat_set").unwrap());
        assert_eq!(pairs[0], ("calls", "3"));
        assert_eq!(pairs[4], ("failed_calls", "1"));
    }

    #[test]
    fn tolerates_odd_input() {
        assert!(Info::parse("").is_empty());
        assert!(Info::parse("no colon here\n\n#\n").is_empty());
        let info = Info::parse("orphan:1\n");
        assert_eq!(info.sections[0].name, "");
        assert_eq!(info.get("orphan"), Some("1"));
    }
}
