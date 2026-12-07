//! Integration tests for `tuxutil tweaks`: same assertions as tests/test_tweaks.py,
//! driven through the compiled binary with a stub systemctl on PATH.

use std::path::PathBuf;
use std::process::{Command, Output};

struct Fixture {
    dir: PathBuf,
}

impl Fixture {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "tuxutil-tweaks-test-{}-{}-{}",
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

    fn os_release(&self, text: &str) {
        std::fs::write(self.dir.join("os-release"), text).unwrap();
    }

    fn stub(&self, name: &str, body: &str) {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let path = self.dir.join(name);
            std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
    }

    /// systemctl stub: unit list without systemd-zram-setup@.service (so zram is
    /// unavailable) and fstrim.timer reported not-enabled (is-enabled exits 1).
    fn systemctl_stub(&self, fstrim_enabled: bool) {
        let enabled = if fstrim_enabled { "exit 0" } else { "exit 1" };
        self.stub(
            "systemctl",
            &format!(
                "case \"$1\" in\n\
                 list-unit-files) printf 'fstrim.timer enabled\\nmasked.service masked\\nbluetooth.service enabled\\n'; exit 0;;\n\
                 is-enabled) [ \"$2\" = \"fstrim.timer\" ] && {enabled} || exit 1;;\n\
                 esac\nexit 0"
            ),
        );
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_tuxutil"))
            .args(args)
            .env("PATH", &self.dir)
            .env_remove("DISPLAY")
            .env_remove("WAYLAND_DISPLAY")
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
fn list_json_shape_and_states() {
    let fx = Fixture::new("list");
    fx.os_release("ID=arch\nPRETTY_NAME=\"Test Arch\"\n");
    fx.systemctl_stub(false);
    fx.stub("ufw", "exit 0");
    let out = fx.run(&["tweaks", "list", "--json"]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let rows: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    let rows = rows.as_array().unwrap();
    assert_eq!(rows.len(), 32);
    for row in rows {
        for key in [
            "id",
            "name",
            "category",
            "description",
            "risk",
            "applied",
            "available",
            "reason",
        ] {
            assert!(row.get(key).is_some(), "missing {key} in {row}");
        }
    }
    let find = |id: &str| rows.iter().find(|r| r["id"] == id).unwrap().clone();
    // available, check ran and reported not applied
    let fstrim = find("fstrim-timer");
    assert_eq!(fstrim["available"], true);
    assert_eq!(fstrim["applied"], false);
    // missing required unit -> unavailable with the reason
    let zram = find("zram");
    assert_eq!(zram["available"], false);
    assert_eq!(zram["reason"], "needs systemd-zram-setup@.service");
    assert_eq!(zram["applied"], serde_json::Value::Null);
    // wrong family
    let firewalld = find("enable-firewalld");
    assert_eq!(firewalld["available"], false);
    assert_eq!(firewalld["reason"], "only for fedora/suse");
    // cmd requirement satisfied by the ufw stub
    let ufw = find("enable-ufw");
    assert_eq!(ufw["available"], true);
}

#[test]
fn list_json_with_flatpak_stub_marks_flathub_tweak_available() {
    // The cmd: requirement is checked on PATH (+ sbin folders); a stub on PATH satisfies it.
    // (The negative case is a unit test: ufw/flatpak really do exist in /usr/sbin on some hosts.)
    let fx = Fixture::new("with-flatpak");
    fx.os_release("ID=arch\nPRETTY_NAME=\"Test Arch\"\n");
    fx.systemctl_stub(false);
    fx.stub("flatpak", "exit 0");
    let out = fx.run(&["tweaks", "list", "--json"]);
    let rows: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    let flathub = rows
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["id"] == "flathub")
        .unwrap();
    assert_eq!(flathub["available"], true);
}

#[test]
fn list_text_output() {
    let fx = Fixture::new("text");
    fx.os_release("ID=arch\nPRETTY_NAME=\"Test Arch\"\n");
    fx.systemctl_stub(true); // fstrim applied
    let out = fx.run(&["tweaks", "list"]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let text = stdout(&out);
    assert!(
        text.contains("fstrim-timer\tEnable weekly SSD trim\tlow\tapplied"),
        "{text}"
    );
    assert!(text.contains("zram\t"), "{text}");
    assert!(
        text.contains("unavailable (needs systemd-zram-setup@.service)"),
        "{text}"
    );
}

#[test]
fn dry_run_apply_prints_the_joined_root_command() {
    let fx = Fixture::new("apply");
    fx.os_release("ID=arch\nPRETTY_NAME=\"Test Arch\"\n");
    fx.systemctl_stub(false); // not applied yet
    let out = fx.run(&["--dry-run", "tweaks", "apply", "fstrim-timer"]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let text = stdout(&out);
    assert!(text.contains("@progress 0 apply 1 tweak(s)"), "{text}");
    assert!(
        text.contains("$ sh -c 'systemctl enable --now fstrim.timer'"),
        "{text}"
    );
    assert!(text.contains("@progress 100 done"), "{text}");
}

#[test]
fn apply_skips_an_already_applied_tweak() {
    let fx = Fixture::new("applied");
    fx.os_release("ID=arch\nPRETTY_NAME=\"Test Arch\"\n");
    fx.systemctl_stub(true); // check reports enabled
    let out = fx.run(&["--dry-run", "tweaks", "apply", "fstrim-timer"]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let text = stdout(&out);
    assert!(
        text.contains("skipping fstrim-timer: already applied"),
        "{text}"
    );
    assert!(text.contains("@progress 100 nothing to do"), "{text}");
    assert!(!text.contains("$ "), "{text}");
}

#[test]
fn undo_skips_a_not_applied_tweak() {
    let fx = Fixture::new("undo");
    fx.os_release("ID=arch\nPRETTY_NAME=\"Test Arch\"\n");
    fx.systemctl_stub(false);
    let out = fx.run(&["--dry-run", "tweaks", "undo", "fstrim-timer"]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert!(
        stdout(&out).contains("skipping fstrim-timer: not applied"),
        "{}",
        stdout(&out)
    );
}

#[test]
fn dry_run_undo_prints_the_undo_command() {
    let fx = Fixture::new("undo-run");
    fx.os_release("ID=arch\nPRETTY_NAME=\"Test Arch\"\n");
    fx.systemctl_stub(true); // applied, so undo runs
    let out = fx.run(&["--dry-run", "tweaks", "undo", "fstrim-timer"]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert!(
        stdout(&out).contains("$ sh -c 'systemctl disable --now fstrim.timer'"),
        "{}",
        stdout(&out)
    );
}

#[test]
fn apply_of_unavailable_tweak_refuses() {
    let fx = Fixture::new("unavail");
    fx.os_release("ID=arch\nPRETTY_NAME=\"Test Arch\"\n");
    fx.systemctl_stub(false);
    let out = fx.run(&["--dry-run", "tweaks", "apply", "zram"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr(&out).contains("Not available on arch: zram (needs systemd-zram-setup@.service)"),
        "{}",
        stderr(&out)
    );
}

#[test]
fn unknown_tweak_id_is_an_error() {
    let fx = Fixture::new("unknown");
    fx.os_release("ID=arch\nPRETTY_NAME=\"Test Arch\"\n");
    fx.systemctl_stub(false);
    let out = fx.run(&["--dry-run", "tweaks", "apply", "bogus"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr(&out).contains("Unknown tweak(s): bogus"),
        "{}",
        stderr(&out)
    );
}

#[test]
fn non_root_tweak_runs_without_escalation() {
    let fx = Fixture::new("nonroot");
    fx.os_release("ID=debian\nPRETTY_NAME=\"Test Debian\"\n");
    fx.systemctl_stub(false);
    fx.stub("ubuntu-report", "exit 0"); // satisfies cmd:ubuntu-report
    let out = fx.run(&["--dry-run", "tweaks", "apply", "disable-ubuntu-report"]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let text = stdout(&out);
    // root: false, so the command runs as-is, no sh -c escalation wrapper
    let dollar: Vec<&str> = text.lines().filter(|l| l.starts_with("$ ")).collect();
    assert_eq!(dollar.len(), 1, "{text}");
    assert_eq!(dollar[0], "$ ubuntu-report -f send no");
}
