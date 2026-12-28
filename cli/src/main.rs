//! `diskdb-cli`: a terminal client for DiskDB.

mod interactive;
mod modes;
mod output;
mod session;

use clap::{ArgAction, Parser};
use diskdb_cli::url::{parse_url, UrlTarget, DEFAULT_PORT};
use diskdb_cli::{Client, ConnectOptions, Target, TlsOptions};
use output::{OutputMode, Printer};
use std::ffi::OsString;
use std::io::{self, IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

const AFTER_HELP: &str = "\
Examples:
  diskdb-cli                               interactive prompt on 127.0.0.1:6380
  diskdb-cli SET greeting \"hello world\"    one command; exit status 1 on an error reply
  diskdb-cli --json HGETALL user:1         the reply as JSON
  printf 'INCR a\\nINCR a\\n' | diskdb-cli   commands from standard input, pipelined
  diskdb-cli -x SET page < page.html       the last argument from standard input
  diskdb-cli -s /run/diskdb/diskdb.sock    Unix socket
  diskdb-cli -u diskdbs://db.example:6380 --askpass
  diskdb-cli --stat -i 2                   a line of server statistics every 2 seconds
  diskdb-cli --latency                     PING round-trip times
  diskdb-cli --info stats                  one INFO section, aligned
  diskdb-cli --slowlog 20                  the 20 newest slow commands

Password: --askpass, --password-file FILE, or the environment variable
DISKDB_CLI_PASSWORD. There is no option that takes the password itself.

In the prompt: `help` lists the commands, `help SET` explains one, Tab completes,
Ctrl-C clears the line, Ctrl-D or `quit` leaves.";

/// Terminal client for DiskDB.
#[derive(Parser, Debug)]
#[command(
    name = "diskdb-cli",
    version,
    about = "Terminal client for DiskDB",
    override_usage = "diskdb-cli [OPTIONS] [COMMAND [ARG]...]",
    disable_help_flag = true,
    after_help = AFTER_HELP
)]
pub struct Args {
    /// Server host name or address [default: 127.0.0.1]
    #[arg(short = 'h', long, value_name = "HOST", help_heading = "Connection")]
    host: Option<String>,

    /// Server TCP port [default: 6380]
    #[arg(short, long, value_name = "PORT", help_heading = "Connection")]
    port: Option<u16>,

    /// Connect through a Unix socket instead of TCP
    #[arg(short, long, value_name = "PATH", help_heading = "Connection")]
    socket: Option<PathBuf>,

    /// diskdb://[:password@]host[:port], diskdbs://... for TLS, or unix:///path
    #[arg(short, long, value_name = "URL", help_heading = "Connection")]
    url: Option<String>,

    /// Use TLS (the server runs with DISKDB_USE_TLS=true)
    #[arg(long, help_heading = "Connection")]
    tls: bool,

    /// PEM certificate (or CA) to trust for TLS, in addition to the system's
    #[arg(long, value_name = "FILE", help_heading = "Connection")]
    cacert: Option<PathBuf>,

    /// UNSAFE: do not verify the server's TLS certificate or host name
    #[arg(long, help_heading = "Connection")]
    insecure: bool,

    /// Ask for the password at a hidden prompt
    #[arg(long, help_heading = "Connection")]
    askpass: bool,

    /// Read the password from a file (one trailing newline is ignored)
    #[arg(long, value_name = "FILE", help_heading = "Connection")]
    password_file: Option<PathBuf>,

    /// Seconds to wait for the connection (and the TLS handshake); 0 = no limit
    #[arg(
        long,
        value_name = "SECONDS",
        default_value = "5",
        help_heading = "Connection"
    )]
    connect_timeout: f64,

    /// Seconds to wait for a reply; 0 = no limit
    #[arg(
        long,
        value_name = "SECONDS",
        default_value = "60",
        help_heading = "Connection"
    )]
    timeout: f64,

    /// Print replies without decoration: strings as they are, arrays one item per line
    /// (the default when standard output is not a terminal)
    #[arg(long, help_heading = "Output")]
    raw: bool,

    /// Print the terminal format, `(integer) 3`, also when standard output is not a terminal
    #[arg(long, conflicts_with = "raw", help_heading = "Output")]
    no_raw: bool,

    /// Print each reply as one line of JSON (strings that are not UTF-8 as {"base64": "..."})
    #[arg(long, conflicts_with_all = ["raw", "no_raw"], help_heading = "Output")]
    json: bool,

    /// Never use colours (also off when NO_COLOR is set or output is not a terminal)
    #[arg(long, help_heading = "Output")]
    no_color: bool,

    /// Read the last argument of COMMAND from standard input (one trailing newline is dropped)
    #[arg(short = 'x', help_heading = "Input")]
    stdin_arg: bool,

    /// Run the prompt loop even when standard input is not a terminal
    #[arg(long, help_heading = "Input")]
    repl: bool,

    /// List keys with SCAN, a batch at a time
    #[arg(long, help_heading = "Helpers")]
    scan: bool,

    /// With --scan: only keys that match this glob pattern (*, ?, [a-z])
    #[arg(
        long,
        value_name = "PATTERN",
        requires = "scan",
        help_heading = "Helpers"
    )]
    pattern: Option<String>,

    /// With --scan: only keys of this type (string, list, set, hash, zset, stream, json)
    #[arg(
        long = "type",
        value_name = "TYPE",
        requires = "scan",
        help_heading = "Helpers"
    )]
    key_type: Option<String>,

    /// With --scan: add the type and the time to live of each key
    #[arg(long, requires = "scan", help_heading = "Helpers")]
    long: bool,

    /// With --scan: keys the server looks at per round trip (SCAN's COUNT)
    #[arg(long, value_name = "N", default_value = "1000", requires = "scan",
          value_parser = clap::value_parser!(u32).range(1..=10000), help_heading = "Helpers")]
    count: u32,

    /// Print a line of server statistics every interval, until Ctrl-C
    #[arg(long, help_heading = "Helpers")]
    stat: bool,

    /// With --stat: count keys exactly with DBSIZE (walks every key) instead of RocksDB's estimate
    #[arg(long, requires = "stat", help_heading = "Helpers")]
    exact_keys: bool,

    /// Measure PING round-trip time continuously, until Ctrl-C
    #[arg(long, help_heading = "Helpers")]
    latency: bool,

    /// Seconds between lines of --stat and --latency
    #[arg(
        short = 'i',
        long,
        value_name = "SECONDS",
        default_value = "1",
        help_heading = "Helpers"
    )]
    interval: f64,

    /// With --stat or --latency: stop after this many lines or pings
    #[arg(long, value_name = "N", help_heading = "Helpers")]
    samples: Option<u64>,

    /// Print INFO, or one section of it, aligned
    #[arg(long, value_name = "SECTION", num_args = 0..=1, default_missing_value = "",
          help_heading = "Helpers")]
    info: Option<String>,

    /// Print the slow log as a table: the newest COUNT entries (default 10, -1 for all)
    #[arg(long, value_name = "COUNT", num_args = 0..=1, default_missing_value = "10",
          allow_negative_numbers = true, help_heading = "Helpers")]
    slowlog: Option<i64>,

    /// Print help
    #[arg(long, action = ArgAction::Help)]
    help: Option<bool>,

    /// The command to run; without one, the interactive prompt starts
    #[arg(
        trailing_var_arg = true,
        allow_hyphen_values = true,
        value_name = "COMMAND"
    )]
    command: Vec<OsString>,
}

/// An error that ends the program with status 1.
#[derive(Debug)]
pub struct Failure(pub String);

impl<E: std::error::Error> From<E> for Failure {
    fn from(e: E) -> Self {
        Failure(e.to_string())
    }
}

pub type Outcome<T> = Result<T, Failure>;

pub fn fail<T>(message: impl Into<String>) -> Outcome<T> {
    Err(Failure(message.into()))
}

/// Set by Ctrl-C while a helper mode runs, so that it can finish its line.
pub static INTERRUPTED: AtomicBool = AtomicBool::new(false);

pub fn interrupted() -> bool {
    INTERRUPTED.load(Ordering::Relaxed)
}

#[cfg(unix)]
extern "C" fn on_sigint(_signal: libc::c_int) {
    INTERRUPTED.store(true, Ordering::Relaxed);
}

/// Make Ctrl-C set [`INTERRUPTED`] instead of ending the process.
pub fn catch_ctrl_c() {
    #[cfg(unix)]
    // SAFETY: the handler only stores to an atomic, which is async-signal-safe.
    unsafe {
        libc::signal(
            libc::SIGINT,
            on_sigint as extern "C" fn(libc::c_int) as libc::sighandler_t,
        );
    }
}

fn seconds(value: f64, option: &str) -> Outcome<Option<Duration>> {
    if !value.is_finite() || value < 0.0 {
        return fail(format!("{option} must be a number of seconds, 0 or more"));
    }
    Ok((value > 0.0).then(|| Duration::from_secs_f64(value)))
}

fn read_password_file(path: &Path) -> Outcome<String> {
    let text = std::fs::read_to_string(path).map_err(|e| {
        Failure(format!(
            "cannot read --password-file {}: {e}",
            path.display()
        ))
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(metadata) = std::fs::metadata(path) {
            if metadata.permissions().mode() & 0o077 != 0 {
                eprintln!(
                    "warning: {} is readable by other users; consider `chmod 600 {}`",
                    path.display(),
                    path.display()
                );
            }
        }
    }
    let password = text.strip_suffix('\n').unwrap_or(&text);
    let password = password.strip_suffix('\r').unwrap_or(password);
    if password.is_empty() {
        return fail(format!("--password-file {} is empty", path.display()));
    }
    Ok(password.to_string())
}

/// Turn the command line into connection options.
fn connect_options(args: &Args) -> Outcome<ConnectOptions> {
    let mut tls = args.tls;
    let mut url_password = None;

    let target = if let Some(url) = &args.url {
        if args.host.is_some() || args.port.is_some() || args.socket.is_some() {
            return fail("--url cannot be combined with --host, --port or --socket");
        }
        let parsed = parse_url(url)?;
        tls |= parsed.tls;
        if parsed.password.is_some() {
            eprintln!(
                "warning: a password in --url is visible in the process list and is saved in \
                 your shell history; prefer --askpass, --password-file or DISKDB_CLI_PASSWORD"
            );
        }
        url_password = parsed.password;
        match parsed.target {
            UrlTarget::Tcp { host, port } => Target::Tcp { host, port },
            UrlTarget::Unix(path) => Target::Unix(path),
        }
    } else if let Some(path) = &args.socket {
        if args.host.is_some() || args.port.is_some() {
            return fail("--socket cannot be combined with --host or --port");
        }
        Target::Unix(path.clone())
    } else {
        Target::Tcp {
            host: args.host.clone().unwrap_or_else(|| "127.0.0.1".to_string()),
            port: args.port.unwrap_or(DEFAULT_PORT),
        }
    };

    if (args.cacert.is_some() || args.insecure) && !tls {
        return fail("--cacert and --insecure only apply with --tls (or a diskdbs:// URL)");
    }
    if tls && matches!(target, Target::Unix(_)) {
        return fail("TLS cannot be used with a Unix socket: the server's socket is always plain");
    }
    if args.insecure {
        eprintln!(
            "warning: --insecure: the server's certificate is NOT verified; \
             the connection can be intercepted"
        );
    }

    let password = if args.askpass {
        if args.password_file.is_some() {
            return fail("--askpass cannot be combined with --password-file");
        }
        let entered = rpassword::prompt_password("Password: ").map_err(|e| {
            Failure(format!(
                "cannot read the password from the terminal: {e}\n  hint: without a terminal, \
                 use --password-file FILE or the environment variable DISKDB_CLI_PASSWORD"
            ))
        })?;
        if entered.is_empty() {
            return fail("no password entered");
        }
        Some(entered)
    } else if let Some(path) = &args.password_file {
        Some(read_password_file(path)?)
    } else if url_password.is_some() {
        url_password
    } else {
        std::env::var("DISKDB_CLI_PASSWORD")
            .ok()
            .filter(|p| !p.is_empty())
    };

    Ok(ConnectOptions {
        target,
        tls: tls.then(|| TlsOptions {
            ca_cert: args.cacert.clone(),
            insecure: args.insecure,
        }),
        password,
        connect_timeout: seconds(args.connect_timeout, "--connect-timeout")?,
        io_timeout: seconds(args.timeout, "--timeout")?,
    })
}

#[cfg(unix)]
fn os_bytes(arg: &OsString) -> Vec<u8> {
    use std::os::unix::ffi::OsStrExt;
    arg.as_bytes().to_vec()
}

#[cfg(not(unix))]
fn os_bytes(arg: &OsString) -> Vec<u8> {
    arg.to_string_lossy().into_owned().into_bytes()
}

fn run(args: Args) -> Outcome<bool> {
    let stdout_is_terminal = io::stdout().is_terminal();
    let helpers = [
        args.scan,
        args.stat,
        args.latency,
        args.info.is_some(),
        args.slowlog.is_some(),
    ]
    .iter()
    .filter(|&&on| on)
    .count();

    // Replies to commands are printed raw when the output goes to a pipe or
    // a file, as redis-cli does, so that `$(diskdb-cli GET k)` is the value.
    // The helpers print their tables unless --raw or --json is given.
    let mode = if args.json {
        OutputMode::Json
    } else if args.raw || (helpers == 0 && !stdout_is_terminal && !args.no_raw) {
        OutputMode::Raw
    } else {
        OutputMode::Human
    };
    let color = stdout_is_terminal
        && !args.no_color
        && std::env::var_os("NO_COLOR").is_none_or(|v| v.is_empty());
    let printer = Printer::new(mode, color);

    if helpers > 1 {
        return fail("use only one of --scan, --stat, --latency, --info and --slowlog");
    }
    if helpers == 1 && (!args.command.is_empty() || args.stdin_arg || args.repl) {
        return fail(
            "--scan, --stat, --latency, --info and --slowlog do not take a command \
             (for `--info SECTION`, write the section right after --info)",
        );
    }
    if args.samples.is_some() && !(args.stat || args.latency) {
        return fail("--samples only applies with --stat or --latency");
    }

    let mut command: Vec<Vec<u8>> = args.command.iter().map(os_bytes).collect();

    // `diskdb-cli help [command]` needs no server.
    if command
        .first()
        .is_some_and(|name| name.eq_ignore_ascii_case(b"help"))
    {
        let topic: Vec<String> = command[1..]
            .iter()
            .map(|a| String::from_utf8_lossy(a).into_owned())
            .collect();
        let mut out = io::stdout().lock();
        let found = session::write_help(&mut out, &topic, printer.style())?;
        return Ok(found);
    }

    if args.stdin_arg {
        if command.is_empty() {
            return fail("-x needs a command: diskdb-cli -x SET key < file");
        }
        let mut last = Vec::new();
        io::stdin().lock().read_to_end(&mut last)?;
        if last.last() == Some(&b'\n') {
            last.pop();
            if last.last() == Some(&b'\r') {
                last.pop();
            }
        }
        command.push(last);
    }

    let options = connect_options(&args)?;
    let stdout = io::stdout();

    if helpers == 1 {
        let mut client = Client::connect(options)?;
        let mut out = io::BufWriter::new(stdout.lock());
        let ok = if args.scan {
            let scan = modes::ScanOptions {
                pattern: args.pattern.clone(),
                key_type: args.key_type.clone(),
                long: args.long,
                count: args.count,
            };
            modes::scan(&mut client, &scan, &printer, &mut out)?
        } else if args.stat {
            let interval = seconds(args.interval, "--interval")?
                .ok_or_else(|| Failure("--interval must be greater than 0".to_string()))?;
            modes::stat(
                &mut client,
                interval,
                args.samples,
                args.exact_keys,
                &printer,
                &mut out,
            )?
        } else if args.latency {
            let interval = seconds(args.interval, "--interval")?
                .ok_or_else(|| Failure("--interval must be greater than 0".to_string()))?;
            modes::latency(&mut client, interval, args.samples, &printer, &mut out)?
        } else if let Some(section) = &args.info {
            modes::info(&mut client, section, &printer, &mut out)?
        } else {
            modes::slowlog(&mut client, args.slowlog.unwrap_or(10), &printer, &mut out)?
        };
        out.flush()?;
        return Ok(ok);
    }

    if !command.is_empty() {
        let mut client = Client::connect(options)?;
        let reply = client.command(&command)?;
        let mut out = stdout.lock();
        printer.print(&mut out, &reply)?;
        out.flush()?;
        if let diskdb_cli::Value::Error(message) = &reply {
            session::explain_error(message, client.options().password.is_some());
            return Ok(false);
        }
        return Ok(true);
    }

    if io::stdin().is_terminal() {
        return interactive::run(options, printer);
    }
    if args.repl {
        return session::run_plain_repl(options, printer);
    }
    session::run_piped(options, printer)
}

fn main() -> ExitCode {
    // End quietly when the reader of our output goes away (`diskdb-cli ... | head`).
    #[cfg(unix)]
    // SAFETY: restoring the default action of SIGPIPE has no preconditions.
    unsafe {
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }

    let args = Args::parse();
    // Everything after the first word that is not an option belongs to the
    // command, so a misspelt option would be sent to the server as a command.
    if let Some(first) = args.command.first().and_then(|arg| arg.to_str()) {
        if first.starts_with('-') && first.len() > 1 {
            use clap::CommandFactory;
            Args::command()
                .error(
                    clap::error::ErrorKind::UnknownArgument,
                    format!("unexpected option '{first}' (options go before the command)"),
                )
                .exit();
        }
    }
    match run(args) {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::from(1),
        Err(Failure(message)) => {
            let _ = io::stdout().flush();
            eprintln!("diskdb-cli: {message}");
            ExitCode::from(1)
        }
    }
}
