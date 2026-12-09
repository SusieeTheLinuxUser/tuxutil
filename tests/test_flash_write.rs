//! Integration tests for `flash write` / `flash _write`: the refusals the
//! Python app's test_flash.py checks, plus the real writer running against a
//! regular file under .work in TUXUTIL_FLASH_TEST_FILE mode, with stub
//! xorriso/7z on PATH. No real block device is ever touched.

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

fn write_stub(dir: &Path, name: &str, body: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join(name);
    std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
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
fn write_raw_library_round_trip() {
    // The same round trip through the library, like Python's
    // test_raw_write_round_trip calling flash.write_raw directly.
    let _g = env_lock();
    unsafe { std::env::set_var("TUXUTIL_FLASH_TEST_FILE", "1") };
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
    tuxutil::flash::write_raw(iso.to_str().unwrap(), target.to_str().unwrap(), false, true)
        .unwrap();
    assert_eq!(std::fs::read(&target).unwrap(), payload);
    unsafe { std::env::remove_var("TUXUTIL_FLASH_TEST_FILE") };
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
    Command::new(BIN)
        .args(&args)
        .env("PATH", path)
        .env("TUXUTIL_FLASH_TEST_FILE", "1")
        .env("TUXUTIL_FLASH_WORK", &fx.work)
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .stdin(stdin)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn tuxutil")
}

#[test]
fn closing_stdin_stops_the_writer_when_asked() {
    let fx = big_writer_fixture("cancel");
    let mut child = spawn_writer(&fx, &["--cancel-on-eof"], Stdio::piped());
    // Closing stdin is the GUI's cancel.
    drop(child.stdin.take());
    let out = child.wait_with_output().expect("wait");
    let text =
        String::from_utf8_lossy(&out.stdout).into_owned() + &String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(143), "{text}");
    assert!(text.contains("cancelled"), "{text}");
    let target = std::fs::read(&fx.stick).unwrap();
    assert!(
        !target.ends_with(b"END"),
        "the cancel must land before the last bytes are written"
    );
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

// --- the Windows (FAT hybrid) path, refused before any wipe ---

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

/// Env-mutating library tests must not run concurrently.
fn env_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
    LOCK.get_or_init(|| std::sync::Mutex::new(()))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

#[test]
fn fat_partition_copy_and_verify_on_an_image_file() {
    if !have_tools(&["sfdisk", "mkfs.vfat", "mcopy"]) {
        eprintln!("skipping: sfdisk, mkfs.vfat and mcopy are required");
        return;
    }
    let _g = env_lock();
    unsafe { std::env::set_var("TUXUTIL_FLASH_TEST_FILE", "1") };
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
    std::fs::write(src.join("setup.exe"), b"setup").unwrap();
    let target = work.join("disk.img");
    let f = std::fs::File::create(&target).unwrap();
    f.set_len(64 * 1024 * 1024).unwrap();
    drop(f);

    // MBR with one FAT32 type-0x0C partition, formatted in place.
    let (offset, length) =
        tuxutil::flash::partition_and_format(target.to_str().unwrap(), false).unwrap();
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

    tuxutil::flash::copy_tree(&src, target.to_str().unwrap(), offset).unwrap();
    tuxutil::flash::verify_tree(&src, target.to_str().unwrap(), offset).unwrap();
    // still a regular file: test mode never opened a block device
    assert!(target.metadata().unwrap().is_file());

    unsafe { std::env::remove_var("TUXUTIL_FLASH_TEST_FILE") };
    let _ = std::fs::remove_dir_all(&dir);
}
