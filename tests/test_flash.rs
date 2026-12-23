//! Integration tests for `tuxutil flash list`: same assertions as
//! tests/test_flash.py's listing tests, driven through the compiled binary
//! with stub lsblk/findmnt on PATH. No real block devices are touched.

mod common;

use common::write_stub;
use std::path::PathBuf;
use std::process::{Command, Output};

const LSBLK_NORMAL: &str = r#"{"blockdevices":[
    {"name":"sda","path":"/dev/sda","type":"disk","size":"256060514304","tran":"sata","rm":false,"model":"Internal","serial":"S1","fstype":null,"mountpoints":[null],
     "children":[{"name":"sda2","path":"/dev/sda2","type":"part","size":"254985748480","fstype":"ext4","mountpoints":["/"]}]},
    {"name":"sdb","path":"/dev/sdb","type":"disk","size":"32017047552","tran":"usb","rm":true,"model":"Stick","serial":"S2","fstype":null,"mountpoints":[null],"children":[]}
]}"#;

const LSBLK_INVERSE: &str = r#"{"blockdevices":[
    {"name":"sda","path":"/dev/sda","type":"disk","children":[]},
    {"name":"sda2","path":"/dev/sda2","type":"part","children":[{"name":"sda","path":"/dev/sda"}]},
    {"name":"sdb","path":"/dev/sdb","type":"disk","children":[]}
]}"#;

const FINDMNT: &str = r#"{"filesystems":[
    {"target":"/","source":"/dev/sda2","fstype":"ext4","children":[]}
]}"#;

struct Fixture {
    dir: PathBuf,
}

impl Fixture {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "tuxutil-flash-test-{}-{}-{}",
            tag,
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let lsblk = format!("if [ \"$1\" = \"-s\" ]; then\nprintf '%s\\n' '{LSBLK_INVERSE}'\nelse\nprintf '%s\\n' '{LSBLK_NORMAL}'\nfi");
        write_stub(&dir, "lsblk", &lsblk);
        write_stub(&dir, "findmnt", &format!("printf '%s\\n' '{FINDMNT}'"));
        // fixture host files so the snapshot is deterministic
        std::fs::write(
            dir.join("swaps"),
            "Filename\t\t\t\tType\t\tSize\tUsed\tPriority\n",
        )
        .unwrap();
        std::fs::create_dir_all(dir.join("sysblock")).unwrap();
        Fixture { dir }
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_tuxutil"))
            .args(args)
            .env("PATH", &self.dir)
            .env("TUXUTIL_PROC_SWAPS", self.dir.join("swaps"))
            .env("TUXUTIL_SYS_BLOCK", self.dir.join("sysblock"))
            .env_remove("DISPLAY")
            .env_remove("WAYLAND_DISPLAY")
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
fn flash_list_json_shape_and_safety() {
    let fx = Fixture::new("list");
    let out = fx.run(&["flash", "list", "--json"]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let rows: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    let rows = rows.as_array().unwrap();
    assert_eq!(rows.len(), 2);
    for row in rows {
        for key in [
            "path",
            "id",
            "model",
            "size_bytes",
            "transport",
            "removable",
            "safe",
            "reason",
        ] {
            assert!(row.get(key).is_some(), "missing {key} in {row}");
        }
    }
    let sda = rows.iter().find(|r| r["path"] == "/dev/sda").unwrap();
    assert_eq!(sda["safe"], false);
    // the host's real /proc/swaps may add "swap" to the reason, so match on the mount part
    assert!(
        sda["reason"].as_str().unwrap().contains("holds /"),
        "{}",
        sda["reason"]
    );
    let sdb = rows.iter().find(|r| r["path"] == "/dev/sdb").unwrap();
    assert_eq!(sdb["safe"], true);
    assert_eq!(sdb["id"], "32017047552:Stick:S2");
}

#[test]
fn dry_run_flash_list_still_reads_disks() {
    // The plan requires this parity: query() never dry-runs, so --dry-run
    // flash list --json still lists the real (stubbed) disks.
    let fx = Fixture::new("dry-list");
    let out = fx.run(&["--dry-run", "flash", "list", "--json"]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let text = stdout(&out);
    assert!(!text.contains("$ "), "{text}");
    let rows: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert_eq!(rows.as_array().unwrap().len(), 2);
}

#[test]
fn flash_list_marks_swap_on_the_stick_unsafe() {
    // Parity with test_flash.py's test_swap_on_usb_refused: /proc/swaps is
    // pointed at a fixture via TUXUTIL_PROC_SWAPS.
    let fx = Fixture::new("swap");
    std::fs::write(
        fx.dir.join("swaps"),
        "Filename\t\t\t\tType\t\tSize\tUsed\tPriority\n/dev/sdb1\t\t\t\tpartition\t1024\t0\t-2\n",
    )
    .unwrap();
    // sdb needs a child so /dev/sdb1 resolves to it; the partition's fstype
    // stays null so TUXUTIL_PROC_SWAPS is the ONLY source of the swap label
    let lsblk = std::fs::read_to_string(fx.dir.join("lsblk")).unwrap();
    let patched = lsblk.replace(
        r#"{"name":"sdb","path":"/dev/sdb","type":"disk","size":"32017047552","tran":"usb","rm":true,"model":"Stick","serial":"S2","fstype":null,"mountpoints":[null],"children":[]}"#,
        r#"{"name":"sdb","path":"/dev/sdb","type":"disk","size":"32017047552","tran":"usb","rm":true,"model":"Stick","serial":"S2","fstype":null,"mountpoints":[null],"children":[{"name":"sdb1","path":"/dev/sdb1","type":"part","size":"32017000000","fstype":null,"mountpoints":[null]}]}"#,
    );
    assert_ne!(patched, lsblk, "the lsblk stub should have been patched");
    write_stub(&fx.dir, "lsblk", &patched);
    let out = fx.run(&["flash", "list", "--json"]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let rows: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    let sdb = rows
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["path"] == "/dev/sdb")
        .unwrap();
    assert_eq!(sdb["safe"], false);
    assert!(
        sdb["reason"].as_str().unwrap().contains("swap"),
        "{}",
        sdb["reason"]
    );
}

#[test]
fn flash_list_marks_a_zram_store_on_the_stick_unsafe() {
    // Nothing else shows this one: the stick is not mounted and holds no swap.
    let fx = Fixture::new("zram");
    let zram = fx.dir.join("sysblock/zram0");
    std::fs::create_dir_all(&zram).unwrap();
    std::fs::write(zram.join("backing_dev"), "/dev/sdb\n").unwrap();
    let out = fx.run(&["flash", "list", "--json"]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let rows: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    let rows = rows.as_array().unwrap();
    let sdb = rows.iter().find(|r| r["path"] == "/dev/sdb").unwrap();
    assert_eq!(sdb["safe"], false);
    assert_eq!(sdb["reason"], "holds zram writeback");
}

#[test]
fn flash_list_text_output() {
    let fx = Fixture::new("text");
    let out = fx.run(&["flash", "list"]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let text = stdout(&out);
    assert!(
        text.contains("/dev/sda\t256060514304\tsata\tunsafe\tholds /"),
        "{text}"
    );
    assert!(
        text.contains("/dev/sdb\t32017047552\tusb\tsafe\t"),
        "{text}"
    );
}
