//! The table of the server's commands, for `help` and tab completion.
//!
//! The data lives in `commands.tsv` next to this file, one command per line,
//! so a new server command is one new line there.

use std::sync::OnceLock;

/// One command of the server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandHelp {
    /// Lower-case group name, such as `string` or `expiry`.
    pub group: &'static str,
    /// Upper-case command name.
    pub name: &'static str,
    /// The arguments in the usual notation; empty when there are none.
    pub args: &'static str,
    pub summary: &'static str,
    /// Subcommands and option words offered by tab completion.
    pub keywords: Vec<&'static str>,
}

impl CommandHelp {
    /// The command with its arguments: `SET key value [NX | XX] ...`.
    pub fn syntax(&self) -> String {
        if self.args.is_empty() {
            self.name.to_string()
        } else {
            format!("{} {}", self.name, self.args)
        }
    }
}

const TABLE: &str = include_str!("commands.tsv");

/// Every command, in the order of the data file.
pub fn commands() -> &'static [CommandHelp] {
    static COMMANDS: OnceLock<Vec<CommandHelp>> = OnceLock::new();
    COMMANDS.get_or_init(|| {
        TABLE
            .lines()
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
            .filter_map(|line| {
                let mut columns = line.split('\t');
                Some(CommandHelp {
                    group: columns.next()?,
                    name: columns.next()?,
                    args: columns.next()?,
                    summary: columns.next()?,
                    keywords: columns.next().unwrap_or("").split_whitespace().collect(),
                })
            })
            .collect()
    })
}

/// Look a command up by name, in any letter case.
pub fn find(name: &str) -> Option<&'static CommandHelp> {
    commands()
        .iter()
        .find(|c| c.name.eq_ignore_ascii_case(name))
}

/// The group names, in the order they first appear.
pub fn groups() -> Vec<&'static str> {
    let mut groups = Vec::new();
    for command in commands() {
        if !groups.contains(&command.group) {
            groups.push(command.group);
        }
    }
    groups
}

/// The commands of one group, in any letter case.
pub fn in_group(group: &str) -> Vec<&'static CommandHelp> {
    commands()
        .iter()
        .filter(|c| c.group.eq_ignore_ascii_case(group))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_line_of_the_data_file_is_a_command() {
        let data_lines = TABLE
            .lines()
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .count();
        assert_eq!(commands().len(), data_lines);
        assert!(data_lines > 70);
        for command in commands() {
            assert!(!command.name.is_empty());
            assert_eq!(command.name, command.name.to_ascii_uppercase());
            assert!(
                !command.summary.is_empty(),
                "{} has no summary",
                command.name
            );
            assert_eq!(command.group, command.group.to_ascii_lowercase());
        }
    }

    #[test]
    fn names_are_unique() {
        let mut names: Vec<_> = commands().iter().map(|c| c.name).collect();
        names.sort_unstable();
        let before = names.len();
        names.dedup();
        assert_eq!(names.len(), before);
    }

    #[test]
    fn covers_expiry_and_transactions() {
        for name in [
            "EXPIRE",
            "PEXPIRE",
            "EXPIREAT",
            "PEXPIREAT",
            "TTL",
            "PTTL",
            "EXPIRETIME",
            "PEXPIRETIME",
            "PERSIST",
            "SETEX",
            "PSETEX",
            "GETEX",
            "GETDEL",
            "MULTI",
            "EXEC",
            "DISCARD",
            "WATCH",
            "UNWATCH",
        ] {
            assert!(find(name).is_some(), "{name} is missing from commands.tsv");
        }
    }

    #[test]
    fn finds_in_any_case_and_builds_syntax() {
        let set = find("set").unwrap();
        assert!(set.syntax().starts_with("SET key value [NX | XX]"));
        assert!(set.keywords.contains(&"KEEPTTL"));
        assert_eq!(find("multi").unwrap().syntax(), "MULTI");
        assert_eq!(find("slowlog").unwrap().keywords, ["GET", "LEN", "RESET"]);
        assert!(find("nosuch").is_none());
    }

    #[test]
    fn groups_are_listed_once() {
        let groups = groups();
        assert!(groups.contains(&"string") && groups.contains(&"transaction"));
        assert_eq!(in_group("TRANSACTION").len(), 5);
    }
}
