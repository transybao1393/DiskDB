//! What the prompt does with a line, independent of how the line was read:
//! local commands (`help`, `quit`, `clear`), sending to the server,
//! reconnecting, and the transaction marker. Also the two loops that need no
//! line editor: commands piped to standard input, and `--repl`.

use crate::output::Printer;
use crate::{fail, Failure, Outcome};
use diskdb_cli::format::Style;
use diskdb_cli::tokenize::split_args;
use diskdb_cli::{help, Client, ConnectOptions, Error, Value};
use std::io::{self, BufRead, Write};

/// Commands sent in one write when reading from a pipe.
const PIPELINE_COMMANDS: usize = 64;
/// ... or this many request bytes, whichever comes first. Small enough that
/// the requests always fit in the socket buffers while replies come back.
const PIPELINE_BYTES: usize = 32 * 1024;

/// Whether the prompt goes on after a line.
#[derive(Debug, PartialEq, Eq)]
pub enum Next {
    Continue,
    Quit,
}

/// Print a hint on standard error for errors that have an obvious fix.
pub fn explain_error(message: &str, have_password: bool) {
    if message.starts_with("NOAUTH") && !have_password {
        eprintln!(
            "hint: this server needs a password: use --askpass, --password-file FILE or the \
             environment variable DISKDB_CLI_PASSWORD (in the prompt: AUTH <password>)"
        );
    }
}

/// True when a line must not be saved in the history: it carries a password.
pub fn is_sensitive(line: &str) -> bool {
    match split_args(line) {
        Ok(args) => args.iter().any(|arg| arg.eq_ignore_ascii_case(b"AUTH")),
        Err(_) => line.to_ascii_lowercase().contains("auth"),
    }
}

/// Write `help`, `help <command>` or `help @<group>`. Returns false when the
/// topic is unknown.
pub fn write_help(out: &mut dyn Write, topic: &[String], style: Style) -> io::Result<bool> {
    let Some(first) = topic.first() else {
        writeln!(
            out,
            "DiskDB commands, by group. `help <command>` shows one, `help @<group>` a group."
        )?;
        writeln!(out)?;
        for group in help::groups() {
            let names: Vec<_> = help::in_group(group).iter().map(|c| c.name).collect();
            writeln!(
                out,
                "  {:<12} {}",
                style.bold(&format!("@{group}")),
                names.join(" ")
            )?;
        }
        writeln!(out)?;
        writeln!(
            out,
            "In the prompt: Tab completes, Ctrl-C clears the line, Ctrl-D or `quit` leaves."
        )?;
        writeln!(
            out,
            "Arguments with spaces go in quotes: SET k \"a b\"; escapes: \\n \\t \\\" \\x00."
        )?;
        return Ok(true);
    };

    let print_one = |out: &mut dyn Write, command: &help::CommandHelp| -> io::Result<()> {
        writeln!(out)?;
        if command.args.is_empty() {
            writeln!(out, "  {}", style.bold(command.name))?;
        } else {
            writeln!(out, "  {} {}", style.bold(command.name), command.args)?;
        }
        writeln!(out, "  {} {}", style.dim("summary:"), command.summary)?;
        writeln!(out, "  {} {}", style.dim("group:"), command.group)
    };

    if let Some(group) = first.strip_prefix('@') {
        let commands = help::in_group(group);
        if commands.is_empty() {
            let groups: Vec<_> = help::groups().iter().map(|g| format!("@{g}")).collect();
            writeln!(out, "No group '@{group}'. Groups: {}", groups.join(" "))?;
            return Ok(false);
        }
        for command in commands {
            print_one(out, command)?;
        }
        writeln!(out)?;
        return Ok(true);
    }

    // `help SLOWLOG GET` and `help slowlog` both find SLOWLOG.
    match help::find(first) {
        Some(command) => {
            print_one(out, command)?;
            writeln!(out)?;
            Ok(true)
        }
        None => {
            writeln!(
                out,
                "No help for '{first}': DiskDB has no such command. `help` lists them all."
            )?;
            Ok(false)
        }
    }
}

/// A connection plus what the prompt has to remember about it.
pub struct Session {
    pub client: Client,
    pub printer: Printer,
    /// Between a successful `MULTI` and its `EXEC` or `DISCARD`.
    pub in_transaction: bool,
    /// False once any server reply was an error, or a command could not be sent.
    pub all_ok: bool,
}

impl Session {
    pub fn new(client: Client, printer: Printer) -> Session {
        Session {
            client,
            printer,
            in_transaction: false,
            all_ok: true,
        }
    }

    /// `127.0.0.1:6380> `, with `(TX)` inside a transaction.
    pub fn prompt(&self) -> String {
        let state = if !self.client.is_connected() {
            " (not connected)"
        } else if self.in_transaction {
            "(TX)"
        } else {
            ""
        };
        format!("{}{state}> ", self.client.target())
    }

    /// Record what a reply says about the connection's state.
    fn track(&mut self, args: &[Vec<u8>], reply: &Value) -> Next {
        let name = args[0].to_ascii_uppercase();
        match name.as_slice() {
            b"MULTI" if !reply.is_error() => self.in_transaction = true,
            b"EXEC" | b"DISCARD" => self.in_transaction = false,
            // Use the password again after a reconnect.
            b"AUTH" if !reply.is_error() => {
                if let Some(password) = args.last().and_then(|p| String::from_utf8(p.clone()).ok())
                {
                    self.client.set_password(Some(password));
                }
            }
            b"QUIT" => return Next::Quit,
            _ => {}
        }
        if let Value::Error(message) = reply {
            self.all_ok = false;
            explain_error(message, self.client.options().password.is_some());
        }
        Next::Continue
    }

    /// Reopen a connection that the server closed while it was idle. Nothing
    /// was in flight, so this loses no command.
    fn ensure_connected(&mut self, err: &mut dyn Write) -> Result<(), Error> {
        if !self.client.is_stale() {
            return Ok(());
        }
        let was_connected = self.client.is_connected();
        let lost_transaction = std::mem::take(&mut self.in_transaction);
        self.client.reconnect()?;
        if was_connected {
            let _ = writeln!(
                err,
                "(the connection was closed by the server; reconnected)"
            );
        }
        if lost_transaction {
            let _ = writeln!(
                err,
                "(the transaction that was open is gone with the old connection: start again with MULTI)"
            );
        }
        Ok(())
    }

    /// Send one command and print its reply.
    pub fn execute(&mut self, args: &[Vec<u8>], out: &mut dyn Write, err: &mut dyn Write) -> Next {
        if args.is_empty() {
            return Next::Continue;
        }
        if let Err(e) = self.ensure_connected(err) {
            self.all_ok = false;
            let _ = writeln!(err, "{e}");
            return Next::Continue;
        }
        match self.client.command(args) {
            Ok(reply) => {
                let _ = self.printer.print(out, &reply);
                self.track(args, &reply)
            }
            Err(e) => {
                self.all_ok = false;
                let lost_transaction = std::mem::take(&mut self.in_transaction);
                let _ = writeln!(err, "{e}");
                if args[0].eq_ignore_ascii_case(b"QUIT") {
                    return Next::Quit;
                }
                if e.is_disconnect() {
                    // The command may have run before the connection broke, so
                    // it is not sent again: INCR twice is worse than an error.
                    let _ = writeln!(
                        err,
                        "The command was not sent again: it may or may not have run. Check, then repeat it if needed."
                    );
                    if lost_transaction {
                        let _ = writeln!(err, "The open transaction was discarded.");
                    }
                    match self.client.reconnect() {
                        Ok(()) => {
                            let _ = writeln!(err, "(reconnected to {})", self.client.target());
                        }
                        Err(e) => {
                            let _ = writeln!(err, "{e}");
                        }
                    }
                }
                Next::Continue
            }
        }
    }

    /// Handle one line typed at the prompt.
    pub fn handle_line(&mut self, line: &str, out: &mut dyn Write, err: &mut dyn Write) -> Next {
        let args = match split_args(line) {
            Ok(args) => args,
            Err(e) => {
                let _ = writeln!(
                    err,
                    "{}",
                    self.printer
                        .style()
                        .red(&format!("Invalid argument(s): {e}"))
                );
                return Next::Continue;
            }
        };
        let Some(first) = args.first() else {
            return Next::Continue;
        };
        let local = String::from_utf8_lossy(first).to_ascii_lowercase();
        match local.as_str() {
            "quit" | "exit" if args.len() == 1 => {
                // Tell the server, so it does not count an abandoned transaction.
                if self.client.is_connected() && !self.client.is_stale() {
                    let _ = self.client.command(&["QUIT"]);
                }
                return Next::Quit;
            }
            "help" | "?" => {
                let topic: Vec<String> = args[1..]
                    .iter()
                    .map(|a| String::from_utf8_lossy(a).into_owned())
                    .collect();
                let _ = write_help(out, &topic, self.printer.style());
                return Next::Continue;
            }
            "clear" if args.len() == 1 => {
                let _ = out.write_all(b"\x1b[2J\x1b[H");
                return Next::Continue;
            }
            _ => {}
        }
        self.execute(&args, out, err)
    }
}

/// Commands from a pipe: one per line, sent in batches, replies in order.
/// Returns false when any reply was an error.
pub fn run_piped(options: ConnectOptions, printer: Printer) -> Outcome<bool> {
    let mut client = Client::connect(options)?;
    // A reader of our own, so that `buffer()` says whether more input is
    // already waiting.
    let mut input = io::BufReader::with_capacity(64 * 1024, io::stdin().lock());
    let stdout = io::stdout();
    let mut out = io::BufWriter::new(stdout.lock());
    let have_password = client.options().password.is_some();

    let mut all_ok = true;
    let mut queued = 0usize;
    let mut line_number = 0u64;
    let mut line = Vec::new();
    let mut at_end = false;

    while !at_end {
        line.clear();
        if input.read_until(b'\n', &mut line)? == 0 {
            at_end = true;
        } else {
            line_number += 1;
            let text = String::from_utf8_lossy(&line);
            match split_args(text.trim_end_matches(['\n', '\r'])) {
                Ok(args) if args.is_empty() => {}
                Ok(args) => {
                    let name = args[0].to_ascii_lowercase();
                    if args.len() == 1 && (name == b"quit" || name == b"exit") {
                        at_end = true;
                    } else {
                        client.queue(&args);
                        queued += 1;
                    }
                }
                Err(e) => {
                    all_ok = false;
                    out.flush()?;
                    eprintln!("line {line_number}: {e} (line skipped)");
                }
            }
        }

        // Send when the batch is full, when the input has ended, or when no
        // more input is waiting, so a slow producer still gets its replies.
        let batch_full = queued >= PIPELINE_COMMANDS || client.queued_bytes() >= PIPELINE_BYTES;
        if queued > 0 && (at_end || batch_full || input.buffer().is_empty()) {
            client.flush().map_err(Failure::from)?;
            for _ in 0..queued {
                let reply = match client.read_reply() {
                    Ok(reply) => reply,
                    Err(e) => {
                        out.flush()?;
                        return fail(e.to_string());
                    }
                };
                if let Value::Error(message) = &reply {
                    all_ok = false;
                    explain_error(message, have_password);
                }
                printer.print(&mut out, &reply)?;
            }
            queued = 0;
            out.flush()?;
        }
    }
    out.flush()?;
    Ok(all_ok)
}

/// The prompt loop without a line editor, for `--repl` with a pipe on
/// standard input: prints the prompt and echoes each line, so the output
/// reads like a terminal session.
pub fn run_plain_repl(options: ConnectOptions, printer: Printer) -> Outcome<bool> {
    let client = Client::connect(options)?;
    let mut session = Session::new(client, printer);
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = stdout.lock();
    let mut err = io::stderr();

    for line in stdin.lock().lines() {
        let line = line?;
        if is_sensitive(&line) {
            writeln!(out, "{}AUTH (hidden)", session.prompt())?;
        } else {
            writeln!(out, "{}{line}", session.prompt())?;
        }
        out.flush()?;
        if session.handle_line(&line, &mut out, &mut err) == Next::Quit {
            break;
        }
        out.flush()?;
    }
    out.flush()?;
    Ok(session.all_ok)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_with_auth_are_sensitive() {
        assert!(is_sensitive("AUTH secret"));
        assert!(is_sensitive("auth default secret"));
        assert!(is_sensitive("HELLO 2 AUTH default secret"));
        assert!(is_sensitive("  Auth \"with space\""));
        // Cannot be split: err on the side of not saving.
        assert!(is_sensitive("auth \"unterminated"));
        assert!(!is_sensitive("SET author bob"));
        assert!(!is_sensitive("GET k"));
    }

    fn help_text(topic: &[&str]) -> (String, bool) {
        let mut out = Vec::new();
        let topic: Vec<String> = topic.iter().map(|s| s.to_string()).collect();
        let found = write_help(&mut out, &topic, Style::PLAIN).unwrap();
        (String::from_utf8(out).unwrap(), found)
    }

    #[test]
    fn help_lists_groups_and_commands() {
        let (text, found) = help_text(&[]);
        assert!(found);
        assert!(text.contains("@string"));
        assert!(text.contains("@transaction") && text.contains("MULTI EXEC DISCARD WATCH UNWATCH"));
        assert!(text.contains("@expiry") && text.contains("PEXPIRETIME"));
    }

    #[test]
    fn help_for_one_command_and_one_group() {
        let (text, found) = help_text(&["expire"]);
        assert!(found);
        assert!(text.contains("EXPIRE key seconds [NX | XX | GT | LT]"));
        assert!(text.contains("group: expiry"));

        let (text, found) = help_text(&["@transaction"]);
        assert!(found);
        assert!(text.contains("WATCH key [key ...]"));

        let (text, found) = help_text(&["NOSUCHCOMMAND"]);
        assert!(!found);
        assert!(text.contains("No help for 'NOSUCHCOMMAND'"));
        assert!(!help_text(&["@nosuch"]).1);
    }
}
