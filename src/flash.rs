//! Write an ISO to a USB stick, safely. Port of `tuxutil/flash.py`.
//! `flash list` is the read-only disk listing; `flash write` / the hidden
//! `flash _write` root re-exec run every safety check, then again immediately
//! before writing, so they cannot be skipped by calling the writer directly.

use std::collections::{HashMap, HashSet};
use std::io::{Read, Write};
use std::os::unix::io::{AsRawFd, FromRawFd};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::cli::CliErr;
use crate::system;

pub const TEST_ENV: &str = "TUXUTIL_FLASH_TEST_FILE";
pub const LSBLK_COLS: &str = "NAME,PATH,PKNAME,TYPE,SIZE,TRAN,RM,MODEL,SERIAL,FSTYPE,MOUNTPOINTS";
const PROTECTED: &[&str] = &["/", "/boot", "/home", "/usr", "/var"];
const DATA_MOUNTS: &[&str] = &["/media", "/run/media", "/mnt"];

pub fn refuse(message: String) -> CliErr {
    CliErr::Msg(format!("refusing: {message}"))
}

pub fn canon(path: &str) -> String {
    if path.is_empty() {
        return path.to_string();
    }
    match realpath(path) {
        Some(p) => p,
        None => {
            // Like os.path.realpath raising OSError (e.g. ELOOP) falling back to normpath.
            let p = Path::new(path);
            let abs = if p.is_absolute() {
                p.to_path_buf()
            } else {
                std::env::current_dir().unwrap_or_default().join(p)
            };
            normalize(&abs)
        }
    }
}

/// os.path.realpath: resolve symlinks component by component (parents first),
/// succeeding even when the final target does not exist — std::fs::canonicalize
/// would fail on it, and a dangling symlink into /dev must still resolve for
/// is_under_dev. None on a symlink loop (ELOOP).
fn realpath(path: &str) -> Option<String> {
    let p = Path::new(path);
    let abs = if p.is_absolute() {
        p.to_path_buf()
    } else {
        std::env::current_dir().ok()?.join(p)
    };
    resolve(&abs, 0)
}

fn resolve(path: &Path, links: usize) -> Option<String> {
    // A trailing .. has no file_name: resolve its parent (expanding symlinks)
    // first, then pop — /tmp/base/link/../x with link -> /tmp/other/sub is
    // /tmp/other/x, not /tmp/base/x.
    if matches!(
        path.components().next_back(),
        Some(std::path::Component::ParentDir)
    ) {
        let parent = path.parent()?;
        let mut resolved = PathBuf::from(resolve(parent, links)?);
        resolved.pop();
        return Some(normalize(&resolved));
    }
    // Resolve the parent chain first, so an intermediate symlink (say
    // /tmp/link -> /dev) is expanded before the final component is inspected.
    let base = match (path.parent(), path.file_name()) {
        (Some(parent), Some(name)) => Path::new(&resolve(parent, links)?).join(name),
        _ => path.to_path_buf(), // the root
    };
    match std::fs::symlink_metadata(&base) {
        Ok(md) if md.file_type().is_symlink() => {
            if links > 40 {
                return None; // ELOOP
            }
            let target = std::fs::read_link(&base).ok()?;
            let joined = if target.is_absolute() {
                target
            } else {
                base.parent().unwrap_or(Path::new("/")).join(&target)
            };
            resolve(&joined, links + 1)
        }
        // Exists, or missing final component: keep it literally (non-strict realpath).
        _ => Some(normalize(&base)),
    }
}

/// os.path.normpath: collapse . and .. lexically.
fn normalize(path: &Path) -> String {
    let mut out = PathBuf::new();
    for part in path.components() {
        use std::path::Component::*;
        match part {
            CurDir => {}
            ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out.to_string_lossy().into_owned()
}

pub fn as_bool(value: &Value) -> bool {
    match value {
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_i64() == Some(1),
        Value::String(s) => matches!(s.as_str(), "1" | "true" | "True"),
        _ => false,
    }
}

/// Block device from a findmnt source. Strips the btrfs subvol suffix.
/// Non-device sources (tmpfs, sysfs, ...) return None.
pub fn device_from_source(source: &Value) -> Option<String> {
    let source = source.as_str()?;
    if !source.starts_with("/dev/") {
        return None;
    }
    Some(source.split('[').next().unwrap_or(source).to_string())
}

/// Read-only query. Runs in dry-run too, and stays off stdout so --json is clean.
pub fn capture(cmd: &[String]) -> Result<String, CliErr> {
    let proc = system::query(cmd, std::time::Duration::from_secs(15));
    if proc.code != 0 {
        let detail = if !proc.stderr.trim().is_empty() {
            proc.stderr.trim().to_string()
        } else {
            proc.stdout.trim().to_string()
        };
        return Err(refuse(format!("{} failed: {}", cmd[0], detail)));
    }
    Ok(proc.stdout)
}

pub const UNREADABLE_ZRAM: &str = "unreadable zram backing_dev";

/// Backing devices from already-read (name, backing_dev) pairs. A directory
/// entry that failed to enumerate (`unreadable_entry`) could hide a store, so
/// it keeps UNREADABLE_ZRAM alongside the entries that did read.
fn collect_backing_devs(
    unreadable_entry: bool,
    mut entries: Vec<(String, std::io::Result<String>)>,
) -> Vec<String> {
    let mut found = Vec::new();
    if unreadable_entry {
        found.push(UNREADABLE_ZRAM.to_string());
    }
    entries.sort_by(|a, b| a.0.cmp(&b.0));
    for (name, read) in entries {
        if !name.starts_with("zram") {
            continue;
        }
        match read {
            Ok(v) => {
                let v = v.trim();
                if !v.is_empty() && v != "none" {
                    found.push(v.to_string());
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => found.push(UNREADABLE_ZRAM.to_string()),
        }
    }
    found
}

/// Device paths zram uses as writeback stores, one per configured zram device.
/// A store the kernel holds open shows no mount and no swap, so nothing else
/// places it on a disk. An entry we cannot read could hide a store, so it comes
/// back as UNREADABLE_ZRAM, which places on no disk and therefore blocks all.
pub fn zram_backing_devs(root: &str) -> Vec<String> {
    let entries = match std::fs::read_dir(root) {
        Ok(e) => e,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Vec::new(),
        Err(_) => return vec![UNREADABLE_ZRAM.to_string()],
    };
    let mut unreadable_entry = false;
    let mut read = Vec::new();
    for entry in entries {
        match entry {
            Ok(e) => {
                let name = e.file_name().to_string_lossy().into_owned();
                if name.starts_with("zram") {
                    let backing = std::fs::read_to_string(format!("{root}/{name}/backing_dev"));
                    read.push((name, backing));
                }
            }
            Err(_) => unreadable_entry = true,
        }
    }
    collect_backing_devs(unreadable_entry, read)
}

/// (lsblk normal, lsblk -s inverse, findmnt -J, /proc/swaps text, zram backing devs)
pub type Snapshot = (Value, Value, Value, String, Vec<String>);

/// Live lsblk (normal and inverse), findmnt, swap devices, and zram writeback stores.
pub fn load_snapshot() -> Result<Snapshot, CliErr> {
    let cols = LSBLK_COLS.to_string();
    let mut normal: Value = serde_json::from_str(&capture(&[
        "lsblk".into(),
        "--json".into(),
        "--bytes".into(),
        "-o".into(),
        cols.clone(),
    ])?)
    .map_err(|e| refuse(format!("lsblk did not print JSON: {e}")))?;
    let inverse: Value = serde_json::from_str(&capture(&[
        "lsblk".into(),
        "-s".into(),
        "--json".into(),
        "--bytes".into(),
        "-o".into(),
        cols,
    ])?)
    .map_err(|e| refuse(format!("lsblk -s did not print JSON: {e}")))?;
    let mounts: Value = serde_json::from_str(&capture(&[
        "findmnt".into(),
        "-J".into(),
        "-o".into(),
        "TARGET,SOURCE,FSTYPE".into(),
    ])?)
    .map_err(|e| refuse(format!("findmnt did not print JSON: {e}")))?;
    // TUXUTIL_PROC_SWAPS / TUXUTIL_SYS_BLOCK are test hooks (like TUXUTIL_FLASH_TEST_FILE):
    // point the snapshot at fixtures instead of the host's real files.
    let swaps_path = std::env::var("TUXUTIL_PROC_SWAPS").unwrap_or_else(|_| "/proc/swaps".into());
    let swaps = std::fs::read_to_string(&swaps_path)
        .map_err(|e| refuse(format!("cannot read {swaps_path}: {e}")))?;
    let sys_block = std::env::var("TUXUTIL_SYS_BLOCK").unwrap_or_else(|_| "/sys/block".into());
    add_diskseq(&mut normal, &sys_block)?;
    Ok((
        normal,
        inverse,
        mounts,
        swaps,
        zram_backing_devs(&sys_block),
    ))
}

/// Put the kernel's diskseq on every disk node. It changes on every replug and
/// media change, so a swapped card in the same reader slot gets a new disk_id.
/// Old kernels have no diskseq file; only then is it left out.
fn add_diskseq(node: &mut Value, sys_block: &str) -> Result<(), CliErr> {
    for key in ["blockdevices", "children"] {
        if let Some(kids) = node.get_mut(key).and_then(|k| k.as_array_mut()) {
            for kid in kids {
                add_diskseq(kid, sys_block)?;
            }
        }
    }
    if node.get("type").and_then(|t| t.as_str()) != Some("disk") {
        return Ok(());
    }
    let Some(path) = node.get("path").and_then(|p| p.as_str()) else {
        return Ok(());
    };
    let name = Path::new(path).file_name().unwrap_or_default();
    match std::fs::read_to_string(Path::new(sys_block).join(name).join("diskseq")) {
        Ok(seq) => node["diskseq"] = Value::String(seq.trim().to_string()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(refuse(format!("cannot read diskseq of {path}: {e}"))),
    }
    Ok(())
}

pub fn walk(node: &Value) -> Vec<&Value> {
    let mut out = Vec::new();
    if !node.is_object() {
        return out;
    }
    out.push(node);
    if let Some(children) = node.get("children").and_then(|c| c.as_array()) {
        for child in children {
            out.extend(walk(child));
        }
    }
    out
}

pub fn walk_doc(doc: &Value) -> Vec<&Value> {
    let mut out = Vec::new();
    if let Some(tops) = doc.get("blockdevices").and_then(|b| b.as_array()) {
        for top in tops {
            out.extend(walk(top));
        }
    }
    out
}

/// (devices by path, parents: device -> every device beneath it).
/// A set, because md and LVM can span disks, and all of those disks count.
pub fn build_topology(
    normal: &Value,
    inverse: &Value,
) -> (HashMap<String, Value>, HashMap<String, HashSet<String>>) {
    let mut devices: HashMap<String, Value> = HashMap::new();
    let mut parents: HashMap<String, HashSet<String>> = HashMap::new();
    for (doc, flipped) in [(normal, false), (inverse, true)] {
        for node in walk_doc(doc) {
            let Some(path) = node.get("path").and_then(|p| p.as_str()).map(String::from) else {
                continue;
            };
            let current = devices
                .entry(path.clone())
                .or_insert_with(|| json!({"path": path.clone()}));
            if let Some(obj) = node.as_object() {
                for (key, value) in obj {
                    if key == "children" {
                        continue;
                    }
                    let empty = value.is_null()
                        || value.as_str() == Some("")
                        || value.as_array().map(|a| a.is_empty()).unwrap_or(false);
                    if !empty || !current.get(key).is_some() {
                        current[key.clone()] = value.clone();
                    }
                }
            }
            if let Some(children) = node.get("children").and_then(|c| c.as_array()) {
                for kid in children {
                    if let Some(kid_path) = kid.get("path").and_then(|p| p.as_str()) {
                        // In `lsblk -s`, the children of a node are its parents.
                        let (child, parent) = if flipped {
                            (path.clone(), kid_path.to_string())
                        } else {
                            (kid_path.to_string(), path.clone())
                        };
                        parents
                            .entry(canon(&child))
                            .or_default()
                            .insert(canon(&parent));
                    }
                }
            }
        }
    }
    (devices, parents)
}

pub fn node_for<'a>(path: &str, devices: &'a HashMap<String, Value>) -> Option<&'a Value> {
    if let Some(n) = devices.get(path) {
        return Some(n);
    }
    let wanted = canon(path);
    devices
        .iter()
        .find(|(k, _)| canon(k) == wanted)
        .map(|(_, v)| v)
}

/// Every whole disk beneath a device or findmnt source.
pub fn ancestor_disks(
    path: &str,
    devices: &HashMap<String, Value>,
    parents: &HashMap<String, HashSet<String>>,
) -> Vec<String> {
    let mut disks = HashSet::new();
    let mut seen = HashSet::new();
    let mut stack = vec![canon(
        &device_from_source(&json!(path)).unwrap_or_else(|| path.to_string()),
    )];
    while let Some(current) = stack.pop() {
        if !seen.insert(current.clone()) {
            continue;
        }
        if let Some(node) = node_for(&current, devices) {
            if node.get("type").and_then(|t| t.as_str()) == Some("disk") {
                disks.insert(canon(
                    node.get("path")
                        .and_then(|p| p.as_str())
                        .unwrap_or(&current),
                ));
                continue;
            }
        }
        if let Some(ps) = parents.get(&current) {
            stack.extend(ps.iter().cloned());
        }
    }
    let mut out: Vec<String> = disks.into_iter().collect();
    out.sort();
    out
}

pub fn flatten_findmnt(doc: &Value) -> Vec<&Value> {
    fn visit<'a>(node: &'a Value, found: &mut Vec<&'a Value>) {
        if !node.is_object() {
            return;
        }
        if node.get("target").is_some() {
            found.push(node);
        }
        if let Some(children) = node.get("children").and_then(|c| c.as_array()) {
            for child in children {
                visit(child, found);
            }
        }
    }
    let mut found = Vec::new();
    if let Some(tops) = doc.get("filesystems").and_then(|f| f.as_array()) {
        for top in tops {
            visit(top, &mut found);
        }
    }
    found
}

/// Decode the octal escapes the kernel writes into /proc/swaps (and
/// /proc/mounts): seq_escape(path, " \t\n\\") renders space, tab, newline and
/// backslash as \040, \011, \012, \134. A swapfile under a mount path with
/// whitespace must still match its real (unescaped) findmnt target.
pub fn decode_proc_escapes(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let escaped = bytes[i] == b'\\'
            && i + 4 <= bytes.len()
            && bytes[i + 1..i + 4].iter().all(|b| matches!(b, b'0'..=b'7'));
        if escaped {
            let value = (bytes[i + 1] - b'0') as u16 * 64
                + (bytes[i + 2] - b'0') as u16 * 8
                + (bytes[i + 3] - b'0') as u16;
            if value <= 0x7f {
                // The input was valid UTF-8 and only ASCII bytes are inserted.
                out.push(value as u8);
                i += 4;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Every swap entry in /proc/swaps: block devices and swapfiles alike, with
/// the kernel's octal escapes decoded.
pub fn parse_swaps(text: &str) -> Vec<String> {
    text.lines()
        .skip(1)
        .filter_map(|l| l.split_whitespace().next())
        .filter(|p| !p.is_empty())
        .map(decode_proc_escapes)
        .collect()
}

/// Does a mount target cover a path (the path is the target or beneath it)?
fn mount_covers(target: &str, path: &str) -> bool {
    if target.is_empty() || !path.starts_with('/') {
        return false;
    }
    if target == "/" {
        return true;
    }
    path == target || path.starts_with(&format!("{target}/"))
}

/// Where a swapfile's active swap lives.
enum SwapfileDevice {
    /// The block device of the mount containing the file.
    Device(String),
    /// The deepest covering mount has no block source (tmpfs and friends):
    /// no disk holds the file.
    NonDevice,
    /// No mount covers the path at all: unknown territory, block every disk.
    Unknown,
}

/// Resolve a swapfile to the block device of the mount that contains it. The
/// longest covering mount target wins, as path resolution does.
fn swapfile_device(swapfile: &str, findmnt_doc: &Value) -> SwapfileDevice {
    let mut best: Option<(&str, Option<String>)> = None;
    for mount in flatten_findmnt(findmnt_doc) {
        let Some(target) = mount.get("target").and_then(|t| t.as_str()) else {
            continue;
        };
        if !mount_covers(target, swapfile) {
            continue;
        }
        if best
            .as_ref()
            .map(|(b, _)| target.len() > b.len())
            .unwrap_or(true)
        {
            let dev = device_from_source(mount.get("source").unwrap_or(&Value::Null));
            best = Some((target, dev));
        }
    }
    match best {
        None => SwapfileDevice::Unknown,
        Some((_, None)) => SwapfileDevice::NonDevice,
        Some((_, Some(dev))) => SwapfileDevice::Device(dev),
    }
}

pub fn mount_labels(node: &Value) -> Vec<String> {
    let mut labels = Vec::new();
    let mut points: Vec<&str> = Vec::new();
    if let Some(arr) = node.get("mountpoints").and_then(|m| m.as_array()) {
        points.extend(arr.iter().filter_map(|m| m.as_str()));
    } else if let Some(m) = node.get("mountpoint").and_then(|m| m.as_str()) {
        points.push(m);
    }
    for point in points {
        if point.is_empty() {
            continue;
        }
        labels.push(if point == "[SWAP]" {
            "swap".to_string()
        } else {
            point.to_string()
        });
    }
    if node.get("fstype").and_then(|f| f.as_str()) == Some("swap")
        && !labels.iter().any(|l| l == "swap")
    {
        labels.push("swap".to_string());
    }
    labels
}

/// Map each whole disk to the mount targets that resolve onto it.
pub fn mounts_by_disk(
    devices: &HashMap<String, Value>,
    parents: &HashMap<String, HashSet<String>>,
    findmnt_doc: &Value,
    swaps_text: &str,
    zram_backing: &[String],
) -> HashMap<String, HashSet<String>> {
    let mut result: HashMap<String, HashSet<String>> = HashMap::new();
    let mut unresolved: HashSet<String> = HashSet::new();

    fn add(
        dev: Option<&str>,
        label: &str,
        loop_ok: bool,
        devices: &HashMap<String, Value>,
        parents: &HashMap<String, HashSet<String>>,
        result: &mut HashMap<String, HashSet<String>>,
        unresolved: &mut HashSet<String>,
    ) {
        let Some(dev) = dev else { return };
        if label.is_empty() {
            return;
        }
        let disks = ancestor_disks(dev, devices, parents);
        for disk in &disks {
            result
                .entry(disk.clone())
                .or_default()
                .insert(label.to_string());
        }
        let node = node_for(&canon(dev), devices);
        // Loop and optical devices really have no disk under them.
        if disks.is_empty()
            && (!loop_ok
                || node.is_none()
                || !matches!(
                    node.and_then(|n| n.get("type")).and_then(|t| t.as_str()),
                    Some("loop") | Some("rom")
                ))
        {
            unresolved.insert(label.to_string());
        }
    }

    for mount in flatten_findmnt(findmnt_doc) {
        add(
            device_from_source(mount.get("source").unwrap_or(&Value::Null)).as_deref(),
            mount.get("target").and_then(|t| t.as_str()).unwrap_or(""),
            true,
            devices,
            parents,
            &mut result,
            &mut unresolved,
        );
    }
    for node in devices.values() {
        for label in mount_labels(node) {
            add(
                node.get("path").and_then(|p| p.as_str()),
                &label,
                true,
                devices,
                parents,
                &mut result,
                &mut unresolved,
            );
        }
    }
    for entry in parse_swaps(swaps_text) {
        if entry.starts_with("/dev/") {
            add(
                Some(&entry),
                "swap",
                true,
                devices,
                parents,
                &mut result,
                &mut unresolved,
            );
            continue;
        }
        // A swapfile holds live swap on whatever disk its mount sits on.
        match swapfile_device(&entry, findmnt_doc) {
            SwapfileDevice::Device(dev) => add(
                Some(&dev),
                "swap",
                true,
                devices,
                parents,
                &mut result,
                &mut unresolved,
            ),
            SwapfileDevice::NonDevice => {}
            SwapfileDevice::Unknown => {
                unresolved.insert("swap".to_string());
            }
        }
    }
    // A zram writeback store holds live data on a disk no mount or swap shows.
    // One we cannot place blocks every disk, like any other unknown holder.
    for dev in zram_backing {
        add(
            Some(dev),
            "zram writeback",
            false,
            devices,
            parents,
            &mut result,
            &mut unresolved,
        );
    }
    // A mount we cannot place (say /dev/root) could be on any disk, so it blocks all of them.
    if !unresolved.is_empty() {
        for (path, node) in devices {
            if node.get("type").and_then(|t| t.as_str()) == Some("disk") {
                result
                    .entry(canon(path))
                    .or_default()
                    .extend(unresolved.iter().cloned());
            }
        }
    }
    result
}

pub fn is_swap(label: &str) -> bool {
    label == "swap" || label == "[SWAP]"
}

pub fn is_protected(label: &str) -> bool {
    if is_swap(label) {
        return true;
    }
    PROTECTED
        .iter()
        .any(|r| label == *r || label.starts_with(&format!("{r}/")))
}

pub fn is_data_mount(label: &str) -> bool {
    // ponytail: a removable data mount is only /media, /run/media, or /mnt.
    if is_swap(label) {
        return false;
    }
    DATA_MOUNTS
        .iter()
        .any(|r| label == *r || label.starts_with(&format!("{r}/")))
}

pub fn bad_labels(labels: &HashSet<String>) -> Vec<String> {
    let mut shown: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut sorted: Vec<&String> = labels.iter().collect();
    // Python sorts by (item != "/", item): "/" first, then alphabetically.
    sorted.sort_by(|a, b| {
        (a.as_str() != "/")
            .cmp(&(b.as_str() != "/"))
            .then_with(|| a.cmp(b))
    });
    for label in sorted {
        let label = label.as_str();
        let text = if is_swap(label) {
            "swap".to_string()
        } else if is_protected(label) {
            PROTECTED
                .iter()
                .find(|r| label == **r || label.starts_with(&format!("{r}/")))
                .unwrap()
                .to_string()
        } else if is_data_mount(label) {
            continue;
        } else {
            label.to_string()
        };
        if seen.insert(text.clone()) {
            shown.push(text);
        }
    }
    shown
}

pub fn disk_reason(node: &Value, labels: &HashSet<String>) -> String {
    if node.get("type").and_then(|t| t.as_str()) != Some("disk") {
        return "not a whole disk".to_string();
    }
    let size = node
        .get("size")
        .and_then(|s| {
            s.as_i64()
                .or_else(|| s.as_str().and_then(|x| x.parse::<i64>().ok()))
        })
        .unwrap_or(0);
    if size <= 0 {
        return "zero-size device (no media)".to_string();
    }
    let bad = bad_labels(labels);
    if !bad.is_empty() {
        return format!("holds {}", bad.join(", "));
    }
    let transport = node.get("tran").and_then(|t| t.as_str()).unwrap_or("");
    if !as_bool(&node["rm"]) && transport.to_lowercase() != "usb" {
        return format!(
            "not removable (transport {})",
            if transport.is_empty() {
                "unknown".into()
            } else {
                transport.to_lowercase()
            }
        );
    }
    String::new()
}

/// Which physical disk this is, as far as lsblk can tell: a path like /dev/sdb is
/// reused by the next stick plugged in. Colons in model/serial are escaped so the
/// id still splits cleanly.
pub fn disk_id(node: &Value) -> String {
    let size = node
        .get("size")
        .and_then(|s| {
            s.as_i64()
                .or_else(|| s.as_str().and_then(|x| x.parse::<i64>().ok()))
        })
        .unwrap_or(0);
    let esc = |k: &str| {
        node.get(k)
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .replace('%', "%25")
            .replace(':', "%3A")
    };
    let seq = esc("diskseq");
    let mut id = format!("{}:{}:{}", size, esc("model"), esc("serial"));
    if !seq.is_empty() {
        id = format!("{id}:{seq}");
    }
    id
}

/// Is this disk the one the id was made for? The kernel never gives a diskseq out twice
/// until a reboot, so with one, a missing serial is fine: an lsblk without udev
/// (Homebrew's, often first in the user's PATH) can't read it. Without one, it is no match.
fn same_disk(id: &str, expect: &str) -> bool {
    let (a, b): (Vec<&str>, Vec<&str>) = (id.split(':').collect(), expect.split(':').collect());
    id == expect
        || (a.len() == 4
            && b.len() == 4
            && (a[0], a[3]) == (b[0], b[3])
            && (a[2] == b[2] || a[2].is_empty() || b[2].is_empty()))
}

pub fn list_disks(
    normal: &Value,
    inverse: &Value,
    findmnt_doc: &Value,
    swaps_text: &str,
    zram_backing: &[String],
) -> Vec<Value> {
    let (devices, parents) = build_topology(normal, inverse);
    let mounts = mounts_by_disk(&devices, &parents, findmnt_doc, swaps_text, zram_backing);
    let mut rows = Vec::new();
    let mut seen = HashSet::new();
    for node in walk_doc(normal) {
        if node.get("type").and_then(|t| t.as_str()) != Some("disk") {
            continue;
        }
        let Some(path) = node.get("path").and_then(|p| p.as_str()).map(String::from) else {
            continue;
        };
        if !seen.insert(path.clone()) {
            continue;
        }
        let merged = devices.get(&path).cloned().unwrap_or_else(|| node.clone());
        let empty = HashSet::new();
        let labels = mounts.get(&canon(&path)).unwrap_or(&empty);
        let reason = disk_reason(&merged, labels);
        let mut mounted: Vec<&String> = labels.iter().collect();
        mounted.sort();
        let transport = merged
            .get("tran")
            .and_then(|t| t.as_str())
            .unwrap_or("")
            .to_string();
        let size = merged
            .get("size")
            .and_then(|s| {
                s.as_i64()
                    .or_else(|| s.as_str().and_then(|x| x.parse::<i64>().ok()))
            })
            .unwrap_or(0);
        rows.push(json!({
            "path": path,
            "id": disk_id(&merged),
            "model": merged.get("model").and_then(|m| m.as_str()).unwrap_or("").trim(),
            "size_bytes": size,
            "transport": transport,
            "removable": as_bool(&merged["rm"]),
            "safe": reason.is_empty(),
            "reason": reason,
            "mounted": mounted,
        }));
    }
    rows
}

pub fn cmd_list(as_json: bool) -> Result<i32, CliErr> {
    let (normal, inverse, mounts, swaps, zram) = load_snapshot()?;
    let rows = list_disks(&normal, &inverse, &mounts, &swaps, &zram);
    if as_json {
        crate::outln!("{}", serde_json::to_string(&rows).unwrap());
    } else {
        for row in &rows {
            let state = if row["safe"].as_bool().unwrap() {
                "safe"
            } else {
                "unsafe"
            };
            crate::outln!(
                "{}	{}	{}	{}	{}",
                row["path"].as_str().unwrap_or(""),
                row["size_bytes"],
                row["transport"].as_str().unwrap_or(""),
                state,
                row["reason"].as_str().unwrap_or("")
            );
        }
    }
    Ok(0)
}

// ---------------------------------------------------------------------------
// flash write: every safety check before any write (the writer itself is phase 4)
// ---------------------------------------------------------------------------

pub fn test_mode() -> bool {
    std::env::var(TEST_ENV).as_deref() == Ok("1")
}

/// True for /dev and anything that resolves into it, including symlinks.
pub fn is_under_dev(path: &str) -> bool {
    for candidate in [path.to_string(), normalize(Path::new(path)), canon(path)] {
        if candidate == "/dev" || candidate.starts_with("/dev/") {
            return true;
        }
    }
    false
}

pub fn is_under_work(path: &str) -> bool {
    canon(path).split('/').any(|part| part == ".work")
}

/// Like Path::resolve() (strict=False): realpath, tolerating a missing target.
fn resolve_like(path: &str) -> String {
    canon(path)
}

pub fn disks_holding_path(
    path: &str,
    devices: &HashMap<String, Value>,
    parents: &HashMap<String, HashSet<String>>,
    findmnt_doc: &Value,
) -> Vec<String> {
    let real = canon(path);
    let mut best: Option<&Value> = None;
    for mount in flatten_findmnt(findmnt_doc) {
        let target = mount.get("target").and_then(|t| t.as_str()).unwrap_or("");
        let best_target_len = best
            .and_then(|b| b.get("target"))
            .and_then(|t| t.as_str())
            .unwrap_or("")
            .len();
        if (real == target || real.starts_with(&format!("{}/", target.trim_end_matches('/'))))
            && (best.is_none() || target.len() > best_target_len)
        {
            best = Some(mount);
        }
    }
    match best {
        None => Vec::new(),
        Some(mount) => ancestor_disks(
            &device_from_source(mount.get("source").unwrap_or(&Value::Null)).unwrap_or_default(),
            devices,
            parents,
        ),
    }
}

pub fn reason_for(path: &str, snapshot: &Snapshot, iso: Option<&str>) -> String {
    let (devices, parents) = build_topology(&snapshot.0, &snapshot.1);
    let Some(node) = node_for(path, &devices) else {
        return "not a known disk".to_string();
    };
    if node.get("type").and_then(|t| t.as_str()) != Some("disk") {
        return "not a whole disk".to_string();
    }
    let mounts = mounts_by_disk(&devices, &parents, &snapshot.2, &snapshot.3, &snapshot.4);
    let reason = disk_reason(node, mounts.get(&canon(path)).unwrap_or(&HashSet::new()));
    if !reason.is_empty() {
        return reason;
    }
    if let Some(iso) = iso {
        if disks_holding_path(iso, &devices, &parents, &snapshot.2).contains(&canon(path)) {
            return "ISO file resides on the target disk".to_string();
        }
    }
    String::new()
}

pub fn require_confirm(device: &str, confirm: &str) -> Result<(), CliErr> {
    if confirm != device {
        return Err(refuse(format!(
            "--confirm '{confirm}' does not exactly match the device '{device}'"
        )));
    }
    Ok(())
}

fn block_size(path: &str, snapshot: &Snapshot) -> Result<u64, CliErr> {
    let (devices, _parents) = build_topology(&snapshot.0, &snapshot.1);
    let Some(node) = node_for(path, &devices) else {
        return Err(refuse(format!("{path} disappeared from lsblk")));
    };
    Ok(node
        .get("size")
        .and_then(|s| {
            s.as_i64()
                .or_else(|| s.as_str().and_then(|x| x.parse::<i64>().ok()))
        })
        .unwrap_or(0) as u64)
}

#[derive(Debug)]
pub struct Plan {
    pub iso: String,
    pub device: String,
    pub size: u64,
    pub block: bool,
    /// st_rdev of the target at check time; the writer refuses if the open
    /// device does not match it (a stick swapped onto the same path).
    pub rdev: u64,
    /// disk_id of the disk that passed, so the next check can insist on it.
    pub id: Option<String>,
}

/// What prepare() needs from stat(): split out so unit tests can fake a
/// block device without ever touching /dev.
pub struct DeviceMeta {
    pub block: bool,
    pub file: bool,
    pub len: u64,
    /// st_rdev for block devices: binds an open fd to the device the checks approved.
    pub rdev: u64,
}

fn real_meta(path: &str) -> std::io::Result<DeviceMeta> {
    let md = std::fs::metadata(path)?;
    #[cfg(unix)]
    let (block, rdev) = {
        use std::os::unix::fs::{FileTypeExt, MetadataExt};
        (md.file_type().is_block_device(), md.rdev())
    };
    #[cfg(not(unix))]
    let (block, rdev) = (false, 0);
    Ok(DeviceMeta {
        block,
        file: md.is_file(),
        len: md.len(),
        rdev,
    })
}

/// Every safety check, except the final unmount. expect_id: the disk_id the user
/// picked from the list, or the one an earlier check passed (Plan::id). Without it,
/// a stick swapped for another one on the same path would be written to.
pub fn prepare(
    iso: &str,
    device: &str,
    confirm: &str,
    snapshot: Option<Snapshot>,
    expect_id: Option<&str>,
) -> Result<Plan, CliErr> {
    prepare_with(
        iso,
        device,
        confirm,
        snapshot,
        expect_id,
        test_mode(),
        &real_meta,
    )
}

#[allow(clippy::too_many_arguments)]
fn prepare_with(
    iso: &str,
    device: &str,
    confirm: &str,
    snapshot: Option<Snapshot>,
    expect_id: Option<&str>,
    test_mode: bool,
    meta: &dyn Fn(&str) -> std::io::Result<DeviceMeta>,
) -> Result<Plan, CliErr> {
    require_confirm(device, confirm)?;
    if test_mode && (is_under_dev(device) || is_under_dev(&canon(device))) {
        // The test-file switch never opens /dev, even if a check below would
        // have allowed that disk. Real sticks do not use this switch.
        return Err(refuse("test mode cannot target /dev".to_string()));
    }
    let iso_real = canon(iso);
    if !Path::new(&iso_real).is_file() {
        return Err(refuse(format!("ISO not found: {iso}")));
    }
    let real = canon(device);
    let md = meta(&real).map_err(|e| refuse(format!("cannot stat {device}: {e}")))?;
    let mut id = None;
    let size = if md.block {
        let snap = match snapshot {
            Some(s) => s,
            None => load_snapshot()?,
        };
        let reason = reason_for(&real, &snap, Some(&iso_real));
        if !reason.is_empty() {
            return Err(refuse(format!("{real}: {reason}")));
        }
        let (devices, _p) = build_topology(&snap.0, &snap.1);
        id = node_for(&real, &devices).map(disk_id);
        if expect_id.is_some_and(|e| !id.as_deref().is_some_and(|id| same_disk(id, e))) {
            return Err(refuse(format!(
                "{real} is no longer the disk you picked (was it swapped?); refresh the list and pick again"
            )));
        }
        block_size(&real, &snap)?
    } else if test_mode && md.file {
        if is_under_dev(&real) || !is_under_work(&real) {
            return Err(refuse(
                "test mode only allows a regular file under .work".to_string(),
            ));
        }
        md.len
    } else {
        return Err(refuse(format!("{real} is not a block device")));
    };
    if size == 0 {
        return Err(refuse(format!("{real} is zero-size (no media)")));
    }
    let iso_size = std::fs::metadata(&iso_real)
        .map_err(|e| refuse(format!("cannot stat {iso}: {e}")))?
        .len();
    if iso_size == 0 {
        return Err(refuse("ISO is empty".to_string()));
    }
    if iso_size > size {
        return Err(refuse(format!(
            "ISO is {iso_size} bytes but the target is {size} bytes"
        )));
    }
    Ok(Plan {
        iso: iso_real,
        device: real,
        size,
        block: md.block,
        rdev: md.rdev,
        id,
    })
}

/// Argv of the root-side writer. The test-file switch is intentionally not
/// passed: the root process must not enter it.
/// ponytail: this assumes pkexec preserves argv. A polkit rule that only
/// allows a packaged console helper would need that helper instead.
pub fn root_argv(args: &WriteArgs, id: Option<String>) -> Result<Vec<String>, CliErr> {
    let mut argv = system::self_cmd().map_err(refuse)?;
    argv.push("flash".into());
    argv.push("_write".into());
    argv.push(resolve_like(&args.iso));
    argv.push(args.device.clone());
    argv.push("--confirm".into());
    argv.push(args.confirm.clone());
    if args.no_verify {
        argv.push("--no-verify".into());
    }
    if args.cancel_on_eof {
        argv.push("--cancel-on-eof".into());
    }
    if let Some(id) = id {
        argv.push("--expect-id".into());
        argv.push(id);
    }
    Ok(argv)
}

pub struct WriteArgs {
    pub iso: String,
    pub device: String,
    pub confirm: String,
    pub no_verify: bool,
    pub cancel_on_eof: bool,
    pub expect_id: Option<String>,
}

pub fn cmd_write(args: &WriteArgs) -> Result<i32, CliErr> {
    if test_mode() {
        return cmd_write_root(args);
    }
    let argv = checked_root_argv(args, None, &real_meta)?;
    system::run(&system::as_root(argv).map_err(CliErr::Msg)?, true, false)?;
    Ok(0)
}

/// Fail closed before the root prompt when the target is obviously wrong. The root side
/// gets the id of the disk checked here, so it can't take another one.
fn checked_root_argv(
    args: &WriteArgs,
    snapshot: Option<Snapshot>,
    meta: &dyn Fn(&str) -> std::io::Result<DeviceMeta>,
) -> Result<Vec<String>, CliErr> {
    let id = args.expect_id.as_deref();
    let plan = prepare_with(
        &args.iso,
        &args.device,
        &args.confirm,
        snapshot,
        id,
        false,
        meta,
    )?;
    root_argv(args, plan.id)
}

// ---------------------------------------------------------------------------
// The writer: unmount, raw write / FAT copy, verify. Every check above runs
// again immediately before any write (prepare_for_write).
// ---------------------------------------------------------------------------

pub const WORK_ENV: &str = "TUXUTIL_FLASH_WORK";
// FAT32 cannot store a file of 4 GiB or larger (the on-disk limit is 2**32-1).
pub const FAT32_MAX_FILE: u64 = (1u64 << 32) - 1;
const INSTALL_NAMES: &[&str] = &["install.wim", "install.esd", "install.swm"];
// Seconds a cancel waits for child tools to exit.
const STOP_WAIT: Duration = Duration::from_secs(10);

fn write_failed(err: std::io::Error) -> CliErr {
    CliErr::Msg(format!("write failed: {err}"))
}

/// Ask the kernel to re-read the partition table. The write itself already
/// succeeded (and verified), so a failed reread is reported as its own outcome:
/// the kernel may keep the old table until the device is reconnected.
fn reread_partition_table(device: &str) {
    let out = system::run(
        &["blockdev".into(), "--rereadpt".into(), device.to_string()],
        false,
        false,
    );
    match out {
        Ok(o) if o.code == 0 => {}
        Ok(o) => {
            let _ = writeln!(
                std::io::stderr(),
                "flash: warning: blockdev --rereadpt {device} exited {}: the kernel may keep the old partition table; reconnect the device",
                o.code
            );
        }
        Err(_) => {
            let _ = writeln!(
                std::io::stderr(),
                "flash: warning: blockdev --rereadpt {device} failed: the kernel may keep the old partition table; reconnect the device"
            );
        }
    }
}

/// The mountpoint a live findmnt currently maps to its source device, if any.
fn live_mountpoint_source(mountpoint: &str) -> Option<String> {
    let out = system::query(
        &[
            "findmnt".into(),
            "-rn".into(),
            "-o".into(),
            "SOURCE".into(),
            "--mountpoint".into(),
            mountpoint.into(),
        ],
        Duration::from_secs(30),
    );
    if out.code != 0 {
        return None;
    }
    // Stacked mounts print one line each. The last is on top: with systemd's
    // automount that is the stick, over its "systemd-1" placeholder.
    let source = out.stdout.lines().last()?.trim();
    (!source.is_empty()).then(|| source.to_string())
}

/// Unmount exactly the approved mount INSTANCE: `umount <mountpoint>`, and
/// only when a LIVE findmnt still maps that mountpoint to the approved device.
/// Never `umount <device>` / `udisksctl -b <device>`: those can select a
/// different (possibly protected) mount of the same device that appeared
/// after the snapshot, and never a bare mountpoint that some other filesystem
/// has since taken over.
fn unmount_one(device: Option<&str>, mountpoint: Option<&str>) -> bool {
    let (Some(dev), Some(mp)) = (device, mountpoint) else {
        return false;
    };
    if mp.is_empty() || mp == "swap" || mp == "[SWAP]" || dev.is_empty() {
        return false;
    }
    let approved = canon(
        &device_from_source(&Value::String(dev.to_string())).unwrap_or_else(|| dev.to_string()),
    );
    let live = live_mountpoint_source(mp)
        .map(|src| canon(&device_from_source(&Value::String(src.clone())).unwrap_or(src)));
    if live.as_deref() != Some(approved.as_str()) {
        return false;
    }
    // umount first writes out everything still in memory. After a big copy onto a
    // slow stick that takes many minutes, so this is only a limit for a dead stick.
    let out = system::query(&["umount".into(), mp.into()], Duration::from_secs(3600));
    out.code == 0
}

/// Unmount filesystems that resolve onto this disk. Abort if any remain.
pub fn unmount_target(device: &str, expect_id: &str) -> Result<(), CliErr> {
    unmount_target_impl(
        device,
        expect_id,
        &load_snapshot()?,
        &load_snapshot,
        &unmount_one,
    )
}

fn unmount_target_impl(
    device: &str,
    expect_id: &str,
    snapshot: &Snapshot,
    reload: &dyn Fn() -> Result<Snapshot, CliErr>,
    unmount: &dyn Fn(Option<&str>, Option<&str>) -> bool,
) -> Result<(), CliErr> {
    let (devices, parents) = build_topology(&snapshot.0, &snapshot.1);
    let wanted = canon(device);
    if !node_for(&wanted, &devices).is_some_and(|node| same_disk(&disk_id(node), expect_id)) {
        return Err(refuse(format!(
            "{device} is no longer the disk you picked; refresh the list and pick again"
        )));
    }
    // Apply the refusal policy to THIS (newer) snapshot before unmounting
    // anything: a protected mount that appeared since the last check must
    // refuse the write, not be unmounted. Data mounts stay unmountable.
    let mounts = mounts_by_disk(&devices, &parents, &snapshot.2, &snapshot.3, &snapshot.4);
    let bad = bad_labels(mounts.get(&wanted).unwrap_or(&HashSet::new()));
    if !bad.is_empty() {
        return Err(refuse(format!("{device} holds {}", bad.join(", "))));
    }
    let mut pending: Vec<(Option<String>, String)> = Vec::new();
    for mount in flatten_findmnt(&snapshot.2) {
        let dev = device_from_source(mount.get("source").unwrap_or(&Value::Null));
        if ancestor_disks(&dev.clone().unwrap_or_default(), &devices, &parents).contains(&wanted) {
            pending.push((
                dev,
                mount
                    .get("target")
                    .and_then(|t| t.as_str())
                    .unwrap_or("")
                    .to_string(),
            ));
        }
    }
    for node in devices.values() {
        let path = node.get("path").and_then(|p| p.as_str()).unwrap_or("");
        if !ancestor_disks(path, &devices, &parents).contains(&wanted) {
            continue;
        }
        for label in mount_labels(node) {
            if label == "swap" || label == "[SWAP]" {
                continue;
            }
            pending.push((
                node.get("path").and_then(|p| p.as_str()).map(String::from),
                label,
            ));
        }
    }
    // Key by resolved device identity: findmnt may report a /dev/disk/by-uuid
    // alias where lsblk reports the /dev/sdXN node for the same mountpoint.
    let mut seen: HashSet<(String, String)> = HashSet::new();
    for (dev, mountpoint) in pending {
        let key = (
            dev.as_deref().map(canon).unwrap_or_default(),
            mountpoint.clone(),
        );
        if !seen.insert(key) {
            continue;
        }
        if !unmount(dev.as_deref(), Some(&mountpoint)) {
            return Err(refuse(format!(
                "could not unmount {} from {device}",
                if mountpoint.is_empty() {
                    dev.clone().unwrap_or_default()
                } else {
                    mountpoint.clone()
                }
            )));
        }
    }
    if seen.is_empty() {
        return Ok(());
    }
    let again = reload()?;
    let (devices, parents) = build_topology(&again.0, &again.1);
    for mount in flatten_findmnt(&again.2) {
        let dev =
            device_from_source(mount.get("source").unwrap_or(&Value::Null)).unwrap_or_default();
        if ancestor_disks(&dev, &devices, &parents).contains(&wanted) {
            return Err(refuse(format!(
                "{} is still mounted on {device}",
                mount.get("target").and_then(|t| t.as_str()).unwrap_or("")
            )));
        }
    }
    Ok(())
}

/// Check, unmount, then check again immediately before any write.
pub fn prepare_for_write(
    iso: &str,
    device: &str,
    confirm: &str,
    expect_id: Option<&str>,
) -> Result<Plan, CliErr> {
    prepare_for_write_with(
        iso,
        device,
        confirm,
        None,
        None,
        expect_id,
        test_mode(),
        &real_meta,
        &unmount_target,
    )
}

#[allow(clippy::too_many_arguments)]
fn prepare_for_write_with(
    iso: &str,
    device: &str,
    confirm: &str,
    first: Option<Snapshot>,
    second: Option<Snapshot>,
    expect_id: Option<&str>,
    test_mode: bool,
    meta: &dyn Fn(&str) -> std::io::Result<DeviceMeta>,
    unmount: &dyn Fn(&str, &str) -> Result<(), CliErr>,
) -> Result<Plan, CliErr> {
    let plan = prepare_with(iso, device, confirm, first, expect_id, test_mode, meta)?;
    let id = plan.id.as_deref();
    if plan.block {
        unmount(
            &plan.device,
            id.ok_or_else(|| refuse("missing disk identity".into()))?,
        )?;
    }
    prepare_with(iso, device, confirm, second, id, test_mode, meta)
}

/// Last check before a byte is written. Test mode never opens /dev or a block device.
pub fn assert_writable_target(path: &str, block: bool) -> Result<String, CliErr> {
    assert_writable_target_with(path, block, test_mode(), &real_meta)
}

fn assert_writable_target_with(
    path: &str,
    block: bool,
    test_mode: bool,
    meta: &dyn Fn(&str) -> std::io::Result<DeviceMeta>,
) -> Result<String, CliErr> {
    let real = canon(path);
    let under_dev = is_under_dev(&real);
    // Before stat: a /dev path must be refused even when it does not exist.
    if test_mode && (block || under_dev) {
        return Err(refuse("test mode cannot target /dev".to_string()));
    }
    let info =
        meta(&real).map_err(|e| CliErr::Msg(format!("write failed: cannot stat {path}: {e}")))?;
    if test_mode && info.block {
        return Err(refuse("test mode cannot target /dev".to_string()));
    }
    if block {
        if !info.block || !under_dev {
            return Err(refuse(format!("{real} is not a /dev block device")));
        }
        return Ok(real);
    }
    if !test_mode || under_dev || !info.file || !is_under_work(&real) {
        return Err(refuse(if under_dev {
            "test mode cannot target /dev".to_string()
        } else {
            format!("{real} is not a test file under .work")
        }));
    }
    Ok(real)
}

/// How long to wait for someone else's lock on the stick. udev holds one for a
/// moment after any program that wrote to the disk closes it.
const LOCK_WAIT: Duration = Duration::from_secs(10);

/// flock `fd` exclusively, waiting up to `wait` for the current holder to let go.
fn lock_exclusive(fd: libc::c_int, wait: Duration) -> std::io::Result<()> {
    let start = std::time::Instant::now();
    while unsafe { libc::flock(fd, libc::LOCK_EX | libc::LOCK_NB) } != 0 {
        let err = std::io::Error::last_os_error();
        if err.kind() != std::io::ErrorKind::WouldBlock || start.elapsed() >= wait {
            return Err(err);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    Ok(())
}

/// Kernel check, and keep other writers away while writing. An O_EXCL open
/// fails with EBUSY if anything still holds an exclusive claim on the disk
/// (a mount, md, LVM, btrfs member — also things no lsblk mountpoint shows).
///
/// `exclusive` selects what is HELD, next to a flock for cooperative writers:
/// - raw writes (exclusive=true) hold an O_EXCL open: nothing reopens the
///   device by path during a raw write, so the kernel-level claim is the
///   strongest hold and no mount can slip in.
/// - the FAT tool path (exclusive=false) must let the child tools reopen the
///   device through /proc/<pid>/fd/N — mkfs.vfat opens its target
///   O_RDWR|O_EXCL, which an exclusive claim would refuse with EBUSY — so it
///   holds a plain open, and does the O_EXCL check once it has the flock.
///
/// The open is rdev-checked against the device the checks approved.
#[derive(Debug)]
pub struct HeldDevice {
    // One flocked fd: the kernel probe and all destructive I/O go through this
    // same open, so a device swapped onto the path after the checks cannot be
    // claimed or written by mistake.
    file: Option<std::fs::File>,
}

// Old kernels omit the fourth ID field. If present, require the same media
// even when a card reader keeps its device node and major/minor numbers.
fn check_diskseq(
    id: Option<&str>,
    read: impl FnOnce() -> std::io::Result<u64>,
) -> Result<(), CliErr> {
    if let Some(expected) = id.and_then(|id| id.split(':').nth(3)) {
        if read().map_err(write_failed)?.to_string() != expected {
            return Err(refuse(
                "media changed since the safety checks (diskseq mismatch)".into(),
            ));
        }
    }
    Ok(())
}

impl HeldDevice {
    pub fn acquire(
        path: &str,
        block: bool,
        expect_rdev: u64,
        exclusive: bool,
        id: Option<&str>,
    ) -> Result<HeldDevice, CliErr> {
        if !block {
            return Ok(HeldDevice { file: None });
        }
        let open = |path: &str, flags: libc::c_int| {
            let path = std::ffi::CString::new(path)?;
            // Not close-on-exec: a tool that outlives us keeps the lock, so no
            // second write can start while it may still be writing.
            match unsafe { libc::open(path.as_ptr(), flags) } {
                -1 => Err(std::io::Error::last_os_error()),
                fd => Ok(unsafe { std::fs::File::from_raw_fd(fd) }),
            }
        };
        let in_use = |err: std::io::Error| refuse(format!("{path} is in use: {err}"));
        let claim = if exclusive { libc::O_EXCL } else { 0 };
        let file = open(path, libc::O_RDWR | claim).map_err(|err| match err.raw_os_error() {
            Some(libc::EBUSY) => in_use(err),
            _ => refuse(format!("{path} cannot be opened for writing: {err}")),
        })?;
        let fd = file.as_raw_fd();
        let held = HeldDevice { file: Some(file) };
        held.check_rdev(expect_rdev)?;
        lock_exclusive(fd, LOCK_WAIT).map_err(in_use)?;
        held.check_media(id)?;
        if !exclusive {
            // Only now: the desktop may have mounted the stick during the wait.
            // Read-only, as closing a writable open makes udev lock the disk.
            let own = format!("/proc/self/fd/{fd}");
            open(&own, libc::O_RDONLY | libc::O_EXCL).map_err(in_use)?;
        }
        Ok(held)
    }

    fn check_media(&self, id: Option<&str>) -> Result<(), CliErr> {
        let Some(file) = self.file() else {
            return Ok(());
        };
        let fd = file.as_raw_fd();
        check_diskseq(id, || {
            let mut seq = 0u64;
            // BLKGETDISKSEQ writes one u64 to the supplied pointer.
            if unsafe { libc::ioctl(fd, libc::_IOR::<u64>(0x12, 128), &mut seq) } < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(seq)
        })
    }

    /// The held device, for writing and read-back through the same open.
    pub fn file(&self) -> Option<&std::fs::File> {
        self.file.as_ref()
    }

    /// Path of the held device for external (child) tools: /proc/<our pid>/fd/N
    /// resolves to this same open in the child, so a tool invoked with it
    /// cannot be redirected to a replacement device that took over the /dev
    /// path. (/proc/self would resolve in the CHILD, so the pid is required.)
    /// None for test files.
    pub fn device_path(&self) -> Option<String> {
        self.file
            .as_ref()
            .map(|f| format!("/proc/{}/fd/{}", std::process::id(), f.as_raw_fd()))
    }

    /// Re-check that the held fd is still the approved device (st_rdev).
    pub fn check_rdev(&self, expect_rdev: u64) -> Result<(), CliErr> {
        let Some(f) = &self.file else {
            return Ok(());
        };
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        if unsafe { libc::fstat(f.as_raw_fd(), &mut st) } != 0 {
            return Err(write_failed(std::io::Error::last_os_error()));
        }
        if expect_rdev != 0 && st.st_rdev as u64 != expect_rdev {
            return Err(refuse(
                "the held device changed identity since the safety checks (st_rdev mismatch); refusing"
                    .to_string(),
            ));
        }
        Ok(())
    }
}

fn fd_is_block(fd: libc::c_int) -> bool {
    unsafe {
        let mut st: libc::stat = std::mem::zeroed();
        libc::fstat(fd, &mut st) == 0 && (st.st_mode & libc::S_IFMT) == libc::S_IFBLK
    }
}

// BLKFLSBUF, _IO(0x12, 97) — not exposed by the libc crate.
const BLKFLSBUF: libc::Ioctl = 0x1261;

/// Drop the page cache for this open. On a block device also flush the kernel's
/// buffer cache through the fd itself (ioctl), never by re-resolving a path.
fn drop_cache(fd: libc::c_int) {
    unsafe {
        libc::posix_fadvise(fd, 0, 0, libc::POSIX_FADV_DONTNEED);
    }
    if fd_is_block(fd) {
        unsafe {
            libc::ioctl(fd, BLKFLSBUF);
        }
    }
}

/// Read until the buffer is full or EOF (Python's file.read(n) on a regular file).
fn read_up_to(reader: &mut impl Read, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut filled = 0;
    while filled < buf.len() {
        match reader.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(filled)
}

fn hex_of(hasher: Sha256) -> String {
    format!("{:x}", hasher.finalize())
}

/// Hash a reader in 1 MiB blocks; with `length`, a short read is refused.
fn sha256_reader(
    reader: &mut impl Read,
    length: Option<u64>,
    mut on_progress: Option<&mut dyn FnMut(u64)>,
    what: &str,
) -> Result<String, CliErr> {
    let mut digest = Sha256::new();
    let mut remaining = length;
    let mut done: u64 = 0;
    let mut buf = vec![0u8; 1024 * 1024];
    loop {
        let chunk_n = match remaining {
            None => buf.len(),
            Some(r) => std::cmp::min(buf.len() as u64, r) as usize,
        };
        if chunk_n == 0 {
            break;
        }
        let n = read_up_to(reader, &mut buf[..chunk_n])
            .map_err(|e| refuse(format!("cannot read {what}: {e}")))?;
        if n == 0 {
            break;
        }
        digest.update(&buf[..n]);
        done += n as u64;
        if let Some(r) = remaining.as_mut() {
            *r -= n as u64;
        }
        if let Some(cb) = on_progress.as_deref_mut() {
            cb(done);
        }
    }
    if let Some(len) = length {
        if done != len {
            return Err(refuse(format!(
                "short read of {what}: got {done} of {len} bytes"
            )));
        }
    }
    Ok(hex_of(digest))
}

pub fn sha256_file(
    path: &str,
    length: Option<u64>,
    on_progress: Option<&mut dyn FnMut(u64)>,
) -> Result<String, CliErr> {
    let mut file = std::fs::File::open(path).map_err(write_failed)?;
    sha256_reader(&mut file, length, on_progress, path)
}

/// Read from an fd at a cursor (pread), for read-back through the held device.
struct FdReader<'a> {
    file: &'a std::fs::File,
    pos: u64,
}

impl Read for FdReader<'_> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        use std::os::unix::fs::FileExt;
        let n = self.file.read_at(buf, self.pos)?;
        self.pos += n as u64;
        Ok(n)
    }
}

/// Raw write in 1 MiB blocks, sha256 read-back verify unless `verify` is false.
/// Test mode and the approved device identity are passed explicitly so tests
/// need no process env changes. `target_size` is the capacity the checks
/// validated; the open image's size is re-validated against it before a single
/// byte is written. `expect_rdev` is the st_rdev the checks approved (0 for a
/// regular file): the write binds its open fd to that identity.
#[allow(clippy::too_many_arguments)]
pub fn write_raw_with(
    iso: &str,
    target: &str,
    block: bool,
    verify: bool,
    test_mode: bool,
    target_size: u64,
    expect_rdev: u64,
    id: Option<&str>,
) -> Result<(), CliErr> {
    let dst_path = assert_writable_target_with(target, block, test_mode, &real_meta)?;
    let mut written: u64 = 0;
    let mut source_hash = Sha256::new();
    let step: u64 = 64 * 1024 * 1024;
    let mut src = std::fs::File::open(iso).map_err(write_failed)?;
    // Validate the OPEN source's size against the target capacity before
    // writing anything: if the ISO grew since the checks, refuse now
    // instead of writing past the validated length.
    let initial = src.metadata().map_err(write_failed)?;
    let total = initial.len();
    let modified = initial.modified().map_err(write_failed)?;
    if total == 0 {
        return Err(refuse("ISO is empty".to_string()));
    }
    if target_size != u64::MAX && total > target_size {
        return Err(refuse(format!(
            "ISO is {total} bytes but the target is {target_size} bytes"
        )));
    }
    {
        // One open, bound to the approved device, is used for the write AND
        // the read-back: no pathname is reopened in between.
        let held = HeldDevice::acquire(target, block, expect_rdev, true, id)?; // raw: keep the O_EXCL claim
        held.check_rdev(expect_rdev)?;
        let owned_dst;
        let dst: &std::fs::File = match held.file() {
            Some(f) => f,
            None => {
                owned_dst = std::fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(&dst_path)
                    .map_err(write_failed)?;
                &owned_dst
            }
        };
        let mut buf = vec![0u8; 1024 * 1024];
        loop {
            // Copy at most the validated image length: if the ISO grows mid-write
            // the extra bytes are never written and the target is not extended.
            let remaining = total - written;
            if remaining == 0 {
                break;
            }
            let want = std::cmp::min(buf.len() as u64, remaining) as usize;
            let n = read_up_to(&mut src, &mut buf[..want]).map_err(write_failed)?;
            if n == 0 {
                break; // premature EOF: caught by the short-write check below
            }
            (&*dst).write_all(&buf[..n]).map_err(write_failed)?;
            source_hash.update(&buf[..n]);
            let previous = written;
            written += n as u64;
            if written / step != previous / step {
                // Sync as we go, or the bar races through RAM and then sits at 70%.
                (&*dst).flush().map_err(write_failed)?;
                if unsafe { libc::fdatasync(dst.as_raw_fd()) } != 0 {
                    return Err(write_failed(std::io::Error::last_os_error()));
                }
                system::progress(std::cmp::min(70, (written * 70 / total) as i64), "writing");
            }
        }
        (&*dst).flush().map_err(write_failed)?;
        if unsafe { libc::fsync(dst.as_raw_fd()) } != 0 {
            return Err(write_failed(std::io::Error::last_os_error()));
        }
        let check_source = || {
            let current = src.metadata().map_err(write_failed)?;
            if current.len() != total || current.modified().map_err(write_failed)? != modified {
                return Err(refuse(
                    "ISO changed while writing; flash again with a finished download".into(),
                ));
            }
            Ok(())
        };
        check_source()?;
        if verify {
            drop_cache(dst.as_raw_fd());
            system::progress(75, "verifying");
            let readback = match held.file() {
                Some(f) => sha256_reader(
                    &mut FdReader { file: f, pos: 0 },
                    Some(total),
                    Some(&mut |done: u64| {
                        if total > 0 && (done == total || done % (32 * 1024 * 1024) < 1024 * 1024) {
                            system::progress((75 + 25 * done / total) as i64, "verifying");
                        }
                    }),
                    target,
                )?,
                None => sha256_file(
                    target,
                    Some(total),
                    Some(&mut |done: u64| {
                        if total > 0 && (done == total || done % (32 * 1024 * 1024) < 1024 * 1024) {
                            system::progress((75 + 25 * done / total) as i64, "verifying");
                        }
                    }),
                )?,
            };
            check_source()?;
            if readback != hex_of(source_hash) {
                return Err(refuse(
                    "SHA-256 of the target does not match the ISO".to_string(),
                ));
            }
            crate::outln!("flash: verified raw write {readback}");
        }
    }
    if written != total {
        return Err(refuse(format!("short write: {written} of {total} bytes")));
    }
    if !verify {
        system::progress(100, "written");
        return Ok(());
    }
    system::progress(100, "verified");
    Ok(())
}

// --- ISO inspection: hybrid boot detection and Windows install files ---

/// An image that is both hybrid and a Windows ISO is raw-copied.
pub fn mode_from_flags(hybrid: bool, has_windows: bool) -> &'static str {
    if hybrid {
        "raw"
    } else if has_windows {
        "windows"
    } else {
        "raw"
    }
}

fn is_word_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// \b(MBR|GPT)\b in the text after "System area summary:" (regex `.` stays on one line).
fn hybrid_summary_line_has_boot(text: &str) -> bool {
    const MARKER: &str = "System area summary:";
    for line in text.lines() {
        if let Some(idx) = line.find(MARKER) {
            let rest = &line[idx + MARKER.len()..];
            for needle in ["MBR", "GPT"] {
                let bytes = rest.as_bytes();
                let needle = needle.as_bytes();
                let Some(max) = bytes.len().checked_sub(needle.len()) else {
                    continue;
                };
                for i in 0..=max {
                    if &bytes[i..i + needle.len()] == needle {
                        let before_ok = i == 0 || !is_word_char(bytes[i - 1]);
                        let after_ok = i + needle.len() >= bytes.len()
                            || !is_word_char(bytes[i + needle.len()]);
                        if before_ok && after_ok {
                            return true;
                        }
                    }
                }
            }
        }
    }
    false
}

/// Decide from xorriso's exit code and combined output whether the ISO has an
/// MBR or GPT system area (isohybrid, grub2-mbr, ...). Microsoft ISOs have no
/// system area; their files are read with 7z.
fn hybrid_boot_from_output(code: i32, text: &str, iso: &str) -> Result<bool, CliErr> {
    // A partial summary cannot override a failed inspection.
    if code != 0 && !(code == 1 && text.contains("No System Area was loaded")) {
        return Err(refuse(format!(
            "xorriso could not inspect {iso}: {}",
            text.trim()
        )));
    }
    Ok(hybrid_summary_line_has_boot(text))
}

pub fn hybrid_boot(iso: &str) -> Result<bool, CliErr> {
    let out = system::query(
        &[
            "xorriso".into(),
            "-osirrox".into(),
            "on".into(),
            "-indev".into(),
            iso.into(),
            "-report_system_area".into(),
            "plain".into(),
        ],
        Duration::from_secs(120),
    );
    let text = format!("{}\n{}", out.stdout, out.stderr);
    hybrid_boot_from_output(out.code, &text, iso)
}

pub fn parse_7z_slt(text: &str) -> Vec<HashMap<String, String>> {
    let mut records = Vec::new();
    let mut current: HashMap<String, String> = HashMap::new();
    for line in text.lines() {
        if line.trim().is_empty() {
            if !current.is_empty() {
                records.push(std::mem::take(&mut current));
            }
            continue;
        }
        if let Some((key, value)) = line.split_once(" = ") {
            current.insert(key.to_string(), value.to_string());
        }
    }
    if !current.is_empty() {
        records.push(current);
    }
    records
}

/// (path, size) of the install images under sources/ in a 7z listing.
pub fn windows_install_files(records: &[HashMap<String, String>]) -> Vec<(String, u64)> {
    let mut found = Vec::new();
    for record in records {
        if record.get("Folder").map(|s| s.as_str()) == Some("+") {
            continue;
        }
        // lstrip("./") strips every leading '.' and '/'.
        let path = record
            .get("Path")
            .cloned()
            .unwrap_or_default()
            .replace('\\', "/");
        let path = path.trim_start_matches(['.', '/']).to_string();
        let (parent, name) = match path.rfind('/') {
            Some(i) => (&path[..i], &path[i + 1..]),
            None => ("", path.as_str()),
        };
        let parent = parent.to_lowercase();
        if parent != "sources" && !parent.ends_with("/sources") {
            continue;
        }
        let lower = name.to_lowercase();
        if !INSTALL_NAMES.contains(&lower.as_str())
            && !(lower.starts_with("install") && lower.ends_with(".swm"))
        {
            continue;
        }
        let size = record
            .get("Size")
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);
        found.push((path, size));
    }
    found
}

pub fn list_iso(iso: &str) -> Result<Vec<HashMap<String, String>>, CliErr> {
    system::require_tools(&["7z"]).map_err(refuse)?;
    let out = system::query(
        &[
            "7z".into(),
            "l".into(),
            "-slt".into(),
            "-ba".into(),
            iso.into(),
        ],
        Duration::from_secs(300),
    );
    // 7z uses exit status 1 for warnings (for example a quirky El Torito image).
    if !matches!(out.code, 0 | 1) {
        return Err(refuse(format!(
            "7z could not list {iso}: {}",
            out.stderr.trim()
        )));
    }
    Ok(parse_7z_slt(&out.stdout))
}

/// What detect_mode decided: the write mode and the install files found.
pub type Mode = (&'static str, Vec<(String, u64)>);

pub fn detect_mode(iso: &str) -> Result<Mode, CliErr> {
    system::require_tools(&["xorriso", "7z"]).map_err(refuse)?;
    let files = windows_install_files(&list_iso(iso)?);
    let hybrid = hybrid_boot(iso)?;
    let mode = mode_from_flags(hybrid, !files.is_empty());
    if mode == "windows" {
        crate::outln!("flash: mode windows (UEFI FAT32 copy; ISO has no hybrid boot)");
    } else if hybrid {
        crate::outln!("flash: mode raw (hybrid ISO)");
    } else {
        crate::outln!(
            "flash: warning: not a hybrid ISO and not Windows, so it may not boot from USB"
        );
    }
    Ok((mode, files))
}

// --- the Windows (non-hybrid) path: extract, FAT32 partition, mtools copy ---

/// The root-side writer's scratch dir, so a SIGTERM can clean it up.
static SCRATCH_DIR: std::sync::Mutex<Option<PathBuf>> = std::sync::Mutex::new(None);

fn make_scratch() -> Result<PathBuf, CliErr> {
    // /var/tmp because the extract is ISO sized, and /tmp is usually RAM.
    let base = std::env::var(WORK_ENV).unwrap_or_else(|_| "/var/tmp".into());
    let template = format!("{base}/tuxutil-flash-XXXXXX");
    let mut bytes = template.into_bytes();
    bytes.push(0);
    let made = unsafe { libc::mkdtemp(bytes.as_mut_ptr() as *mut libc::c_char) };
    if made.is_null() {
        return Err(CliErr::Msg(format!(
            "write failed: cannot create a scratch dir in {base}: {}",
            std::io::Error::last_os_error()
        )));
    }
    Ok(PathBuf::from(
        unsafe { std::ffi::CStr::from_ptr(made) }
            .to_string_lossy()
            .into_owned(),
    ))
}

/// Also an atexit handler: when stdout is gone (the GUI died), outln! exits the
/// process at once and ScratchGuard never drops.
extern "C" fn remove_scratch() {
    if let Ok(mut guard) = SCRATCH_DIR.lock() {
        if let Some(dir) = guard.take() {
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

struct ScratchGuard;

impl Drop for ScratchGuard {
    fn drop(&mut self) {
        remove_scratch();
    }
}

pub fn tree_files(root: &Path) -> Result<Vec<PathBuf>, CliErr> {
    fn visit(dir: &Path, out: &mut Vec<PathBuf>) -> std::io::Result<()> {
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            if kind.is_dir() {
                visit(&entry.path(), out)?;
            } else if kind.is_file() {
                out.push(entry.path());
            }
        }
        Ok(())
    }
    let mut out = Vec::new();
    visit(root, &mut out).map_err(write_failed)?;
    if out.is_empty() {
        return Err(refuse("ISO extract has no files".into()));
    }
    Ok(out)
}

/// Return (mkfs.vfat --offset, byte offset). sfdisk's start and mkfs.vfat
/// --offset both count the disk's logical sectors. --offset is not a count of
/// 512-byte sectors: mkfs multiplies it by the sector size, so on a 4096-byte
/// disk that conversion formats 56 MiB past the partition. mtools still needs
/// the byte offset.
pub fn vfat_offset_arg(start: u64, sector_size: u64) -> Result<(u64, u64), CliErr> {
    if sector_size < 512 || !sector_size.is_multiple_of(512) {
        return Err(refuse(format!("unexpected sector size {sector_size}")));
    }
    Ok((start, start * sector_size))
}

/// MBR with one FAT32 partition (type 0x0C), formatted in place. No loop device.
/// Not an EFI System Partition: Windows does not mount those, so Setup boots
/// and then cannot find its own files ("a media driver is missing").
/// ponytail: UEFI only, using the ISO's own Secure Boot loader. No BIOS boot
/// code, no third-party bootloader. Partitions are capped at 2 TiB by MBR.
/// --no-tell-kernel keeps partition nodes from appearing mid-write.
pub fn partition_and_format(target: &str, block: bool) -> Result<(u64, u64), CliErr> {
    partition_and_format_with(target, block, test_mode())
}

/// Same, with test mode passed explicitly so tests need no process env changes.
pub fn partition_and_format_with(
    target: &str,
    block: bool,
    test_mode: bool,
) -> Result<(u64, u64), CliErr> {
    partition_and_format_on(target, target, block, test_mode, || Ok(()))
}

/// Partition and format `tool_path`, after asserting on `assert_path`. For a
/// block device the writer passes the held fd's /proc/self/fd/N as tool_path,
/// so the tools operate on the very open that was checked — never on a
/// re-resolved pathname.
pub fn partition_and_format_on(
    assert_path: &str,
    tool_path: &str,
    block: bool,
    test_mode: bool,
    check_media: impl Fn() -> Result<(), CliErr>,
) -> Result<(u64, u64), CliErr> {
    let _asserted = assert_writable_target_with(assert_path, block, test_mode, &real_meta)?;
    let target = tool_path.to_string();
    check_media()?;
    system::run_opts(
        &[
            "sfdisk".into(),
            "--wipe".into(),
            "always".into(),
            "--wipe-partitions".into(),
            "always".into(),
            "--no-reread".into(),
            "--no-tell-kernel".into(),
            target.clone(),
        ],
        true,
        false,
        Some("label: dos\nstart=2048, type=c, bootable\n"),
        &[],
    )?;
    let out = capture(&["sfdisk".into(), "--json".into(), target.clone()])?;
    let table: Value = serde_json::from_str(&out)
        .map_err(|e| refuse(format!("sfdisk did not print JSON: {e}")))?;
    let table = &table["partitiontable"];
    let parts = table
        .get("partitions")
        .and_then(|p| p.as_array())
        .cloned()
        .unwrap_or_default();
    if parts.len() != 1 {
        return Err(refuse(format!(
            "expected one partition, sfdisk produced {}",
            parts.len()
        )));
    }
    let sector = table
        .get("sectorsize")
        .and_then(|s| s.as_u64())
        .unwrap_or(512);
    let start = parts[0].get("start").and_then(|s| s.as_u64()).unwrap_or(0);
    let psize = parts[0].get("size").and_then(|s| s.as_u64()).unwrap_or(0);
    let (mkfs_offset, offset) = vfat_offset_arg(start, sector)?;
    let length = psize * sector;
    // -I: the kernel still lists the old partitions (--no-tell-kernel), and
    // mkfs would refuse a disk with children. We already checked this target.
    check_media()?;
    system::run(
        &[
            "mkfs.vfat".into(),
            "-I".into(),
            "-F".into(),
            "32".into(),
            "-n".into(),
            "TUXUTIL".into(),
            format!("--offset={mkfs_offset}"),
            target.clone(),
            (length / 1024).to_string(),
        ],
        true,
        false,
    )?;
    Ok((offset, length))
}

fn image_spec(target: &str, offset: u64) -> String {
    format!("{target}@@{offset}")
}

pub fn copy_tree(
    src: &Path,
    target: &str,
    offset: u64,
    check_media: impl Fn() -> Result<(), CliErr>,
) -> Result<(), CliErr> {
    let mut entries: Vec<PathBuf> = std::fs::read_dir(src)
        .map_err(write_failed)?
        .map(|entry| entry.map(|e| e.path()))
        .collect::<std::io::Result<_>>()
        .map_err(write_failed)?;
    entries.sort();
    // -o: don't prompt when a name already exists. stdin is /dev/null so mtools
    // cannot fall back to an interactive question.
    let mut cmd = vec![
        "mcopy".into(),
        "-b".into(),
        "-s".into(),
        "-n".into(),
        "-o".into(),
        "-i".into(),
        image_spec(target, offset),
    ];
    cmd.extend(entries.iter().map(|p| p.to_string_lossy().into_owned()));
    cmd.push("::/".into());
    check_media()?;
    system::run_with(
        &cmd,
        true,
        false,
        system::Stdin::Null,
        &[("MTOOLS_SKIP_CHECK", "1")],
    )?;
    Ok(())
}

fn tree_size(files: &[PathBuf]) -> Result<u64, CliErr> {
    files
        .iter()
        .map(|f| f.metadata().map(|m| m.len()).map_err(write_failed))
        .sum()
}

pub fn verify_tree(src: &Path, target: &str, offset: u64, files: &[PathBuf]) -> Result<(), CliErr> {
    let spec = image_spec(target, offset);
    if files.is_empty() {
        return Err(refuse("ISO extract has no files".into()));
    }
    let total = tree_size(files)?.max(1);
    let mut done: u64 = 0;
    for path in files {
        let rel = path
            .strip_prefix(src)
            .unwrap_or(path)
            .to_string_lossy()
            .replace('\\', "/");
        // mtools reads [..] as a wildcard, and "[[]" as a plain "[".
        let name = format!("::/{}", rel.replace('[', "[[]"));
        let mut cmd = Command::new("mcopy");
        cmd.args(["-n", "-i", &spec, &name, "-"])
            .env("MTOOLS_SKIP_CHECK", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        system::reset_sigmask(&mut cmd);
        let mut child = system::spawn_tracked(&mut cmd).map_err(write_failed)?;
        let child_id = child.id();
        let mut digest = Sha256::new();
        let mut stdout = child.stdout.take().unwrap();
        let mut buf = vec![0u8; 1024 * 1024];
        loop {
            let n = read_up_to(&mut stdout, &mut buf).map_err(write_failed)?;
            if n == 0 {
                break;
            }
            digest.update(&buf[..n]);
        }
        let status = child.wait().map_err(write_failed)?;
        system::unregister_child(child_id);
        let mut stderr = child.stderr.take().unwrap();
        let mut err = String::new();
        let _ = stderr.read_to_string(&mut err);
        if !status.success() {
            return Err(refuse(format!("could not read back {rel}: {}", err.trim())));
        }
        let want = sha256_file(&path.to_string_lossy(), None, None)?;
        if hex_of(digest) != want {
            return Err(refuse(format!("verify failed for {rel}")));
        }
        done += path.metadata().map(|m| m.len()).unwrap_or(0);
        system::progress((80 + 20 * done / total) as i64, "verifying");
    }
    crate::outln!("flash: verified {} files", files.len());
    Ok(())
}

/// Case-insensitive lookup of a '/'-separated relative path under root.
pub fn find_named(root: &Path, relative: &str) -> Option<PathBuf> {
    let mut current = root.to_path_buf();
    for part in relative.split('/') {
        if !current.is_dir() {
            return None;
        }
        let mut found = None;
        if let Ok(rd) = std::fs::read_dir(&current) {
            for entry in rd.flatten() {
                if entry.file_name().to_string_lossy().to_lowercase() == part.to_lowercase() {
                    found = Some(entry.path());
                    break;
                }
            }
        }
        current = found?;
    }
    Some(current)
}

pub fn split_oversized_wims(tree: &Path) -> Result<Vec<PathBuf>, CliErr> {
    let Some(sources) = find_named(tree, "sources") else {
        return Err(refuse("Windows ISO has no sources directory".to_string()));
    };
    let wim = find_named(&sources, "install.wim");
    let wim_size = wim
        .as_ref()
        .filter(|w| w.is_file())
        .and_then(|w| w.metadata().ok())
        .map(|m| m.len());
    if wim_size.map(|s| s > FAT32_MAX_FILE).unwrap_or(false) {
        let wim = wim.unwrap();
        system::require_tools(&["wimlib-imagex"]).map_err(refuse)?;
        let dest = wim.parent().unwrap().join("install.swm");
        crate::outln!(
            "flash: splitting {} ({} bytes) into 4000 MiB SWM parts",
            wim.file_name().unwrap_or_default().to_string_lossy(),
            wim.metadata().map(|m| m.len()).unwrap_or(0)
        );
        system::run(
            &[
                "wimlib-imagex".into(),
                "split".into(),
                wim.to_string_lossy().into_owned(),
                dest.to_string_lossy().into_owned(),
                "4000".into(),
            ],
            true,
            false,
        )?;
        std::fs::remove_file(&wim).map_err(write_failed)?;
        let mut parts: Vec<PathBuf> = std::fs::read_dir(&sources)
            .map(|rd| {
                rd.flatten()
                    .map(|e| e.path())
                    .filter(|p| {
                        p.file_name()
                            .map(|n| {
                                let n = n.to_string_lossy().to_lowercase();
                                n.starts_with("install") && n.ends_with(".swm")
                            })
                            .unwrap_or(false)
                    })
                    .collect()
            })
            .unwrap_or_default();
        parts.sort();
        if parts.is_empty() {
            return Err(refuse(
                "wimlib-imagex split produced no .swm files".to_string(),
            ));
        }
        for part in &parts {
            let size = part.metadata().map(|m| m.len()).unwrap_or(0);
            if size > FAT32_MAX_FILE {
                return Err(refuse(format!(
                    "{} is still over the FAT32 limit",
                    part.file_name().unwrap_or_default().to_string_lossy()
                )));
            }
            crate::outln!(
                "flash: {} {} bytes",
                part.file_name().unwrap_or_default().to_string_lossy(),
                size
            );
        }
        system::run(
            &[
                "wimlib-imagex".into(),
                "info".into(),
                parts[0].to_string_lossy().into_owned(),
            ],
            true,
            false,
        )?;
    } else if let Some(esd) = find_named(&sources, "install.esd") {
        let size = esd.metadata().map(|m| m.len()).unwrap_or(0);
        if esd.is_file() && size > FAT32_MAX_FILE {
            return Err(refuse(format!(
                "{} is {size} bytes, over the FAT32 limit, and is not a split WIM",
                esd.file_name().unwrap_or_default().to_string_lossy()
            )));
        }
    }
    let files = tree_files(tree)?;
    for path in &files {
        if path.metadata().map_err(write_failed)?.len() > FAT32_MAX_FILE {
            return Err(refuse(format!(
                "{} is over the FAT32 4 GiB limit",
                path.display()
            )));
        }
    }
    Ok(files)
}

pub fn extract_iso(iso: &str, dest: &Path) -> Result<(), CliErr> {
    system::require_tools(&["7z"]).map_err(refuse)?;
    if dest.exists() {
        std::fs::remove_dir_all(dest).map_err(write_failed)?;
    }
    std::fs::create_dir_all(dest).map_err(write_failed)?;
    system::progress(5, "extracting ISO");
    system::run_with(
        &[
            "7z".into(),
            "x".into(),
            "-y".into(),
            format!("-o{}", dest.display()),
            iso.into(),
        ],
        true,
        false,
        system::Stdin::Null,
        &[],
    )?;
    Ok(())
}

/// 7z usually extracts the ISO root directly. Sometimes it adds one directory.
pub fn extracted_root(dest: &Path) -> PathBuf {
    if find_named(dest, "sources").is_some() || find_named(dest, "efi").is_some() {
        return dest.to_path_buf();
    }
    let dirs: Vec<PathBuf> = std::fs::read_dir(dest)
        .map(|rd| {
            rd.flatten()
                .map(|e| e.path())
                .filter(|p| p.is_dir())
                .collect()
        })
        .unwrap_or_default();
    if dirs.len() == 1
        && (find_named(&dirs[0], "sources").is_some() || find_named(&dirs[0], "efi").is_some())
    {
        return dirs[0].clone();
    }
    dest.to_path_buf()
}

pub fn write_windows(
    iso: &str,
    device: &str,
    confirm: &str,
    verify: bool,
    expect_id: Option<&str>,
) -> Result<(), CliErr> {
    system::require_tools(&["7z", "sfdisk", "mkfs.vfat", "mcopy", "wimlib-imagex"])
        .map_err(refuse)?;
    // Create AND publish the scratch dir under the same lock the reaper's
    // cleanup takes, refusing if cancellation already began: the reaper then
    // either sees the path and removes it, or no dir is created at all.
    let work = {
        let mut guard = SCRATCH_DIR
            .lock()
            .map_err(|_| CliErr::Msg("flash: scratch lock poisoned".to_string()))?;
        if system::shutdown_started() {
            return Err(CliErr::Msg("flash: cancelled".to_string()));
        }
        let w = make_scratch()?;
        *guard = Some(w.clone());
        w
    };
    let _scratch = ScratchGuard;
    let tree = work.join("extract");
    extract_iso(iso, &tree)?;
    let root = extracted_root(&tree);
    // 7z invents this for the El Torito image. It is not on the ISO's filesystem.
    let _ = std::fs::remove_dir_all(root.join("[BOOT]"));
    system::progress(30, "preparing install images");
    let files = split_oversized_wims(&root)?;
    // Extract can take a long time. Unmount and check again before touching the disk.
    let plan = prepare_for_write(iso, device, confirm, expect_id)?;
    let payload = tree_size(&files)?;
    // ponytail: 5% is a rough allowance for FAT tables and cluster slack.
    if payload as f64 > plan.size as f64 * 0.95 {
        return Err(refuse(format!(
            "files are {payload} bytes and the target is {} bytes",
            plan.size
        )));
    }
    {
        let held = HeldDevice::acquire(
            &plan.device,
            plan.block,
            plan.rdev,
            false,
            plan.id.as_deref(),
        )?; // FAT tools reopen via /proc/<pid>/fd/N
            // Every destructive tool runs through the held open: /proc/<pid>/fd/N
            // for a block device (a pathname could be re-resolved to a replacement
            // stick between check and write), the plain path for a test file.
        let tool_path = held.device_path().unwrap_or_else(|| plan.device.clone());
        held.check_rdev(plan.rdev)?;
        let check_media = || held.check_media(plan.id.as_deref());
        system::progress(45, "partitioning");
        let (offset, _length) = partition_and_format_on(
            &plan.device,
            &tool_path,
            plan.block,
            test_mode(),
            check_media,
        )?;
        system::progress(55, "copying files");
        copy_tree(&root, &tool_path, offset, check_media)?;
        // fsync/drop the held fd itself — no pathname reopen.
        if let Some(f) = held.file() {
            let fd = f.as_raw_fd();
            let sync = unsafe { libc::fsync(fd) };
            let sync_err = std::io::Error::last_os_error();
            drop_cache(fd);
            if sync != 0 {
                return Err(write_failed(sync_err));
            }
        }
        if verify {
            system::progress(80, "verifying");
            verify_tree(&root, &tool_path, offset, &files)?;
        }
    }
    if plan.block {
        // The lock is gone, so the kernel can now see the finished table.
        reread_partition_table(&plan.device);
    }
    system::progress(100, if verify { "verified" } else { "written" });
    Ok(())
}

// --- cancellation: the GUI closes stdin to stop a root-side flash ---

/// Set once the reaper has seen SIGTERM: the run is being cancelled and every
/// exit path must report 143, not a command's failure.
static CANCELLED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn cancelled() -> bool {
    CANCELLED.load(std::sync::atomic::Ordering::SeqCst)
}

/// SIGTERM (GUI cancel), SIGINT (Ctrl-C) and SIGHUP (terminal closed) all stop
/// the writer the same way, so each one cleans up the scratch dir.
fn stop_signals() -> libc::sigset_t {
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        for sig in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
            libc::sigaddset(&mut set, sig);
        }
        set
    }
}

fn block_sigterm() {
    let set = stop_signals();
    unsafe {
        libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut());
    }
}

/// Block SIGTERM everywhere and handle it on a dedicated thread. Python runs its
/// SIGTERM handler on the main thread, where SystemExit unwinds through the
/// finally blocks; a Rust signal handler cannot run cleanup safely, so the reaper
/// thread sigwaits for the signal and does the shutdown in normal thread context.
fn start_sigterm_reaper() {
    unsafe { libc::atexit(remove_scratch) };
    block_sigterm();
    std::thread::spawn(|| unsafe {
        let set = stop_signals();
        let mut sig = 0;
        libc::sigwait(&set, &mut sig);
        CANCELLED.store(true, std::sync::atomic::Ordering::SeqCst);
        // Refuse any further tool spawns FIRST, so a spawn racing this point is
        // either already registered below or never starts at all.
        system::begin_shutdown();
        // Signal ONLY the child tools this writer spawned, each through its
        // pidfd — never a process-group broadcast and never a bare PID, which
        // could reach an unrelated process that reused it. And never reap them:
        // each child's exit status belongs to the code that spawned it.
        system::signal_tracked_children(libc::SIGTERM);
        let deadline = std::time::Instant::now() + STOP_WAIT;
        while system::children_alive() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        // A tool that ignored SIGTERM must not keep writing after we exit and
        // drop the lock: escalate to SIGKILL and give it a moment to die.
        if system::children_alive() {
            system::signal_tracked_children(libc::SIGKILL);
            let kill_deadline = std::time::Instant::now() + Duration::from_secs(1);
            while system::children_alive() && std::time::Instant::now() < kill_deadline {
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        std::process::exit(143); // remove_scratch runs at exit
    });
}

/// Stop this process and its children when stdin closes. The GUI cancels this
/// way, as it can't signal a process running as root.
pub fn cancel_on_stdin_eof() {
    std::thread::spawn(|| {
        let mut stdin = std::io::stdin();
        let mut buf = [0u8; 4096];
        loop {
            match stdin.read(&mut buf) {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
        }
        // Not outln!: when the GUI died, stdout is gone too, and exiting on that would
        // leave the running tool writing to the stick with nobody left to stop it.
        let _ = writeln!(
            std::io::stdout(),
            "flash: cancelled; flash the stick again before using it."
        );
        // Repeated, as one that lands just before the reaper starts waiting
        // wouldn't wake it.
        loop {
            unsafe { libc::kill(libc::getpid(), libc::SIGTERM) };
            std::thread::sleep(Duration::from_millis(200));
        }
    });
}

pub fn cmd_write_root(args: &WriteArgs) -> Result<i32, CliErr> {
    // The root child repeats every safety check, so calling the writer
    // directly skips nothing.
    let plan = prepare(
        &args.iso,
        &args.device,
        &args.confirm,
        None,
        args.expect_id.as_deref(),
    )?;
    if system::dry_run() {
        crate::outln!("flash: dry-run; not unmounting or writing {}", plan.device);
        return Ok(0);
    }
    start_sigterm_reaper();
    // Opt-in only: stdin is /dev/null under cron or a script, and that must not abort the flash.
    if args.cancel_on_eof {
        cancel_on_stdin_eof();
    }
    let result: Result<(), CliErr> = (|| {
        let (mode, _files) = detect_mode(&plan.iso)?;
        if mode == "windows" {
            write_windows(
                &args.iso,
                &args.device,
                &args.confirm,
                !args.no_verify,
                plan.id.as_deref(),
            )
        } else {
            // Check, unmount, then check again immediately before the raw write.
            let plan =
                prepare_for_write(&args.iso, &args.device, &args.confirm, plan.id.as_deref())?;
            write_raw_with(
                &plan.iso,
                &plan.device,
                plan.block,
                !args.no_verify,
                test_mode(),
                plan.size,
                plan.rdev,
                plan.id.as_deref(),
            )?;
            if plan.block {
                // The lock is gone, so the kernel can now see the new layout.
                reread_partition_table(&plan.device);
            }
            Ok(())
        }
    })();
    if cancelled() {
        // The reaper owns exit(143) and the scratch cleanup; park here so this
        // thread cannot exit first and leak the scratch dir. CANCELLED is only
        // ever set by the reaper, which always exits the process.
        loop {
            std::thread::sleep(Duration::from_secs(60));
        }
    }
    result?;
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(text: &str) -> Value {
        serde_json::from_str(text).unwrap()
    }

    /// One internal disk holding / and /home, one USB stick, nothing else.
    fn fixture() -> (Value, Value, Value, &'static str) {
        let normal = v(r#"{"blockdevices":[
            {"name":"sda","path":"/dev/sda","type":"disk","size":"256060514304","tran":"sata","rm":false,"model":"Internal","serial":"S1","fstype":null,"mountpoints":[null],
             "children":[{"name":"sda1","path":"/dev/sda1","type":"part","size":"1073741824","fstype":"vfat","mountpoints":["/boot"]},
                         {"name":"sda2","path":"/dev/sda2","type":"part","size":"254985748480","fstype":"ext4","mountpoints":["/"]}]},
            {"name":"sdb","path":"/dev/sdb","type":"disk","size":"32017047552","tran":"usb","rm":true,"model":"Stick","serial":"S2","fstype":null,"mountpoints":[null],"children":[]}
        ]}"#);
        // lsblk -s: children are parents.
        let inverse = v(r#"{"blockdevices":[
            {"name":"sda","path":"/dev/sda","type":"disk","children":[]},
            {"name":"sda1","path":"/dev/sda1","type":"part","children":[{"name":"sda","path":"/dev/sda"}]},
            {"name":"sda2","path":"/dev/sda2","type":"part","children":[{"name":"sda","path":"/dev/sda"}]},
            {"name":"sdb","path":"/dev/sdb","type":"disk","children":[]}
        ]}"#);
        let findmnt = v(r#"{"filesystems":[
            {"target":"/","source":"/dev/sda2","fstype":"ext4","children":[]},
            {"target":"/boot","source":"/dev/sda1","fstype":"vfat","children":[]}
        ]}"#);
        (
            normal,
            inverse,
            findmnt,
            "Filename\t\t\t\tType\t\tSize\tUsed\tPriority\n",
        )
    }

    #[test]
    fn list_disks_marks_system_disk_unsafe_and_stick_safe() {
        let (normal, inverse, findmnt, swaps) = fixture();
        let rows = list_disks(&normal, &inverse, &findmnt, swaps, &[]);
        assert_eq!(rows.len(), 2);
        let sda = rows.iter().find(|r| r["path"] == "/dev/sda").unwrap();
        assert_eq!(sda["safe"], false);
        assert_eq!(sda["reason"], "holds /, /boot");
        assert_eq!(sda["id"], "256060514304:Internal:S1");
        assert_eq!(sda["removable"], false);
        let sdb = rows.iter().find(|r| r["path"] == "/dev/sdb").unwrap();
        assert_eq!(sdb["safe"], true);
        assert_eq!(sdb["reason"], "");
        assert_eq!(sdb["id"], "32017047552:Stick:S2");
        assert_eq!(sdb["transport"], "usb");
        assert_eq!(sdb["removable"], true);
        assert_eq!(sdb["size_bytes"], 32017047552i64);
    }

    #[test]
    fn usb_transport_without_rm_flag_is_still_removable() {
        let (normal, inverse, findmnt, swaps) = fixture();
        let mut doc = normal.clone();
        doc["blockdevices"][1]["rm"] = Value::Null;
        let rows = list_disks(&doc, &inverse, &findmnt, swaps, &[]);
        let sdb = rows.iter().find(|r| r["path"] == "/dev/sdb").unwrap();
        assert_eq!(sdb["safe"], true, "{}", sdb["reason"]);
    }

    #[test]
    fn non_removable_disk_is_unsafe_even_without_mounts() {
        let (normal, inverse, _, swaps) = fixture();
        let mut doc = normal.clone();
        doc["blockdevices"][0]["tran"] = Value::Null;
        // no mounts anywhere: the lsblk mountpoints of the parts count too, so wipe them
        doc["blockdevices"][0]["children"][0]["mountpoints"] = v(r#"[null]"#);
        doc["blockdevices"][0]["children"][1]["mountpoints"] = v(r#"[null]"#);
        let empty_findmnt = v(r#"{"filesystems":[]}"#);
        let rows = list_disks(&doc, &inverse, &empty_findmnt, swaps, &[]);
        let sda = rows.iter().find(|r| r["path"] == "/dev/sda").unwrap();
        assert_eq!(sda["safe"], false);
        assert_eq!(sda["reason"], "not removable (transport unknown)");
    }

    #[test]
    fn swap_on_a_disk_blocks_it() {
        let (normal, inverse, _, _) = fixture();
        let empty = v(r#"{"filesystems":[]}"#);
        let swaps = "Filename\t\t\t\tType\t\tSize\tUsed\tPriority\n/dev/sdb\t\t\t\tpartition\t1024\t0\t-2\n";
        let rows = list_disks(&normal, &inverse, &empty, swaps, &[]);
        let sdb = rows.iter().find(|r| r["path"] == "/dev/sdb").unwrap();
        assert_eq!(sdb["safe"], false);
        assert_eq!(sdb["reason"], "holds swap");
    }

    #[test]
    fn zram_writeback_store_blocks_its_disk() {
        let (normal, inverse, _, swaps) = fixture();
        let empty = v(r#"{"filesystems":[]}"#);
        // wipe the lsblk mountpoints of sda's children so only zram marks it
        let mut doc = normal.clone();
        doc["blockdevices"][0]["children"][0]["mountpoints"] = v(r#"[null]"#);
        doc["blockdevices"][0]["children"][1]["mountpoints"] = v(r#"[null]"#);
        let rows = list_disks(&doc, &inverse, &empty, swaps, &["/dev/sda".to_string()]);
        let sda = rows.iter().find(|r| r["path"] == "/dev/sda").unwrap();
        assert_eq!(sda["safe"], false);
        assert_eq!(sda["reason"], "holds zram writeback");
        // an unreadable store blocks every disk
        let rows = list_disks(
            &doc,
            &inverse,
            &empty,
            swaps,
            &[UNREADABLE_ZRAM.to_string()],
        );
        assert!(rows.iter().all(|r| !r["safe"].as_bool().unwrap()));
    }

    #[test]
    fn unplaceable_mount_blocks_every_disk() {
        let (normal, inverse, _, swaps) = fixture();
        let findmnt =
            v(r#"{"filesystems":[{"target":"/weird","source":"/dev/root","fstype":"ext4"}]}"#);
        let rows = list_disks(&normal, &inverse, &findmnt, swaps, &[]);
        assert!(
            rows.iter().all(|r| !r["safe"].as_bool().unwrap()),
            "{rows:?}"
        );
    }

    #[test]
    fn data_mount_on_the_stick_does_not_block_it() {
        let (mut normal, inverse, _, swaps) = fixture();
        normal["blockdevices"][1]["mountpoints"] = v(r#"["/run/media/user/STICK"]"#);
        normal["blockdevices"][1]["fstype"] = v(r#""exfat""#);
        let findmnt = v(
            r#"{"filesystems":[{"target":"/run/media/user/STICK","source":"/dev/sdb","fstype":"exfat"}]}"#,
        );
        let rows = list_disks(&normal, &inverse, &findmnt, swaps, &[]);
        let sdb = rows.iter().find(|r| r["path"] == "/dev/sdb").unwrap();
        assert_eq!(sdb["safe"], true, "{}", sdb["reason"]);
        // Safe, but listed as mounted so the GUI warns and never pre-selects it.
        assert_eq!(sdb["mounted"], v(r#"["/run/media/user/STICK"]"#));
    }

    #[test]
    fn diskseq_tells_a_swapped_card_apart() {
        // Same reader, same size: only the kernel's diskseq changes when the card is swapped.
        let dir = std::env::temp_dir().join(format!("tuxutil-diskseq-{}", std::process::id()));
        let root = dir.to_str().unwrap();
        let doc = || {
            v(
                r#"{"blockdevices":[{"name":"sdb","path":"/dev/sdb","type":"disk","size":8,"model":"Reader","children":[{"name":"sdb1","path":"/dev/sdb1","type":"part"}]}]}"#,
            )
        };
        let id_with = |seq: Option<&str>| {
            if let Some(seq) = seq {
                std::fs::create_dir_all(dir.join("sdb")).unwrap();
                std::fs::write(dir.join("sdb/diskseq"), seq).unwrap();
            }
            let mut d = doc();
            add_diskseq(&mut d, root).unwrap();
            assert!(d["blockdevices"][0]["children"][0].get("diskseq").is_none());
            disk_id(&d["blockdevices"][0])
        };
        // A missing diskseq file (old kernel) is left out of the id.
        assert_eq!(id_with(None), "8:Reader:");
        assert_eq!(id_with(Some("17\n")), "8:Reader::17");
        assert_eq!(id_with(Some("18\n")), "8:Reader::18");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn disk_id_escapes_colons_and_percents() {
        let node = v(r#"{"size":"1000","model":"Mo:del%1","serial":"S:2"}"#);
        assert_eq!(disk_id(&node), "1000:Mo%3Adel%251:S%3A2");
    }

    #[test]
    fn parse_swaps_returns_devices_and_swapfiles() {
        let text = "Filename\t\t\t\tType\t\tSize\tUsed\tPriority\n/dev/zram0\t\t\t\tswap\t100\t0\t-1\n/mnt/stick/swapfile\t\t\t\tfile\t1\t0\t-2\n";
        assert_eq!(parse_swaps(text), vec!["/dev/zram0", "/mnt/stick/swapfile"]);
    }

    #[test]
    fn parse_swaps_decodes_the_kernels_octal_escapes() {
        // seq_escape writes a space in the path as \040, so the field has no
        // literal whitespace and still splits as one token.
        let text = "Filename\t\t\t\tType\t\tSize\tUsed\tPriority\n/run/media/u/My\\040Stick/swapfile\t\t\t\tfile\t1024\t0\t-2\n";
        assert_eq!(parse_swaps(text), vec!["/run/media/u/My Stick/swapfile"]);
    }

    #[test]
    fn decode_proc_escapes_decodes_space_tab_newline_and_backslash() {
        assert_eq!(
            decode_proc_escapes("/a\\040b\\011c\\012d\\134e"),
            "/a b\tc\nd\\e"
        );
        assert_eq!(decode_proc_escapes("/plain/path"), "/plain/path");
        // A backslash that is not an octal escape stays literal.
        assert_eq!(decode_proc_escapes("/a\\b"), "/a\\b");
        assert_eq!(decode_proc_escapes("\\1340"), "\\0");
    }

    #[test]
    fn collect_backing_devs_keeps_the_marker_on_entry_error() {
        let entries = vec![
            ("zram0".to_string(), Ok("/dev/sda\n".to_string())),
            ("zram1".to_string(), Ok("none\n".to_string())),
            (
                "zram2".to_string(),
                Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    "denied",
                )),
            ),
            ("sda".to_string(), Ok("/dev/sda\n".to_string())),
        ];
        let mut got = collect_backing_devs(true, entries);
        got.sort();
        // one marker for the entry error, one for zram2's unreadable backing_dev
        assert_eq!(got, vec!["/dev/sda", UNREADABLE_ZRAM, UNREADABLE_ZRAM]);
        let got = collect_backing_devs(
            false,
            vec![("zram0".to_string(), Ok("/dev/sda\n".to_string()))],
        );
        assert_eq!(got, vec!["/dev/sda"]);
    }

    #[test]
    fn mount_covers_matches_the_target_and_its_children_only() {
        assert!(mount_covers("/", "/anything"));
        assert!(mount_covers("/mnt/stick", "/mnt/stick"));
        assert!(mount_covers("/mnt/stick", "/mnt/stick/swapfile"));
        assert!(!mount_covers("/mnt/stick", "/mnt/sticker"));
        assert!(!mount_covers("/mnt/stick", "/mnt"));
        assert!(!mount_covers("", "/mnt"));
    }

    #[test]
    fn swapfile_device_picks_the_deepest_covering_mount() {
        let doc = v(r#"{"filesystems":[
            {"target":"/","source":"/dev/sda2","fstype":"ext4"},
            {"target":"/mnt","source":"/dev/sdb1","fstype":"ext4"},
            {"target":"/mnt/stick","source":"tmpfs","fstype":"tmpfs"}
        ]}"#);
        // /mnt/stick is a tmpfs stacked on /dev/sdb1: the file lives on the tmpfs.
        assert!(matches!(
            swapfile_device("/mnt/stick/swap", &doc),
            SwapfileDevice::NonDevice
        ));
        assert!(
            matches!(swapfile_device("/mnt/other/swap", &doc), SwapfileDevice::Device(d) if d == "/dev/sdb1")
        );
        assert!(
            matches!(swapfile_device("/nowhere/swap", &doc), SwapfileDevice::Device(d) if d == "/dev/sda2")
        );
        let empty = v(r#"{"filesystems":[]}"#);
        assert!(matches!(
            swapfile_device("/mnt/stick/swap", &empty),
            SwapfileDevice::Unknown
        ));
    }

    #[test]
    fn active_swapfile_blocks_the_disk_holding_its_mount() {
        let (normal, mut inverse, _, _) = fixture();
        inverse["blockdevices"]
            .as_array_mut()
            .unwrap()
            .push(v(
                r#"{"name":"sdb1","path":"/dev/sdb1","type":"part","children":[{"name":"sdb","path":"/dev/sdb"}]}"#,
            ));
        let findmnt = v(r#"{"filesystems":[
            {"target":"/","source":"/dev/sda2","fstype":"ext4"},
            {"target":"/boot","source":"/dev/sda1","fstype":"vfat"},
            {"target":"/mnt/stick","source":"/dev/sdb1","fstype":"ext4"}
        ]}"#);
        let swaps = "Filename\t\t\t\tType\t\tSize\tUsed\tPriority\n/mnt/stick/swapfile\t\t\t\tfile\t1024\t0\t-2\n";
        let rows = list_disks(&normal, &inverse, &findmnt, swaps, &[]);
        let sdb = rows.iter().find(|r| r["path"] == "/dev/sdb").unwrap();
        assert_eq!(sdb["safe"], false);
        assert_eq!(sdb["reason"], "holds swap");
        // the swapfile must not leak onto the disk holding /
        let sda = rows.iter().find(|r| r["path"] == "/dev/sda").unwrap();
        assert_eq!(sda["reason"], "holds /, /boot");
    }

    #[test]
    fn swapfile_under_a_mount_path_with_a_space_blocks_the_right_disk() {
        // /proc/swaps escapes the space in the mount path as \040; without
        // decoding, the swapfile matches no mount and the stick shows safe.
        let (normal, mut inverse, _, _) = fixture();
        inverse["blockdevices"]
            .as_array_mut()
            .unwrap()
            .push(v(
                r#"{"name":"sdb1","path":"/dev/sdb1","type":"part","children":[{"name":"sdb","path":"/dev/sdb"}]}"#,
            ));
        let findmnt = v(r#"{"filesystems":[
            {"target":"/","source":"/dev/sda2","fstype":"ext4"},
            {"target":"/boot","source":"/dev/sda1","fstype":"vfat"},
            {"target":"/run/media/u/My Stick","source":"/dev/sdb1","fstype":"exfat"}
        ]}"#);
        let swaps = "Filename\t\t\t\tType\t\tSize\tUsed\tPriority\n/run/media/u/My\\040Stick/swapfile\t\t\t\tfile\t1024\t0\t-2\n";
        let rows = list_disks(&normal, &inverse, &findmnt, swaps, &[]);
        let sdb = rows.iter().find(|r| r["path"] == "/dev/sdb").unwrap();
        assert_eq!(sdb["safe"], false, "the stick holds the swapfile");
        assert_eq!(sdb["reason"], "holds swap");
        // the swapfile must not leak onto the disk holding /
        let sda = rows.iter().find(|r| r["path"] == "/dev/sda").unwrap();
        assert_eq!(sda["reason"], "holds /, /boot");
    }

    #[test]
    fn unresolvable_swapfile_blocks_every_disk() {
        let (normal, inverse, _, _) = fixture();
        let empty = v(r#"{"filesystems":[]}"#);
        let swaps = "Filename\t\t\t\tType\t\tSize\tUsed\tPriority\n/nowhere/swapfile\t\t\t\tfile\t1024\t0\t-2\n";
        let rows = list_disks(&normal, &inverse, &empty, swaps, &[]);
        assert!(rows.iter().all(|r| !r["safe"].as_bool().unwrap()));
        let sdb = rows.iter().find(|r| r["path"] == "/dev/sdb").unwrap();
        assert_eq!(sdb["reason"], "holds swap");
    }

    #[test]
    fn swapfile_on_a_non_device_mount_blocks_no_disk() {
        let (normal, inverse, _, _) = fixture();
        let findmnt = v(r#"{"filesystems":[
            {"target":"/","source":"/dev/sda2","fstype":"ext4"},
            {"target":"/boot","source":"/dev/sda1","fstype":"vfat"},
            {"target":"/tmp","source":"tmpfs","fstype":"tmpfs"}
        ]}"#);
        let swaps = "Filename\t\t\t\tType\t\tSize\tUsed\tPriority\n/tmp/swapfile\t\t\t\tfile\t1024\t0\t-2\n";
        let rows = list_disks(&normal, &inverse, &findmnt, swaps, &[]);
        let sdb = rows.iter().find(|r| r["path"] == "/dev/sdb").unwrap();
        assert_eq!(sdb["safe"], true, "{}", sdb["reason"]);
    }

    #[test]
    fn device_from_source_strips_btrfs_subvol() {
        assert_eq!(
            device_from_source(&v(r#""/dev/nvme0n1p2[/@home]""#)),
            Some("/dev/nvme0n1p2".into())
        );
        assert_eq!(device_from_source(&v(r#""tmpfs""#)), None);
        assert_eq!(device_from_source(&Value::Null), None);
    }

    #[test]
    fn zram_backing_devs_reads_a_fixture_sysfs() {
        let dir = std::env::temp_dir().join(format!("tuxutil-zram-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("zram0")).unwrap();
        std::fs::create_dir_all(dir.join("sda")).unwrap();
        std::fs::write(dir.join("zram0/backing_dev"), "/dev/sda\n").unwrap();
        std::fs::create_dir_all(dir.join("zram1")).unwrap();
        std::fs::write(dir.join("zram1/backing_dev"), "none\n").unwrap();
        // a kernel without zram writeback has no backing_dev file at all
        std::fs::create_dir_all(dir.join("zram2")).unwrap();
        let mut got = zram_backing_devs(dir.to_str().unwrap());
        got.sort();
        assert_eq!(got, vec!["/dev/sda"]);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(zram_backing_devs(dir.to_str().unwrap()).is_empty());
    }
}

#[cfg(test)]
mod write_tests {
    use super::*;

    fn v(text: &str) -> Value {
        serde_json::from_str(text).unwrap()
    }

    fn snap(findmnt: &str) -> Snapshot {
        let normal = v(r#"{"blockdevices":[
            {"name":"sdb","path":"/dev/sdb","type":"disk","size":"32017047552","tran":"usb","rm":true,"model":"Stick","serial":"S2","fstype":null,"mountpoints":[null],"children":[]}
        ]}"#);
        let inverse = normal.clone();
        (normal, inverse, v(findmnt), String::new(), Vec::new())
    }

    #[test]
    fn reason_for_reports_known_verdicts() {
        let s = snap(r#"{"filesystems":[]}"#);
        assert_eq!(reason_for("/dev/sdb", &s, None), "");
        assert_eq!(reason_for("/dev/sdb1", &s, None), "not a known disk");
        // a partition node is not a whole disk (both lsblk docs carry the type)
        let mut s3 = snap(r#"{"filesystems":[]}"#);
        s3.0["blockdevices"][0]["type"] = v(r#""part""#);
        s3.1["blockdevices"][0]["type"] = v(r#""part""#);
        assert_eq!(reason_for("/dev/sdb", &s3, None), "not a whole disk");
    }

    #[test]
    fn reason_for_catches_iso_living_on_the_target() {
        // the stick is mounted at /run/media/STICK and the ISO sits on it
        let s = snap(
            r#"{"filesystems":[{"target":"/run/media/STICK","source":"/dev/sdb","fstype":"exfat"}]}"#,
        );
        assert_eq!(
            reason_for("/dev/sdb", &s, Some("/run/media/STICK/iso/linux.iso")),
            "ISO file resides on the target disk"
        );
        // but a data mount alone does not make the disk unsafe
        assert_eq!(reason_for("/dev/sdb", &s, None), "");
    }

    #[test]
    fn require_confirm_needs_an_exact_match() {
        assert!(require_confirm("/dev/sdb", "/dev/sdb").is_ok());
        let err = require_confirm("/dev/sdb", "/dev/sdb ").unwrap_err();
        match err {
            CliErr::Msg(m) => assert!(
                m.contains("--confirm '/dev/sdb ' does not exactly match the device '/dev/sdb'"),
                "{m}"
            ),
            _ => panic!(),
        }
    }

    #[test]
    fn disks_holding_path_picks_the_longest_matching_target() {
        let s = snap(
            r#"{"filesystems":[
            {"target":"/run/media","source":"/dev/sdb","fstype":"exfat"},
            {"target":"/run/media/STICK","source":"/dev/sdb","fstype":"exfat"}
        ]}"#,
        );
        let (devices, parents) = build_topology(&s.0, &s.1);
        assert_eq!(
            disks_holding_path("/run/media/STICK/iso.iso", &devices, &parents, &s.2),
            vec!["/dev/sdb"]
        );
        assert!(disks_holding_path("/etc/passwd", &devices, &parents, &s.2).is_empty());
    }

    #[test]
    fn is_under_dev_and_work() {
        assert!(is_under_dev("/dev"));
        assert!(is_under_dev("/dev/sda"));
        assert!(!is_under_dev("/tmp/x"));
        assert!(is_under_work("/tmp/foo/.work/stick.img"));
        assert!(!is_under_work("/tmp/foo/stick.img"));
    }

    #[test]
    fn root_argv_targets_the_hidden_write_command() {
        let args = WriteArgs {
            iso: "/tmp/x.iso".into(),
            device: "/dev/sdb".into(),
            confirm: "/dev/sdb".into(),
            no_verify: true,
            cancel_on_eof: false,
            expect_id: None,
        };
        let argv = match root_argv(&args, Some("32017047552:Stick:S2".into())) {
            Ok(argv) => argv,
            Err(CliErr::Msg(m)) => panic!("root_argv: {m}"),
            Err(CliErr::Run(e)) => panic!("root_argv: {e:?}"),
        };
        assert_eq!(
            &argv[1..],
            [
                "flash",
                "_write",
                "/tmp/x.iso",
                "/dev/sdb",
                "--confirm",
                "/dev/sdb",
                "--no-verify",
                "--expect-id",
                "32017047552:Stick:S2"
            ]
        );
    }

    // --- the block-device branch of prepare(): fake stat, fixture snapshot ---

    /// A stat stand-in that reports any /dev path as a block device and defers
    /// to the real fs for everything else (the ISO). No /dev file is read.
    fn fake_block_meta(path: &str) -> std::io::Result<DeviceMeta> {
        if path.starts_with("/dev/") {
            Ok(DeviceMeta {
                block: true,
                file: false,
                len: 0,
                rdev: 0,
            })
        } else {
            real_meta(path)
        }
    }

    const TEST_DISK: &str = "/dev/tuxutiltest0"; // cannot exist on a real host

    /// A snapshot whose only whole disk is the stick at TEST_DISK.
    fn block_snap(findmnt: &str, swaps: &str) -> Snapshot {
        let normal = v(r#"{"blockdevices":[
            {"name":"tuxutiltest0","path":"/dev/tuxutiltest0","type":"disk","size":"32017047552","tran":"usb","rm":true,"model":"Stick","serial":"S2","fstype":null,"mountpoints":[null],
             "children":[{"name":"tuxutiltest0p1","path":"/dev/tuxutiltest0p1","type":"part","size":"32017000000","fstype":null,"mountpoints":[null]}]}
        ]}"#);
        let inverse = v(r#"{"blockdevices":[
            {"name":"tuxutiltest0","path":"/dev/tuxutiltest0","type":"disk","children":[]},
            {"name":"tuxutiltest0p1","path":"/dev/tuxutiltest0p1","type":"part","children":[{"name":"tuxutiltest0","path":"/dev/tuxutiltest0"}]}
        ]}"#);
        (normal, inverse, v(findmnt), swaps.to_string(), Vec::new())
    }

    fn temp_iso() -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "tuxutil-prepare-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::write(&path, vec![0u8; 100]).unwrap();
        path
    }

    fn err_msg(result: Result<Plan, CliErr>) -> String {
        match result {
            Err(CliErr::Msg(m)) => m,
            Err(CliErr::Run(e)) => format!("run error: {e:?}"),
            Ok(_) => panic!("expected a refusal"),
        }
    }

    fn plan_of(result: Result<Plan, CliErr>) -> Plan {
        match result {
            Ok(p) => p,
            Err(CliErr::Msg(m)) => panic!("unexpected refusal: {m}"),
            Err(CliErr::Run(e)) => panic!("unexpected run error: {e:?}"),
        }
    }

    #[test]
    fn prepare_refuses_a_block_disk_that_holds_a_swapfile_under_a_spaced_mount() {
        // Never test mode here: the block branch is what is under test.
        std::env::remove_var(TEST_ENV);
        let iso = temp_iso();
        // The swapfile sits under a mount path with a space; /proc/swaps
        // escapes it as \040, which parse_swaps now decodes.
        let findmnt = r#"{"filesystems":[
            {"target":"/run/media/u/My Stick","source":"/dev/tuxutiltest0p1","fstype":"exfat"}
        ]}"#;
        let swaps = "Filename\t\t\t\tType\t\tSize\tUsed\tPriority\n/run/media/u/My\\040Stick/swapfile\t\t\t\tfile\t1024\t0\t-2\n";
        let snap = block_snap(findmnt, swaps);
        let err = err_msg(prepare_with(
            iso.to_str().unwrap(),
            TEST_DISK,
            TEST_DISK,
            Some(snap),
            None,
            false,
            &fake_block_meta,
        ));
        assert!(
            err.contains(&format!("refusing: {TEST_DISK}: holds swap")),
            "{err}"
        );
        let _ = std::fs::remove_file(&iso);
    }

    #[test]
    fn prepare_refuses_a_disk_that_stores_zram_pages() {
        std::env::remove_var(TEST_ENV);
        let iso = temp_iso();
        // No mount and no swap entry names the disk; only zram's backing_dev does.
        let mut snap = block_snap(r#"{"filesystems":[]}"#, "");
        snap.4 = vec!["/dev/tuxutiltest0p1".into()];
        let err = err_msg(prepare_with(
            iso.to_str().unwrap(),
            TEST_DISK,
            TEST_DISK,
            Some(snap),
            None,
            false,
            &fake_block_meta,
        ));
        assert!(
            err.contains(&format!("refusing: {TEST_DISK}: holds zram writeback")),
            "{err}"
        );
        let _ = std::fs::remove_file(&iso);
    }

    #[test]
    fn the_root_side_gets_the_id_of_the_checked_disk() {
        let iso = temp_iso();
        let args = WriteArgs {
            iso: iso.to_str().unwrap().into(),
            device: TEST_DISK.into(),
            confirm: TEST_DISK.into(),
            no_verify: false,
            cancel_on_eof: false,
            expect_id: None,
        };
        let snap = block_snap(r#"{"filesystems":[]}"#, "");
        let argv = checked_root_argv(&args, Some(snap), &fake_block_meta).unwrap();
        assert_eq!(
            argv[argv.len() - 2..],
            ["--expect-id", "32017047552:Stick:S2"]
        );
        let _ = std::fs::remove_file(&iso);
    }

    #[test]
    fn the_same_stick_is_recognised_without_its_serial() {
        // Homebrew's lsblk, first in the user's PATH, can't read serials. Root's can.
        assert!(same_disk("8:Ultra Fit:S1:7", "8:Ultra::7"));
        assert!(!same_disk("8:Ultra:S1:8", "8:Ultra:S1:7"));
        // An id saved before a reboot: the kernel's numbers start again.
        assert!(!same_disk("8:Ultra:S2:7", "8:Ultra:S1:7"));
        assert!(!same_disk("9:Ultra:S1:7", "8:Ultra:S1:7"));
        // Without the kernel's number, everything has to match.
        assert!(same_disk("8:Ultra:S1", "8:Ultra:S1"));
        assert!(!same_disk("8:Ultra:S1", "8:Ultra:"));
        assert!(!same_disk("8:Ultra:S1:7", "8:Ultra:S1"));
        assert!(!same_disk("8:Ultra:7", "8:Other:7"));
    }

    #[test]
    fn prepare_refuses_a_stick_swapped_onto_the_same_path() {
        std::env::remove_var(TEST_ENV);
        let iso = temp_iso();
        let empty_swaps = "Filename\t\t\t\tType\t\tSize\tUsed\tPriority\n";
        let findmnt = r#"{"filesystems":[]}"#;
        // The picked id belongs to a different stick now on the same path.
        let err = err_msg(prepare_with(
            iso.to_str().unwrap(),
            TEST_DISK,
            TEST_DISK,
            Some(block_snap(findmnt, empty_swaps)),
            Some("32017047552:Other:X"),
            false,
            &fake_block_meta,
        ));
        assert!(err.contains("no longer the disk you picked"), "{err}");
        // The matching id passes and yields a block plan of the lsblk size.
        let plan = plan_of(prepare_with(
            iso.to_str().unwrap(),
            TEST_DISK,
            TEST_DISK,
            Some(block_snap(findmnt, empty_swaps)),
            Some("32017047552:Stick:S2"),
            false,
            &fake_block_meta,
        ));
        assert!(plan.block);
        assert_eq!(plan.size, 32017047552);
        assert_eq!(plan.device, TEST_DISK);
        // Without --expect-id the same disk is allowed too.
        let plan = plan_of(prepare_with(
            iso.to_str().unwrap(),
            TEST_DISK,
            TEST_DISK,
            Some(block_snap(findmnt, empty_swaps)),
            None,
            false,
            &fake_block_meta,
        ));
        assert!(plan.block);
        let _ = std::fs::remove_file(&iso);
    }
}

#[cfg(test)]
const TEST_ID: &str = "8589934592:Stick:S2";

#[cfg(test)]
mod writer_tests {
    use super::*;

    fn v(text: &str) -> Value {
        serde_json::from_str(text).unwrap()
    }

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "tuxutil-flashw-{}-{}-{}",
                tag,
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            TempDir(dir)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    // --- mode detection ---

    #[test]
    fn mode_prefers_hybrid_raw() {
        assert_eq!(mode_from_flags(true, true), "raw");
        assert_eq!(mode_from_flags(true, false), "raw");
        assert_eq!(mode_from_flags(false, true), "windows");
        assert_eq!(mode_from_flags(false, false), "raw");
    }

    #[test]
    fn hybrid_summaries_match_xorriso_output() {
        // Summaries are xorriso's real output for the ISO named.
        for (text, want) in [
            (
                "System area summary: MBR isohybrid cyl-align-off GPT\n",
                true,
            ), // Arch
            (
                "System area summary: MBR protective-msdos-label grub2-mbr cyl-align-off GPT\n",
                true,
            ), // Ubuntu
            ("System area summary: MBR grub2-mbr cyl-align-off\n", true), // Manjaro
            ("xorriso : NOTE : No System Area was loaded\n", false),      // Windows 11, Tails
        ] {
            assert_eq!(
                hybrid_boot_from_output(0, text, "x.iso").unwrap(),
                want,
                "{text}"
            );
        }
        // word boundaries: "MBRS" is not an MBR summary
        assert!(!hybrid_summary_line_has_boot(
            "System area summary: MBRS GPTX\n"
        ));
        // a failed xorriso that still explains itself is not a refusal
        assert!(!hybrid_boot_from_output(1, "No System Area was loaded\n", "x.iso").unwrap());
        let err = hybrid_boot_from_output(2, "some other failure\n", "x.iso").unwrap_err();
        match err {
            CliErr::Msg(m) => assert!(m.contains("xorriso could not inspect x.iso"), "{m}"),
            _ => panic!(),
        }
    }

    #[test]
    fn parse_7z_slt_splits_records_on_blank_lines() {
        let text = "Path = a.txt\nSize = 10\nFolder = -\n\nPath = dir/b.txt\nSize = 20\n\n";
        let records = parse_7z_slt(text);
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].get("Path").unwrap(), "a.txt");
        assert_eq!(records[1].get("Size").unwrap(), "20");
        assert!(parse_7z_slt("").is_empty());
        // a trailing record without a blank line still counts
        assert_eq!(parse_7z_slt("Path = x\n").len(), 1);
    }

    #[test]
    fn windows_install_names_and_sizes() {
        let records = parse_7z_slt(
            "Path = README.TXT\nSize = 10\n\n\
             Path = sources\\install.wim\nSize = 8158846937\n\n\
             Path = sources/boot.wim\nSize = 100\n\n\
             Path = ./sources/install.swm\nSize = 20\nFolder = -\n\n",
        );
        let found = windows_install_files(&records);
        assert_eq!(
            found.iter().map(|(p, _)| p.as_str()).collect::<Vec<_>>(),
            ["sources/install.wim", "sources/install.swm"]
        );
        assert!(found[0].1 > FAT32_MAX_FILE);
        // a folder record is skipped even if its path looks like an install file
        let records = parse_7z_slt("Path = sources/install.wim\nFolder = +\nSize = 5\n\n");
        assert!(windows_install_files(&records).is_empty());
    }

    // --- FAT path helpers ---

    #[test]
    fn vfat_offset_stays_in_logical_sectors_on_a_4k_disk() {
        // mkfs.vfat --offset uses the disk's logical sectors, same as sfdisk
        // start. On a 4096-byte disk, start 2048 is 8 MiB. Telling mkfs 16384
        // would format 64 MiB in, 56 MiB past the partition, while mtools
        // copies at 8 MiB.
        assert_eq!(vfat_offset_arg(2048, 512).unwrap(), (2048, 2048 * 512));
        assert_eq!(vfat_offset_arg(2048, 4096).unwrap(), (2048, 2048 * 4096));
        assert!(vfat_offset_arg(2048, 513).is_err());
        assert!(vfat_offset_arg(2048, 0).is_err());
    }

    #[test]
    fn image_spec_is_target_at_byte_offset() {
        assert_eq!(image_spec("/dev/sdb", 1048576), "/dev/sdb@@1048576");
    }

    #[test]
    fn find_named_matches_case_insensitively() {
        let tmp = TempDir::new("findnamed");
        std::fs::create_dir_all(tmp.path().join("Sources")).unwrap();
        std::fs::write(tmp.path().join("Sources/install.wim"), b"w").unwrap();
        assert_eq!(
            find_named(tmp.path(), "sources/install.wim"),
            Some(tmp.path().join("Sources/install.wim"))
        );
        assert_eq!(
            find_named(tmp.path(), "SOURCES/INSTALL.WIM").unwrap(),
            tmp.path().join("Sources/install.wim")
        );
        assert!(find_named(tmp.path(), "sources/boot.wim").is_none());
        assert!(find_named(tmp.path(), "nope/x").is_none());
    }

    #[test]
    fn empty_extract_is_refused_before_copy() {
        let tmp = TempDir::new("empty-extract");
        std::fs::create_dir(tmp.path().join("sources")).unwrap();
        assert!(tree_files(&tmp.path().join("missing")).is_err());
        assert!(split_oversized_wims(tmp.path()).is_err());
    }

    #[test]
    fn split_oversized_wims_refusals() {
        let tmp = TempDir::new("splitwim");
        // no sources directory
        let err = split_oversized_wims(tmp.path()).unwrap_err();
        match err {
            CliErr::Msg(m) => assert!(m.contains("no sources directory"), "{m}"),
            _ => panic!(),
        }
        // an oversized esd is refused because it is not a split wim (sparse: no real 4 GiB)
        let tree = tmp.path().join("esd");
        std::fs::create_dir_all(tree.join("sources")).unwrap();
        let esd = tree.join("sources/install.esd");
        let f = std::fs::File::create(&esd).unwrap();
        f.set_len(FAT32_MAX_FILE + 1).unwrap();
        drop(f);
        let err = split_oversized_wims(&tree).unwrap_err();
        match err {
            CliErr::Msg(m) => assert!(m.contains("not a split WIM"), "{m}"),
            _ => panic!(),
        }
        // any other file over the FAT32 limit is refused
        let tree = tmp.path().join("bigfile");
        std::fs::create_dir_all(tree.join("sources")).unwrap();
        std::fs::write(tree.join("sources/install.wim"), b"w").unwrap();
        let big = tree.join("bigfile.bin");
        let f = std::fs::File::create(&big).unwrap();
        f.set_len(FAT32_MAX_FILE + 1).unwrap();
        drop(f);
        let err = split_oversized_wims(&tree).unwrap_err();
        match err {
            CliErr::Msg(m) => assert!(m.contains("over the FAT32 4 GiB limit"), "{m}"),
            _ => panic!(),
        }
        // a small install image is left alone (no wimlib needed)
        let tree = tmp.path().join("small");
        std::fs::create_dir_all(tree.join("Sources")).unwrap();
        let wim = tree.join("Sources/install.wim");
        std::fs::write(&wim, b"w").unwrap();
        split_oversized_wims(&tree).unwrap();
        assert!(wim.is_file());
    }

    // --- sha256 ---

    #[test]
    fn sha256_reader_hashes_everything_and_reports_progress() {
        let data: Vec<u8> = (0..1000u32).map(|i| (i % 251) as u8).collect();
        let mut cursor = std::io::Cursor::new(data.clone());
        let mut seen = Vec::new();
        let got = sha256_reader(
            &mut cursor,
            Some(data.len() as u64),
            Some(&mut |d| seen.push(d)),
            "data.bin",
        )
        .unwrap();
        let mut expect = Sha256::new();
        expect.update(&data);
        assert_eq!(got, hex_of(expect));
        assert_eq!(seen, vec![data.len() as u64]);
    }

    #[test]
    fn sha256_reader_refuses_a_short_read() {
        let mut cursor = std::io::Cursor::new(vec![b'x'; 100]);
        let err = sha256_reader(&mut cursor, Some(101), None, "data.bin").unwrap_err();
        match err {
            CliErr::Msg(m) => assert!(
                m.contains("short read of data.bin: got 100 of 101 bytes"),
                "{m}"
            ),
            _ => panic!(),
        }
    }

    #[test]
    fn sha256_file_hashes_a_real_file() {
        let tmp = TempDir::new("sha");
        let path = tmp.path().join("data.bin");
        std::fs::write(&path, b"hello flash").unwrap();
        let got = sha256_file(path.to_str().unwrap(), None, None).unwrap();
        let mut expect = Sha256::new();
        expect.update(b"hello flash");
        assert_eq!(got, hex_of(expect));
    }

    // --- the last check before a byte is written ---

    #[test]
    fn assert_writable_target_block_must_be_a_dev_block_device() {
        let tmp = TempDir::new("awt");
        let fake_disk = tmp.path().join("disk.img");
        std::fs::write(&fake_disk, vec![0u8; 64]).unwrap();
        let err = assert_writable_target_with(fake_disk.to_str().unwrap(), true, false, &real_meta)
            .unwrap_err();
        match err {
            CliErr::Msg(m) => assert!(m.contains("is not a /dev block device"), "{m}"),
            _ => panic!(),
        }
    }

    #[test]
    fn assert_writable_target_test_mode_needs_a_work_file() {
        let tmp = TempDir::new("awt2");
        let work = tmp.path().join(".work");
        std::fs::create_dir_all(&work).unwrap();
        let allowed = work.join("disk.img");
        std::fs::write(&allowed, vec![0u8; 64]).unwrap();
        // test mode: a regular file under .work is fine
        assert_eq!(
            assert_writable_target_with(allowed.to_str().unwrap(), false, true, &real_meta)
                .unwrap(),
            canon(allowed.to_str().unwrap())
        );
        // outside .work: refused
        let outside = tmp.path().join("disk.img");
        std::fs::write(&outside, vec![0u8; 64]).unwrap();
        let err = assert_writable_target_with(outside.to_str().unwrap(), false, true, &real_meta)
            .unwrap_err();
        match err {
            CliErr::Msg(m) => assert!(m.contains("is not a test file under .work"), "{m}"),
            _ => panic!(),
        }
        // without test mode a regular file is never written
        let err = assert_writable_target_with(allowed.to_str().unwrap(), false, false, &real_meta)
            .unwrap_err();
        match err {
            CliErr::Msg(m) => assert!(m.contains("is not a test file under .work"), "{m}"),
            _ => panic!(),
        }
        // test mode never targets /dev, even through a symlink
        let link = work.join("stick");
        #[cfg(unix)]
        std::os::unix::fs::symlink("/dev/sda", &link).unwrap();
        let err = assert_writable_target_with(link.to_str().unwrap(), false, true, &real_meta)
            .unwrap_err();
        match err {
            CliErr::Msg(m) => assert!(m.contains("test mode cannot target /dev"), "{m}"),
            _ => panic!(),
        }
    }

    #[test]
    fn canon_resolves_symlinks_like_realpath() {
        let tmp = TempDir::new("realpath");
        // a dangling symlink into /dev still resolves (CI runners have no such
        // /dev node; fs::canonicalize would fail and is_under_dev would miss it)
        let link = tmp.path().join("stick");
        #[cfg(unix)]
        std::os::unix::fs::symlink("/dev/does-not-exist-xyz", &link).unwrap();
        assert_eq!(canon(link.to_str().unwrap()), "/dev/does-not-exist-xyz");
        assert!(is_under_dev(link.to_str().unwrap()));
        // an intermediate symlink is expanded too
        let real = tmp.path().join("real");
        std::fs::create_dir_all(&real).unwrap();
        let dirlink = tmp.path().join("dirlink");
        #[cfg(unix)]
        std::os::unix::fs::symlink(&real, &dirlink).unwrap();
        assert_eq!(
            canon(dirlink.join("sub/f.txt").to_str().unwrap()),
            real.join("sub/f.txt").to_str().unwrap().to_string()
        );
        // a relative symlink target resolves against the link's parent
        let rel = tmp.path().join("rel");
        #[cfg(unix)]
        std::os::unix::fs::symlink("real", &rel).unwrap();
        assert_eq!(
            canon(rel.to_str().unwrap()),
            real.to_str().unwrap().to_string()
        );
        // a symlink loop falls back to normpath, like realpath's OSError path
        let a = tmp.path().join("a");
        let b = tmp.path().join("b");
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&b, &a).unwrap();
            std::os::unix::fs::symlink(&a, &b).unwrap();
        }
        assert_eq!(canon(a.to_str().unwrap()), a.to_str().unwrap());
        // plain paths are unchanged
        assert_eq!(canon("/dev/../dev/sda"), "/dev/sda");
        assert_eq!(canon(""), "");
    }

    #[test]
    fn is_under_dev_catches_dotdot_and_symlinks() {
        assert!(is_under_dev("/dev"));
        assert!(is_under_dev("/dev/sda"));
        assert!(is_under_dev("/dev/../dev/sda"));
        assert!(!is_under_dev("/devx"));
        assert!(!is_under_dev("/home/user"));
        assert!(!is_under_dev(""));
        let tmp = TempDir::new("underdev");
        let link = tmp.path().join("stick");
        #[cfg(unix)]
        std::os::unix::fs::symlink("/dev", &link).unwrap();
        assert!(is_under_dev(link.to_str().unwrap()));
    }

    // --- unmount + the recheck before writing ---

    fn stick_snap(mounts: &str, swaps: &str) -> Snapshot {
        let normal = v(r#"{"blockdevices":[
            {"name":"tuxutiltest0","path":"/dev/tuxutiltest0","type":"disk","size":"8589934592","tran":"usb","rm":true,"model":"Stick","serial":"S2","fstype":null,"mountpoints":[null],
             "children":[{"name":"tuxutiltest0p1","path":"/dev/tuxutiltest0p1","type":"part","size":"8589000000","fstype":"vfat","mountpoints":["/run/media/user/STICK"]}]}
        ]}"#);
        let inverse = v(r#"{"blockdevices":[
            {"name":"tuxutiltest0","path":"/dev/tuxutiltest0","type":"disk","children":[]},
            {"name":"tuxutiltest0p1","path":"/dev/tuxutiltest0p1","type":"part","children":[{"name":"tuxutiltest0","path":"/dev/tuxutiltest0"}]}
        ]}"#);
        (normal, inverse, v(mounts), swaps.to_string(), Vec::new())
    }

    const TEST_DISK: &str = "/dev/tuxutiltest0"; // cannot exist on a real host

    fn fake_block_meta(path: &str) -> std::io::Result<DeviceMeta> {
        if path.starts_with("/dev/") {
            Ok(DeviceMeta {
                block: true,
                file: false,
                len: 0,
                rdev: 0,
            })
        } else {
            real_meta(path)
        }
    }

    fn temp_iso(dir: &Path) -> PathBuf {
        let path = dir.join("x.iso");
        std::fs::write(&path, vec![0u8; 1024]).unwrap();
        path
    }

    #[test]
    fn unmount_target_refuses_when_a_mount_cannot_be_unmounted() {
        let snap = stick_snap(
            r#"{"filesystems":[{"target":"/run/media/user/STICK","source":"/dev/tuxutiltest0p1","fstype":"vfat"}]}"#,
            "",
        );
        let again = stick_snap(r#"{"filesystems":[]}"#, "");
        let calls = std::cell::RefCell::new(Vec::new());
        let err = unmount_target_impl(
            TEST_DISK,
            TEST_ID,
            &snap,
            &|| Ok(again.clone()),
            &|dev, mp| {
                calls
                    .borrow_mut()
                    .push((dev.map(String::from), mp.map(String::from)));
                false
            },
        )
        .unwrap_err();
        match err {
            CliErr::Msg(m) => assert!(
                m.contains("could not unmount /run/media/user/STICK from /dev/tuxutiltest0"),
                "{m}"
            ),
            _ => panic!(),
        }
        assert_eq!(
            calls.borrow().as_slice(),
            &[(
                Some("/dev/tuxutiltest0p1".to_string()),
                Some("/run/media/user/STICK".to_string())
            )]
        );
    }

    #[test]
    fn unmount_target_refuses_a_mount_that_survives_the_recheck() {
        let mounted = stick_snap(
            r#"{"filesystems":[{"target":"/run/media/user/STICK","source":"/dev/tuxutiltest0p1","fstype":"vfat"}]}"#,
            "",
        );
        let still = stick_snap(
            r#"{"filesystems":[{"target":"/run/media/user/STICK","source":"/dev/tuxutiltest0p1","fstype":"vfat"}]}"#,
            "",
        );
        let err = unmount_target_impl(
            TEST_DISK,
            TEST_ID,
            &mounted,
            &|| Ok(still.clone()),
            &|_, _| true,
        )
        .unwrap_err();
        match err {
            CliErr::Msg(m) => assert!(
                m.contains("/run/media/user/STICK is still mounted on /dev/tuxutiltest0"),
                "{m}"
            ),
            _ => panic!(),
        }
        // once nothing is mounted anymore, the recheck passes
        let empty = stick_snap(r#"{"filesystems":[]}"#, "");
        unmount_target_impl(
            TEST_DISK,
            TEST_ID,
            &mounted,
            &|| Ok(empty.clone()),
            &|_, _| true,
        )
        .unwrap();
    }

    #[test]
    fn replacement_is_refused_before_unmounting_its_data() {
        let tmp = TempDir::new("swap-before-unmount");
        let iso = temp_iso(tmp.path());
        let picked = stick_snap(r#"{"filesystems":[]}"#, "");
        let mut replacement = picked.clone();
        replacement.0["blockdevices"][0]["serial"] = v(r#""other""#);
        let called = std::cell::Cell::new(false);
        let result = prepare_for_write_with(
            iso.to_str().unwrap(),
            TEST_DISK,
            TEST_DISK,
            Some(picked),
            Some(replacement.clone()),
            None,
            false,
            &fake_block_meta,
            &|dev, id| {
                unmount_target_impl(
                    dev,
                    id,
                    &replacement,
                    &|| Ok(replacement.clone()),
                    &|_, _| {
                        called.set(true);
                        true
                    },
                )
            },
        );
        assert!(result.is_err());
        assert!(!called.get(), "the replacement was already unmounted");
    }

    #[test]
    fn a_swap_during_unmount_is_refused_by_the_recheck() {
        // Picked stick A, unmount ran, then stick B was plugged in and got the
        // same path: the second prepare must refuse.
        let tmp = TempDir::new("swaprecheck");
        let iso = temp_iso(tmp.path());
        let stick = |model, serial| {
            let normal = v(&format!(
                r#"{{"blockdevices":[{{"name":"tuxutiltest0","path":"/dev/tuxutiltest0","type":"disk","size":"8589934592","tran":"usb","rm":true,"model":"{model}","serial":"{serial}","fstype":null,"mountpoints":[null],"children":[]}}]}}"#
            ));
            (
                normal.clone(),
                normal,
                v(r#"{"filesystems":[]}"#),
                String::new(),
                Vec::new(),
            )
        };
        let picked = disk_id(&v(r#"{"size":"8589934592","model":"A","serial":"1"}"#));
        // Without --expect-id, the disk that passed the first check counts.
        for expect in [Some(picked.as_str()), None] {
            let unmounted = std::cell::Cell::new(false);
            let err = prepare_for_write_with(
                iso.to_str().unwrap(),
                TEST_DISK,
                TEST_DISK,
                Some(stick("A", "1")),
                Some(stick("B", "2")),
                expect,
                false,
                &fake_block_meta,
                &|dev, _| {
                    unmounted.set(true);
                    assert_eq!(dev, TEST_DISK);
                    Ok(())
                },
            )
            .unwrap_err();
            assert!(unmounted.get(), "the first check passed, so unmount ran");
            match err {
                CliErr::Msg(m) => assert!(m.contains("no longer the disk you picked"), "{m}"),
                _ => panic!(),
            }
        }
    }

    // --- listing parity with tests/test_flash.py's SafetyTest ---

    fn disk_node(
        name: &str,
        path: &str,
        size: u64,
        tran: &str,
        rm: bool,
        model: &str,
        children: Value,
    ) -> Value {
        json!({"name": name, "path": path, "pkname": null, "type": "disk", "size": size.to_string(),
               "tran": tran, "rm": rm, "model": model, "serial": null, "fstype": null, "mountpoints": [], "children": children})
    }

    fn part_node(
        name: &str,
        path: &str,
        parent: &str,
        fstype: Option<&str>,
        mountpoints: Value,
    ) -> Value {
        json!({"name": name, "path": path, "pkname": parent, "type": "part", "size": "1024",
               "tran": null, "rm": false, "model": null, "fstype": fstype, "mountpoints": mountpoints})
    }

    fn empty_snap() -> (Value, Value, Value, String) {
        (
            v(r#"{"blockdevices":[]}"#),
            v(r#"{"blockdevices":[]}"#),
            v(r#"{"filesystems":[]}"#),
            String::new(),
        )
    }

    #[test]
    fn luks_lvm_root_on_usb_is_refused_via_the_inverse_tree() {
        // Normal lsblk shows a bare USB disk. The root mount is on a LUKS/LVM
        // child that only `lsblk -s` connects back to that disk.
        let normal = v(r#"{"blockdevices":[
            {"name":"sdb","path":"/dev/sdb","type":"disk","size":"32000000000","tran":"usb","rm":true,"model":"Cruzer","serial":null,"mountpoints":[]}
        ]}"#);
        let inverse = v(r#"{"blockdevices":[{
            "name":"vg-root","path":"/dev/mapper/vg-root","type":"lvm","size":"1000",
            "children":[{"name":"luks","path":"/dev/mapper/luks","type":"crypt",
                "children":[{"name":"sdb1","path":"/dev/sdb1","type":"part",
                    "children":[{"name":"sdb","path":"/dev/sdb","type":"disk","size":"32000000000","tran":"usb","rm":true}]}]}]}]}"#);
        let mounts =
            v(r#"{"filesystems":[{"target":"/","source":"/dev/mapper/vg-root","fstype":"ext4"}]}"#);
        let reason = reason_for(
            "/dev/sdb",
            &(
                normal.clone(),
                inverse.clone(),
                mounts.clone(),
                String::new(),
                Vec::new(),
            ),
            None,
        );
        assert_eq!(reason, "holds /");
        let rows = list_disks(&normal, &inverse, &mounts, "", &[]);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["safe"], false);
    }

    #[test]
    fn btrfs_subvolume_mounts_are_refused() {
        let normal = v(r#"{"blockdevices":[
            {"name":"nvme0n1","path":"/dev/nvme0n1","type":"disk","size":"4000","tran":"nvme","rm":false,"model":"SSD","serial":null,"mountpoints":[],
             "children":[
                {"name":"nvme0n1p1","path":"/dev/nvme0n1p1","type":"part","size":"1024","fstype":"vfat","mountpoints":[]},
                {"name":"nvme0n1p2","path":"/dev/nvme0n1p2","type":"part","size":"1024","fstype":"btrfs","mountpoints":[]}]}
        ]}"#);
        let inverse = v(r#"{"blockdevices":[]}"#);
        let mounts = v(r#"{"filesystems":[{
            "target":"/","source":"/dev/nvme0n1p2[/@]","fstype":"btrfs",
            "children":[
                {"target":"/home","source":"/dev/nvme0n1p2[/@home]","fstype":"btrfs"},
                {"target":"/var","source":"/dev/nvme0n1p2[/@var]","fstype":"btrfs"},
                {"target":"/boot","source":"/dev/nvme0n1p1","fstype":"vfat"}]}]}"#);
        let reason = reason_for(
            "/dev/nvme0n1",
            &(normal, inverse, mounts, String::new(), Vec::new()),
            None,
        );
        let held: Vec<&str> = reason.strip_prefix("holds ").unwrap().split(", ").collect();
        let mut held: Vec<&str> = held.to_vec();
        held.sort_unstable();
        assert_eq!(held, ["/", "/boot", "/home", "/var"]);
    }

    #[test]
    fn empty_card_reader_rom_and_partitions_are_refused() {
        let (mut normal, inverse, mounts, swaps) = empty_snap();
        normal["blockdevices"] = json!([
            disk_node("sda", "/dev/sda", 0, "usb", true, "Mass-Storage", json!([])),
            disk_node(
                "sdc",
                "/dev/sdc",
                16_000_000_000,
                "usb",
                true,
                "Ultra",
                json!([part_node("sdc1", "/dev/sdc1", "sdc", None, json!([]))])
            ),
            json!({"name":"sr0","path":"/dev/sr0","type":"rom","size":"100","tran":"usb","rm":true,"model":"DVD","mountpoints":[]})
        ]);
        let rows = list_disks(&normal, &inverse, &mounts, &swaps, &[]);
        // the rom is not even listed; the zero-size reader is unsafe
        assert_eq!(
            rows.iter()
                .map(|r| r["path"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["/dev/sda", "/dev/sdc"]
        );
        let sda = rows.iter().find(|r| r["path"] == "/dev/sda").unwrap();
        assert_eq!(sda["safe"], false);
        assert!(
            sda["reason"].as_str().unwrap().contains("zero-size"),
            "{}",
            sda["reason"]
        );
        assert_eq!(sda["size_bytes"], 0);
        // a partition is not a whole disk
        let snap = (normal, inverse, mounts, swaps, Vec::new());
        assert_eq!(reason_for("/dev/sdc1", &snap, None), "not a whole disk");
    }

    #[test]
    fn opt_mount_on_usb_is_refused() {
        let normal = v(r#"{"blockdevices":[
            {"name":"sde","path":"/dev/sde","type":"disk","size":"8000","tran":"usb","rm":true,"model":null,"serial":null,"mountpoints":[],
             "children":[{"name":"sde1","path":"/dev/sde1","type":"part","size":"1024","fstype":null,"mountpoints":["/opt"]}]}
        ]}"#);
        let (inverse, mounts, swaps) = (
            v(r#"{"blockdevices":[]}"#),
            v(r#"{"filesystems":[]}"#),
            String::new(),
        );
        let snap = (normal, inverse, mounts, swaps, Vec::new());
        assert_eq!(reason_for("/dev/sde", &snap, None), "holds /opt");
    }

    #[test]
    fn raid_across_two_disks_blocks_both() {
        let inverse = v(r#"{"blockdevices":[{
            "name":"md0","path":"/dev/md0","type":"raid1","size":"100",
            "children":[
                {"name":"nvme0n1","path":"/dev/nvme0n1","type":"disk","size":"100","tran":"nvme","rm":false},
                {"name":"sdb","path":"/dev/sdb","type":"disk","size":"100","tran":"usb","rm":true}]}]}"#);
        let normal = v(r#"{"blockdevices":[
            {"name":"nvme0n1","path":"/dev/nvme0n1","type":"disk","size":"100","tran":"nvme","rm":false,"model":null,"serial":null,"mountpoints":[]},
            {"name":"sdb","path":"/dev/sdb","type":"disk","size":"100","tran":"usb","rm":true,"model":null,"serial":null,"mountpoints":[]}
        ]}"#);
        let mounts = v(r#"{"filesystems":[{"target":"/","source":"/dev/md0","fstype":"ext4"}]}"#);
        let snap = (normal, inverse, mounts, String::new(), Vec::new());
        assert_eq!(reason_for("/dev/sdb", &snap, None), "holds /");
    }

    #[test]
    fn loop_mount_does_not_block() {
        let normal = v(r#"{"blockdevices":[
            {"name":"sdb","path":"/dev/sdb","type":"disk","size":"100","tran":"usb","rm":true,"model":null,"serial":null,"mountpoints":[]},
            {"name":"loop0","path":"/dev/loop0","type":"loop","size":"10","tran":null,"rm":false,"model":null,"serial":null,"mountpoints":[]}
        ]}"#);
        let inverse = v(r#"{"blockdevices":[]}"#);
        let mounts = v(
            r#"{"filesystems":[{"target":"/opt/iso","source":"/dev/loop0","fstype":"iso9660"}]}"#,
        );
        let rows = list_disks(&normal, &inverse, &mounts, "", &[]);
        let sdb = rows.iter().find(|r| r["path"] == "/dev/sdb").unwrap();
        assert_eq!(sdb["safe"], true, "{}", sdb["reason"]);
        // zram storing its pages in that loop device is different: the file behind it
        // can be on any disk, and nothing says which.
        let rows = list_disks(&normal, &inverse, &mounts, "", &["/dev/loop0".into()]);
        let sdb = rows.iter().find(|r| r["path"] == "/dev/sdb").unwrap();
        assert_eq!(sdb["safe"], false);
    }

    #[test]
    fn zram_backing_by_id_symlink_resolves_to_its_disk() {
        // /dev/disk/by-id/... is a symlink to the partition node. canon
        // (realpath) must resolve it, or the label lands nowhere and blocks
        // every disk instead of just its own.
        let tmp = TempDir::new("zramlink");
        let sdb2 = tmp.path().join("sdb2");
        std::fs::write(&sdb2, b"").unwrap();
        let by_id = tmp.path().join("by-id");
        std::fs::create_dir_all(&by_id).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&sdb2, by_id.join("usb-Ultra_0001-part2")).unwrap();
        let sdb2_str = sdb2.to_str().unwrap();
        let by_id_str = by_id
            .join("usb-Ultra_0001-part2")
            .to_str()
            .unwrap()
            .to_string();
        let normal = v(&format!(
            r#"{{"blockdevices":[
                {{"name":"sdb","path":"{sdb2_str}/..","type":"disk","size":"16000000000","tran":"usb","rm":true,"model":"Ultra","serial":null,"mountpoints":[],
                 "children":[{{"name":"sdb2","path":"{sdb2_str}","type":"part","size":"100","fstype":null,"mountpoints":[]}}]}},
                {{"name":"sdc","path":"/dev/sdc","type":"disk","size":"8000","tran":"usb","rm":true,"model":"Other","serial":null,"mountpoints":[]}}
            ]}}"#
        ));
        let sdb_path = format!("{sdb2_str}/..");
        let inverse = v(&format!(
            r#"{{"blockdevices":[{{"name":"sdb2","path":"{sdb2_str}","type":"part","children":[{{"name":"sdb","path":"{sdb_path}"}}]}}]}}"#
        ));
        let mounts = v(r#"{"filesystems":[]}"#);
        let rows = list_disks(&normal, &inverse, &mounts, "", &[by_id_str]);
        let by_disk: HashMap<&str, &Value> = rows
            .iter()
            .map(|r| (r["path"].as_str().unwrap(), r))
            .collect();
        let sdb = by_disk[&sdb_path.as_str()];
        assert_eq!(sdb["safe"], false, "{sdb}");
        assert!(
            sdb["reason"].as_str().unwrap().contains("zram writeback"),
            "{}",
            sdb["reason"]
        );
        let sdc = by_disk["/dev/sdc"];
        assert_eq!(sdc["safe"], true, "{sdc}");
    }
}

#[cfg(test)]
mod review_fix_tests {
    use super::*;

    fn v(text: &str) -> Value {
        serde_json::from_str(text).unwrap()
    }

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "tuxutil-flashrf-{}-{}-{}",
                tag,
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            TempDir(dir)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn canon_resolves_dotdot_after_a_symlink() {
        // /base/link -> /other/sub, so /base/link/../image.iso is /other/image.iso
        let tmp = TempDir::new("dotdot");
        let other = tmp.path().join("other");
        std::fs::create_dir_all(other.join("sub")).unwrap();
        let base = tmp.path().join("base");
        std::fs::create_dir_all(&base).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(other.join("sub"), base.join("link")).unwrap();
        let got = canon(base.join("link/../image.iso").to_str().unwrap());
        assert_eq!(
            got,
            other.join("image.iso").to_str().unwrap().to_string(),
            "the .. must resolve against the symlink target, not the link's parent"
        );
    }

    #[test]
    fn hybrid_summary_with_an_empty_flag_list_does_not_panic() {
        assert!(!hybrid_summary_line_has_boot("System area summary:\n"));
        assert!(!hybrid_summary_line_has_boot("System area summary: M\n"));
        assert!(hybrid_summary_line_has_boot("System area summary: MBR\n"));
    }

    #[test]
    fn same_reader_new_card_is_refused() {
        let id = Some("4:Reader:S:17");
        assert!(check_diskseq(id, || Ok(18)).is_err());
        assert!(check_diskseq(id, || Ok(17)).is_ok());
        assert!(check_diskseq(id, || Err(std::io::ErrorKind::PermissionDenied.into())).is_err());
        check_diskseq(Some("4:Reader:S"), || panic!("no diskseq")).unwrap();
    }

    #[test]
    fn held_device_refuses_a_device_identity_mismatch() {
        // A regular file stands in for a block device here (never a real /dev
        // node): with an expected rdev that cannot match, the open is refused.
        let tmp = TempDir::new("held");
        let f = tmp.path().join("disk.img");
        std::fs::write(&f, vec![0u8; 64]).unwrap();
        let err = match HeldDevice::acquire(f.to_str().unwrap(), true, 0xdeadbeef, true, None) {
            Err(e) => e,
            Ok(_) => panic!("expected a refusal"),
        };
        match err {
            CliErr::Msg(m) => assert!(m.contains("st_rdev mismatch"), "{m}"),
            _ => panic!(),
        }
        // no expectation: the open succeeds and is flocked (regular files allow it)
        let held = HeldDevice::acquire(f.to_str().unwrap(), true, 0, true, None).unwrap();
        assert!(held.file().is_some());
        // test files hold nothing
        let held = HeldDevice::acquire(f.to_str().unwrap(), false, 0, false, None).unwrap();
        assert!(held.file().is_none());
    }

    #[test]
    fn held_device_waits_for_udev_to_let_go_of_the_stick() {
        // udev locks a disk for a moment after any writer closes it. A regular file
        // stands in for the stick, a second open for udev.
        let tmp = TempDir::new("udevlock");
        for exclusive in [true, false] {
            // A file per round: another test's child may have inherited the last lock.
            let f = tmp.path().join(format!("disk-{exclusive}.img"));
            std::fs::write(&f, vec![0u8; 64]).unwrap();
            let udev = std::fs::File::open(&f).unwrap();
            assert_eq!(unsafe { libc::flock(udev.as_raw_fd(), libc::LOCK_SH) }, 0);
            let done = std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(100));
                drop(udev);
            });
            let _held = HeldDevice::acquire(f.to_str().unwrap(), true, 0, exclusive, None).unwrap();
            done.join().unwrap();
            // A holder that stays is still refused in the end.
            let late = std::fs::File::open(&f).unwrap();
            let err = lock_exclusive(late.as_raw_fd(), Duration::from_millis(50)).unwrap_err();
            assert_eq!(err.kind(), std::io::ErrorKind::WouldBlock);
        }
    }

    #[test]
    fn a_tool_that_outlives_the_writer_keeps_the_stick_locked() {
        let tmp = TempDir::new("toollock");
        let f = tmp.path().join("disk.img");
        std::fs::write(&f, vec![0u8; 64]).unwrap();
        let held = HeldDevice::acquire(f.to_str().unwrap(), true, 0, false, None).unwrap();
        let mut tool = std::process::Command::new("/bin/sleep")
            .arg("60")
            .spawn()
            .unwrap();
        drop(held);
        let next = std::fs::File::open(&f).unwrap();
        let lock = lock_exclusive(next.as_raw_fd(), Duration::from_millis(50));
        tool.kill().unwrap();
        tool.wait().unwrap();
        assert!(lock.is_err());
    }

    #[test]
    fn unmount_target_refuses_a_protected_mount_seen_in_the_newer_snapshot() {
        // The stick was fine at the first check, but by the time unmount_target
        // reads its snapshot a system mount has appeared on it: refuse, do not
        // unmount it.
        let normal = v(r#"{"blockdevices":[
            {"name":"tuxutiltest0","path":"/dev/tuxutiltest0","type":"disk","size":"8589934592","tran":"usb","rm":true,"model":"Stick","serial":"S2","fstype":null,"mountpoints":[null],
             "children":[{"name":"tuxutiltest0p1","path":"/dev/tuxutiltest0p1","type":"part","size":"8589000000","fstype":"ext4","mountpoints":[null]}]}
        ]}"#);
        let inverse = v(r#"{"blockdevices":[
            {"name":"tuxutiltest0","path":"/dev/tuxutiltest0","type":"disk","children":[]},
            {"name":"tuxutiltest0p1","path":"/dev/tuxutiltest0p1","type":"part","children":[{"name":"tuxutiltest0","path":"/dev/tuxutiltest0"}]}
        ]}"#);
        let mounts = v(
            r#"{"filesystems":[{"target":"/home","source":"/dev/tuxutiltest0p1","fstype":"ext4"}]}"#,
        );
        let snap = (normal, inverse, mounts, String::new(), Vec::new());
        let again = snap.clone();
        let unmounted = std::cell::Cell::new(false);
        let err = unmount_target_impl(
            "/dev/tuxutiltest0",
            TEST_ID,
            &snap,
            &|| Ok(again.clone()),
            &|_, _| {
                unmounted.set(true);
                true
            },
        )
        .unwrap_err();
        assert!(
            !unmounted.get(),
            "no unmount may run once a protected mount is seen"
        );
        match err {
            CliErr::Msg(m) => assert!(m.contains("holds /home"), "{m}"),
            _ => panic!(),
        }
    }

    #[test]
    fn unmount_dedup_uses_the_resolved_device_identity() {
        // findmnt reports a by-uuid-style alias, lsblk the sdXN node: one unmount.
        // The alias must look like a device path (device_from_source requires the
        // /dev/ prefix) yet resolve to the same file: "/dev/../<real path>" does
        // exactly that, since canon resolves the ".." like os.path.realpath.
        let tmp = TempDir::new("dedup");
        let part = tmp.path().join("sdb1");
        std::fs::write(&part, b"").unwrap();
        let part = std::fs::canonicalize(&part).unwrap();
        let part_str = part.to_str().unwrap();
        let alias_str = format!("/dev/../{part_str}");
        let normal = v(&format!(
            r#"{{"blockdevices":[{{"name":"sdb","path":"{part_str}/..","type":"disk","size":"8589934592","tran":"usb","rm":true,"model":"Stick","serial":"S2","fstype":null,"mountpoints":[null],
             "children":[{{"name":"sdb1","path":"{part_str}","type":"part","size":"8589000000","fstype":"vfat","mountpoints":["/run/media/user/STICK"]}}]}}]}}"#
        ));
        let disk_path = format!("{part_str}/..");
        let inverse = v(&format!(
            r#"{{"blockdevices":[{{"name":"sdb1","path":"{part_str}","type":"part","children":[{{"name":"sdb","path":"{disk_path}"}}]}}]}}"#
        ));
        let mounts = v(&format!(
            r#"{{"filesystems":[{{"target":"/run/media/user/STICK","source":"{alias_str}","fstype":"vfat"}}]}}"#
        ));
        let snap = (normal, inverse, mounts, String::new(), Vec::new());
        let again = (
            v(r#"{"blockdevices":[]}"#),
            v(r#"{"blockdevices":[]}"#),
            v(r#"{"filesystems":[]}"#),
            String::new(),
            Vec::new(),
        );
        let calls = std::cell::RefCell::new(Vec::new());
        unmount_target_impl(
            &disk_path,
            TEST_ID,
            &snap,
            &|| Ok(again.clone()),
            &|dev, mp| {
                calls
                    .borrow_mut()
                    .push((dev.map(String::from), mp.map(String::from)));
                true
            },
        )
        .unwrap();
        // the by-uuid alias and the lsblk node resolved to the same device:
        // exactly one unmount for the one mountpoint, and the alias itself is
        // what reached the dedup (proving both aliases were considered)
        assert_eq!(calls.borrow().len(), 1, "{:?}", calls.borrow());
        assert_eq!(
            calls.borrow()[0].0.as_deref(),
            Some(alias_str.as_str()),
            "the findmnt alias must be the entry that reached the dedup"
        );
    }
}

#[cfg(test)]
mod toctou_fix_tests {
    use super::*;

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "tuxutil-toctou-{}-{}-{}",
                tag,
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            TempDir(dir)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn held_device_exposes_its_fd_as_a_tool_path() {
        // A regular file stands in for the block device (never a real /dev
        // node): the held open must be usable as /proc/self/fd/N by tools.
        let tmp = TempDir::new("fdpath");
        let work = tmp.path().join(".work");
        std::fs::create_dir_all(&work).unwrap();
        let f = work.join("disk.img");
        std::fs::write(&f, b"device-bytes").unwrap();
        let held = HeldDevice::acquire(f.to_str().unwrap(), true, 0, true, None).unwrap();
        let fd_path = held.device_path().expect("block holds have a device_path");
        // /proc/<pid>/fd/N, not /proc/self (that would resolve in the tool child)
        let expected = format!("/proc/{}/fd/", std::process::id());
        assert!(fd_path.starts_with(&expected), "{fd_path}");
        // reading through the fd path yields the same file, not something else
        let via_fd = std::fs::read(&fd_path).unwrap();
        assert_eq!(via_fd, b"device-bytes");
        // identity re-check: a wrong expected rdev is refused
        let err = held.check_rdev(0xdeadbeef).unwrap_err();
        match err {
            CliErr::Msg(m) => assert!(m.contains("st_rdev mismatch"), "{m}"),
            _ => panic!(),
        }
        held.check_rdev(0).unwrap();
        // test files expose no device path
        let held = HeldDevice::acquire(f.to_str().unwrap(), false, 0, false, None).unwrap();
        assert!(held.device_path().is_none());
    }

    #[test]
    fn write_raw_refuses_an_oversized_open_iso_before_writing_a_byte() {
        // The ISO grew past the capacity the checks validated: refuse before
        // any write, and the target stays untouched.
        let tmp = TempDir::new("bound");
        let work = tmp.path().join(".work");
        std::fs::create_dir_all(&work).unwrap();
        let iso = work.join("big.iso");
        std::fs::write(&iso, vec![0xAB; 100]).unwrap();
        let target = work.join("stick.img");
        std::fs::write(&target, vec![0u8; 1000]).unwrap();
        let before = std::fs::read(&target).unwrap();
        let err = write_raw_with(
            iso.to_str().unwrap(),
            target.to_str().unwrap(),
            false,
            true,
            true, // test mode
            50,   // validated capacity: smaller than the 100-byte ISO
            0,    // regular file: no rdev binding
            None,
        )
        .unwrap_err();
        match err {
            CliErr::Msg(m) => assert!(
                m.contains("refusing: ISO is 100 bytes but the target is 50 bytes"),
                "{m}"
            ),
            _ => panic!(),
        }
        assert_eq!(
            std::fs::read(&target).unwrap(),
            before,
            "no byte was written"
        );
        // with the correct capacity the same write succeeds and verifies
        write_raw_with(
            iso.to_str().unwrap(),
            target.to_str().unwrap(),
            false,
            true,
            true,
            1000,
            0,
            None,
        )
        .unwrap();
        let got = std::fs::read(&target).unwrap();
        assert_eq!(&got[..100], &vec![0xABu8; 100][..]);
    }
}
