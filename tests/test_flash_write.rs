//! Integration tests for `flash write` / `flash _write`: the refusals the
//! Python app's test_flash.py checks, plus the real writer running against a
//! regular file under .work in TUXUTIL_FLASH_TEST_FILE mode, with stub
//! xorriso/7z on PATH. No real block device is ever touched.

mod common;

use common::write_stub;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

const BIN: &str = env!("CARGO_BIN_EXE_tuxutil");

struct Fixture {
    dir: PathBuf,
    work: PathBuf,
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
        let iso = work.join("test.iso");
        std::fs::write(&iso, vec![0x42u8; 100]).unwrap();
        let stick = work.join("stick.img");
        std::fs::write(&stick, vec![0u8; 1000]).unwrap();
        // Stub xorriso/7z so detect_mode sees a hybrid, non-Windows ISO and
        // picks the raw path without needing real ISOs.
        write_stub(
            &dir,
            "xorriso",
            "echo 'System area summary: MBR isohybrid cyl-align-off GPT'; exit 0",
        );
        write_stub(&dir, "7z", "if [ \"$1\" = l ]; then echo '----------'; echo 'Path = README.TXT'; echo 'Size = 10'; exit 0; fi; exit 0");
        Fixture {
            dir,
            work,
            iso,
            stick,
        }
    }

    fn run(&self, args: &[&str]) -> Output {
        self.run_env(args, &[], &[])
    }

    /// extra_env: extra variables; removed: variables to remove.
    fn run_env(&self, args: &[&str], extra_env: &[(&str, &str)], removed: &[&str]) -> Output {
        let mut cmd = Command::new(BIN);
        // Stubs first so they win for their own names (a stub sfdisk/mkfs
        // leaves a marker if it ever runs); the rest of PATH stays visible so
        // stub scripts can use ordinary tools like mkdir.
        let path = format!(
            "{}:{}",
            self.dir.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        cmd.args(args)
            .env("PATH", path)
            .env("TUXUTIL_FLASH_TEST_FILE", "1")
            .env("TUXUTIL_FLASH_WORK", &self.work)
            .env_remove("DISPLAY")
            .env_remove("WAYLAND_DISPLAY");
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        for k in removed {
            cmd.env_remove(k);
        }
        cmd.output().expect("run tuxutil")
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

    fn run_write(&self, extra: &[&str]) -> Output {
        let args = self.write_args(extra);
        let arg_refs: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
        self.run(&arg_refs)
    }

    fn run_dry_write(&self, extra: &[&str]) -> Output {
        let args = self.write_args(extra);
        let arg_refs: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
        let mut full: Vec<&str> = vec!["--dry-run"];
        full.extend(arg_refs);
        self.run(&full)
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

// --- refusals (parity with tests/test_flash.py WriteGuardTest) ---

#[test]
fn dry_run_write_plan_on_a_test_file() {
    let fx = Fixture::new("plan");
    let before = std::fs::read(&fx.stick).unwrap();
    let out = fx.run_dry_write(&[]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let text = stdout(&out);
    assert!(
        text.contains(&format!(
            "flash: dry-run; not unmounting or writing {}",
            fx.stick.display()
        )),
        "{text}"
    );
    // dry-run never writes
    assert_eq!(std::fs::read(&fx.stick).unwrap(), before);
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
fn test_mode_refuses_a_symlink_into_dev() {
    let fx = Fixture::new("devlink");
    let link = fx.work.join("stick-link");
    #[cfg(unix)]
    std::os::unix::fs::symlink("/dev/sda", &link).unwrap();
    let out = fx.run(&[
        "--dry-run",
        "flash",
        "write",
        fx.iso.to_str().unwrap(),
        link.to_str().unwrap(),
        "--confirm",
        link.to_str().unwrap(),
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
fn empty_iso_is_refused() {
    let fx = Fixture::new("emptyiso");
    std::fs::write(&fx.iso, b"").unwrap();
    let out = fx.run_dry_write(&[]);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr(&out).contains("refusing: ISO is empty"),
        "{}",
        stderr(&out)
    );
}

#[test]
fn iso_bigger_than_target_is_refused() {
    let fx = Fixture::new("big");
    // shrink the stick below the 100-byte ISO
    std::fs::write(&fx.stick, vec![0u8; 50]).unwrap();
    let out = fx.run_dry_write(&[]);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr(&out).contains("refusing: ISO is 100 bytes but the target is 50 bytes"),
        "{}",
        stderr(&out)
    );
}

#[test]
fn zero_size_target_is_refused() {
    let fx = Fixture::new("zero");
    std::fs::write(&fx.stick, b"").unwrap();
    let out = fx.run_dry_write(&[]);
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("zero-size"), "{}", stderr(&out));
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
    let out = fx.run_env(
        &[
            "--dry-run",
            "flash",
            "write",
            fx.iso.to_str().unwrap(),
            fx.stick.to_str().unwrap(),
            "--confirm",
            fx.stick.to_str().unwrap(),
        ],
        &[],
        &["TUXUTIL_FLASH_TEST_FILE"],
    );
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr(&out).contains("is not a block device"),
        "{}",
        stderr(&out)
    );
}

// --- the real writer, on a regular file (test mode) ---

#[test]
fn failed_inspector_never_starts_a_write() {
    for (tool, failure) in [
        ("7z", "kill -KILL $$"),
        ("xorriso", "kill -KILL $$"),
        ("xorriso", "exit 5"),
    ] {
        let fx = Fixture::new(tool);
        write_stub(
            &fx.dir,
            tool,
            &format!("echo 'System area summary: MBR'; {failure}"),
        );
        let out = fx.run_write(&[]);
        assert_eq!(std::fs::read(&fx.stick).unwrap(), vec![0; 1000], "{tool}");
        assert!(!out.status.success(), "{tool}: {}", stdout(&out));
        assert!(stderr(&out).contains(tool), "{}", stderr(&out));
    }
}

#[test]
fn raw_write_round_trip_via_the_binary() {
    let fx = Fixture::new("roundtrip");
    // a payload bigger than one 1 MiB block, with a recognizable tail
    let mut payload: Vec<u8> = (0..3 * 1024 * 1024 + 7u32)
        .map(|i| (i % 253) as u8)
        .collect();
    payload.extend_from_slice(b"END");
    std::fs::write(&fx.iso, &payload).unwrap();
    std::fs::write(&fx.stick, vec![0u8; payload.len() + 4096]).unwrap();
    let out = fx.run_write(&[]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let text = stdout(&out);
    assert!(text.contains("flash: mode raw (hybrid ISO)"), "{text}");
    assert!(text.contains("flash: verified raw write"), "{text}");
    assert!(text.contains("@progress 100 verified"), "{text}");
    let got = std::fs::read(&fx.stick).unwrap();
    assert_eq!(
        &got[..payload.len()],
        &payload[..],
        "the ISO bytes landed on the target"
    );
    // the tail past the ISO is untouched
    assert_eq!(&got[payload.len()..], &vec![0u8; 4096][..]);
}

#[test]
fn raw_write_no_verify_skips_the_readback() {
    let fx = Fixture::new("noverify");
    let payload: Vec<u8> = (0..2 * 1024 * 1024u32).map(|i| (i % 251) as u8).collect();
    std::fs::write(&fx.iso, &payload).unwrap();
    std::fs::write(&fx.stick, vec![0u8; payload.len()]).unwrap();
    let out = fx.run_write(&["--no-verify"]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let text = stdout(&out);
    assert!(text.contains("@progress 100 written"), "{text}");
    assert!(!text.contains("verified raw write"), "{text}");
    assert_eq!(std::fs::read(&fx.stick).unwrap(), payload);
}

#[test]
fn changed_raw_source_is_not_verified() {
    // A hard link makes the write itself change the source mtime deterministically.
    let fx = Fixture::new("source-changed");
    std::fs::remove_file(&fx.stick).unwrap();
    std::fs::hard_link(&fx.iso, &fx.stick).unwrap();
    for flags in [&[][..], &["--no-verify"][..]] {
        std::fs::File::open(&fx.iso)
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH)
            .unwrap();
        let out = fx.run_write(flags);
        assert!(stderr(&out).contains("ISO changed"), "{}", stdout(&out));
        assert!(!stdout(&out).contains("verified raw write"));
    }
}

#[test]
fn write_raw_library_round_trip() {
    // The same round trip through the library, like Python's
    // test_raw_write_round_trip calling flash.write_raw directly. Test mode
    // is passed explicitly, not via the process environment.
    let dir = std::env::temp_dir().join(format!(
        "tuxutil-flashlib-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let work = dir.join(".work");
    std::fs::create_dir_all(&work).unwrap();
    let payload: Vec<u8> = (0..64 * 1024u32).map(|i| (i % 247) as u8).collect();
    let iso = work.join("payload.iso");
    let target = work.join("disk.img");
    std::fs::write(&iso, &payload).unwrap();
    std::fs::write(&target, vec![0u8; payload.len()]).unwrap();
    tuxutil::flash::write_raw_with(
        iso.to_str().unwrap(),
        target.to_str().unwrap(),
        false,
        true,
        true, // test mode, explicit
        payload.len() as u64,
        0, // regular file: no rdev binding
        None,
    )
    .unwrap();
    assert_eq!(std::fs::read(&target).unwrap(), payload);
    let _ = std::fs::remove_dir_all(&dir);
}

// --- cancellation (parity with the Python cancel_on_stdin_eof tests) ---

/// A 64 MiB sparse ISO whose last bytes are "END", and an equally sized target.
fn big_writer_fixture(tag: &str) -> Fixture {
    let fx = Fixture::new(tag);
    let size: u64 = 64 * 1024 * 1024;
    let iso = fx.work.join("big.iso");
    let stick = fx.work.join("big.img");
    let f = std::fs::File::create(&iso).unwrap();
    f.set_len(size - 3).unwrap();
    drop(f);
    use std::os::unix::fs::FileExt;
    let f = std::fs::File::options().write(true).open(&iso).unwrap();
    f.write_all_at(b"END", size - 3).unwrap();
    drop(f);
    std::fs::write(&stick, vec![0u8; 0]).unwrap();
    let f = std::fs::File::create(&stick).unwrap();
    f.set_len(size).unwrap();
    drop(f);
    let out = Fixture {
        iso,
        stick,
        dir: fx.dir.clone(),
        work: fx.work.clone(),
    };
    // fx's Drop would delete the directory the returned fixture points at.
    std::mem::forget(fx);
    out
}

fn spawn_writer(fx: &Fixture, extra: &[&str], stdin: Stdio) -> std::process::Child {
    spawn_writer_env(fx, extra, stdin, &[])
}

fn spawn_writer_env(
    fx: &Fixture,
    extra: &[&str],
    stdin: Stdio,
    extra_env: &[(&str, &str)],
) -> std::process::Child {
    let mut args = vec![
        "flash".to_string(),
        "write".to_string(),
        fx.iso.to_string_lossy().into_owned(),
        fx.stick.to_string_lossy().into_owned(),
        "--confirm".to_string(),
        fx.stick.to_string_lossy().into_owned(),
        "--no-verify".to_string(),
    ];
    args.extend(extra.iter().map(|s| s.to_string()));
    let path = format!(
        "{}:{}",
        fx.dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let mut cmd = Command::new(BIN);
    cmd.args(&args)
        .env("PATH", path)
        .env("TUXUTIL_FLASH_TEST_FILE", "1")
        .env("TUXUTIL_FLASH_WORK", &fx.work)
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .stdin(stdin)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    cmd.spawn().expect("spawn tuxutil")
}

/// Close the writer's stdin, the GUI's cancel, while a stubbed xorriso runs. `on_term` is
/// what that tool does with SIGTERM, as in `trap`: `-` to die of it, `''` to ignore it.
fn cancel_during_the_inspection(tag: &str, on_term: &str) {
    let fx = big_writer_fixture(tag);
    // The xorriso stub says it started (marker file) and then blocks. Closing stdin
    // only after that marker makes the cancel deterministic: the writer can no
    // longer finish the write before the cancel lands.
    let marker = fx.dir.join("xorriso-started");
    write_stub(
        &fx.dir,
        "xorriso",
        // exec: the tracked PID must BE the blocking process, not a shell
        // whose child (sleep) would survive the reaper's SIGTERM.
        &format!(
            r#"trap {on_term} TERM
             echo $$ > "$TUXUTIL_STUB_MARKER.new"; mv "$TUXUTIL_STUB_MARKER.new" "$TUXUTIL_STUB_MARKER"
             exec sleep 60"#
        ),
    );
    let mut child = spawn_writer_env(
        &fx,
        &["--cancel-on-eof"],
        Stdio::piped(),
        &[("TUXUTIL_STUB_MARKER", marker.to_str().unwrap())],
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
    while !marker.exists() {
        assert!(
            std::time::Instant::now() < deadline,
            "the writer never reached the stubbed inspection stage"
        );
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let cancelled = std::time::Instant::now();
    drop(child.stdin.take());
    let out = child.wait_with_output().expect("wait");
    let text =
        String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(143), "{text}");
    assert!(text.contains("cancelled"), "{text}");
    assert!(cancelled.elapsed().as_secs() < 30, "the cancel hung");
    let pid = std::fs::read_to_string(&marker).unwrap();
    // Gone, or dead and not cleaned up yet: then its command line is empty.
    let running = std::fs::read(format!("/proc/{}/cmdline", pid.trim())).unwrap_or_default();
    assert!(running.is_empty(), "the tool still runs");
    let target = std::fs::read(&fx.stick).unwrap();
    assert_eq!(
        target,
        vec![0u8; target.len()],
        "the cancel landed before any byte was written"
    );
}

#[test]
fn closing_stdin_stops_the_writer_when_asked() {
    cancel_during_the_inspection("cancel", "-");
}

/// Takes 10 s: the writer waits that long (STOP_WAIT) before it kills the tool.
#[test]
fn a_tool_that_ignores_the_cancel_is_killed() {
    cancel_during_the_inspection("stubborn", "''");
}

#[test]
fn closed_stdin_cannot_stop_a_flash_unless_asked() {
    let fx = big_writer_fixture("nocancel");
    let child = spawn_writer(&fx, &[], Stdio::null());
    let out = child.wait_with_output().expect("wait");
    let text =
        String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(0), "{text}");
    assert!(!text.contains("cancelled"), "{text}");
    let target = std::fs::read(&fx.stick).unwrap();
    assert!(target.ends_with(b"END"), "the full ISO was written");
}

/// The GUI can die in the middle of a Windows flash. The running tool must stop, and
/// the extracted files (5 GB and more) must not stay in /var/tmp.
#[test]
fn losing_the_gui_stops_the_tool_and_removes_the_scratch_folder() {
    // First every pipe closes at once, as when the GUI dies; then only stdout.
    for (tag, code) in [("deadgui", 143), ("nostdout", 1)] {
        let fx = Fixture::new(tag);
        write_stub(
            &fx.dir,
            "7z",
            r#"here=$(dirname "$0"); case "$1" in
             l) printf '%s\n' '----------' 'Path = sources/install.wim' 'Size = 4096' 'Folder = -' '';;
             x) for a in "$@"; do case "$a" in -o*) mkdir -p "${a#-o}/sources";; esac; done
                echo $$ > "$here/pid.new"; mv "$here/pid.new" "$here/pid"
                while [ -e "$0" ] && [ ! -e "$here/go" ]; do sleep 0.02; done;;
           esac"#,
        );
        write_stub(&fx.dir, "xorriso", "echo 'No System Area was loaded'");
        for tool in ["sfdisk", "mkfs.vfat", "mcopy", "wimlib-imagex"] {
            write_stub(&fx.dir, tool, "exit 0");
        }
        let mut child = spawn_writer(&fx, &["--cancel-on-eof"], Stdio::piped());
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        let pid = loop {
            if let Ok(pid) = std::fs::read_to_string(fx.dir.join("pid")) {
                break pid;
            }
            assert!(std::time::Instant::now() < deadline, "7z never started");
            std::thread::sleep(std::time::Duration::from_millis(20));
        };
        let stdin = child.stdin.take(); // wait() would close it, which is a cancel
        drop(child.stdout.take());
        if tag == "deadgui" {
            drop((child.stderr.take(), stdin));
        } else {
            std::mem::forget(stdin);
            std::fs::write(fx.dir.join("go"), "").unwrap();
        }
        assert_eq!(child.wait().unwrap().code(), Some(code), "{tag}");
        assert!(
            !Path::new("/proc").join(pid.trim()).exists(),
            "{tag}: 7z still runs"
        );
        let left: Vec<_> = std::fs::read_dir(&fx.work)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|name| name.starts_with("tuxutil-flash-"))
            .collect();
        assert!(left.is_empty(), "{tag}: scratch left behind: {left:?}");
    }
}

// --- the Windows (FAT hybrid) path, refused before any wipe ---

#[test]
fn recheck_card_before_format() {
    // Isolate the fake tool PATH from the other tests in this process.
    if std::env::var_os("TUXUTIL_TEST_CARD").is_none() {
        let fx = Fixture::new("card-tools");
        write_stub(
            &fx.dir,
            "sfdisk",
            r#"
            if [ "$1" = --json ]; then
                echo '{"partitiontable":{"partitions":[{"start":2048,"size":4096}]}}'
            else
                echo partitioned > "$TUXUTIL_TEST_CARD"
            fi
        "#,
        );
        write_stub(
            &fx.dir,
            "mkfs.vfat",
            r#"echo formatted > "$TUXUTIL_TEST_CARD""#,
        );
        let status = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "recheck_card_before_format"])
            .env("PATH", &fx.dir)
            .env("TUXUTIL_TEST_CARD", fx.dir.join("stage"))
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }
    let stage = PathBuf::from(std::env::var_os("TUXUTIL_TEST_CARD").unwrap());
    for swapped in [true, false] {
        let target = stage.parent().unwrap().join(".work/stick.img");
        let target = target.to_str().unwrap();
        let result = tuxutil::flash::partition_and_format_on(target, target, false, true, || {
            let seq = if swapped && stage.exists() { 18 } else { 17 };
            if seq != 17 {
                return Err(tuxutil::flash::refuse("diskseq mismatch".into()));
            }
            Ok(())
        });
        assert_eq!(result.is_err(), swapped);
        let expected = if swapped { "partitioned" } else { "formatted" };
        assert_eq!(std::fs::read_to_string(&stage).unwrap().trim(), expected);
    }
}

#[test]
fn windows_path_refuses_a_too_small_target_before_wiping() {
    let fx = Fixture::new("winsmall");
    // 7z lists a sources/install.wim (so detect_mode picks "windows") and
    // "extracts" it as a 4096-byte file. sfdisk/mkfs/mcopy are stubs that
    // leave a marker if they ever run: the refusal must happen first.
    write_stub(
        &fx.dir,
        "7z",
        r#"case "$1" in
             l) printf '%s\n' '----------' 'Path = sources/install.wim' 'Size = 4096' 'Folder = -' ''; exit 0;;
             x) dest=""; for a in "$@"; do case "$a" in -o*) dest="${a#-o}";; esac; done
                mkdir -p "$dest/sources"; head -c 4096 /dev/zero > "$dest/sources/install.wim"; exit 0;;
           esac; exit 0"#,
    );
    write_stub(
        &fx.dir,
        "xorriso",
        "echo 'xorriso : NOTE : No System Area was loaded'; exit 0",
    );
    for tool in ["sfdisk", "mkfs.vfat", "mcopy", "wimlib-imagex"] {
        write_stub(
            &fx.dir,
            tool,
            &format!("touch \"$(dirname \"$0\")/{tool}-ran\"; exit 1"),
        );
    }
    std::fs::write(&fx.stick, vec![0u8; 1024]).unwrap();
    let out = fx.run_write(&[]);
    assert_eq!(out.status.code(), Some(1), "{}", stdout(&out));
    assert!(
        stderr(&out).contains("refusing: files are 4096 bytes and the target is 1024 bytes"),
        "{}",
        stderr(&out)
    );
    // nothing was wiped, and the scratch extract is cleaned up
    assert_eq!(std::fs::read(&fx.stick).unwrap(), vec![0u8; 1024]);
    for tool in ["sfdisk", "mkfs.vfat", "mcopy", "wimlib-imagex"] {
        assert!(
            !fx.dir.join(format!("{tool}-ran")).exists(),
            "{tool} must not run before the size refusal"
        );
    }
    let leftovers: Vec<_> = std::fs::read_dir(&fx.work)
        .unwrap()
        .flatten()
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with("tuxutil-flash-")
        })
        .collect();
    assert!(leftovers.is_empty(), "scratch left behind: {leftovers:?}");
}

// --- the FAT path end to end on an image file (needs sfdisk/mkfs.vfat/mcopy) ---

fn have_tools(tools: &[&str]) -> bool {
    let path = std::env::var_os("PATH").unwrap_or_default();
    tools
        .iter()
        .all(|t| std::env::split_paths(&path).any(|d| d.join(t).is_file()))
}

/// Real sfdisk/mkfs.vfat/mcopy against a regular image file. The default test
/// suite uses fixtures and stub executables only (AGENTS.md), so this runs
/// only when explicitly opted in: TUXUTIL_FLASH_REAL_FAT_TEST=1 cargo test. CI does.
#[test]
fn fat_partition_copy_and_verify_on_an_image_file() {
    let opted_in = std::env::var("TUXUTIL_FLASH_REAL_FAT_TEST").as_deref() == Ok("1");
    if !opted_in {
        eprintln!("skipping: set TUXUTIL_FLASH_REAL_FAT_TEST=1 to run");
        return;
    }
    // Explicitly requested but not runnable: fail, don't silently pass.
    let missing: Vec<&str> = ["sfdisk", "mkfs.vfat", "mcopy"]
        .into_iter()
        .filter(|t| !have_tools(&[*t]))
        .collect();
    assert!(
        missing.is_empty(),
        "TUXUTIL_FLASH_REAL_FAT_TEST=1 but these tools are not on PATH: {}",
        missing.join(", ")
    );
    let dir = std::env::temp_dir().join(format!(
        "tuxutil-fatcopy-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let work = dir.join(".work");
    let src = work.join("tree");
    std::fs::create_dir_all(src.join("efi/boot")).unwrap();
    std::fs::create_dir_all(src.join("sources")).unwrap();
    std::fs::write(src.join("efi/boot/bootx64.efi"), b"signed-bootloader").unwrap();
    std::fs::write(src.join("sources/boot.wim"), b"boot-wim-bytes").unwrap();
    std::fs::write(src.join("sources/net [RTL8111].inf"), b"driver").unwrap();
    std::fs::write(src.join("setup.exe"), b"setup").unwrap();
    let target = work.join("disk.img");
    let f = std::fs::File::create(&target).unwrap();
    f.set_len(64 * 1024 * 1024).unwrap();
    drop(f);

    // MBR with one FAT32 type-0x0C partition, formatted in place.
    let (offset, length) = tuxutil::flash::partition_and_format_with(
        target.to_str().unwrap(),
        false,
        true, // test mode, explicit
    )
    .unwrap();
    // the same, but every tool runs through the held open (/proc/self/fd/N),
    // which is how the block-device path avoids re-resolving the pathname
    {
        use std::os::unix::io::AsRawFd;
        let held = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&target)
            .unwrap();
        let fd_path = format!("/proc/{}/fd/{}", std::process::id(), held.as_raw_fd());
        let (fd_offset, _) = tuxutil::flash::partition_and_format_on(
            target.to_str().unwrap(),
            &fd_path,
            false,
            true,
            || Ok(()),
        )
        .unwrap();
        assert_eq!(fd_offset, offset);
        let files = tuxutil::flash::tree_files(&src).unwrap();
        tuxutil::flash::copy_tree(&src, &fd_path, fd_offset, || Ok(())).unwrap();
        tuxutil::flash::verify_tree(&src, &fd_path, fd_offset, &files).unwrap();
    }
    assert!(length > 32 * 1024 * 1024);
    // Windows does not mount an EFI System Partition, so Setup would fail:
    // the single partition must be type "c", on a dos label.
    let table = Command::new("sfdisk")
        .args(["--json", target.to_str().unwrap()])
        .output()
        .unwrap();
    let table: serde_json::Value = serde_json::from_slice(&table.stdout).unwrap();
    assert_eq!(table["partitiontable"]["label"], "dos");
    assert_eq!(table["partitiontable"]["partitions"][0]["type"], "c");

    let files = tuxutil::flash::tree_files(&src).unwrap();
    tuxutil::flash::copy_tree(&src, target.to_str().unwrap(), offset, || Ok(())).unwrap();
    tuxutil::flash::verify_tree(&src, target.to_str().unwrap(), offset, &files).unwrap();
    // still a regular file: test mode never opened a block device
    assert!(target.metadata().unwrap().is_file());

    let _ = std::fs::remove_dir_all(&dir);
}

// --- the Windows FAT path end to end, with stub tools (default suite) ---

#[test]
fn windows_fat_path_end_to_end_with_stubs() {
    let fx = Fixture::new("winfat");
    let stub_dir = fx.dir.join("stub-out");
    let stub_tree = fx.dir.join("tree");
    std::fs::create_dir_all(&stub_dir).unwrap();
    let envs: Vec<(&str, String)> = vec![
        ("TUXUTIL_STUB_DIR", stub_dir.to_string_lossy().into_owned()),
        (
            "TUXUTIL_STUB_TREE",
            stub_tree.to_string_lossy().into_owned(),
        ),
    ];
    // 7z: list a sources/install.wim (mode windows), "extract" a small tree.
    write_stub(
        &fx.dir,
        "7z",
        r#"case "$1" in
             l) printf '%s\n' '----------' 'Path = sources/install.wim' 'Size = 4096' 'Folder = -' ''; exit 0;;
             x) dest=""; for a in "$@"; do case "$a" in -o*) dest="${a#-o}";; esac; done
                mkdir -p "$dest/sources" "$TUXUTIL_STUB_TREE/sources"
                head -c 4096 /dev/zero > "$dest/sources/install.wim"
                cp "$dest/sources/install.wim" "$TUXUTIL_STUB_TREE/sources/install.wim"
                printf 'setup' > "$dest/setup.exe"; cp "$dest/setup.exe" "$TUXUTIL_STUB_TREE/setup.exe"
                exit 0;;
           esac; exit 0"#,
    );
    // xorriso: no system area -> not hybrid -> windows mode
    write_stub(
        &fx.dir,
        "xorriso",
        "echo 'xorriso : NOTE : No System Area was loaded'; exit 0",
    );
    // sfdisk: record the stdin script; answer --json with one type-0x0C partition.
    write_stub(
        &fx.dir,
        "sfdisk",
        r#"if [ "$1" = "--json" ]; then
             printf '%s\n' '{"partitiontable":{"label":"dos","sectorsize":512,"partitions":[{"start":2048,"size":129024,"type":"c"}]}}'
             exit 0
           fi
           cat > "$TUXUTIL_STUB_DIR/sfdisk.stdin"; exit 0"#,
    );
    write_stub(
        &fx.dir,
        "mkfs.vfat",
        r#"printf '%s\n' "$@" > "$TUXUTIL_STUB_DIR/mkfs.args"; exit 0"#,
    );
    // mcopy: read-back mode (last arg "-") cats the stub tree file; copy mode records args+env.
    // Both modes record the -i image spec so the test can check that copy and
    // read-back addressed the SAME image at the SAME offset.
    write_stub(
        &fx.dir,
        "mcopy",
        r#"rel=""; last=""; spec=""; prev=""
           for a in "$@"; do last="$a"; [ "$prev" = "-i" ] && spec="$a"; case "$a" in ::/*) rel="$a";; esac; prev="$a"; done
           printf '%s\n' "$spec" >> "$TUXUTIL_STUB_DIR/mcopy-i.args"
           if [ "$last" = "-" ]; then cat "$TUXUTIL_STUB_TREE/${rel#::/}"; exit 0; fi
           printf '%s\n' "$@" > "$TUXUTIL_STUB_DIR/mcopy-copy.args"
           printf '%s\n' "$MTOOLS_SKIP_CHECK" > "$TUXUTIL_STUB_DIR/mcopy-env"
           exit 0"#,
    );
    write_stub(&fx.dir, "wimlib-imagex", "exit 0");
    // a 1 MiB stick image
    let stick = fx.work.join("stick.img");
    std::fs::write(&stick, vec![0u8; 1024 * 1024]).unwrap();
    let args = vec![
        "flash",
        "write",
        fx.iso.to_str().unwrap(),
        stick.to_str().unwrap(),
        "--confirm",
        stick.to_str().unwrap(),
    ];
    let env_refs: Vec<(&str, &str)> = envs.iter().map(|(k, v)| (*k, v.as_str())).collect();
    let out = fx.run_env(&args, &env_refs, &[]);
    let text = stdout(&out);
    assert_eq!(out.status.code(), Some(0), "{text}{}", stderr(&out));
    assert!(
        text.contains("flash: mode windows (UEFI FAT32 copy; ISO has no hybrid boot)"),
        "{text}"
    );
    assert!(text.contains("flash: verified 2 files"), "{text}");
    assert!(text.contains("@progress 100 verified"), "{text}");
    // sfdisk got the dos/type-c script on stdin, mkfs the logical-sector offset
    let sfdisk_stdin = std::fs::read_to_string(stub_dir.join("sfdisk.stdin")).unwrap();
    assert!(
        sfdisk_stdin.contains("label: dos") && sfdisk_stdin.contains("type=c"),
        "{sfdisk_stdin}"
    );
    let mkfs_args = std::fs::read_to_string(stub_dir.join("mkfs.args")).unwrap();
    assert!(
        mkfs_args.contains("-I") && mkfs_args.contains("--offset=2048"),
        "{mkfs_args}"
    );
    // mcopy copied with the skip-check env and a null stdin path
    let copy_args = std::fs::read_to_string(stub_dir.join("mcopy-copy.args")).unwrap();
    assert!(copy_args.contains("::/"), "{copy_args}");
    assert_eq!(
        std::fs::read_to_string(stub_dir.join("mcopy-env"))
            .unwrap()
            .trim(),
        "1"
    );
    // every mcopy call (copy AND read-back) used the exact same image spec:
    // the canonical stick path at the 1 MiB partition offset — unfiltered, so
    // a call that omitted -i shows up as an empty/wrong record
    let i_args = std::fs::read_to_string(stub_dir.join("mcopy-i.args")).unwrap();
    let records: Vec<&str> = i_args.lines().collect();
    let expected = format!(
        "{}@@1048576",
        tuxutil::flash::canon(stick.to_str().unwrap())
    );
    // exactly one copy call plus one read-back per file (2 files) = 3 records
    assert_eq!(
        records.len(),
        3,
        "expected one copy + two read-back -i specs, got {i_args:?}"
    );
    assert!(
        records.iter().all(|r| *r == expected),
        "every mcopy call must use the exact image spec {expected:?}, got {records:?}"
    );
    // Lose one scratch file after the copy. The other file still verifies.
    write_stub(
        &fx.dir,
        "mcopy",
        r#"
        for a in "$@"; do
            case "$a" in
                */extract/setup.exe) rm -f "$a" ;;
                ::/*) rel="${a#::/}" ;;
            esac
        done
        if [ "$a" = "-" ]; then cat "$TUXUTIL_STUB_TREE/$rel"; fi
    "#,
    );
    let out = fx.run_env(&args, &env_refs, &[]);
    assert!(!out.status.success(), "{}", stdout(&out));
    assert!(!stdout(&out).contains("flash: verified"));
    // scratch cleaned up
    let leftovers: Vec<_> = std::fs::read_dir(&fx.work)
        .unwrap()
        .flatten()
        .filter(|e| {
            e.file_name()
                .to_string_lossy()
                .starts_with("tuxutil-flash-")
        })
        .collect();
    assert!(leftovers.is_empty(), "scratch left behind: {leftovers:?}");
}
