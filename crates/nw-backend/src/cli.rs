//! Command-line options answered before the backend starts.
//!
//! `nw-backend --version` and `nw-backend --help` print and exit 0 without
//! doing anything else: no log, settings file, data folder, database,
//! GStreamer, network or child process. Only the first argument is looked
//! at, and only an exact match counts, so every other command line (none,
//! `--supervise`, anything the supervisor or a restart forwards) starts the
//! backend as before.

use std::ffi::OsString;
use std::io::Write as _;

/// What the command line asks for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    /// `--version` or `-V`: print [`version_line`].
    Version,
    /// `--help` or `-h`: print [`USAGE`].
    Help,
    /// Anything else: run the backend.
    Run,
}

/// The command asked for by `args` (the arguments after the program name).
pub fn parse<I>(args: I) -> Command
where
    I: IntoIterator<Item = OsString>,
{
    match args.into_iter().next() {
        Some(first) if first == "--version" || first == "-V" => Command::Version,
        Some(first) if first == "--help" || first == "-h" => Command::Help,
        _ => Command::Run,
    }
}

/// `nw-backend <version>`, one line.
pub fn version_line() -> String {
    format!("nw-backend {}", env!("CARGO_PKG_VERSION"))
}

/// Shown by `nw-backend --help`.
pub const USAGE: &str = "\
Usage: nw-backend [--supervise]

The NeuroWatch recorder service. It runs until it is stopped.

Options:
  --supervise    run the recorder as a child process and start it again after a crash
  -V, --version  print the version and exit
  -h, --help     print this help and exit";

/// Print what `command` asks for on standard output. True when the process
/// should now exit 0; false for [`Command::Run`].
pub fn answer(command: Command) -> bool {
    let text = match command {
        Command::Version => version_line(),
        Command::Help => USAGE.to_owned(),
        Command::Run => return false,
    };
    // A closed pipe (`nw-backend --help | head -1`) is not an error here.
    let mut out = std::io::stdout().lock();
    let _ = writeln!(out, "{text}");
    let _ = out.flush();
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(args: &[&str]) -> Command {
        parse(args.iter().map(OsString::from))
    }

    #[test]
    fn version_and_help_are_recognized_as_the_first_argument() {
        assert_eq!(parsed(&["--version"]), Command::Version);
        assert_eq!(parsed(&["-V"]), Command::Version);
        assert_eq!(parsed(&["--help"]), Command::Help);
        assert_eq!(parsed(&["-h"]), Command::Help);
        assert_eq!(parsed(&["--version", "--supervise"]), Command::Version);
    }

    #[test]
    fn every_other_command_line_runs_the_backend() {
        assert_eq!(parsed(&[]), Command::Run);
        assert_eq!(parsed(&["--supervise"]), Command::Run);
        // The supervisor forwards its other arguments to the backend it runs.
        assert_eq!(parsed(&["--supervise", "--version"]), Command::Run);
        assert_eq!(parsed(&["--unknown"]), Command::Run);
        assert_eq!(parsed(&["-v"]), Command::Run);
        assert_eq!(parsed(&["--version=1"]), Command::Run);
        assert_eq!(parsed(&["version"]), Command::Run);
    }

    #[test]
    fn the_version_line_names_the_program_and_its_version() {
        assert_eq!(
            version_line(),
            format!("nw-backend {}", env!("CARGO_PKG_VERSION"))
        );
        assert!(!version_line().contains('\n'));
    }

    #[test]
    fn the_help_lists_every_option_the_backend_reads() {
        for option in ["--supervise", "--version", "-V", "--help", "-h"] {
            assert!(USAGE.contains(option), "{option} missing from the help");
        }
        assert_eq!(crate::supervise::FLAG, "--supervise");
    }

    #[test]
    fn only_version_and_help_end_the_process() {
        assert!(!answer(Command::Run));
    }
}
