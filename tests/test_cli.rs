//! Integration tests for the Rust CLI: the same assertions the Python
//! test_system.py/test_selfupdate.py make, driven through the compiled binary.
//! No root, no network, no real tools: stub executables on PATH and fixture
//! os-release files via TUXUTIL_OS_RELEASE only.

mod common;

use std::path::PathBuf;
use std::process::{Command, Output};

struct Fixture {
    dir: PathBuf,
}

impl Fixture {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "tuxutil-cli-test-{}-{}-{}",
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

    fn os_release(&self, text: &str) -> PathBuf {
        let f = self.dir.join("os-release");
        std::fs::write(&f, text).unwrap();
        f
    }

    /// An executable stub named `name` with the given shell body.
    fn stub(&self, name: &str, body: &str) {
        common::write_stub(&self.dir, name, body);
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_tuxutil"))
            .args(args)
            .env("PATH", &self.dir) // only the stubs are visible
            .env_remove("DISPLAY")
            .env_remove("WAYLAND_DISPLAY")
            // fails fast (connection refused), so the update check reports "couldn't check"
            .env("TUXUTIL_RELEASES_URL", "http://127.0.0.1:1/")
            .env("TUXUTIL_OS_RELEASE", self.dir.join("os-release"))
            .output()
            .expect("run tuxutil")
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
fn dry_run_update_prints_one_joined_root_command() {
    let fx = Fixture::new("update");
    fx.os_release("ID=debian\nPRETTY_NAME=\"Test Debian\"\n");
    let out = fx.run(&["--dry-run", "update"]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let text = stdout(&out);
    let lines: Vec<&str> = text.lines().filter(|l| l.starts_with("$ ")).collect();
    assert_eq!(lines.len(), 1, "{text}");
    // No escalation binary is on PATH and dry-run needs none, so the line is the bare argv.
    assert_eq!(
        lines[0],
        "$ sh -c 'apt-get update && env DEBIAN_FRONTEND=noninteractive apt-get dist-upgrade -y -o Dpkg::Options::=--force-confdef,confold'"
    );
}

#[test]
fn nixos_update_does_not_pretend_it_ran() {
    let fx = Fixture::new("nixos");
    fx.os_release("ID=nixos\nPRETTY_NAME=\"NixOS\"\n");
    let out = fx.run(&["update"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("nixos"), "{}", stderr(&out));
    assert!(!stdout(&out).contains("$ "), "{}", stdout(&out));
}

#[test]
fn update_still_updates_flatpak_without_a_family_command() {
    let fx = Fixture::new("flatpak");
    fx.os_release("ID=nixos\nPRETTY_NAME=\"NixOS\"\n");
    fx.stub("flatpak", "exit 0");
    let out = fx.run(&["--dry-run", "update"]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert!(
        stdout(&out).contains("$ flatpak update -y"),
        "{}",
        stdout(&out)
    );
}

#[test]
fn doctor_json_shape() {
    let fx = Fixture::new("doctor-json");
    fx.os_release("ID=ubuntu\nPRETTY_NAME=\"Test Ubuntu\"\nID_LIKE=debian\n");
    let out = fx.run(&["doctor", "--json"]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let v: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    assert_eq!(v["id"], "ubuntu");
    assert_eq!(v["name"], "Test Ubuntu");
    assert_eq!(v["family"], "debian");
    let missing = v["missing"].as_array().unwrap();
    assert!(missing.iter().any(|m| m == "xorriso"), "{missing:?}");
    assert_eq!(v["tuxutil"]["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(v["tuxutil"]["update_available"], false);
    assert_eq!(v["tuxutil"]["latest"], serde_json::Value::Null);
}

#[test]
fn doctor_text_output() {
    let fx = Fixture::new("doctor-text");
    fx.os_release("ID=arch\nPRETTY_NAME=\"Test Arch\"\n");
    let out = fx.run(&["doctor"]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let text = stdout(&out);
    assert!(text.contains("Distro: Test Arch (family: arch)"), "{text}");
    assert!(
        text.contains("Missing tools: ") && text.contains("xorriso"),
        "{text}"
    );
    assert!(
        text.contains(concat!(
            "tuxutil ",
            env!("CARGO_PKG_VERSION"),
            " (couldn't check for updates)"
        )),
        "{text}"
    );
}

#[test]
fn doctor_install_dry_run_prints_the_install_command() {
    let fx = Fixture::new("install");
    fx.os_release("ID=debian\nPRETTY_NAME=\"Test Debian\"\n");
    let out = fx.run(&["--dry-run", "doctor", "--install"]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let text = stdout(&out);
    let line = text
        .lines()
        .find(|l| l.starts_with("$ "))
        .expect("a $ line");
    assert!(line.contains("apt-get install -y"), "{line}");
    assert!(line.contains("wimtools"), "{line}"); // wimlib-imagex on debian
    assert!(line.contains("p7zip-full"), "{line}"); // 7z on debian
    assert!(line.contains("xorriso"), "{line}");
}

#[test]
fn doctor_json_install_keeps_installer_output_off_stdout() {
    let fx = Fixture::new("json-install");
    fx.os_release("ID=debian\nPRETTY_NAME=\"Test Debian\"\n");
    fx.stub("pkexec", "echo installer-output; echo installer-error >&2");
    let out = Command::new(env!("CARGO_BIN_EXE_tuxutil"))
        .args(["doctor", "--json", "--install"])
        .env("PATH", &fx.dir)
        .env("DISPLAY", ":0")
        .env("TUXUTIL_RELEASES_URL", "http://127.0.0.1:1/")
        .env("TUXUTIL_OS_RELEASE", fx.dir.join("os-release"))
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let text = stdout(&out);
    serde_json::from_str::<serde_json::Value>(text.trim()).expect(&text);
    assert!(!text.contains("installer-output"), "{text}");
    let err = stderr(&out);
    assert!(err.contains("installer-output"), "{err}");
    assert!(err.contains("installer-error"), "{err}");
}

#[test]
fn doctor_json_install_keeps_a_failed_installer_off_stdout() {
    let fx = Fixture::new("json-install-fail");
    fx.os_release("ID=debian\nPRETTY_NAME=\"Test Debian\"\n");
    fx.stub("pkexec", "echo installer-output; exit 2");
    let out = Command::new(env!("CARGO_BIN_EXE_tuxutil"))
        .args(["doctor", "--json", "--install"])
        .env("PATH", &fx.dir)
        .env("DISPLAY", ":0")
        .env("TUXUTIL_RELEASES_URL", "http://127.0.0.1:1/")
        .env("TUXUTIL_OS_RELEASE", fx.dir.join("os-release"))
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2), "{}", stderr(&out));
    let text = stdout(&out);
    serde_json::from_str::<serde_json::Value>(text.trim()).expect(&text);
    assert!(!text.contains("installer-output"), "{text}");
    assert!(
        stderr(&out).contains("installer-output"),
        "{}",
        stderr(&out)
    );
}

#[test]
fn doctor_install_on_unknown_family_refuses() {
    let fx = Fixture::new("unknown");
    fx.os_release("ID=weirddistro\nPRETTY_NAME=\"Weird\"\n");
    let out = fx.run(&["--dry-run", "doctor", "--install"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr(&out).contains("Don't know how to install packages on family 'unknown'."),
        "{}",
        stderr(&out)
    );
}

#[test]
fn failed_escalated_command_is_one_line_with_its_exit_code() {
    let fx = Fixture::new("fail");
    fx.os_release("ID=debian\nPRETTY_NAME=\"Test Debian\"\n");
    fx.stub("pkexec", "exit 2"); // stands in for the real escalation; runs nothing else
    let out = Command::new(env!("CARGO_BIN_EXE_tuxutil"))
        .args(["doctor", "--install"])
        .env("PATH", &fx.dir)
        .env("DISPLAY", ":0") // desktop session: as_root picks pkexec
        .env("TUXUTIL_RELEASES_URL", "http://127.0.0.1:1/")
        .env("TUXUTIL_OS_RELEASE", fx.dir.join("os-release"))
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    let err = stderr(&out);
    assert!(
        err.contains(
            "Command failed (exit 2): pkexec env DEBIAN_FRONTEND=noninteractive apt-get install -y"
        ),
        "{err}"
    );
    assert!(
        !err.contains("Traceback") && err.lines().count() == 1,
        "{err}"
    );
}

/// Ctrl-C goes to the package manager as well, and that may first finish its work.
/// The prompt must not come back while it still runs as root.
#[test]
fn ctrl_c_waits_for_the_package_manager() {
    use std::io::BufRead;
    use std::os::unix::process::CommandExt;
    use std::process::Stdio;
    let fx = Fixture::new("ctrlc");
    fx.os_release("ID=debian\nPRETTY_NAME=\"Test Debian\"\n");
    fx.stub(
        "pkexec",
        "trap '' INT; echo started; /bin/sleep 1; : > \"$0.finished\"",
    );
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_tuxutil"));
    cmd.args(["doctor", "--install"])
        .env("PATH", &fx.dir)
        .env("DISPLAY", ":0") // desktop session: as_root picks pkexec
        .env("TUXUTIL_RELEASES_URL", "http://127.0.0.1:1/")
        .env("TUXUTIL_OS_RELEASE", fx.dir.join("os-release"))
        .process_group(0) // a terminal's Ctrl-C signals the whole group
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = common::allow_cancel(&mut cmd).spawn().unwrap();
    let mut lines = std::io::BufReader::new(child.stdout.take().unwrap()).lines();
    assert!(lines.any(|l| l.unwrap() == "started"));
    let group = -(child.id() as i32);
    assert_eq!(unsafe { libc::kill(group, libc::SIGINT) }, 0);
    let status = child.wait().unwrap();
    assert!(fx.dir.join("pkexec.finished").exists());
    assert_eq!(status.code(), Some(130));
    let err = stderr(&child.wait_with_output().unwrap());
    assert!(err.ends_with("Interrupted.\n"), "{err}");
}
