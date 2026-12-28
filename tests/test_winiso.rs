//! `winiso info/options/build` through the compiled binary.
//! External tools are stub executables on PATH. No root, no real ISO, no network.

mod common;

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

struct Fixture {
    dir: PathBuf,
}

impl Fixture {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "tuxutil-winiso-{}-{}-{}",
            tag,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        Fixture { dir }
    }

    fn stub(&self, name: &str, body: &str) {
        common::write_stub(&self.dir, name, body);
    }

    /// `system_path` keeps /usr/bin visible so a stub can call mkdir and head.
    /// The stub directory stays first, so `7z` is still our fake.
    fn run_with(&self, args: &[&str], extra: &[(&str, &str)], system_path: bool) -> Output {
        self.run_full(args, extra, system_path, None)
    }

    fn run_full(
        &self,
        args: &[&str],
        extra: &[(&str, &str)],
        system_path: bool,
        cwd: Option<&Path>,
    ) -> Output {
        let path = if system_path {
            let mut path = self.dir.as_os_str().to_os_string();
            path.push(":");
            if let Some(rest) = std::env::var_os("PATH") {
                path.push(rest);
            }
            path
        } else {
            self.dir.as_os_str().to_os_string()
        };
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_tuxutil"));
        cmd.args(args)
            .env("PATH", path)
            .env("XDG_CACHE_HOME", &self.dir)
            .env("TUXUTIL_STUB_DIR", &self.dir)
            .env_remove("DISPLAY")
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("TUXUTIL_PASSWORD");
        for (key, value) in extra {
            cmd.env(key, value);
        }
        if let Some(cwd) = cwd {
            cmd.current_dir(cwd);
        }
        cmd.output().expect("run tuxutil")
    }

    fn run(&self, args: &[&str]) -> Output {
        self.run_with(args, &[], false)
    }

    fn run_tools(&self, args: &[&str]) -> Output {
        self.run_with(args, &[], true)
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

fn tool_stubs(fx: &Fixture) {
    fx.stub(
        "7z",
        r#"
if [ -n "$TUXUTIL_STUB_DIR" ]; then
  env > "$TUXUTIL_STUB_DIR/child-env.txt"
fi
cmd=$1
shift
if [ "$cmd" = l ]; then
  printf '%s\n' 'sources/install.wim'
  exit 0
fi
dest=
img=
for a in "$@"; do
  case $a in
    -o*) dest=${a#-o} ;;
    sources/*) img=$a ;;
  esac
done
mkdir -p "$dest/sources" "$dest/boot" "$dest/efi/microsoft/boot"
if [ "$cmd" = e ]; then
  base=$(basename "$img")
  head -c 1048577 /dev/zero > "$dest/$base"
elif [ "$cmd" = x ]; then
  head -c 1048577 /dev/zero > "$dest/sources/install.wim"
  : > "$dest/boot/etfsboot.com"
  : > "$dest/efi/microsoft/boot/efisys.bin"
else
  exit 1
fi
"#,
    );
    fx.stub(
        "wimlib-imagex",
        r#"
cmd=$1
if [ "$cmd" = info ]; then
  cat <<'EOF'
Index:                  1
Name:                   Windows 11 Pro
Architecture:           x86_64
Total Bytes:            2048
Build:                  26100
Service Pack Build:     1742
Edition ID:             Professional
Default Language:       en-US
EOF
  exit 0
fi
if [ "$cmd" = export ]; then
  head -c 4096 /dev/zero > "$4"
  exit 0
fi
if [ "$cmd" = update ]; then
  cat > "$TUXUTIL_STUB_DIR/update.txt"
  # The source argument may be quoted because its path contains spaces, so do
  # not split it on whitespace: strip the trailing destination, then the quotes.
  line=$(awk '/tuxutil-setup\.ps1/ {print; exit}' "$TUXUTIL_STUB_DIR/update.txt")
  rest=${line#add }
  ps1=${rest%% /Windows/Setup/Scripts/tuxutil-setup.ps1}
  ps1=${ps1#'"'}
  ps1=${ps1%'"'}
  cp "$ps1" "$TUXUTIL_STUB_DIR/setup.ps1"
  exit 0
fi
if [ "$cmd" = extract ] || [ "$cmd" = split ]; then
  exit 0
fi
exit 1
"#,
    );
    fx.stub(
        "xorriso",
        r#"
prev=
out=
extract=
for a in "$@"; do
  if [ "$prev" = -o ]; then
    out=$a
  fi
  prev=$a
  extract=$a
done
printf 'iso\n' > "$out"
cp "$extract/autounattend.xml" "$TUXUTIL_STUB_DIR/autounattend.xml"
exit 0
"#,
    );
}

#[test]
fn options_json_lists_build_flags() {
    let fx = Fixture::new("options");
    let out = fx.run(&["winiso", "options", "--json"]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let text = stdout(&out);
    for flag in [
        "--edition",
        "--username",
        "--compression",
        "--locale",
        "--drivers",
        "--compact-os",
        "--wipe-disk",
        "--work-dir",
    ] {
        assert!(
            text.contains(&format!("\"flag\": \"{flag}\"")),
            "{flag}\n{text}"
        );
    }
    assert!(text.contains("\"type\": \"path\""));
    assert!(text.contains("Directory for the build's temporary files"));
    assert!(text.contains("\"default\": \"solid\""));
}

#[test]
fn info_reads_the_iso_even_when_dry_run() {
    let fx = Fixture::new("info");
    tool_stubs(&fx);
    let iso = fx.dir.join("in.iso");
    std::fs::write(&iso, b"not a real iso").unwrap();
    let iso = iso.to_str().unwrap();
    for args in [
        vec!["winiso", "info", iso, "--json"],
        vec!["--dry-run", "winiso", "info", iso, "--json"],
    ] {
        let out = fx.run_tools(&args);
        assert_eq!(
            out.status.code(),
            Some(0),
            "{}\n{}",
            stdout(&out),
            stderr(&out)
        );
        let text = stdout(&out);
        assert!(text.contains("\"name\": \"Windows 11 Pro\""), "{text}");
        assert!(text.contains("\"index\": 1"), "{text}");
        assert!(text.contains("\"arch\": \"x86_64\""), "{text}");
        assert!(text.contains("\"build\": \"26100.1742\""), "{text}");
        assert!(text.contains("\"size_bytes\": 2048"), "{text}");
    }
}

#[test]
fn an_unreadable_iso_names_the_7z_error() {
    let fx = Fixture::new("unreadable");
    tool_stubs(&fx);
    fx.stub("7z", "echo 'E_FAIL boom' >&2; exit 2");
    let iso = fx.dir.join("in.iso");
    std::fs::write(&iso, b"x").unwrap();
    let out = fx.run(&["winiso", "info", iso.to_str().unwrap(), "--json"]);
    assert_eq!(out.status.code(), Some(1), "{}", stdout(&out));
    let want = format!("Cannot read ISO: {}\nE_FAIL boom", iso.display());
    assert!(stderr(&out).contains(&want), "{}", stderr(&out));
}

#[test]
fn dry_run_build_prints_the_plan_and_rejects_a_bad_username() {
    let fx = Fixture::new("dry");
    let iso = fx.dir.join("in.iso");
    let out_iso = fx.dir.join("out.iso");
    std::fs::write(&iso, b"x").unwrap();
    let out = fx.run(&[
        "--dry-run",
        "winiso",
        "build",
        iso.to_str().unwrap(),
        "-o",
        out_iso.to_str().unwrap(),
    ]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let text = stdout(&out);
    assert!(text.contains("Would build"));
    assert!(text.contains("xorriso"));
    assert!(!out_iso.exists());

    let bad = fx.run(&[
        "--dry-run",
        "winiso",
        "build",
        iso.to_str().unwrap(),
        "-o",
        out_iso.to_str().unwrap(),
        "--username",
        "con",
    ]);
    assert_eq!(bad.status.code(), Some(1));
    assert!(stderr(&bad).contains("is reserved by Windows"));

    let same = fx.run(&[
        "winiso",
        "build",
        iso.to_str().unwrap(),
        "-o",
        iso.to_str().unwrap(),
    ]);
    assert_eq!(same.status.code(), Some(1));
    assert!(stderr(&same).contains("different from input"));
}

#[test]
fn build_with_stubs_writes_an_iso_and_keeps_the_password_out_of_commands() {
    let fx = Fixture::new("build");
    tool_stubs(&fx);
    let iso = fx.dir.join("in.iso");
    let out_iso = fx.dir.join("out.iso");
    std::fs::write(&iso, b"windows").unwrap();
    let secret = "p<q>&secret";
    let out = fx.run_with(
        &[
            "winiso",
            "build",
            iso.to_str().unwrap(),
            "-o",
            out_iso.to_str().unwrap(),
            "--password",
            secret,
            "--username",
            "Alice",
        ],
        &[("TUXUTIL_PASSWORD", "from-env-should-not-survive")],
        true,
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout:\n{}\nstderr:\n{}",
        stdout(&out),
        stderr(&out)
    );
    let text = stdout(&out);
    assert!(
        text.contains("@progress 0 Extracting ISO contents..."),
        "{text}"
    );
    assert!(text.contains("@progress 100 "), "{text}");
    assert!(text.contains("Selected edition: Windows 11 Pro"));
    assert!(text.contains("Build complete:"));
    assert!(!text.contains(secret), "{text}");
    assert!(!text.contains("from-env-should-not-survive"), "{text}");
    assert_eq!(std::fs::read(&out_iso).unwrap(), b"iso\n");
    let xml = std::fs::read_to_string(fx.dir.join("autounattend.xml")).unwrap();
    assert!(xml.contains("Alice"));
    assert!(xml.contains("p&lt;q&gt;&amp;secret"));
    assert!(!xml.contains("from-env-should-not-survive"));
    assert!(xml.contains("BypassTPMCheck"));
    let update = std::fs::read_to_string(fx.dir.join("update.txt")).unwrap();
    assert!(update.contains("delete --force /Windows/System32/OneDriveSetup.exe"));
    assert!(update.contains("tuxutil-setup.ps1"));
    assert!(!update.contains(secret));
    let script = std::fs::read(fx.dir.join("setup.ps1")).unwrap();
    assert!(script.starts_with(&[0xEF, 0xBB, 0xBF]));
    let script = String::from_utf8_lossy(&script);
    assert!(script.contains("Remove-AppxProvisionedPackage"));
    assert!(script.contains("\r\n"));
    let child_env = std::fs::read_to_string(fx.dir.join("child-env.txt")).unwrap();
    assert!(!child_env.contains("TUXUTIL_PASSWORD="));
    let leftovers: Vec<_> = std::fs::read_dir(&fx.dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("tuxutil-winiso-"))
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");
}

#[test]
fn build_with_a_spaced_work_dir_still_captures_the_setup_script() {
    let fx = Fixture::new("spaced");
    tool_stubs(&fx);
    let iso = fx.dir.join("in.iso");
    let out_iso = fx.dir.join("out.iso");
    let work = fx.dir.join("work dir");
    std::fs::create_dir_all(&work).unwrap();
    std::fs::write(&iso, b"windows").unwrap();
    let out = fx.run_with(
        &[
            "winiso",
            "build",
            iso.to_str().unwrap(),
            "-o",
            out_iso.to_str().unwrap(),
            "--work-dir",
            work.to_str().unwrap(),
        ],
        &[("TUXUTIL_PASSWORD", "from-env")],
        true,
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "stdout:\n{}\nstderr:\n{}",
        stdout(&out),
        stderr(&out)
    );
    // The script path is quoted in the update file; the stub must copy the
    // whole quoted path, not its first whitespace-separated field.
    let update = std::fs::read_to_string(fx.dir.join("update.txt")).unwrap();
    assert!(update.contains("\""), "expected a quoted path: {update}");
    let script = std::fs::read(fx.dir.join("setup.ps1")).unwrap();
    let script = String::from_utf8_lossy(&script);
    assert!(script.contains("Remove-AppxProvisionedPackage"), "{script}");
    // Without --password, the account gets the one from the environment.
    let xml = std::fs::read_to_string(fx.dir.join("autounattend.xml")).unwrap();
    assert!(xml.contains("<Value>from-env</Value>"), "{xml}");
}

#[test]
fn driver_dir_with_a_quote_is_rejected_before_extraction() {
    let fx = Fixture::new("quote");
    tool_stubs(&fx);
    let iso = fx.dir.join("in.iso");
    let out_iso = fx.dir.join("out.iso");
    let drivers = fx.dir.join("Net\"Drivers");
    std::fs::create_dir_all(&drivers).unwrap();
    std::fs::write(&iso, b"windows").unwrap();
    let out = fx.run_tools(&[
        "winiso",
        "build",
        iso.to_str().unwrap(),
        "-o",
        out_iso.to_str().unwrap(),
        "--drivers",
        drivers.to_str().unwrap(),
    ]);
    assert_eq!(out.status.code(), Some(1));
    let err = stderr(&out);
    assert!(err.contains("quotes are not supported"), "{err}");
    assert!(!out_iso.exists());
}

#[test]
fn driver_symlink_to_a_quoted_folder_is_rejected_before_extraction() {
    let fx = Fixture::new("linkquote");
    tool_stubs(&fx);
    let iso = fx.dir.join("in.iso");
    let out_iso = fx.dir.join("out.iso");
    let quoted = fx.dir.join("Net\"Drivers");
    let link = fx.dir.join("drivers");
    std::fs::create_dir_all(&quoted).unwrap();
    std::os::unix::fs::symlink(&quoted, &link).unwrap();
    std::fs::write(&iso, b"windows").unwrap();
    let out = fx.run_tools(&[
        "winiso",
        "build",
        iso.to_str().unwrap(),
        "-o",
        out_iso.to_str().unwrap(),
        "--drivers",
        link.to_str().unwrap(),
    ]);
    assert_eq!(out.status.code(), Some(1));
    let err = stderr(&out);
    assert!(err.contains("quotes are not supported"), "{err}");
    assert!(!out_iso.exists());
}

#[test]
fn driver_symlink_to_a_non_utf8_folder_is_rejected_before_extraction() {
    use std::os::unix::ffi::OsStringExt;
    let fx = Fixture::new("utf8drv");
    tool_stubs(&fx);
    let iso = fx.dir.join("in.iso");
    let out_iso = fx.dir.join("out.iso");
    let real = fx
        .dir
        .join(std::ffi::OsString::from_vec(b"drv-\xff".to_vec()));
    let link = fx.dir.join("drivers");
    std::fs::create_dir_all(&real).unwrap();
    std::os::unix::fs::symlink(&real, &link).unwrap();
    std::fs::write(&iso, b"windows").unwrap();
    let out = fx.run_tools(&[
        "winiso",
        "build",
        iso.to_str().unwrap(),
        "-o",
        out_iso.to_str().unwrap(),
        "--drivers",
        link.to_str().unwrap(),
    ]);
    assert_eq!(out.status.code(), Some(1));
    let err = stderr(&out);
    assert!(err.contains("path is not valid UTF-8"), "{err}");
    assert!(!out_iso.exists());
}

#[test]
fn relative_driver_path_with_a_quote_in_cwd_is_rejected() {
    let fx = Fixture::new("cwdquote");
    tool_stubs(&fx);
    let iso = fx.dir.join("in.iso");
    let out_iso = fx.dir.join("out.iso");
    let cwd = fx.dir.join("cq\"wd");
    std::fs::create_dir_all(cwd.join("drv")).unwrap();
    std::fs::write(&iso, b"windows").unwrap();
    // The driver path itself has no quote, but making it absolute joins the
    // current directory, which does.
    let out = fx.run_full(
        &[
            "winiso",
            "build",
            iso.to_str().unwrap(),
            "-o",
            out_iso.to_str().unwrap(),
            "--drivers",
            "drv",
        ],
        &[],
        true,
        Some(&cwd),
    );
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr(&out).contains("quotes are not supported"),
        "{}",
        stderr(&out)
    );
    assert!(!out_iso.exists());
}

#[test]
fn driver_dir_with_a_line_break_is_rejected_before_extraction() {
    let fx = Fixture::new("nlpath");
    tool_stubs(&fx);
    let iso = fx.dir.join("in.iso");
    let out_iso = fx.dir.join("out.iso");
    let drivers = fx.dir.join("drv\nmore");
    std::fs::create_dir_all(&drivers).unwrap();
    std::fs::write(&iso, b"windows").unwrap();
    let out = fx.run_tools(&[
        "winiso",
        "build",
        iso.to_str().unwrap(),
        "-o",
        out_iso.to_str().unwrap(),
        "--drivers",
        drivers.to_str().unwrap(),
    ]);
    assert_eq!(out.status.code(), Some(1));
    let err = stderr(&out);
    assert!(err.contains("line breaks are not supported"), "{err}");
    assert!(!out_iso.exists());
}

#[test]
fn quoted_work_dir_is_rejected_and_cleaned_up() {
    let fx = Fixture::new("workquote");
    tool_stubs(&fx);
    let iso = fx.dir.join("in.iso");
    let out_iso = fx.dir.join("out.iso");
    let work = fx.dir.join("work\"dir");
    std::fs::create_dir_all(&work).unwrap();
    std::fs::write(&iso, b"windows").unwrap();
    let out = fx.run_tools(&[
        "winiso",
        "build",
        iso.to_str().unwrap(),
        "-o",
        out_iso.to_str().unwrap(),
        "--work-dir",
        work.to_str().unwrap(),
    ]);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr(&out).contains("quotes are not supported"),
        "{}",
        stderr(&out)
    );
    assert!(!out_iso.exists());
    let leftovers: Vec<_> = std::fs::read_dir(&work)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("tuxutil-winiso-"))
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");
}

#[test]
fn disk_space_failure_removes_the_work_dir() {
    let fx = Fixture::new("space");
    tool_stubs(&fx);
    let iso = fx.dir.join("in.iso");
    let out_iso = fx.dir.join("out.iso");
    let file = std::fs::File::create(&iso).unwrap();
    // A build needs three times the ISO's size, so this stays too big even when another
    // program frees some space meanwhile.
    file.set_len(free_bytes(&fx.dir)).expect("sparse iso");
    let out = fx.run_tools(&[
        "winiso",
        "build",
        iso.to_str().unwrap(),
        "-o",
        out_iso.to_str().unwrap(),
    ]);
    assert_ne!(out.status.code(), Some(0), "{}", stdout(&out));
    assert!(
        stderr(&out).contains("Not enough disk space"),
        "{}",
        stderr(&out)
    );
    let leftovers: Vec<_> = std::fs::read_dir(&fx.dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("tuxutil-winiso-"))
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");
}

fn free_bytes(dir: &Path) -> u64 {
    let out = Command::new("df")
        .args(["-B1", "-P"])
        .arg(dir)
        .output()
        .expect("df");
    let text = String::from_utf8_lossy(&out.stdout);
    let line = text.lines().nth(1).expect("df output");
    line.split_whitespace()
        .nth(3)
        .unwrap()
        .parse()
        .expect("available bytes")
}

#[test]
fn missing_tools_are_named() {
    let fx = Fixture::new("missing");
    let iso = fx.dir.join("in.iso");
    std::fs::write(&iso, b"x").unwrap();
    let out = fx.run(&["winiso", "info", iso.to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(1));
    let err = stderr(&out);
    assert!(err.contains("Missing tools: 7z, wimlib-imagex"), "{err}");
}

#[test]
fn json_output_survives_a_closed_stdout_pipe() {
    // `tuxutil winiso options --json | head -n1` closes the pipe early. The
    // write then fails with EPIPE: outln! reports it and exits 1, while a
    // plain println! would panic with exit 101.
    let (read_end, write_end) = std::io::pipe().unwrap();
    drop(read_end); // no reader: the child's first stdout write gets EPIPE
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_tuxutil"));
    cmd.args(["winiso", "options", "--json"])
        .stdout(std::process::Stdio::from(write_end))
        .stderr(std::process::Stdio::piped());
    let out = cmd.output().expect("run tuxutil");
    assert_eq!(
        out.status.code(),
        Some(1),
        "must exit 1, not panic with 101; stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("cannot write to stdout"),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn build_with_closed_stdout_still_removes_the_work_dir() {
    // outln! exits the process on EPIPE without unwinding, so DirGuard::drop
    // does not run; the atexit handler registered by build_in must remove the
    // multi-GB work dir anyway.
    let fx = Fixture::new("epipe-build");
    tool_stubs(&fx);
    let iso = fx.dir.join("in.iso");
    let out_iso = fx.dir.join("out.iso");
    std::fs::write(&iso, b"windows").unwrap();
    let (read_end, write_end) = std::io::pipe().unwrap();
    drop(read_end); // no reader: the first progress line gets EPIPE
    let mut path = fx.dir.as_os_str().to_os_string();
    path.push(":");
    if let Some(rest) = std::env::var_os("PATH") {
        path.push(rest);
    }
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_tuxutil"));
    cmd.args([
        "winiso",
        "build",
        iso.to_str().unwrap(),
        "-o",
        out_iso.to_str().unwrap(),
    ])
    .env("PATH", &path)
    .env("XDG_CACHE_HOME", &fx.dir)
    .env("TUXUTIL_STUB_DIR", &fx.dir)
    .stdout(std::process::Stdio::from(write_end))
    .stderr(std::process::Stdio::piped());
    let out = cmd.output().expect("run tuxutil");
    assert_eq!(
        out.status.code(),
        Some(1),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stderr).contains("cannot write to stdout"));
    let leftovers: Vec<_> = std::fs::read_dir(&fx.dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("tuxutil-winiso-"))
        .collect();
    assert!(leftovers.is_empty(), "work dir left behind: {leftovers:?}");
}

/// Start tuxutil in its own process group, as the GUI does, so a test can cancel it.
fn spawn_group(fx: &Fixture, args: &[&str]) -> std::process::Child {
    use std::os::unix::process::CommandExt;
    let mut path = fx.dir.as_os_str().to_os_string();
    path.push(":");
    path.push(std::env::var_os("PATH").unwrap_or_default());
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_tuxutil"));
    cmd.args(args)
        .env("PATH", &path)
        .env("XDG_CACHE_HOME", &fx.dir)
        .env("TUXUTIL_STUB_DIR", &fx.dir)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .process_group(0);
    common::allow_cancel(&mut cmd).spawn().expect("run tuxutil")
}

/// Cancel like the GUI does: SIGINT to the group, SIGKILL after 10 seconds.
fn cancel(child: std::process::Child) -> Output {
    cancel_with(child, libc::SIGINT)
}

fn cancel_with(mut child: std::process::Child, sig: i32) -> Output {
    let group = -(child.id() as i32);
    unsafe { libc::kill(group, sig) };
    for _ in 0..200 {
        if child.try_wait().unwrap().is_some() {
            return child.wait_with_output().unwrap();
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    unsafe { libc::kill(group, libc::SIGKILL) };
    child.wait_with_output().unwrap()
}

fn assert_cancelled_cleanly(out: &Output, dir: &Path) {
    assert_eq!(out.status.code(), Some(1), "stderr: {}", stderr(out));
    assert!(stderr(out).contains("Interrupted."), "{}", stderr(out));
    let leftovers: Vec<_> = std::fs::read_dir(dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with("tuxutil-winiso-") || n.starts_with("winiso-info-"))
        .collect();
    assert!(leftovers.is_empty(), "work dir left behind: {leftovers:?}");
}

#[test]
fn cancelling_while_a_tool_runs_removes_the_work_dir() {
    let fx = Fixture::new("sigint-tool");
    tool_stubs(&fx);
    // Extraction that hangs until it is signalled.
    fx.stub(
        "7z",
        r#"
if [ "$1" = l ]; then echo sources/install.wim; exit 0; fi
: > "$TUXUTIL_STUB_DIR/extracting"
exec sleep 60
"#,
    );
    let iso = fx.dir.join("in.iso");
    let out_iso = fx.dir.join("out.iso");
    let marker = fx.dir.join("extracting");
    std::fs::write(&iso, b"windows").unwrap();
    let iso = iso.to_str().unwrap();
    let build = ["winiso", "build", iso, "-o", out_iso.to_str().unwrap()];
    let info = ["winiso", "info", iso];
    // build works next to the output, info in $XDG_CACHE_HOME/tuxutil.
    // SIGHUP is what closing the terminal sends.
    for (args, work_parent, sig) in [
        (&build[..], fx.dir.clone(), libc::SIGINT),
        (&build[..], fx.dir.clone(), libc::SIGHUP),
        (&build[..], fx.dir.clone(), libc::SIGTERM),
        (&info[..], fx.dir.join("tuxutil"), libc::SIGINT),
    ] {
        let _ = std::fs::remove_file(&marker);
        let child = spawn_group(&fx, args);
        for _ in 0..200 {
            if marker.exists() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        let out = cancel_with(child, sig);
        assert!(marker.exists(), "never extracted: {}", stderr(&out));
        assert_cancelled_cleanly(&out, &work_parent);
    }
}

#[test]
fn cancelling_a_driver_copy_removes_the_work_dir() {
    use std::io::BufRead;
    let fx = Fixture::new("sigint-drivers");
    tool_stubs(&fx);
    let iso = fx.dir.join("in.iso");
    let out_iso = fx.dir.join("out.iso");
    std::fs::write(&iso, b"windows").unwrap();
    // Many files to cancel in, then a fifo: a copy that ignores the cancel
    // reaches it and hangs until the SIGKILL.
    let many = fx.dir.join("many");
    let stuck = fx.dir.join("stuck");
    std::fs::create_dir(&many).unwrap();
    std::fs::create_dir(&stuck).unwrap();
    // Hard links: quick to make here, but copied one by one, so the copy lasts
    // long enough for the signal to land in it on a busy machine.
    std::fs::write(many.join("0.sys"), b"x").unwrap();
    for n in 1..30000 {
        std::fs::hard_link(many.join("0.sys"), many.join(format!("{n}.sys"))).unwrap();
    }
    let fifo = std::ffi::CString::new(stuck.join("fifo").to_str().unwrap()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);
    let mut child = spawn_group(
        &fx,
        &[
            "winiso",
            "build",
            iso.to_str().unwrap(),
            "-o",
            out_iso.to_str().unwrap(),
            "--drivers",
            many.to_str().unwrap(),
            "--drivers",
            stuck.to_str().unwrap(),
        ],
    );
    let mut lines = std::io::BufReader::new(child.stdout.take().unwrap()).lines();
    let copying = lines.any(|l| l.unwrap().contains("Copying drivers"));
    let out = cancel(child);
    assert!(copying, "never copied drivers: {}", stderr(&out));
    assert_cancelled_cleanly(&out, &fx.dir);
}

#[test]
fn the_source_iso_is_not_replaced_through_a_linked_folder() {
    let fx = Fixture::new("same");
    tool_stubs(&fx);
    let data = fx.dir.join("data");
    std::fs::create_dir(&data).unwrap();
    std::os::unix::fs::symlink(&data, fx.dir.join("ISOs")).unwrap();
    let iso = data.join("win11.iso");
    std::fs::write(&iso, b"the original").unwrap();
    let linked = fx.dir.join("ISOs/win11.iso");
    let out = fx.run_tools(&[
        "winiso",
        "build",
        linked.to_str().unwrap(),
        "-o",
        iso.to_str().unwrap(),
    ]);
    assert_eq!(std::fs::read(&iso).unwrap(), b"the original");
    assert_eq!(out.status.code(), Some(1), "{}", stdout(&out));
    assert!(stderr(&out).contains("different from input"));
}

#[test]
fn a_driver_folder_that_holds_the_work_dir_is_refused() {
    // Copying it into the work dir would copy the copy too, until the disk is full.
    let fx = Fixture::new("nested");
    tool_stubs(&fx);
    let downloads = fx.dir.join("Downloads");
    std::fs::create_dir(&downloads).unwrap();
    let iso = downloads.join("in.iso");
    std::fs::write(&iso, b"windows").unwrap();
    let out = fx.run_tools(&[
        "winiso",
        "build",
        iso.to_str().unwrap(),
        "-o",
        downloads.join("out.iso").to_str().unwrap(),
        "--drivers",
        downloads.to_str().unwrap(),
    ]);
    assert_eq!(out.status.code(), Some(1), "{}", stdout(&out));
    assert!(stderr(&out).contains("--work-dir"), "{}", stderr(&out));
    assert!(!stdout(&out).contains("Extracting"));
    assert_eq!(std::fs::read_dir(&downloads).unwrap().count(), 1);
}
