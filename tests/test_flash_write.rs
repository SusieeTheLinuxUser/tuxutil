//! Integration tests for the `flash write` dry-run plan: every refusal the
//! Python app's test_flash.py checks, driven through the compiled binary in
//! TUXUTIL_FLASH_TEST_FILE mode against regular files under .work. No real
//! block device is ever touched.

use std::path::PathBuf;
use std::process::{Command, Output};

struct Fixture {
    dir: PathBuf,
    iso: PathBuf,
    stick: PathBuf,
}

impl Fixture {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "tuxutil-flashwrite-test-{}-{}-{}",
            tag,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let work = dir.join(".work");
        std::fs::create_dir_all(&work).unwrap();
        let iso = dir.join("test.iso");
        std::fs::write(&iso, vec![0u8; 100]).unwrap();
        let stick = work.join("stick.img");
        std::fs::write(&stick, vec![0u8; 1000]).unwrap();
        Fixture { dir, iso, stick }
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_tuxutil"))
            .args(args)
            .env("PATH", &self.dir) // no real tools visible
            .env("TUXUTIL_FLASH_TEST_FILE", "1")
            .env_remove("DISPLAY")
            .env_remove("WAYLAND_DISPLAY")
            .output()
            .expect("run tuxutil")
    }

    fn write_args(&self, extra: &[&str]) -> Vec<String> {
        let mut args = vec![
            "flash".to_string(),
            "write".to_string(),
            self.iso.to_string_lossy().into_owned(),
            self.stick.to_string_lossy().into_owned(),
            "--confirm".to_string(),
            self.stick.to_string_lossy().into_owned(),
        ];
        args.extend(extra.iter().map(|s| s.to_string()));
        args
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

#[test]
fn dry_run_write_plan_on_a_test_file() {
    let fx = Fixture::new("plan");
    let args = fx.write_args(&[]);
    let arg_refs: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
    let mut full: Vec<&str> = vec!["--dry-run"];
    full.extend(arg_refs);
    let out = fx.run(&full);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let text = stdout(&out);
    assert!(
        text.contains(&format!(
            "flash: dry-run; not unmounting or writing {}",
            fx.stick.display()
        )),
        "{text}"
    );
}

#[test]
fn confirm_must_equal_the_device_exactly() {
    let fx = Fixture::new("confirm");
    let mut args = fx.write_args(&[]);
    let n = args.len();
    args[n - 1] = "/dev/sdb".to_string(); // wrong confirm value
    let arg_refs: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
    let mut full: Vec<&str> = vec!["--dry-run"];
    full.extend(arg_refs);
    let out = fx.run(&full);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr(&out).contains("refusing: --confirm '/dev/sdb' does not exactly match the device"),
        "{}",
        stderr(&out)
    );
}

#[test]
fn test_mode_never_targets_dev() {
    let fx = Fixture::new("dev");
    let out = fx.run(&[
        "--dry-run",
        "flash",
        "write",
        fx.iso.to_str().unwrap(),
        "/dev/sda",
        "--confirm",
        "/dev/sda",
    ]);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr(&out).contains("refusing: test mode cannot target /dev"),
        "{}",
        stderr(&out)
    );
}

#[test]
fn missing_iso_is_refused() {
    let fx = Fixture::new("noiso");
    let out = fx.run(&[
        "--dry-run",
        "flash",
        "write",
        "/nonexistent.iso",
        fx.stick.to_str().unwrap(),
        "--confirm",
        fx.stick.to_str().unwrap(),
    ]);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr(&out).contains("refusing: ISO not found: /nonexistent.iso"),
        "{}",
        stderr(&out)
    );
}

#[test]
fn iso_bigger_than_target_is_refused() {
    let fx = Fixture::new("big");
    // shrink the stick below the 100-byte ISO
    std::fs::write(&fx.stick, vec![0u8; 50]).unwrap();
    let args = fx.write_args(&[]);
    let arg_refs: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
    let mut full: Vec<&str> = vec!["--dry-run"];
    full.extend(arg_refs);
    let out = fx.run(&full);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr(&out).contains("refusing: ISO is 100 bytes but the target is 50 bytes"),
        "{}",
        stderr(&out)
    );
}

#[test]
fn test_mode_only_allows_files_under_work() {
    let fx = Fixture::new("nowork");
    // Not under temp_dir(): TMPDIR could itself be /tmp/.work, which would
    // put a ".work" component into the target and break this test's premise.
    // The crate's target dir is writable during tests and TMPDIR-independent.
    let outside_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(format!(
        "target/tuxutil-nowork-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&outside_dir).unwrap();
    let outside = outside_dir.join("stick.img"); // not under .work
    std::fs::write(&outside, vec![0u8; 1000]).unwrap();
    let outside_str = outside.to_str().unwrap().to_string();
    assert!(
        !outside_str.split('/').any(|part| part == ".work"),
        "test premise broken: {outside_str} has a .work component"
    );
    let out = fx.run(&[
        "--dry-run",
        "flash",
        "write",
        fx.iso.to_str().unwrap(),
        &outside_str,
        "--confirm",
        &outside_str,
    ]);
    let _ = std::fs::remove_dir_all(&outside_dir);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr(&out).contains("refusing: test mode only allows a regular file under .work"),
        "{}",
        stderr(&out)
    );
}

#[test]
fn regular_file_outside_test_mode_is_refused() {
    let fx = Fixture::new("notest");
    let out = Command::new(env!("CARGO_BIN_EXE_tuxutil"))
        .args([
            "--dry-run",
            "flash",
            "write",
            fx.iso.to_str().unwrap(),
            fx.stick.to_str().unwrap(),
            "--confirm",
            fx.stick.to_str().unwrap(),
        ])
        .env("PATH", &fx.dir)
        .env_remove("TUXUTIL_FLASH_TEST_FILE")
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr(&out).contains("is not a block device"),
        "{}",
        stderr(&out)
    );
}

#[test]
fn write_without_dry_run_refuses_until_phase_4() {
    // Even with every check passing, the Rust binary must not write anything yet.
    let fx = Fixture::new("nowrite");
    // ISO bytes differ from the target's, so any write — truncating or not —
    // changes the full contents and would be caught below.
    std::fs::write(&fx.iso, vec![0xAB; 100]).unwrap();
    let before = std::fs::read(&fx.stick).unwrap();
    let args = fx.write_args(&[]);
    let arg_refs: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
    let out = fx.run(&arg_refs);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr(&out).contains("not ported to Rust yet (phase 4)"),
        "{}",
        stderr(&out)
    );
    // and the target file is untouched, byte for byte
    assert_eq!(std::fs::read(&fx.stick).unwrap(), before);
}
