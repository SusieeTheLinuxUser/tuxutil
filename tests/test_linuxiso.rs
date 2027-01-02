//! `linuxiso info/options/build` through the compiled binary.
//! External tools are stub executables on PATH. No root, no real ISO, no network.
//! `--dry-run` must print the unshare re-exec and must not start it.

mod common;

use std::path::PathBuf;
use std::process::{Command, Output};

struct Fixture {
    dir: PathBuf,
}

impl Fixture {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "tuxutil-linuxiso-it-{}-{}-{}",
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

    fn run_with(&self, args: &[&str], system_path: bool) -> Output {
        self.run_env(args, system_path, &[])
    }

    fn run_env(&self, args: &[&str], system_path: bool, extra: &[(&str, &str)]) -> Output {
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
            .env("TUXUTIL_STUB_DIR", &self.dir)
            .env_remove("TUXUTIL_LINUXISO_INNER")
            .env_remove("TUXUTIL_LINUXISO_SCRATCH")
            .env_remove("TUXUTIL_LINUXISO_KEEP")
            .env_remove("TUXUTIL_LINUXISO_FREE_BYTES")
            .env_remove("DISPLAY")
            .env_remove("WAYLAND_DISPLAY");
        for (key, value) in extra {
            cmd.env(key, value);
        }
        cmd.output().expect("run tuxutil")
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

fn build_stubs(fx: &Fixture) {
    // If a stub runs, it leaves a mark. --dry-run must not execute any of them.
    let body = r#"echo "$0" >> "$TUXUTIL_STUB_DIR/ran.txt"; exit 0"#;
    for name in [
        "xorriso",
        "unsquashfs",
        "mksquashfs",
        "unshare",
        "newuidmap",
        "newgidmap",
        "mdir",
        "mcopy",
    ] {
        fx.stub(name, body);
    }
}

/// Runs the build itself, without a namespace of its own.
const UNSHARE: &str = r#"
while [ $# -gt 0 ]; do
  case "$1" in
    --propagation) shift 2 ;;
    --map-auto|--map-root-user|--mount|--fork|--pid|--mount-proc) shift ;;
    *) exec "$@" ;;
  esac
done
exit 1
"#;

#[test]
fn options_json_lists_build_flags() {
    let fx = Fixture::new("options");
    let out = fx.run_with(&["linuxiso", "options", "--json"], false);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let specs: Vec<serde_json::Value> = serde_json::from_str(&stdout(&out)).unwrap();
    let flags: Vec<&str> = specs.iter().filter_map(|s| s["flag"].as_str()).collect();
    assert!(!flags.contains(&"-o") && !flags.contains(&"--output"));
    for spec in &specs {
        for key in ["flag", "type", "label", "help", "default", "choices"] {
            assert!(spec.get(key).is_some(), "{key} missing in {spec}");
        }
    }
    for flag in [
        "--add-pkg",
        "--remove-pkg",
        "--overlay",
        "--first-boot",
        "--hostname",
        "--label",
        "--kernel-arg",
        "--default-timeout",
        "--compression",
    ] {
        assert!(flags.contains(&flag), "{flag}");
    }
}

#[test]
fn info_json_reads_a_stub_iso() {
    let fx = Fixture::new("info");
    fx.stub(
        "xorriso",
        r#"
set -- "$@"
args="$*"
case "$args" in
  *report_lba*) exit 0 ;;
  *-find*)
    printf '%s\n' '/casper/filesystem.squashfs' '/boot/grub/grub.cfg' '/EFI/BOOT/BOOTX64.EFI'
    exit 0
    ;;
  *pvd_info*)
    printf '%s\n' "Volume id: 'UBUNTU'"
    exit 0
    ;;
  *osirrox*)
    dest=
    prev=
    inner=
    for a in "$@"; do
      if [ "$prev" = -extract ]; then inner=$a; fi
      prev=$a
      dest=$a
    done
    printf '%s\n' 'linux /casper/vmlinuz boot=casper quiet ---' > "$dest"
    exit 0
    ;;
esac
exit 0
"#,
    );
    let iso = fx.dir.join("in.iso");
    std::fs::write(&iso, b"not a real iso").unwrap();
    let out = fx.run_with(
        &["linuxiso", "info", iso.to_str().unwrap(), "--json"],
        false,
    );
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let info: serde_json::Value = serde_json::from_str(stdout(&out).trim()).unwrap();
    assert_eq!(info["family"], "ubuntu");
    assert_eq!(info["squashfs"], "/casper/filesystem.squashfs");
    assert_eq!(info["label"], "UBUNTU");
    assert_eq!(info["arch"], "x86_64");
    assert_eq!(info["supported"], false);
    assert!(info["notes"]
        .as_str()
        .unwrap_or("")
        .contains("not recognized"));
}

/// `linuxiso info` on an ISO whose live system is the squashfs `image`, in sector 1.
fn info_of(fx: &Fixture, image: &str) -> serde_json::Value {
    fx.stub(
        "xorriso",
        &r#"
args="$*"
case "$args" in
  *report_lba*)
    printf '%s\n' 'File data lba: 0 , 1 ,'
    exit 0
    ;;
  *-find*)
    printf '%s\n' 'IMAGE' '/EFI/BOOT/BOOTX64.EFI'
    exit 0
    ;;
  *pvd_info*)
    printf '%s\n' "Volume id: 'LIVE'"
    exit 0
    ;;
esac
exit 0
"#
        .replace("IMAGE", image),
    );
    let iso = fx.dir.join("in.iso");
    let mut bytes = vec![0u8; 2048];
    bytes.extend(b"hsqs");
    bytes.resize(2048 + 64, 0);
    assert_ne!(&bytes[..4], b"hsqs");
    std::fs::write(&iso, bytes).unwrap();
    let out = fx.run_with(
        &["linuxiso", "info", iso.to_str().unwrap(), "--json"],
        false,
    );
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    serde_json::from_str(stdout(&out).trim()).unwrap()
}

#[test]
fn info_json_accepts_squashfs_magic_at_the_reported_offset() {
    let fx = Fixture::new("info-ok");
    let info = info_of(&fx, "/casper/filesystem.squashfs");
    assert_eq!(info["family"], "ubuntu");
    assert_eq!(info["supported"], true, "{info}");
}

#[test]
fn info_json_refuses_a_fedora_root_inside_another_image() {
    let fx = Fixture::new("info-fedora");
    for (answer, supported) in [
        ("", true),
        ("echo LiveOS/rootfs.img", false),
        ("exit 1", false),
    ] {
        // It has to look where the image starts, which is sector 1.
        let body = format!("case \"$*\" in *'-o 2048 '*) {answer} ;; *) exit 1 ;; esac");
        fx.stub("unsquashfs", &body);
        let info = info_of(&fx, "/LiveOS/squashfs.img");
        assert_eq!(info["family"], "fedora");
        assert_eq!(info["supported"], supported, "{answer}: {info}");
    }
}

#[test]
fn dry_run_build_prints_unshare_and_leaves_existing_work() {
    let fx = Fixture::new("build");
    build_stubs(&fx);
    let iso = fx.dir.join("in.iso");
    std::fs::write(&iso, b"x").unwrap();
    let keep = fx.dir.join("out.iso.work").join("keep");
    std::fs::create_dir_all(keep.parent().unwrap()).unwrap();
    std::fs::write(&keep, "mine").unwrap();
    let out_iso = fx.dir.join("out.iso");
    let out = fx.run_env(
        &[
            "--dry-run",
            "linuxiso",
            "build",
            iso.to_str().unwrap(),
            "-o",
            out_iso.to_str().unwrap(),
            "--label=My_ISO",
            "--kernel-arg=console=ttyS0 quiet splash",
        ],
        false,
        &[("TUXUTIL_LINUXISO_FREE_BYTES", "9999999999999")],
    );
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}\n{}",
        stdout(&out),
        stderr(&out)
    );
    let text = stdout(&out);
    assert!(
        text.contains("unshare --map-auto --map-root-user"),
        "{text}"
    );
    assert!(text.contains("--mount --propagation private"), "{text}");
    assert!(text.contains("--fork --pid --mount-proc"), "{text}");
    assert!(text.contains("--dry-run"), "{text}");
    assert!(text.contains("linuxiso build"), "{text}");
    assert!(text.contains("--label=My_ISO"), "{text}");
    assert!(!fx.dir.join("ran.txt").exists(), "dry-run executed a tool");
    assert_eq!(std::fs::read_to_string(&keep).unwrap(), "mine");
    let names: Vec<_> = std::fs::read_dir(&fx.dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n == "in.iso" || n == "out.iso.work" || n.starts_with("out.iso.work-"))
        .collect();
    assert!(names.iter().any(|n| n == "in.iso"));
    assert!(names.iter().any(|n| n == "out.iso.work"));
    assert!(
        !names.iter().any(|n| n.starts_with("out.iso.work-")),
        "scratch left behind: {names:?}"
    );
}

#[test]
fn low_free_space_is_rejected_before_unshare() {
    let fx = Fixture::new("space");
    build_stubs(&fx);
    let iso = fx.dir.join("in.iso");
    std::fs::write(&iso, b"x").unwrap();
    let out = fx.run_env(
        &[
            "--dry-run",
            "linuxiso",
            "build",
            iso.to_str().unwrap(),
            "-o",
            fx.dir.join("out.iso").to_str().unwrap(),
        ],
        false,
        &[("TUXUTIL_LINUXISO_FREE_BYTES", "0")],
    );
    assert_eq!(out.status.code(), Some(1), "{}", stdout(&out));
    assert!(
        stderr(&out).contains("Not enough disk space"),
        "{}",
        stderr(&out)
    );
    assert!(!stdout(&out).contains("unshare"));
    assert!(!fx.dir.join("ran.txt").exists());
}

#[test]
fn erofs_extract_failure_does_not_repack() {
    let fx = Fixture::new("erofs");
    let record = r#"echo "$0" >> "$TUXUTIL_STUB_DIR/ran.txt"; exit 0"#;
    for name in [
        "unsquashfs",
        "mksquashfs",
        "newuidmap",
        "newgidmap",
        "mdir",
        "mcopy",
        "mkfs.erofs",
    ] {
        fx.stub(name, record);
    }
    fx.stub("unshare", UNSHARE);
    fx.stub(
        "xorriso",
        r#"
args="$*"
case "$args" in
  *report_lba*)
    printf '%s\n' 'File data lba: 0 , 0 ,'
    exit 0
    ;;
  *-find*)
    printf '%s\n' '/arch/x86_64/airootfs.erofs'
    exit 0
    ;;
  *pvd_info*)
    printf '%s\n' "Volume id: 'ARCH'"
    exit 0
    ;;
  *osirrox*)
    dest=
    for a in "$@"; do dest=$a; done
    # Fixture-only PATH: write the EROFS image with shell builtins only
    # (1024 zero bytes, then the magic at offset 1024) and propagate failure.
    if { i=0; while [ "$i" -lt 1024 ]; do printf '\000'; i=$((i+1)); done; printf '\342\341\365\340'; } > "$dest"; then
      exit 0
    fi
    echo "xorriso stub: cannot write $dest" >&2
    exit 1
    ;;
esac
exit 0
"#,
    );
    fx.stub(
        "fsck.erofs",
        r#"
echo fsck.erofs >> "$TUXUTIL_STUB_DIR/ran.txt"
extract=
for arg in "$@"; do
  case "$arg" in
    --extract=*) extract=${arg#--extract=} ;;
  esac
done
# Fixture-only PATH has no mkdir; creating the etc entry by redirection is
# what the extracted-root check looks for, and proves partial extraction.
if [ -n "$extract" ] && : > "$extract/etc"; then
  echo partial >> "$TUXUTIL_STUB_DIR/ran.txt"
fi
exit 1
"#,
    );
    let mut bytes = vec![0u8; 4096];
    bytes[1024..1028].copy_from_slice(&[0xe2, 0xe1, 0xf5, 0xe0]);
    let iso = fx.dir.join("in.iso");
    std::fs::write(&iso, &bytes).unwrap();
    let out = fx.run_env(
        &[
            "linuxiso",
            "build",
            iso.to_str().unwrap(),
            "-o",
            fx.dir.join("out.iso").to_str().unwrap(),
        ],
        false,
        &[("TUXUTIL_LINUXISO_FREE_BYTES", "9999999999999")],
    );
    assert_ne!(out.status.code(), Some(0), "{}", stdout(&out));
    let ran = std::fs::read_to_string(fx.dir.join("ran.txt")).unwrap_or_default();
    assert!(
        ran.contains("fsck.erofs"),
        "extract did not run:\n{ran}\nstdout:\n{}\nstderr:\n{}",
        stdout(&out),
        stderr(&out)
    );
    assert!(
        ran.contains("partial"),
        "extract did not establish partial extraction before exit 1:\n{ran}\nstdout:\n{}\nstderr:\n{}",
        stdout(&out),
        stderr(&out)
    );
    assert!(
        !ran.contains("mkfs.erofs"),
        "repack started after a failed extract:\n{ran}\n{}",
        stderr(&out)
    );
}

#[test]
fn build_rejects_control_characters_and_a_missing_iso() {
    let fx = Fixture::new("reject");
    let iso = fx.dir.join("in.iso");
    std::fs::write(&iso, b"x").unwrap();
    let out_iso = fx.dir.join("out.iso");
    let bad = fx.run_with(
        &[
            "linuxiso",
            "build",
            iso.to_str().unwrap(),
            "-o",
            out_iso.to_str().unwrap(),
            "--label=bad\u{7}label",
        ],
        false,
    );
    assert_eq!(bad.status.code(), Some(1));
    assert!(
        stderr(&bad).contains("control character"),
        "{}",
        stderr(&bad)
    );
    let missing = fx.run_with(&["linuxiso", "info", "/no/such/linux.iso", "--json"], false);
    assert_eq!(missing.status.code(), Some(1));
    assert!(
        stderr(&missing).contains("ISO not found"),
        "{}",
        stderr(&missing)
    );
}

/// Manjaro stacks images: livefs hides mhwdfs, which hides desktopfs, which hides rootfs.
/// Here an image is a text file with its own path in it, and its content a real folder.
#[test]
fn a_stacked_image_gets_the_overlay_and_the_hostname_where_they_show() {
    for (tag, named, changed) in [
        ("stacked", "mhwdfs", &["rootfs", "mhwdfs"][..]),
        ("stacked-none", "none", &["rootfs"][..]),
        ("fat-read", "fat-read", &[][..]),
        ("fat-list", "fat-list", &[][..]),
        ("stacked-link", "linked", &[][..]),
    ] {
        let fx = Fixture::new(tag);
        build_stubs(&fx);
        fx.stub(
            "mdir",
            r#"[ "$HOSTNAME_IN" != fat-list ] || exit 1
            echo ::/README.txt
            echo ::/EFI/BOOT/grub.cfg"#,
        );
        fx.stub("mcopy", "exit 1");
        fx.stub("unshare", UNSHARE);
        fx.stub(
            "xorriso",
            r#"
for last; do before=$now now=$last; done
case "$*" in
  *report_lba*) echo 'File data lba: 0 , 0 ,' ;;
  *-find*)
    printf '/manjaro/x86_64/%s.sfs\n' rootfs desktopfs mhwdfs
    echo /boot/grub/grub.cfg
    if [ "$HOSTNAME_IN" = linked ]; then
      echo '/manjaro/x86_64/livefs.sfs"'
    else
      echo /manjaro/x86_64/livefs.sfs
    fi ;;
  *pvd_info*) echo "Volume id: 'MANJARO'" ;;
  *osirrox*)
    case "$before:$HOSTNAME_IN" in
      */livefs.sfs:linked) ln -s "$TUXUTIL_STUB_DIR/backup.sfs" "$last" ;;
      */grub.cfg:fat-*) printf '%54sFAT16%42s' '' '' > "$last" ;;
      */grub.cfg:*) ln -s "$TUXUTIL_STUB_DIR/precious" "$last" ;;
      *) echo "hsqs$before" > "$last" ;;
    esac ;;
  *-outdev*)
    echo "$*" > "$TUXUTIL_STUB_DIR/rebuild.txt"
    while [ "$1" != -outdev ]; do shift; done
    echo iso > "$2"
    ;;
esac
"#,
        );
        fx.stub(
            "unsquashfs",
            r#"
for last; do :; done
name=$(basename "$(cat "$last")" .sfs)
case "$1" in
  -s) printf 'Compression zstd\nBlock size 131072\n' ;;
  -lln)
    file=hosts
    [ "$name" = "$HOSTNAME_IN" ] && file=hostname
    echo "-rw-r--r-- 0/0 8 2026-01-01 00:00 squashfs-root/etc/$file"
    ;;
  *)
    while [ "$1" != -d ]; do shift; done
    mkdir -p "$2/etc"
    echo "$name" > "$2/name"
    ln -s "$TUXUTIL_STUB_DIR/precious" "$2/motd"
    ;;
esac
"#,
        );
        fx.stub(
            "mksquashfs",
            r#"cp -a "$1" "$TUXUTIL_STUB_DIR/packed-$(cat "$1/name")"; echo hsqs > "$2""#,
        );
        let iso = fx.dir.join("in.iso");
        std::fs::write(&iso, b"hsqs").unwrap();
        std::fs::write(fx.dir.join("backup.sfs"), b"hsqs/backup.sfs").unwrap();
        let precious = fx.dir.join("precious");
        std::fs::write(&precious, "precious").unwrap();
        let overlay = fx.dir.join("overlay");
        std::fs::create_dir(&overlay).unwrap();
        std::fs::write(overlay.join("motd"), "new").unwrap();
        let out_iso = fx.dir.join("out.iso");
        let out = fx.run_env(
            &[
                "linuxiso",
                "build",
                iso.to_str().unwrap(),
                "-o",
                out_iso.to_str().unwrap(),
                "--hostname=tux",
                "--overlay",
                overlay.to_str().unwrap(),
            ],
            true,
            &[
                ("TUXUTIL_LINUXISO_FREE_BYTES", "9999999999999"),
                ("HOSTNAME_IN", named),
            ],
        );
        if named.starts_with("fat-") {
            let expected = if named == "fat-list" {
                "mdir failed"
            } else {
                "::/EFI/BOOT/grub.cfg"
            };
            assert!(!out.status.success());
            assert!(stderr(&out).contains(expected), "{}", stderr(&out));
            assert!(!out_iso.exists());
            assert!(!fx.dir.join("rebuild.txt").exists());
            continue;
        }
        if named == "linked" {
            assert!(!out.status.success());
            assert!(stderr(&out)
                .contains("/manjaro/x86_64/livefs.sfs is a link in this ISO, not a file."));
            assert!(!out_iso.exists());
            assert!(!fx.dir.join("rebuild.txt").exists());
            continue;
        }
        assert_eq!(
            out.status.code(),
            Some(0),
            "{}\n{}",
            stdout(&out),
            stderr(&out)
        );
        assert_eq!(std::fs::read(&out_iso).unwrap(), b"iso\n");
        // Only the lowest image, and the topmost one with a hostname, are packed again.
        let rebuild = std::fs::read_to_string(fx.dir.join("rebuild.txt")).unwrap();
        for name in ["rootfs", "desktopfs", "mhwdfs", "livefs"] {
            let packed = fx.dir.join(format!("packed-{name}"));
            let new = rebuild.contains(&format!(" /manjaro/x86_64/{name}.sfs"));
            assert_eq!(new, changed.contains(&name), "{name}: {rebuild}");
            assert_eq!(packed.exists(), new, "{name}");
            if new {
                let hostname = std::fs::read_to_string(packed.join("etc/hostname"));
                assert_eq!(hostname.unwrap(), "tux\n", "{name}");
                // The overlay replaces a link in the image and never writes where it points.
                let motd = std::fs::read_to_string(packed.join("motd")).unwrap();
                assert_eq!(motd, if name == "rootfs" { "new" } else { "precious" });
            }
        }
        assert_eq!(std::fs::read_to_string(&precious).unwrap(), "precious");
    }
}

fn sleeping_build(fx: &Fixture) -> Command {
    use std::os::unix::process::CommandExt;
    use std::process::Stdio;
    build_stubs(fx);
    fx.stub(
        "unshare",
        r#"ln -s "$TUXUTIL_LINUXISO_SCRATCH" "$TUXUTIL_STUB_DIR/running"; exec sleep 30"#,
    );
    let iso = fx.dir.join("in.iso");
    std::fs::write(&iso, b"x").unwrap();
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_tuxutil"));
    cmd.args([
        "linuxiso",
        "build",
        iso.to_str().unwrap(),
        "-o",
        fx.dir.join("out.iso").to_str().unwrap(),
    ])
    .env("PATH", format!("{}:/bin:/usr/bin", fx.dir.display()))
    .env("TUXUTIL_STUB_DIR", &fx.dir)
    .env("TUXUTIL_LINUXISO_FREE_BYTES", "9999999999999")
    .env_remove("TUXUTIL_LINUXISO_INNER")
    .env_remove("TUXUTIL_LINUXISO_KEEP")
    .stdout(Stdio::null())
    .stderr(Stdio::null())
    .process_group(0);
    cmd
}

#[test]
fn ignored_hangup_does_not_stop_the_build() {
    use std::os::unix::process::CommandExt;
    let fx = Fixture::new("nohup");
    let mut cmd = sleeping_build(&fx);
    unsafe {
        cmd.pre_exec(|| {
            libc::signal(libc::SIGINT, libc::SIG_DFL);
            libc::signal(libc::SIGHUP, libc::SIG_IGN);
            Ok(())
        });
    }
    let mut child = cmd.spawn().unwrap();
    let marker = fx.dir.join("running");
    for _ in 0..100 {
        if marker.exists() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    assert!(marker.exists(), "build never started");
    let pid = child.id() as i32;
    assert_eq!(unsafe { libc::kill(pid, libc::SIGHUP) }, 0);
    std::thread::sleep(std::time::Duration::from_millis(300));
    assert!(
        child.try_wait().unwrap().is_none(),
        "nohup build died on hangup"
    );
    unsafe {
        libc::kill(-pid, libc::SIGTERM);
    }
    let _ = child.wait();
}

#[test]
fn second_interrupt_does_not_abandon_scratch() {
    use std::time::{Duration, Instant};
    let fx = Fixture::new("double-cancel");
    let mut child = common::allow_cancel(&mut sleeping_build(&fx))
        .spawn()
        .unwrap();
    let marker = fx.dir.join("running");
    let deadline = Instant::now() + Duration::from_secs(5);
    while !marker.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(10));
    }
    let scratch = marker.read_link().unwrap();
    for i in 0..2048 {
        std::fs::write(scratch.join(i.to_string()), b"").unwrap();
    }
    // Wait for the first entry to disappear so the second signal hits scrub.
    let first = scratch.read_dir().unwrap().next().unwrap().unwrap().path();
    let pid = child.id() as i32;
    assert_eq!(unsafe { libc::kill(pid, libc::SIGINT) }, 0);
    let deadline = Instant::now() + Duration::from_secs(5);
    while first.exists() && Instant::now() < deadline {
        std::thread::yield_now();
    }
    unsafe { libc::kill(pid, libc::SIGINT) };
    assert_eq!(child.wait().unwrap().code(), Some(130));
    assert!(!scratch.exists());
}
