//! Integration tests for the phase-0 binary: same assertions the Python
//! tests make, driven through the compiled binary (CARGO_BIN_EXE_tuxutil).

use std::process::Command;

const VERSION: &str = concat!(env!("CARGO_PKG_VERSION"), "\n");

fn tuxutil(args: &[&str]) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_tuxutil"))
        .args(args)
        .output()
        .expect("run tuxutil")
}

#[test]
fn version_is_bare_like_argparse() {
    let out = tuxutil(&["--version"]);
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&out.stdout), VERSION);
}

#[test]
fn version_works_with_dry_run() {
    let out = tuxutil(&["--dry-run", "--version"]);
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&out.stdout), VERSION);
}

#[test]
fn version_before_an_invalid_subcommand_wins_like_argparse() {
    // argparse's action="version" exits when it sees --version, before the
    // unknown subcommand is reported.
    let out = tuxutil(&["--version", "frobnicate"]);
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(String::from_utf8_lossy(&out.stdout), VERSION);
}

#[test]
fn version_after_a_subcommand_is_still_a_usage_error() {
    // Only the top-level parser knows --version; a subparser rejects it.
    let out = tuxutil(&["apps", "list", "--version"]);
    assert_eq!(out.status.code(), Some(2));
}

#[test]
fn help_lists_gui_without_launching_it() {
    let out = tuxutil(&["--help"]);
    assert!(out.status.success());
    let help = String::from_utf8_lossy(&out.stdout);
    assert!(help.contains("gui"));
    assert!(help.contains("--dry-run"), "{help}");
}

#[test]
fn unknown_subcommand_is_a_usage_error() {
    let out = tuxutil(&["frobnicate"]);
    assert_eq!(out.status.code(), Some(2));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        err.contains("unexpected argument") || err.contains("unrecognized"),
        "{err}"
    );
}
