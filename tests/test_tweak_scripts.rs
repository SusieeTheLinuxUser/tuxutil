//! Run the file-editing tweak scripts from tweaks.json for real, on a scratch
//! copy of /etc. Port of `LineUndoTest` and the shell checks in
//! tests/test_tweaks.py. PATH holds links to a few text tools and nothing else,
//! so a script that calls systemctl, pacman or the like fails instead of running it.

mod common;

use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

const TEXT_TOOLS: &[&str] = &[
    "awk", "cat", "cmp", "grep", "mkdir", "mv", "nproc", "rm", "touch",
];

struct Etc {
    dir: PathBuf,
}

impl Etc {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "tuxutil-tweak-scripts-{tag}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        // create_dir, not create_dir_all: fail if the path is someone else's
        std::fs::create_dir(&dir).unwrap();
        std::fs::create_dir(dir.join("bin")).unwrap();
        std::fs::create_dir(dir.join("etc")).unwrap();
        for tool in TEXT_TOOLS {
            let real = ["/usr/bin", "/bin"]
                .iter()
                .map(|d| Path::new(d).join(tool))
                .find(|p| p.exists())
                .unwrap_or_else(|| panic!("{tool} not found"));
            std::os::unix::fs::symlink(real, dir.join("bin").join(tool)).unwrap();
        }
        Etc { dir }
    }

    fn write(&self, name: &str, text: &str) {
        let path = self.dir.join("etc").join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    fn read(&self, name: &str) -> String {
        std::fs::read_to_string(self.dir.join("etc").join(name)).unwrap()
    }

    fn exists(&self, name: &str) -> bool {
        self.dir.join("etc").join(name).exists()
    }

    /// Run one catalog argv with every /etc pointing at the scratch dir.
    fn succeeds(&self, argv: &Value) -> bool {
        self.run_with_stdout(argv, std::process::Stdio::inherit())
    }

    fn run_with_stdout(&self, argv: &Value, stdout: std::process::Stdio) -> bool {
        let etc = self.dir.join("etc");
        let argv: Vec<String> = argv
            .as_array()
            .unwrap()
            .iter()
            .map(|a| a.as_str().unwrap().replace("/etc", etc.to_str().unwrap()))
            .collect();
        let (program, args) = match argv[0].as_str() {
            "sh" => (PathBuf::from("/bin/sh"), &argv[1..]),
            tool => (self.dir.join("bin").join(tool), &argv[1..]),
        };
        common::allow_cancel(&mut Command::new(program))
            .stdout(stdout)
            .args(args)
            .env("PATH", self.dir.join("bin"))
            .status()
            .unwrap()
            .success()
    }

    fn apply(&self, tweak: &Value) {
        assert!(self.succeeds(&tweak["apply"][0]), "apply {}", tweak["id"]);
        assert!(self.succeeds(&tweak["check"]), "check {}", tweak["id"]);
    }

    fn undo(&self, tweak: &Value) {
        assert!(self.succeeds(&tweak["undo"][0]), "undo {}", tweak["id"]);
        assert!(!self.succeeds(&tweak["check"]), "check {}", tweak["id"]);
    }
}

impl Drop for Etc {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn tweak(id: &str) -> Value {
    tuxutil::tweaks::load()
        .unwrap()
        .into_iter()
        .find(|t| t["id"] == id)
        .unwrap()
}

#[test]
fn sysctl_writes_survive_a_closed_output_pipe() {
    let etc = Etc::new("closed-pipe");
    etc.write("sysctl.d/other.conf", "");
    common::write_stub(
        &etc.dir.join("bin"),
        "sysctl",
        r#"
        if [ "$1" = -n ]; then echo 42; exit; fi
        quiet=no
        if [ "$1" = -q ]; then quiet=yes; shift; fi
        [ "$1" = -w ] || exit 1
        echo "$2" >> "${0%/*}/writes"
        if [ "$quiet" = no ]; then echo "$2"; fi
    "#,
    );
    for id in [
        "swappiness",
        "max-map-count",
        "inotify-watches",
        "vfs-cache-pressure",
        "tcp-bbr",
    ] {
        let t = tweak(id);
        for action in ["apply", "undo"] {
            let (reader, writer) = std::io::pipe().unwrap();
            drop(reader);
            assert!(
                etc.run_with_stdout(&t[action][0], writer.into()),
                "{action} {id}"
            );
            assert_eq!(etc.succeeds(&t["check"]), action == "apply");
        }
    }
    let writes = std::fs::read_to_string(etc.dir.join("bin/writes")).unwrap();
    assert_eq!(
        writes.lines().filter(|line| line.ends_with("=42")).count(),
        6
    );
}

#[test]
fn sysctl_failures_keep_the_live_values_and_allow_retry() {
    let etc = Etc::new("sysctl");
    let bin = etc.dir.join("bin");
    common::write_stub(
        &bin,
        "sysctl",
        r#"
        cd "${0%/*}" || exit 1
        if [ "$1" = -q ]; then shift; fi
        key=${2%%=*}
        if [ "$1" = -n ]; then cat "$key"; exit; fi
        [ "$2" != "$(cat refuse)" ] || exit 1
        printf '%s\n' "${2#*=}" > "$key"
    "#,
    );
    let mut failures = Vec::new();
    for (id, key, old, new) in [
        ("swappiness", "vm.swappiness", "20", "10"),
        ("max-map-count", "vm.max_map_count", "90000", "1048576"),
        (
            "inotify-watches",
            "fs.inotify.max_user_watches",
            "12000",
            "524288",
        ),
        ("vfs-cache-pressure", "vm.vfs_cache_pressure", "75", "50"),
        ("tcp-bbr", "net.core.default_qdisc", "cake", "fq"),
    ] {
        let t = tweak(id);
        let cc = "net.ipv4.tcp_congestion_control";
        etc.write("sysctl.d/other.conf", "untouched");
        std::fs::write(bin.join(cc), "reno\n").unwrap();
        std::fs::write(bin.join(key), old).unwrap();
        std::fs::write(bin.join("refuse"), format!("{key}={new}")).unwrap();
        assert!(!etc.succeeds(&t["apply"][0]));
        if etc.succeeds(&t["check"]) || std::fs::read_to_string(bin.join(cc)).unwrap() != "reno\n" {
            failures.push(format!("{id} left changes after failed apply"));
        }
        std::fs::write(bin.join("refuse"), "").unwrap();
        etc.apply(&t);
        let refused = if id == "tcp-bbr" {
            format!("{cc}=reno")
        } else {
            format!("{key}={old}")
        };
        std::fs::write(bin.join("refuse"), refused).unwrap();
        assert!(!etc.succeeds(&t["undo"][0]));
        if !etc.succeeds(&t["check"])
            || std::fs::read_to_string(bin.join(key)).unwrap().trim() != new
        {
            failures.push(format!("{id} cannot retry undo"));
            continue;
        }
        std::fs::write(bin.join("refuse"), "").unwrap();
        etc.undo(&t);
        assert_eq!(std::fs::read_to_string(bin.join(key)).unwrap().trim(), old);
        assert_eq!(std::fs::read_to_string(bin.join(cc)).unwrap(), "reno\n");
    }
    assert!(failures.is_empty(), "{failures:?}");
}

#[test]
fn interrupted_sysctl_restores_or_keeps_the_original_for_retry() {
    for id in [
        "swappiness",
        "max-map-count",
        "inotify-watches",
        "vfs-cache-pressure",
    ] {
        let t = tweak(id);
        let prev = format!("sysctl.d/99-tuxutil-{id}.conf.prev");
        let etc = Etc::new(id);
        etc.write("sysctl.d/other.conf", "");
        let bin = etc.dir.join("bin");
        common::write_stub(
            &bin,
            "sysctl",
            r#"
            cd "${0%/*}" || exit 1
            if [ "$1" = -n ]; then cat live; exit; fi
            mode=$(cat mode)
            value=${3#*=}
            if [ "$value" = 42 ] && [ "$mode" = failed-restore ]; then exit 1; fi
            echo "$value" > live
            if [ "$value" != 42 ] && [ "$mode" != retry ]; then
                if [ "$mode" = failed-restore ]; then mode=TERM; fi
                kill -s "$mode" "$PPID"
            fi
        "#,
        );
        for mode in ["INT", "TERM", "HUP", "failed-restore"] {
            std::fs::write(bin.join("live"), "42\n").unwrap();
            std::fs::write(bin.join("mode"), mode).unwrap();
            assert!(!etc.succeeds(&t["apply"][0]), "{id} {mode}");
            assert!(!etc.succeeds(&t["check"]));
            if mode != "failed-restore" {
                assert_eq!(
                    std::fs::read_to_string(bin.join("live")).unwrap(),
                    "42\n",
                    "{id} {mode}"
                );
                assert!(!etc.exists(&prev));
            }
        }
        assert_eq!(etc.read(&prev), "42\n");
        // Another interrupted attempt must not discard the earlier backup.
        std::fs::write(bin.join("mode"), "TERM").unwrap();
        assert!(!etc.succeeds(&t["apply"][0]));
        assert_eq!(etc.read(&prev), "42\n");
        std::fs::write(bin.join("mode"), "retry").unwrap();
        etc.apply(&t);
        etc.undo(&t);
        assert_eq!(std::fs::read_to_string(bin.join("live")).unwrap(), "42\n");
    }
}

#[test]
fn interrupted_bbr_restores_or_keeps_backups() {
    let t = tweak("tcp-bbr");
    for signal in ["INT", "TERM", "HUP", "failed-restore"] {
        let etc = Etc::new(signal);
        etc.write("sysctl.d/other.conf", "");
        let bin = etc.dir.join("bin");
        std::fs::write(bin.join("cc"), "reno\n").unwrap();
        std::fs::write(bin.join("signal"), signal).unwrap();
        common::write_stub(
            &bin,
            "sysctl",
            r#"
            cd "${0%/*}" || exit 1
            sig=$(cat signal)
            if [ "$1" = -q ]; then shift; fi
            case "$2" in
                net.core.default_qdisc) echo cake ;;
                net.ipv4.tcp_congestion_control) cat cc ;;
                *=bbr) echo bbr > cc
                       if [ "$sig" = failed-restore ]; then sig=TERM; fi
                       kill -s "$sig" "$PPID" ;;
                *=reno) [ "$sig" != failed-restore ] || exit 1; echo reno > cc ;;
            esac
        "#,
        );
        assert!(!etc.succeeds(&t["apply"][0]));
        assert!(!etc.succeeds(&t["check"]));
        if signal == "failed-restore" {
            assert_eq!(etc.read("sysctl.d/99-tuxutil-bbr.conf.cc.prev"), "reno\n");
            assert_eq!(
                etc.read("sysctl.d/99-tuxutil-bbr.conf.qdisc.prev"),
                "cake\n"
            );
        } else {
            assert_eq!(std::fs::read_to_string(bin.join("cc")).unwrap(), "reno\n");
            assert!(!etc.exists("sysctl.d/99-tuxutil-bbr.conf.cc.prev"));
        }
    }
}

#[test]
fn failed_config_removal_keeps_undo_values() {
    let etc = Etc::new("remove");
    common::write_stub(&etc.dir.join("bin"), "sysctl", "echo cake");
    for id in [
        "tcp-bbr",
        "swappiness",
        "max-map-count",
        "inotify-watches",
        "vfs-cache-pressure",
    ] {
        let name = id.strip_prefix("tcp-").unwrap_or(id);
        let conf = format!("sysctl.d/99-tuxutil-{name}.conf");
        etc.write(&format!("{conf}/keep"), "cannot unlink a directory");
        let suffixes: &[&str] = if id == "tcp-bbr" {
            &["cc.prev", "qdisc.prev"]
        } else {
            &["prev"]
        };
        for suffix in suffixes {
            etc.write(&format!("{conf}.{suffix}"), "42");
        }
        assert!(!etc.succeeds(&tweak(id)["undo"][0]));
        for suffix in suffixes {
            assert!(etc.exists(&format!("{conf}.{suffix}")), "{id}");
        }
    }
}

#[test]
fn every_shell_snippet_parses() {
    for tweak in tuxutil::tweaks::load().unwrap() {
        let mut cmds = vec![tweak["check"].clone()];
        cmds.extend(tweak["apply"].as_array().unwrap().clone());
        cmds.extend(tweak["undo"].as_array().unwrap().clone());
        for cmd in cmds.iter().filter(|c| c[0] == "sh") {
            assert_eq!(cmd[1], "-c", "{}", tweak["id"]);
            // -n only parses the script, it runs none of it
            let status = Command::new("/bin/sh")
                .args(["-n", "-c", cmd[2].as_str().unwrap()])
                .status()
                .unwrap();
            assert!(status.success(), "{}", tweak["id"]);
        }
    }
}

#[test]
fn pacman_tweaks_undo_only_their_own_lines() {
    let etc = Etc::new("pacman");
    let (parallel, multilib) = (tweak("pacman-parallel"), tweak("pacman-multilib"));
    let stock = "# user note\n#ParallelDownloads = 5\n\
                 #[multilib-testing]\n#Include = /x/mirrorlist\n\
                 #[multilib]\n#Include = /x/mirrorlist\n";
    etc.write("pacman.conf", stock);
    etc.apply(&parallel);
    etc.apply(&multilib);
    let both = "# user note\nParallelDownloads = 5\n\
                #[multilib-testing]\n#Include = /x/mirrorlist\n\
                [multilib]\nInclude = /x/mirrorlist\n";
    assert_eq!(etc.read("pacman.conf"), both);
    etc.write("pacman.conf", &format!("{both}USER_EDIT=1\n"));
    etc.undo(&parallel);
    etc.undo(&multilib);
    assert_eq!(etc.read("pacman.conf"), format!("{stock}USER_EDIT=1\n"));
    // A [multilib] the user enabled themselves is not this tweak's to undo.
    let own = "[multilib]\nInclude = /x/mirrorlist\n";
    etc.write("pacman.conf", own);
    assert!(etc.succeeds(&multilib["undo"][0]));
    assert_eq!(etc.read("pacman.conf"), own);
}

#[test]
fn pacman_parallel_lands_in_options_when_absent() {
    // At the end it would sit in the last repo section, where pacman ignores it.
    let etc = Etc::new("pacman-options");
    let parallel = tweak("pacman-parallel");
    let stock = "[options]\nArchitecture = auto\n\n[core]\nInclude = /x/mirrorlist\n";
    etc.write("pacman.conf", stock);
    etc.apply(&parallel);
    assert_eq!(
        etc.read("pacman.conf"),
        stock.replace("[options]\n", "[options]\nParallelDownloads = 5\n")
    );
    etc.undo(&parallel);
    assert_eq!(etc.read("pacman.conf"), stock);
}

#[test]
fn dnf_undo_keeps_a_later_edit() {
    let etc = Etc::new("dnf");
    let dnf = tweak("dnf-parallel");
    etc.write("dnf/dnf.conf", "[main]\ngpgcheck=1\n");
    etc.apply(&dnf);
    let edited = etc.read("dnf/dnf.conf").replace("gpgcheck=1", "gpgcheck=0");
    etc.write("dnf/dnf.conf", &edited);
    etc.undo(&dnf);
    assert_eq!(etc.read("dnf/dnf.conf"), "[main]\ngpgcheck=0\n");
}

#[test]
fn makepkg_writes_a_literal_nproc_and_undoes_it() {
    let etc = Etc::new("makepkg");
    let makepkg = tweak("makepkg-jobs");
    let stock = "#MAKEFLAGS=\"-j2\"\nOTHER=1\n";
    etc.write("makepkg.conf", stock);
    etc.apply(&makepkg);
    assert_eq!(
        etc.read("makepkg.conf"),
        "MAKEFLAGS=\"-j$(nproc)\"\nOTHER=1\n"
    );
    etc.undo(&makepkg);
    assert_eq!(etc.read("makepkg.conf"), stock);
}

#[test]
fn popularity_contest_undo_keeps_other_lines_and_removes_its_own_file() {
    let etc = Etc::new("popcon");
    let popcon = tweak("disable-popularity-contest");
    let conf = "popularity-contest.conf";
    etc.write(conf, "MAILTO=root\nPARTICIPATE=\"yes\"\n");
    etc.apply(&popcon);
    etc.write(conf, &format!("{}EXTRA=1\n", etc.read(conf)));
    etc.undo(&popcon);
    assert_eq!(
        etc.read(conf),
        "MAILTO=root\nPARTICIPATE=\"yes\"\nEXTRA=1\n"
    );
    std::fs::remove_file(etc.dir.join("etc").join(conf)).unwrap();
    etc.apply(&popcon);
    assert!(etc.exists(conf));
    etc.undo(&popcon);
    assert!(!etc.exists(conf));
}

#[test]
fn zram_check_only_counts_its_own_config() {
    // A user's own zstd config must not read as applied: undo would delete it.
    let etc = Etc::new("zram");
    let check = &tweak("zram")["check"];
    let conf = "systemd/zram-generator.conf";
    assert!(!etc.succeeds(check));
    etc.write(
        conf,
        "[zram0]\nzram-size = ram\ncompression-algorithm = zstd\n",
    );
    assert!(!etc.succeeds(check));
    etc.write(
        conf,
        "[zram0]\nzram-size = min(ram / 2, 4096)\ncompression-algorithm = zstd\nswap-priority = 100\n",
    );
    assert!(etc.succeeds(check));
    // It looks for exactly the text that apply writes.
    let script = check[2].as_str().unwrap();
    let written = script.split(" | ").next().unwrap();
    let apply = tweak("zram")["apply"][0][2].as_str().unwrap().to_owned();
    assert!(apply.contains(written), "{written}");
}
