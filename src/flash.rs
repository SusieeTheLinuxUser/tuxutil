//! Write an ISO to a USB stick, safely. Port of `tuxutil/flash.py`.
//! Phase 1 milestone: the read-only disk listing (`flash list`). The writer
//! (`flash write` / `_write`) is phase 4; the safety analysis below is shared.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use serde_json::{json, Value};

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
    match std::fs::canonicalize(path) {
        Ok(p) => p.to_string_lossy().into_owned(),
        Err(_) => {
            // Like os.path.realpath falling back to normpath on error.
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
    let normal: Value = serde_json::from_str(&capture(&[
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
    Ok((
        normal,
        inverse,
        mounts,
        swaps,
        zram_backing_devs(&sys_block),
    ))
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
    format!("{}:{}:{}", size, esc("model"), esc("serial"))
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
        let reason = disk_reason(
            &merged,
            mounts.get(&canon(&path)).unwrap_or(&HashSet::new()),
        );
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

/// Like Path::resolve() without requiring the file to exist.
fn resolve_like(path: &str) -> String {
    match std::fs::canonicalize(path) {
        Ok(p) => p.to_string_lossy().into_owned(),
        Err(_) => {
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

pub struct Plan {
    pub iso: String,
    pub device: String,
    pub size: u64,
    pub block: bool,
}

/// What prepare() needs from stat(): split out so unit tests can fake a
/// block device without ever touching /dev.
pub struct DeviceMeta {
    pub block: bool,
    pub file: bool,
    pub len: u64,
}

fn real_meta(path: &str) -> std::io::Result<DeviceMeta> {
    let md = std::fs::metadata(path)?;
    #[cfg(unix)]
    let block = {
        use std::os::unix::fs::FileTypeExt;
        md.file_type().is_block_device()
    };
    #[cfg(not(unix))]
    let block = false;
    Ok(DeviceMeta {
        block,
        file: md.is_file(),
        len: md.len(),
    })
}

/// Every safety check, except the final unmount. expect_id: the disk_id the user
/// picked from the list; without it, a stick swapped for another one on the same
/// path between pick and write would be written to.
pub fn prepare(
    iso: &str,
    device: &str,
    confirm: &str,
    snapshot: Option<Snapshot>,
    expect_id: Option<&str>,
) -> Result<Plan, CliErr> {
    prepare_with(iso, device, confirm, snapshot, expect_id, real_meta)
}

fn prepare_with(
    iso: &str,
    device: &str,
    confirm: &str,
    snapshot: Option<Snapshot>,
    expect_id: Option<&str>,
    meta: impl Fn(&str) -> std::io::Result<DeviceMeta>,
) -> Result<Plan, CliErr> {
    require_confirm(device, confirm)?;
    if test_mode() && (is_under_dev(device) || is_under_dev(&canon(device))) {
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
    let size = if md.block {
        let snap = match snapshot {
            Some(s) => s,
            None => load_snapshot()?,
        };
        let reason = reason_for(&real, &snap, Some(&iso_real));
        if !reason.is_empty() {
            return Err(refuse(format!("{real}: {reason}")));
        }
        if let Some(expect) = expect_id {
            let (devices, _p) = build_topology(&snap.0, &snap.1);
            // Exact match, serial included: a stick with no serial must not stand in for one with.
            // ponytail: two serial-less sticks of one model and size still look the same to lsblk.
            match node_for(&real, &devices) {
                Some(node) if disk_id(node) == expect => {}
                _ => {
                    return Err(refuse(format!(
                        "{real} is no longer the disk you picked (was it swapped?); refresh the list and pick again"
                    )))
                }
            }
        }
        block_size(&real, &snap)?
    } else if test_mode() && md.file {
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
    })
}

/// Argv of the root-side writer. The test-file switch is intentionally not
/// passed: the root process must not enter it.
/// ponytail: this assumes pkexec preserves argv. A polkit rule that only
/// allows a packaged console helper would need that helper instead.
pub fn root_argv(
    iso: &str,
    device: &str,
    confirm: &str,
    no_verify: bool,
    cancel_on_eof: bool,
    expect_id: Option<&str>,
) -> Result<Vec<String>, CliErr> {
    let mut argv = system::self_cmd().map_err(refuse)?;
    argv.push("flash".into());
    argv.push("_write".into());
    argv.push(resolve_like(iso));
    argv.push(device.to_string());
    argv.push("--confirm".into());
    argv.push(confirm.to_string());
    if no_verify {
        argv.push("--no-verify".into());
    }
    if cancel_on_eof {
        argv.push("--cancel-on-eof".into());
    }
    if let Some(id) = expect_id {
        argv.push("--expect-id".into());
        argv.push(id.to_string());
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
    // Fail closed before the root prompt when the target is obviously wrong.
    prepare(
        &args.iso,
        &args.device,
        &args.confirm,
        None,
        args.expect_id.as_deref(),
    )?;
    let argv = root_argv(
        &args.iso,
        &args.device,
        &args.confirm,
        args.no_verify,
        args.cancel_on_eof,
        args.expect_id.as_deref(),
    )?;
    let root = system::as_root(argv).map_err(CliErr::Msg)?;
    system::run(&root, true, false)?;
    Ok(0)
}

pub fn cmd_write_root(args: &WriteArgs) -> Result<i32, CliErr> {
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
    // Phase 4 ports the actual writer (unmount, raw write, verify, recheck).
    // Until then the Rust binary refuses to write anything.
    Err(CliErr::Msg(
        "flash _write is not ported to Rust yet (phase 4); refusing to write. Use the Python app."
            .to_string(),
    ))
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
        let mut got = zram_backing_devs(dir.to_str().unwrap());
        got.sort();
        assert_eq!(got, vec!["/dev/sda"]);
        let _ = std::fs::remove_dir_all(&dir);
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
        let argv = match root_argv(
            "/tmp/x.iso",
            "/dev/sdb",
            "/dev/sdb",
            true,
            false,
            Some("32017047552:Stick:S2"),
        ) {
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
            fake_block_meta,
        ));
        assert!(
            err.contains(&format!("refusing: {TEST_DISK}: holds swap")),
            "{err}"
        );
        let _ = std::fs::remove_file(&iso);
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
            fake_block_meta,
        ));
        assert!(err.contains("no longer the disk you picked"), "{err}");
        // The matching id passes and yields a block plan of the lsblk size.
        let plan = plan_of(prepare_with(
            iso.to_str().unwrap(),
            TEST_DISK,
            TEST_DISK,
            Some(block_snap(findmnt, empty_swaps)),
            Some("32017047552:Stick:S2"),
            fake_block_meta,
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
            fake_block_meta,
        ));
        assert!(plan.block);
        let _ = std::fs::remove_file(&iso);
    }
}
