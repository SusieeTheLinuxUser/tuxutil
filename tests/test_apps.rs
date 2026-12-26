//! Integration tests for `tuxutil apps`: same assertions as tests/test_apps.py,
//! driven through the compiled binary with stub package managers on PATH.

mod common;

use std::path::PathBuf;
use std::process::{Command, Output};

struct Fixture {
    dir: PathBuf,
}

impl Fixture {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "tuxutil-apps-test-{}-{}-{}",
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
        common::write_stub(&self.dir, name, body);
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
fn list_json_shape_and_installed_state() {
    let fx = Fixture::new("list");
    fx.os_release("ID=arch\nPRETTY_NAME=\"Test Arch\"\n");
    fx.stub("pacman", "printf 'firefox\\nchromium\\n'"); // pacman -Qq
    fx.stub("flatpak", "printf 'org.videolan.VLC\\n'"); // flatpak list --app --columns=application
    let out = fx.run(&["apps", "list", "--json"]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let rows: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    let rows = rows.as_array().unwrap();
    assert_eq!(rows.len(), 99);
    for row in rows {
        for key in [
            "id",
            "name",
            "category",
            "description",
            "installed",
            "available",
        ] {
            assert!(row.get(key).is_some(), "missing {key} in {row}");
        }
    }
    let find = |id: &str| rows.iter().find(|r| r["id"] == id).unwrap().clone();
    // native install detected via pacman -Qq
    let firefox = find("firefox");
    assert_eq!(firefox["installed"], true);
    assert_eq!(firefox["available"], true);
    // flatpak-only install detected via flatpak list (vlc also has arch packages)
    let vlc = find("vlc");
    assert_eq!(vlc["installed"], true);
    // nothing installed
    let git = find("git");
    assert_eq!(git["installed"], false);
    assert_eq!(git["available"], true);
}

#[test]
fn list_text_output() {
    let fx = Fixture::new("list-text");
    fx.os_release("ID=arch\nPRETTY_NAME=\"Test Arch\"\n");
    fx.stub("pacman", "printf 'firefox\\n'");
    let out = fx.run(&["apps", "list"]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let text = stdout(&out);
    assert!(
        text.contains("firefox\tFirefox\tbrowsers\tinstalled"),
        "{text}"
    );
    assert!(text.contains("git\tGit\tdev\tavailable"), "{text}");
}

#[test]
fn dry_run_install_prints_the_package_manager_command() {
    let fx = Fixture::new("install");
    fx.os_release("ID=arch\nPRETTY_NAME=\"Test Arch\"\n");
    let out = fx.run(&["--dry-run", "apps", "install", "firefox", "vlc"]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let text = stdout(&out);
    assert!(text.contains("@progress 0 install 2 app(s)"), "{text}");
    assert!(
        text.contains("$ pacman -S --needed --noconfirm firefox vlc"),
        "{text}"
    );
    assert!(text.contains("@progress 100 done"), "{text}");
}

#[test]
fn dry_run_debian_install_batches_apt_update_and_install_in_one_escalation() {
    let fx = Fixture::new("debian-install");
    fx.os_release("ID=debian\nPRETTY_NAME=\"Test Debian\"\n");
    let out = fx.run(&["--dry-run", "apps", "install", "vlc"]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let text = stdout(&out);
    let lines: Vec<&str> = text.lines().filter(|l| l.starts_with("$ ")).collect();
    // Two root steps share one escalation: a single sh -c joining both.
    assert_eq!(lines.len(), 1, "{text}");
    let line = lines[0];
    assert!(line.contains("sh -c"), "{line}");
    assert!(line.contains("apt-get update || true"), "{line}");
    assert!(
        line.contains("env DEBIAN_FRONTEND=noninteractive apt-get install -y -o Dpkg::Options::=--force-confdef,confold vlc"),
        "{line}"
    );
}

#[test]
fn dry_run_flatpak_only_app_uses_the_user_remote_without_root() {
    let fx = Fixture::new("flatpak-install");
    fx.os_release("ID=arch\nPRETTY_NAME=\"Test Arch\"\n");
    let out = fx.run(&["--dry-run", "apps", "install", "brave"]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let text = stdout(&out);
    assert!(text.contains("$ flatpak remote-add --user --if-not-exists flathub https://dl.flathub.org/repo/flathub.flatpakrepo"), "{text}");
    assert!(
        text.contains("$ flatpak install --user -y flathub com.brave.Browser"),
        "{text}"
    );
    // no root step at all: no sh -c escalation line
    assert!(
        !text
            .lines()
            .any(|l| l.starts_with("$ ") && l.contains("sh -c")),
        "{text}"
    );
}

#[test]
fn dry_run_remove_plans_only_what_is_installed() {
    let fx = Fixture::new("remove");
    fx.os_release("ID=arch\nPRETTY_NAME=\"Test Arch\"\n");
    fx.stub("pacman", "printf 'firefox\\n'");
    let out = fx.run(&["--dry-run", "apps", "remove", "firefox", "git"]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let text = stdout(&out);
    // git is not installed, so only firefox is planned
    assert!(text.contains("$ pacman -Rns --noconfirm firefox"), "{text}");
    assert!(!text.contains(" git"), "{text}");
}

#[test]
fn remove_with_failed_query_refuses_instead_of_removing_nothing() {
    let fx = Fixture::new("remove-strict");
    fx.os_release("ID=arch\nPRETTY_NAME=\"Test Arch\"\n");
    fx.stub("pacman", "exit 1");
    let out = fx.run(&["--dry-run", "apps", "remove", "firefox"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr(&out).contains("Could not read the installed apps with pacman"),
        "{}",
        stderr(&out)
    );
}

#[test]
fn unknown_app_id_is_an_error() {
    let fx = Fixture::new("unknown");
    fx.os_release("ID=arch\nPRETTY_NAME=\"Test Arch\"\n");
    let out = fx.run(&["--dry-run", "apps", "install", "bogus-id"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr(&out).contains("Unknown app(s): bogus-id"),
        "{}",
        stderr(&out)
    );
}

#[test]
fn unavailable_app_on_family_is_an_error() {
    let fx = Fixture::new("unavail");
    fx.os_release("ID=nixos\nPRETTY_NAME=\"NixOS\"\n");
    // git has no nixos packages and no flatpak id
    let out = fx.run(&["--dry-run", "apps", "install", "git"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr(&out).contains("Not available on nixos: git"),
        "{}",
        stderr(&out)
    );
}

#[test]
fn a_distro_based_on_ubuntu_gets_ubuntus_packages() {
    // Ubuntu's own firefox package only installs a snap, so there it comes from Flathub.
    let fx = Fixture::new("id-like");
    for (like, command) in [
        ("\"ubuntu debian\"", " org.mozilla.firefox"),
        ("debian", " firefox-esr"),
    ] {
        fx.os_release(&format!("ID=myubuntu\nID_LIKE={like}\n"));
        let out = fx.run(&["--dry-run", "apps", "install", "firefox"]);
        assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
        for package in [" org.mozilla.firefox", " firefox-esr"] {
            let planned = stdout(&out).contains(package);
            assert_eq!(planned, package == command, "{like}: {}", stdout(&out));
        }
    }
    fx.os_release("ID=linuxmint\nID_LIKE=\"ubuntu debian\"\n");
    let out = fx.run(&["--dry-run", "apps", "install", "fastfetch"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("Not available"), "{}", stderr(&out));
    assert!(!stdout(&out).contains("$ "), "{}", stdout(&out));
}

#[test]
fn remove_of_not_installed_app_is_nothing_to_do() {
    let fx = Fixture::new("nothing");
    fx.os_release("ID=arch\nPRETTY_NAME=\"Test Arch\"\n");
    fx.stub("pacman", "printf ''"); // nothing installed
    let out = fx.run(&["--dry-run", "apps", "remove", "firefox"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("Nothing to do."), "{}", stderr(&out));
}

/// The one real (not dry-run) pass through the binary. PATH holds only the
/// fixture dir, and every command it could reach there is a stub that logs its
/// arguments, so nothing on the host can start.
#[test]
fn real_install_hands_the_command_to_the_escalation_tool() {
    let fx = Fixture::new("real-install");
    fx.os_release("ID=arch\nPRETTY_NAME=\"Test Arch\"\n");
    let log = fx.dir.join("log");
    for name in ["sudo", "pkexec", "doas", "pacman", "flatpak", "sh"] {
        // $0 is the stub's full path; keep only the name
        let body = format!("echo \"${{0##*/}} $*\" >> '{}'", log.display());
        fx.stub(name, &body);
    }
    let out = fx.run(&["apps", "install", "firefox", "brave"]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let ran = std::fs::read_to_string(&log).unwrap();
    // Running the tests as root skips the sudo prefix.
    let ran = ran.strip_prefix("sudo ").unwrap_or(&ran);
    assert_eq!(
        ran,
        "pacman -S --needed --noconfirm firefox\n\
         flatpak remote-add --user --if-not-exists flathub https://dl.flathub.org/repo/flathub.flatpakrepo\n\
         flatpak install --user -y flathub com.brave.Browser\n"
    );
    assert!(stdout(&out).ends_with("@progress 100 done\n"));
}
