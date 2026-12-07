//! Integration tests for `tuxutil iso`: same assertions as tests/test_isodl.py's
//! listing/dry-run tests, driven through the compiled binary. No network.

use std::process::{Command, Output};

fn run(args: &[&str], extra_env: &[(&str, &str)]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_tuxutil"));
    cmd.args(args).env_remove("TUXUTIL_DOWNLOAD_URL");
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    cmd.output().expect("run tuxutil")
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

#[test]
fn iso_list_json_shape() {
    let out = run(&["iso", "list", "--json"], &[]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let rows: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    let rows = rows.as_array().unwrap();
    assert_eq!(rows.len(), 11);
    for row in rows {
        for key in ["id", "name", "kind", "direct", "page", "notes"] {
            assert!(row.get(key).is_some(), "missing {key} in {row}");
        }
        assert!(matches!(row["kind"].as_str(), Some("linux" | "windows")));
    }
    let win = rows.iter().find(|r| r["id"] == "windows-11").unwrap();
    assert_eq!(win["direct"], false);
    assert_eq!(win["kind"], "windows");
}

#[test]
fn iso_list_requires_json_flag_like_python() {
    // argparse has required=True for --json here; keep the same contract.
    let out = run(&["iso", "list"], &[]);
    assert_eq!(out.status.code(), Some(2));
}

#[test]
fn dry_run_download_catalog_id() {
    let dir = std::env::temp_dir().join(format!("tuxutil-iso-test-{}", std::process::id()));
    let out = run(
        &[
            "--dry-run",
            "iso",
            "download",
            "arch",
            "-o",
            dir.join("a.iso").to_str().unwrap(),
        ],
        &[("HOME", "/home/tester")],
    );
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let dest = dir.join("a.iso").to_string_lossy().into_owned();
    assert_eq!(stdout(&out), format!("Would download arch to {dest}\n"));
}

#[test]
fn dry_run_download_url_uses_the_host_name() {
    let out = run(
        &[
            "--dry-run",
            "iso",
            "download",
            "https://example.com/files/win.iso",
            "--dir",
            "/tmp/dl",
        ],
        &[("HOME", "/home/tester")],
    );
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(stdout(&out), "Would download example.com to /tmp/dl\n");
}

#[test]
fn dry_run_download_defaults_to_downloads_folder() {
    let out = run(
        &["--dry-run", "iso", "download", "arch"],
        &[("HOME", "/home/tester")],
    );
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(
        stdout(&out),
        "Would download arch to /home/tester/Downloads\n"
    );
}

#[test]
fn download_target_from_env() {
    let out = run(
        &["--dry-run", "iso", "download"],
        &[
            ("TUXUTIL_DOWNLOAD_URL", "https://example.com/x.iso"),
            ("HOME", "/home/tester"),
        ],
    );
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(
        stdout(&out),
        "Would download example.com to /home/tester/Downloads\n"
    );
}

#[test]
fn missing_target_is_an_error() {
    let out = run(
        &["--dry-run", "iso", "download"],
        &[("HOME", "/home/tester")],
    );
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr(&out)
            .contains("Download failed: TARGET is required: a catalog ID or an http(s) URL."),
        "{}",
        stderr(&out)
    );
}

#[test]
fn non_direct_catalog_entry_is_refused() {
    let out = run(&["--dry-run", "iso", "download", "windows-11"], &[]);
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("Windows 11 has no direct download; open https://www.microsoft.com/software-download/windows11 in a browser."), "{}", stderr(&out));
}

#[test]
fn bad_target_and_bad_sha256_are_refused() {
    let out = run(&["--dry-run", "iso", "download", "ftp://x/y.iso"], &[]);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr(&out).contains("TARGET must be a direct catalog ID or an http(s) URL."),
        "{}",
        stderr(&out)
    );

    let out = run(
        &["--dry-run", "iso", "download", "arch", "--sha256", "xyz"],
        &[],
    );
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr(&out).contains("--sha256 must contain exactly 64 hexadecimal characters."),
        "{}",
        stderr(&out)
    );

    // 64 hex chars passes validation and reaches the dry-run line
    let ok = "0123456789abcdef".repeat(4);
    let out = run(
        &[
            "--dry-run",
            "iso",
            "download",
            "arch",
            "--sha256",
            &ok,
            "-o",
            "/tmp/x.iso",
        ],
        &[],
    );
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert!(
        stdout(&out).contains("Would download arch to /tmp/x.iso"),
        "{}",
        stdout(&out)
    );
}

#[test]
fn dry_run_download_expands_named_user_in_output() {
    // ~root resolves through the passwd database to /root (dry-run only prints).
    let out = run(
        &["--dry-run", "iso", "download", "arch", "-o", "~root/x.iso"],
        &[("HOME", "/home/tester")],
    );
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(stdout(&out), "Would download arch to /root/x.iso\n");
}

#[test]
fn download_without_dry_run_refuses_until_phase_5() {
    // A test-owned temp dir, never a shared /tmp path.
    let dir = std::env::temp_dir().join(format!(
        "tuxutil-iso-nowrite-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let target = dir.join("should-not-exist.iso");
    let out = run(
        &["iso", "download", "arch", "-o", target.to_str().unwrap()],
        &[],
    );
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr(&out).contains("not ported to Rust yet (phase 5)"),
        "{}",
        stderr(&out)
    );
    assert!(!target.exists());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn empty_target_is_the_required_error_not_a_url_error() {
    // Python: `if not target: raise ValueError("TARGET is required: ...")` —
    // for an empty argv TARGET and for an empty TUXUTIL_DOWNLOAD_URL alike.
    let out = run(
        &["--dry-run", "iso", "download", ""],
        &[("HOME", "/home/tester")],
    );
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr(&out)
            .contains("Download failed: TARGET is required: a catalog ID or an http(s) URL."),
        "{}",
        stderr(&out)
    );
    let out = run(
        &["--dry-run", "iso", "download"],
        &[("TUXUTIL_DOWNLOAD_URL", "")],
    );
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr(&out).contains("TARGET is required: a catalog ID or an http(s) URL."),
        "{}",
        stderr(&out)
    );
    // an empty argv TARGET falls back to the env var, like Python's `or`
    let out = run(
        &["--dry-run", "iso", "download", ""],
        &[
            ("TUXUTIL_DOWNLOAD_URL", "https://example.com/x.iso"),
            ("HOME", "/home/tester"),
        ],
    );
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(
        stdout(&out),
        "Would download example.com to /home/tester/Downloads\n"
    );
}

#[test]
fn empty_output_and_dir_fall_back_to_downloads_like_python() {
    // Python: `if args.output` / `if args.dir` — "" counts as unset.
    let out = run(
        &["--dry-run", "iso", "download", "arch", "-o", ""],
        &[("HOME", "/home/tester")],
    );
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(
        stdout(&out),
        "Would download arch to /home/tester/Downloads\n"
    );
    let out = run(
        &["--dry-run", "iso", "download", "arch", "--dir", ""],
        &[("HOME", "/home/tester")],
    );
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(
        stdout(&out),
        "Would download arch to /home/tester/Downloads\n"
    );
}

#[test]
fn url_validation_matches_urlsplit_and_refuses_userinfo() {
    // urlsplit rejects these (empty netloc); WHATWG Url accepted https:///x.iso.
    for bad in ["https:///x.iso", "https:example.com/x.iso", "https://"] {
        let out = run(&["--dry-run", "iso", "download", bad], &[]);
        assert_eq!(out.status.code(), Some(1), "{bad}");
        assert!(
            stderr(&out).contains("TARGET must be a direct catalog ID or an http(s) URL."),
            "{bad}: {}",
            stderr(&out)
        );
    }
    // userinfo is refused (Python's _check_url does the same at request time)
    let out = run(
        &[
            "--dry-run",
            "iso",
            "download",
            "https://user:pw@example.com/x.iso",
        ],
        &[],
    );
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr(&out).contains("Links with a user name or password are not supported."),
        "{}",
        stderr(&out)
    );
    // a space in the host is accepted by urlsplit and printed un-punycoded
    let out = run(
        &[
            "--dry-run",
            "iso",
            "download",
            "https://exa mple.com/x.iso",
            "--dir",
            "/tmp/dl",
        ],
        &[("HOME", "/home/tester")],
    );
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(stdout(&out), "Would download exa mple.com to /tmp/dl\n");
    // an unbalanced bracket in the authority is refused; balanced IPv6 is fine
    for bad in ["https://ex[ample.com/x.iso", "https://example.com]/x.iso"] {
        let out = run(&["--dry-run", "iso", "download", bad], &[]);
        assert_eq!(out.status.code(), Some(1), "{bad}");
        assert!(
            stderr(&out).contains("TARGET must be a direct catalog ID or an http(s) URL."),
            "{bad}: {}",
            stderr(&out)
        );
    }
    let out = run(
        &[
            "--dry-run",
            "iso",
            "download",
            "http://[::1]:8080/x.iso",
            "--dir",
            "/tmp/dl",
        ],
        &[("HOME", "/home/tester")],
    );
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(stdout(&out), "Would download ::1 to /tmp/dl\n");
    // leading whitespace is stripped before URL validation
    let out = run(
        &[
            "--dry-run",
            "iso",
            "download",
            "  https://example.com/x.iso",
            "--dir",
            "/tmp/dl",
        ],
        &[("HOME", "/home/tester")],
    );
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(stdout(&out), "Would download example.com to /tmp/dl\n");
}
