//! Command line entry point. Port of `tuxutil/cli.py`: same flags, same
//! `--dry-run` semantics, same error mapping (one line, exit code preserved).

use clap::{CommandFactory, Parser, Subcommand};

use crate::system::{self, RunError};

#[derive(Parser)]
#[command(
    name = "tuxutil",
    about = "Winutil for Linux (Rust port in progress; the Python app is the shipping one until cutover)",
    disable_version_flag = true
)]
struct Cli {
    /// print commands instead of running them
    #[arg(long, global = true)]
    dry_run: bool,
    /// print the version (bare, like argparse's action="version")
    #[arg(long)]
    version: bool,
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand)]
enum Commands {}

/// Map a command failure to the one stderr line and exit code Python prints.
pub fn map_run_error(err: &RunError) -> (i32, String) {
    match err {
        RunError::NotFound(name) => (127, format!("Command not found (exit 127): {name}")),
        RunError::Failed { code, cmd } => {
            let code = if *code > 0 { *code } else { 1 };
            (
                code,
                format!("Command failed (exit {code}): {}", system::shell_join(cmd)),
            )
        }
    }
}

/// Run a command handler, mapping errors exactly like Python's cli.main().
pub fn dispatch(result: Result<i32, RunError>) -> i32 {
    match result {
        Ok(code) => code,
        Err(ref e) => {
            let (code, msg) = map_run_error(e);
            eprintln!("{msg}");
            code
        }
    }
}

pub fn main() -> i32 {
    let cli = Cli::parse();
    system::set_dry_run(cli.dry_run);
    if cli.version {
        println!("{}", env!("CARGO_PKG_VERSION"));
        return 0;
    }
    match cli.command {
        // Phase 0: no subcommands yet. Python opens the GUI here; the Rust GUI
        // is phase 6, so for now no arguments prints the help.
        None => {
            let mut cmd = Cli::command();
            let _ = cmd.print_help();
            eprintln!();
            2
        }
        Some(_) => unreachable!("no subcommands in phase 0"),
    }
}
