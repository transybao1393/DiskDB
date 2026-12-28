//! The interactive prompt: line editing, history and completion.

use crate::output::Printer;
use crate::session::{is_sensitive, Next, Session};
use crate::{Failure, Outcome};
use diskdb_cli::{help, Client, ConnectOptions};
use rustyline::completion::{Completer, Pair};
use rustyline::error::ReadlineError;
use rustyline::highlight::Highlighter;
use rustyline::hint::Hinter;
use rustyline::history::DefaultHistory;
use rustyline::validate::Validator;
use rustyline::{CompletionType, Config, Context, Editor, Helper};
use std::borrow::Cow;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

/// Words the prompt understands itself.
const LOCAL_COMMANDS: [&str; 4] = ["help", "quit", "exit", "clear"];

/// Where the history is kept: `$DISKDB_CLI_HISTFILE` (empty turns it off),
/// else `$XDG_DATA_HOME/diskdb-cli/history`, else `~/.diskdb_cli_history`.
fn history_path() -> Option<PathBuf> {
    if let Some(explicit) = std::env::var_os("DISKDB_CLI_HISTFILE") {
        return (!explicit.is_empty()).then(|| PathBuf::from(explicit));
    }
    if let Some(data) = std::env::var_os("XDG_DATA_HOME").filter(|v| !v.is_empty()) {
        return Some(PathBuf::from(data).join("diskdb-cli").join("history"));
    }
    let home = std::env::var_os("HOME").filter(|v| !v.is_empty())?;
    Some(PathBuf::from(home).join(".diskdb_cli_history"))
}

/// Make sure the history file exists and only its owner can read it.
fn secure_history_file(path: &Path) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut options = std::fs::OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    }
    Ok(())
}

/// Give a candidate the letter case of what was typed.
fn in_case_of(typed: &str, candidate: &str) -> String {
    if typed.chars().any(|c| c.is_ascii_lowercase()) {
        candidate.to_ascii_lowercase()
    } else {
        candidate.to_string()
    }
}

/// Completions for the word that ends at `pos`: the start of that word and
/// the candidates.
pub fn complete_line(line: &str, pos: usize) -> (usize, Vec<String>) {
    let before = &line[..pos];
    let start = before.rfind(char::is_whitespace).map_or(0, |i| i + 1);
    let word = &before[start..];
    let earlier: Vec<&str> = before[..start].split_whitespace().collect();
    let matches = |candidate: &str| {
        candidate.len() >= word.len() && candidate[..word.len()].eq_ignore_ascii_case(word)
    };

    let mut candidates: Vec<String> = Vec::new();
    match earlier.first() {
        // The first word: a command of the server or of the prompt.
        None => {
            candidates.extend(
                help::commands()
                    .iter()
                    .map(|c| c.name)
                    .filter(|n| matches(n))
                    .map(|n| in_case_of(word, n)),
            );
            candidates.extend(
                LOCAL_COMMANDS
                    .iter()
                    .filter(|n| matches(n))
                    .map(|n| n.to_string()),
            );
        }
        // After `help`: a command or an @group.
        Some(first) if first.eq_ignore_ascii_case("help") && earlier.len() == 1 => {
            if word.starts_with('@') {
                candidates.extend(
                    help::groups()
                        .iter()
                        .map(|g| format!("@{g}"))
                        .filter(|g| matches(g)),
                );
            } else {
                candidates.extend(
                    help::commands()
                        .iter()
                        .map(|c| c.name)
                        .filter(|n| matches(n))
                        .map(|n| in_case_of(word, n)),
                );
            }
        }
        // After a command: its subcommands and option words.
        Some(first) => {
            if let Some(command) = help::find(first) {
                // With nothing typed yet, offer words only where a subcommand
                // comes next (`SLOWLOG `), not where a key does (`SET `).
                let offer =
                    !word.is_empty() || (earlier.len() == 1 && !command.args.starts_with("key"));
                if offer {
                    let case = if word.is_empty() { first } else { word };
                    candidates.extend(
                        command
                            .keywords
                            .iter()
                            .filter(|k| matches(k))
                            .map(|k| in_case_of(case, k)),
                    );
                }
            }
        }
    }
    candidates.dedup();
    (start, candidates)
}

/// The arguments of the command being typed, shown dimmed after the cursor.
pub fn hint_for(line: &str, pos: usize) -> Option<String> {
    if pos != line.len() {
        return None;
    }
    let mut words = line.split_whitespace();
    let command = help::find(words.next()?)?;
    if words.next().is_some() || command.args.is_empty() {
        return None;
    }
    if line.ends_with(char::is_whitespace) {
        Some(command.args.to_string())
    } else {
        Some(format!(" {}", command.args))
    }
}

struct PromptHelper {
    color: bool,
}

impl Completer for PromptHelper {
    type Candidate = Pair;

    fn complete(
        &self,
        line: &str,
        pos: usize,
        _ctx: &Context<'_>,
    ) -> rustyline::Result<(usize, Vec<Pair>)> {
        let (start, candidates) = complete_line(line, pos);
        let pairs = candidates
            .into_iter()
            .map(|c| Pair {
                display: c.clone(),
                replacement: format!("{c} "),
            })
            .collect();
        Ok((start, pairs))
    }
}

impl Hinter for PromptHelper {
    type Hint = String;

    fn hint(&self, line: &str, pos: usize, _ctx: &Context<'_>) -> Option<String> {
        hint_for(line, pos)
    }
}

impl Highlighter for PromptHelper {
    fn highlight_hint<'h>(&self, hint: &'h str) -> Cow<'h, str> {
        if self.color {
            Cow::Owned(format!("\x1b[2m{hint}\x1b[0m"))
        } else {
            Cow::Borrowed(hint)
        }
    }
}

impl Validator for PromptHelper {}
impl Helper for PromptHelper {}

/// Run the prompt until `quit`, Ctrl-D or end of input.
pub fn run(options: ConnectOptions, printer: Printer) -> Outcome<bool> {
    // Start the prompt even if the server is down: the first command retries.
    let client = match Client::connect(options.clone()) {
        Ok(client) => client,
        Err(e @ (diskdb_cli::Error::Auth(_) | diskdb_cli::Error::Config(_))) => {
            return Err(Failure(e.to_string()))
        }
        Err(e) => {
            eprintln!("{e}");
            eprintln!("(not connected: the next command tries again)");
            Client::disconnected(options)
        }
    };
    let mut session = Session::new(client, printer);

    let config = Config::builder()
        .completion_type(CompletionType::List)
        .max_history_size(10_000)
        .and_then(|builder| builder.history_ignore_dups(true))
        .map_err(|e| Failure(format!("cannot set up the prompt: {e}")))?
        .history_ignore_space(true)
        .build();
    let mut editor: Editor<PromptHelper, DefaultHistory> = Editor::with_config(config)
        .map_err(|e| Failure(format!("cannot set up the prompt: {e}")))?;
    editor.set_helper(Some(PromptHelper {
        color: printer.style().color,
    }));

    let history = history_path();
    if let Some(path) = &history {
        match secure_history_file(path) {
            Ok(()) => {
                let _ = editor.load_history(path);
            }
            Err(e) => eprintln!("(history is off: cannot use {}: {e})", path.display()),
        }
    }

    let stdout = io::stdout();
    let mut err = io::stderr();
    loop {
        match editor.readline(&session.prompt()) {
            Ok(line) => {
                if line.trim().is_empty() {
                    continue;
                }
                // A line with a password never reaches the history.
                if !is_sensitive(&line) {
                    let _ = editor.add_history_entry(line.as_str());
                }
                let mut out = stdout.lock();
                let next = session.handle_line(&line, &mut out, &mut err);
                let _ = out.flush();
                if next == Next::Quit {
                    break;
                }
            }
            // Ctrl-C: drop the line and prompt again.
            Err(ReadlineError::Interrupted) => continue,
            // Ctrl-D.
            Err(ReadlineError::Eof) => break,
            Err(e) => {
                eprintln!("diskdb-cli: cannot read the line: {e}");
                break;
            }
        }
    }

    if let Some(path) = &history {
        if editor.save_history(path).is_ok() {
            let _ = secure_history_file(path);
        }
    }
    // Leaving the prompt is a success, whatever the replies were.
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn complete(line: &str) -> Vec<String> {
        complete_line(line, line.len()).1
    }

    #[test]
    fn completes_command_names_in_the_case_typed() {
        assert_eq!(complete("HGETA"), ["HGETALL"]);
        assert_eq!(complete("hgeta"), ["hgetall"]);
        assert_eq!(complete("EXPIRE"), ["EXPIRE", "EXPIREAT", "EXPIRETIME"]);
        assert_eq!(complete("mu"), ["multi"]);
        assert_eq!(complete("json."), ["json.set", "json.get", "json.del"]);
        assert!(complete("he").contains(&"help".to_string()));
        assert!(complete("he").contains(&"hello".to_string()));
        assert!(complete("zzz").is_empty());
        assert!(complete("").len() > 70);
    }

    #[test]
    fn completes_subcommands_and_options() {
        assert_eq!(complete("SLOWLOG "), ["GET", "LEN", "RESET"]);
        assert_eq!(complete("slowlog r"), ["reset"]);
        assert_eq!(complete("CLIENT SET"), ["SETNAME", "SETINFO"]);
        assert_eq!(complete("SET k v K"), ["KEEPTTL"]);
        assert_eq!(complete("EXPIRE k 10 g"), ["gt"]);
        assert_eq!(complete("INFO st"), ["stats", "storage"]);
        // No guesses where a key or value goes.
        assert!(complete("GET ").is_empty());
        assert!(complete("SET k v ").is_empty());
        assert!(complete("SET ").is_empty());
    }

    #[test]
    fn completes_help_topics() {
        assert_eq!(complete("help WAT"), ["WATCH"]);
        assert_eq!(complete("help @tr"), ["@transaction"]);
    }

    #[test]
    fn replaces_only_the_word_under_the_cursor() {
        assert_eq!(complete_line("SLOWLOG re", 10).0, 8);
        assert_eq!(complete_line("ge", 2).0, 0);
        // The cursor in the middle of the line.
        assert_eq!(
            complete_line("ge foo", 2),
            (
                0,
                vec!["get".to_string(), "getex".to_string(), "getdel".to_string()]
            )
        );
    }

    #[test]
    fn hints_show_the_arguments() {
        assert_eq!(
            hint_for("SET", 3).as_deref().map(|h| &h[..10]),
            Some(" key value")
        );
        assert_eq!(
            hint_for("expire ", 7).as_deref(),
            Some("key seconds [NX | XX | GT | LT]")
        );
        assert_eq!(hint_for("GET k", 5), None);
        assert_eq!(hint_for("MULTI", 5), None);
        assert_eq!(hint_for("nosuch", 6), None);
        assert_eq!(hint_for("SET", 1), None);
    }

    #[test]
    fn history_file_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("diskdb-cli-hist-{}", std::process::id()));
        let path = dir.join("nested").join("history");
        secure_history_file(&path).unwrap();
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        // An existing file with loose permissions is tightened.
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        secure_history_file(&path).unwrap();
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
