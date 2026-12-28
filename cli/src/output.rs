//! How replies are written to standard output.

use diskdb_cli::format::{self, Style};
use diskdb_cli::Value;
use std::io::{self, Write};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputMode {
    Human,
    Raw,
    Json,
}

#[derive(Debug, Clone, Copy)]
pub struct Printer {
    pub mode: OutputMode,
    color: bool,
}

impl Printer {
    pub fn new(mode: OutputMode, color: bool) -> Printer {
        Printer {
            mode,
            color: color && mode == OutputMode::Human,
        }
    }

    pub fn style(&self) -> Style {
        Style { color: self.color }
    }

    /// Write one reply in the chosen format.
    pub fn print(&self, out: &mut dyn Write, value: &Value) -> io::Result<()> {
        match self.mode {
            OutputMode::Human => out.write_all(format::human(value, self.style()).as_bytes()),
            OutputMode::Raw => out.write_all(&format::raw(value)),
            OutputMode::Json => out.write_all(format::json_line(value).as_bytes()),
        }
    }
}
