"""Write an ISO to a USB stick, safely.

Whole disks only. The target must be removable or USB, and must not hold a
system mount, swap, or a zram writeback store. `flash write` checks again
immediately before writing. The root re-exec (`flash _write`) repeats those
checks, so they cannot be skipped by calling the writer directly.
"""
import argparse
import fcntl
import hashlib
import json
import os
import re
import shlex
import shutil
import signal
import stat
import subprocess
import sys
import tempfile
import threading
import time
from contextlib import contextmanager
from pathlib import Path

from . import system

TEST_ENV = "TUXUTIL_FLASH_TEST_FILE"
WORK_ENV = "TUXUTIL_FLASH_WORK"
# FAT32 cannot store a file of 4 GiB or larger (the on-disk limit is 2**32-1).
FAT32_MAX_FILE = 2**32 - 1
PROTECTED = ("/", "/boot", "/home", "/usr", "/var")
DATA_MOUNTS = ("/media", "/run/media", "/mnt")
INSTALL_NAMES = {"install.wim", "install.esd", "install.swm"}
LSBLK_COLS = "NAME,PATH,PKNAME,TYPE,SIZE,TRAN,RM,MODEL,SERIAL,FSTYPE,MOUNTPOINTS"


def refuse(message):
    raise SystemExit(f"refusing: {message}")


def canon(path):
    if not path:
        return path
    try:
        return os.path.realpath(path)
    except OSError:
        return os.path.normpath(path)


def is_under_dev(path):
    """True for /dev and anything that resolves into it, including symlinks."""
    for candidate in (path, os.path.normpath(path), canon(path)):
        if candidate == "/dev" or str(candidate).startswith("/dev/"):
            return True
    return False


def is_under_work(path):
    return ".work" in Path(canon(path)).parts


def as_bool(value):
    return value in (True, 1, "1", "true", "True")


def device_from_source(source):
    """Block device from a findmnt source. Strips the btrfs subvol suffix.

    findmnt prints btrfs as ``/dev/nvme0n1p2[/@home]``. The bracket is not part
    of the device path. Non-device sources (tmpfs, sysfs, …) return None.
    """
    if not source or not isinstance(source, str) or not source.startswith("/dev/"):
        return None
    return source.split("[", 1)[0]


def capture(cmd):
    """Read-only query. Runs in dry-run too, and stays off stdout so --json is clean."""
    proc = system.query(cmd)
    if proc.returncode != 0:
        refuse(f"{cmd[0]} failed: {(proc.stderr or proc.stdout or '').strip()}")
    return proc.stdout


def load_snapshot():
    """Live lsblk (normal and inverse), findmnt, swap devices, and zram writeback stores.

    Parent links come from both trees. ``lsblk -s`` is what resolves a mount
    on a LUKS/LVM/md/btrfs child back to the disk that holds it.
    """
    normal = add_diskseq(json.loads(capture(["lsblk", "--json", "--bytes", "-o", LSBLK_COLS])))
    inverse = json.loads(capture(["lsblk", "-s", "--json", "--bytes", "-o", LSBLK_COLS]))
    mounts = json.loads(capture(["findmnt", "-J", "-o", "TARGET,SOURCE,FSTYPE"]))
    try:
        swaps = Path("/proc/swaps").read_text()
    except OSError as err:
        refuse(f"cannot read /proc/swaps: {err}")
    return normal, inverse, mounts, swaps, zram_backing_devs()


UNREADABLE_ZRAM = "unreadable zram backing_dev"


def add_diskseq(doc, root="/sys/block"):
    """Put the kernel's diskseq on every disk node. It changes on every replug and
    media change, so a swapped card in the same reader slot gets a new disk_id.
    Old kernels have no diskseq file; only then is it left out."""
    for node in walk_doc(doc):
        if node.get("type") != "disk" or not node.get("path"):
            continue
        try:
            node["diskseq"] = (Path(root) / os.path.basename(node["path"]) / "diskseq").read_text().strip()
        except FileNotFoundError:
            pass
        except OSError as err:
            refuse(f"cannot read diskseq of {node['path']}: {err}")
    return doc


def zram_backing_devs(root="/sys/block"):
    """Device paths zram uses as writeback stores, one per configured zram device.

    The kernel holds a backing device open: it shows no mount and no swap, so
    nothing else in the snapshot places it on a disk. Missing, empty and
    'none' entries mean no store; real paths are placed like any other device,
    so a path under /dev/disk/by-id resolves through canon(). An entry we
    cannot read could hide a store, so it comes back as UNREADABLE_ZRAM, which
    places on no disk and therefore blocks them all.
    """
    found = []
    try:
        names = sorted(os.listdir(root))
    except FileNotFoundError:
        return found
    except OSError:
        return [UNREADABLE_ZRAM]
    for name in names:
        if not name.startswith("zram"):
            continue
        try:
            value = (Path(root) / name / "backing_dev").read_text().strip()
        except FileNotFoundError:
            continue
        except OSError:
            found.append(UNREADABLE_ZRAM)
            continue
        if value and value != "none":
            found.append(value)
    return found


def walk(node):
    if not isinstance(node, dict):
        return
    yield node
    for child in node.get("children") or []:
        yield from walk(child)


def walk_doc(doc):
    for top in (doc or {}).get("blockdevices") or []:
        yield from walk(top)


def build_topology(normal, inverse):
    """Return (devices, parents). parents maps a device to every device beneath it.

    A set, because md and LVM can span disks, and all of those disks count.
    """
    devices = {}
    parents = {}
    for doc, flipped in ((normal, False), (inverse, True)):
        for node in walk_doc(doc):
            path = node.get("path")
            if not path:
                continue
            current = devices.setdefault(path, {"path": path})
            for key, value in node.items():
                if key == "children":
                    continue
                if value not in (None, "", []) or key not in current:
                    current[key] = value
            for kid in node.get("children") or []:
                if kid.get("path"):
                    # In `lsblk -s`, the children of a node are its parents.
                    child, parent = (path, kid["path"]) if flipped else (kid["path"], path)
                    parents.setdefault(canon(child), set()).add(canon(parent))
    return devices, parents


def node_for(path, devices):
    if path in devices:
        return devices[path]
    wanted = canon(path)
    for key, node in devices.items():
        if canon(key) == wanted:
            return node
    return None


def ancestor_disks(path, devices, parents):
    """Every whole disk beneath a device or findmnt source."""
    disks = set()
    seen = set()
    stack = [canon(device_from_source(path) or path)]
    while stack:
        current = stack.pop()
        if current in seen:
            continue
        seen.add(current)
        node = node_for(current, devices)
        if node and node.get("type") == "disk":
            disks.add(canon(node.get("path") or current))
        else:
            stack.extend(parents.get(current, ()))
    return sorted(disks)


def flatten_findmnt(doc):
    found = []

    def visit(node):
        if not isinstance(node, dict):
            return
        if node.get("target"):
            found.append(node)
        for child in node.get("children") or []:
            visit(child)

    for top in (doc or {}).get("filesystems") or []:
        visit(top)
    return found


def parse_swaps(text):
    devices = []
    for line in (text or "").splitlines()[1:]:
        parts = line.split()
        if parts and parts[0].startswith("/"):
            # /proc/swaps escapes whitespace and backslashes as octal.
            devices.append(re.sub(r"\\([0-7]{3})", lambda m: chr(int(m[1], 8)), parts[0]))
    return devices


def mount_labels(node):
    labels = []
    points = node.get("mountpoints")
    if points is None and node.get("mountpoint"):
        points = [node.get("mountpoint")]
    for point in points or []:
        if not point:
            continue
        labels.append("swap" if point == "[SWAP]" else point)
    if node.get("fstype") == "swap" and "swap" not in labels:
        labels.append("swap")
    return labels


def mounts_by_disk(devices, parents, findmnt_doc, swaps_text, zram_backing=()):
    """Map each whole disk to the mount targets that resolve onto it."""
    result = {}
    unresolved = set()

    def add(dev, label, loop_ok=True):
        if not dev or not label:
            return
        disks = ancestor_disks(dev, devices, parents)
        for disk in disks:
            result.setdefault(disk, set()).add(label)
        node = node_for(canon(dev), devices)
        # Loop and optical devices really have no disk under them.
        if not disks and (not loop_ok or node is None or node.get("type") not in ("loop", "rom")):
            unresolved.add(label)

    for mount in flatten_findmnt(findmnt_doc):
        add(device_from_source(mount.get("source")), mount.get("target"))
    for node in devices.values():
        for label in mount_labels(node):
            add(node.get("path"), label)
    for path in parse_swaps(swaps_text):
        if path.startswith("/dev/"):
            add(path, "swap")
        else:
            mount = covering_mount(path, findmnt_doc)
            if mount is None:
                unresolved.add("swap")
            else:
                add(device_from_source(mount.get("source")), "swap")
    # A zram writeback store holds live data on a disk no mount or swap shows.
    # One we cannot place blocks every disk, like any other unknown holder. A loop
    # store counts too: its backing file may sit on a stick mounted under /mnt.
    for dev in zram_backing or ():
        add(dev, "zram writeback", loop_ok=False)
    # A mount we cannot place (say /dev/root) could be on any disk, so it blocks all of them.
    if unresolved:
        for path, node in devices.items():
            if node.get("type") == "disk":
                result.setdefault(canon(path), set()).update(unresolved)
    return result


def is_swap(label):
    return label in {"swap", "[SWAP]"}


def is_protected(label):
    if is_swap(label):
        return True
    for root in PROTECTED:
        if label == root or label.startswith(root + "/"):
            return True
    return False


def is_data_mount(label):
    # ponytail: a removable data mount is only /media, /run/media, or /mnt.
    # An internal disk mounted there still fails the removable/USB check.
    if is_swap(label):
        return False
    for root in DATA_MOUNTS:
        if label == root or label.startswith(root + "/"):
            return True
    return False


def bad_labels(labels):
    shown = []
    seen = set()
    for label in sorted(labels, key=lambda item: (item != "/", item)):
        if is_swap(label):
            text = "swap"
        elif is_protected(label):
            text = next(root for root in PROTECTED if label == root or label.startswith(root + "/"))
        elif is_data_mount(label):
            continue
        else:
            text = label
        if text not in seen:
            seen.add(text)
            shown.append(text)
    return shown


def disk_reason(node, labels):
    if node.get("type") != "disk":
        return "not a whole disk"
    try:
        size = int(node.get("size") or 0)
    except (TypeError, ValueError):
        size = 0
    if size <= 0:
        return "zero-size device (no media)"
    bad = bad_labels(labels)
    if bad:
        return "holds " + ", ".join(bad)
    transport = node.get("tran") or ""
    if not isinstance(transport, str):
        transport = ""
    if not as_bool(node.get("rm")) and transport.lower() != "usb":
        return f"not removable (transport {transport.lower() or 'unknown'})"
    return ""


def disk_id(node):
    """Which physical disk this is, as far as lsblk can tell: a path like /dev/sdb is reused by the next stick plugged in."""
    try:
        size = int(node.get("size") or 0)
    except (TypeError, ValueError):
        size = 0
    # Escaped, so a colon inside a model or serial can't shift where the id splits.
    model, serial, seq = (str(node.get(k) or "").strip().replace("%", "%25").replace(":", "%3A")
                          for k in ("model", "serial", "diskseq"))
    return f"{size}:{model}:{serial}" + (f":{seq}" if seq else "")


def same_disk(disk, expect):
    """Is this disk the one the id was made for? The kernel never gives a diskseq out twice
    until a reboot, so with one, a missing serial is fine: an lsblk without udev
    (Homebrew's, often first in the user's PATH) can't read it. Without one, it is no match."""
    a, b = disk.split(":"), expect.split(":")
    return disk == expect or (len(a) == len(b) == 4 and (a[0], a[3]) == (b[0], b[3])
                              and (a[2] == b[2] or not a[2] or not b[2]))


def list_disks(normal, inverse, findmnt_doc, swaps_text, zram_backing=()):
    devices, parents = build_topology(normal, inverse)
    mounts = mounts_by_disk(devices, parents, findmnt_doc, swaps_text, zram_backing)
    rows = []
    seen = set()
    for node in walk_doc(normal):
        if node.get("type") != "disk":
            continue
        path = node.get("path")
        if not path or path in seen:
            continue
        seen.add(path)
        merged = devices.get(path, node)
        labels = mounts.get(canon(path), set())
        reason = disk_reason(merged, labels)
        transport = merged.get("tran") or ""
        if not isinstance(transport, str):
            transport = ""
        try:
            size = int(merged.get("size") or 0)
        except (TypeError, ValueError):
            size = 0
        rows.append({
            "path": path,
            "id": disk_id(merged),
            "model": str(merged.get("model") or "").strip(),
            "size_bytes": size,
            "transport": transport,
            "removable": as_bool(merged.get("rm")),
            "safe": reason == "",
            "reason": reason,
            "mounted": sorted(labels),
        })
    return rows


def covering_mount(real, findmnt_doc):
    best = None
    for mount in flatten_findmnt(findmnt_doc):
        target = mount.get("target") or ""
        if real == target or real.startswith(target.rstrip("/") + "/"):
            if best is None or len(target) > len(best.get("target") or ""):
                best = mount
    return best


def disks_holding_path(path, devices, parents, findmnt_doc):
    best = covering_mount(canon(path), findmnt_doc)
    if not best:
        return []
    return ancestor_disks(best.get("source"), devices, parents)


def reason_for(path, normal, inverse, findmnt_doc, swaps_text, zram_backing=(), iso=None):
    devices, parents = build_topology(normal, inverse)
    node = node_for(path, devices)
    if node is None:
        return "not a known disk"
    if node.get("type") != "disk":
        return "not a whole disk"
    reason = disk_reason(node, mounts_by_disk(devices, parents, findmnt_doc, swaps_text, zram_backing).get(canon(path), set()))
    if reason:
        return reason
    if iso and canon(path) in disks_holding_path(iso, devices, parents, findmnt_doc):
        return "ISO file resides on the target disk"
    return ""


def require_confirm(device, confirm):
    if confirm != device:
        refuse(f"--confirm {confirm!r} does not exactly match the device {device!r}")


def test_mode():
    return os.environ.get(TEST_ENV) == "1"


def prepare(iso, device, confirm, snapshot=None, expect_id=None):
    """Every safety check, except the final unmount. Raises SystemExit.

    expect_id: the disk_id the user picked from the list, or the one an earlier check
    passed (its "id"). Without it, a stick swapped for another one on the same path
    would be written to.
    """
    require_confirm(device, confirm)
    if test_mode() and (is_under_dev(device) or is_under_dev(canon(device))):
        # The test-file switch never opens /dev, even if a check below would
        # have allowed that disk. Real sticks do not use this switch.
        refuse("test mode cannot target /dev")
    iso_real = canon(iso)
    if not os.path.isfile(iso_real):
        refuse(f"ISO not found: {iso}")
    real = canon(device)
    try:
        st = os.stat(real)
    except OSError as err:
        refuse(f"cannot stat {device}: {err}")
    block = stat.S_ISBLK(st.st_mode)
    disk = None
    if block:
        if snapshot is None:
            snapshot = load_snapshot()
        reason = reason_for(real, *snapshot, iso=iso_real)
        if reason:
            refuse(f"{real}: {reason}")
        # Not None: reason_for has just found this disk.
        disk = disk_id(node_for(real, build_topology(snapshot[0], snapshot[1])[0]))
        if expect_id is not None and not same_disk(disk, expect_id):
            refuse(f"{real} is no longer the disk you picked (was it swapped?); refresh the list and pick again")
        size = _block_size(real, snapshot)
    elif test_mode() and stat.S_ISREG(st.st_mode):
        if is_under_dev(real) or not is_under_work(real):
            refuse("test mode only allows a regular file under .work")
        size = st.st_size
    else:
        refuse(f"{real} is not a block device")
    if size <= 0:
        refuse(f"{real} is zero-size (no media)")
    iso_size = os.path.getsize(iso_real)
    if iso_size <= 0:
        refuse("ISO is empty")
    if iso_size > size:
        refuse(f"ISO is {iso_size} bytes but the target is {size} bytes")
    return {
        "iso": iso_real,
        "device": real,
        "size": size,
        "block": block,
        "stat": st,
        "id": disk,
    }


def _block_size(path, snapshot):
    devices, _parents = build_topology(snapshot[0], snapshot[1])
    node = node_for(path, devices)
    if not node:
        refuse(f"{path} disappeared from lsblk")
    try:
        return int(node.get("size") or 0)
    except (TypeError, ValueError):
        return 0


def unmount_one(device, mountpoint):
    # Unmount only this mount. A device can have other, protected mounts.
    if not device or not mountpoint or not is_data_mount(mountpoint):
        return False
    live = system.query(["findmnt", "-rn", "-o", "SOURCE", "--mountpoint", mountpoint], timeout=30)
    sources = live.stdout.splitlines()
    if live.returncode or not sources or canon(device_from_source(sources[-1])) != canon(device):
        return False
    return system.query(["umount", mountpoint], timeout=3600).returncode == 0


def unmount_target(device, expect_id):
    """Unmount filesystems that resolve onto this disk. Abort if any remain."""
    snapshot = load_snapshot()
    reason = reason_for(device, *snapshot)
    if reason:
        refuse(f"{device}: {reason}")
    devices, parents = build_topology(snapshot[0], snapshot[1])
    wanted = canon(device)
    if not same_disk(disk_id(node_for(wanted, devices)), expect_id):
        refuse(f"{device} is no longer the disk you picked; refresh the list and pick again")
    pending = []
    for mount in flatten_findmnt(snapshot[2]):
        disks = ancestor_disks(mount.get("source"), devices, parents)
        if wanted in disks:
            pending.append((device_from_source(mount.get("source")), mount.get("target")))
    for node in devices.values():
        if wanted not in ancestor_disks(node.get("path"), devices, parents):
            continue
        for label in mount_labels(node):
            if label in {"swap", "[SWAP]"}:
                continue
            pending.append((node.get("path"), label))
    seen = set()
    for dev, mountpoint in pending:
        key = (canon(dev), mountpoint)
        if key in seen:
            continue
        seen.add(key)
        if not unmount_one(dev, mountpoint):
            refuse(f"could not unmount {mountpoint or dev} from {device}")
    if not seen:
        return
    again = load_snapshot()
    devices, parents = build_topology(again[0], again[1])
    for mount in flatten_findmnt(again[2]):
        if wanted in ancestor_disks(mount.get("source"), devices, parents):
            refuse(f"{mount.get('target')} is still mounted on {device}")


def prepare_for_write(iso, device, confirm, expect_id=None):
    """Check, unmount, then check again immediately before any write."""
    plan = prepare(iso, device, confirm, expect_id=expect_id)
    if plan["block"]:
        unmount_target(plan["device"], plan["id"])
    return prepare(iso, device, confirm, expect_id=plan["id"])


def root_argv(iso, device, confirm, no_verify=False, cancel_on_eof=False, expect_id=None):
    """Argv of the root-side writer.

    The test-file switch is intentionally not passed: the root process must not enter it.
    ponytail: this assumes pkexec preserves argv. A polkit rule that only
    allows a packaged console helper would need that helper instead.
    """
    argv = [*system.self_cmd(), "flash", "_write", str(Path(iso).resolve()), device, "--confirm", confirm]
    if no_verify:
        argv.append("--no-verify")
    if cancel_on_eof:
        argv.append("--cancel-on-eof")
    if expect_id is not None:
        argv += ["--expect-id", expect_id]
    return argv


def mode_from_flags(hybrid, has_windows):
    # An image that is both hybrid and a Windows ISO is raw-copied.
    if hybrid:
        return "raw"
    if has_windows:
        return "windows"
    return "raw"


def hybrid_boot(iso):
    """True when xorriso reports an MBR or GPT system area, such as isohybrid or grub2-mbr.

    This does not list files. Microsoft ISOs have no system area;
    their files are read with 7z.
    """
    proc = subprocess.run(
        ["xorriso", "-osirrox", "on", "-indev", iso, "-report_system_area", "plain"],
        check=False, capture_output=True, text=True,
    )
    text = (proc.stdout or "") + "\n" + (proc.stderr or "")
    # A partial summary cannot override a failed inspection.
    if proc.returncode != 0 and not (proc.returncode == 1 and "No System Area was loaded" in text):
        refuse(f"xorriso could not inspect {iso}: {text.strip()}")
    return re.search(r"System area summary:.*\b(MBR|GPT)\b", text) is not None


def parse_7z_slt(text):
    records = []
    current = {}
    for line in text.splitlines():
        if not line.strip():
            if current:
                records.append(current)
                current = {}
            continue
        if " = " in line:
            key, value = line.split(" = ", 1)
            current[key] = value
    if current:
        records.append(current)
    return records


def windows_install_files(records):
    found = []
    for record in records:
        if record.get("Folder") == "+":
            continue
        path = (record.get("Path") or "").replace("\\", "/").lstrip("./")
        parent, _, name = path.rpartition("/")
        if parent.lower() != "sources" and not parent.lower().endswith("/sources"):
            continue
        lower = name.lower()
        if lower not in INSTALL_NAMES and not (lower.startswith("install") and lower.endswith(".swm")):
            continue
        try:
            size = int(record.get("Size") or 0)
        except ValueError:
            size = 0
        found.append((path, size))
    return found


def list_iso(iso):
    system.require_tools(["7z"])
    proc = subprocess.run(["7z", "l", "-slt", "-ba", iso], check=False, capture_output=True, text=True)
    # 7z uses exit status 1 for warnings (for example a quirky El Torito image).
    if proc.returncode not in (0, 1):
        refuse(f"7z could not list {iso}: {(proc.stderr or '').strip()}")
    return parse_7z_slt(proc.stdout)


def detect_mode(iso):
    system.require_tools(["xorriso", "7z"])
    files = windows_install_files(list_iso(iso))
    hybrid = hybrid_boot(iso)
    mode = mode_from_flags(hybrid, bool(files))
    if mode == "windows":
        print("flash: mode windows (UEFI FAT32 copy; ISO has no hybrid boot)", flush=True)
    elif hybrid:
        print("flash: mode raw (hybrid ISO)", flush=True)
    else:
        print("flash: warning: not a hybrid ISO and not Windows, so it may not boot from USB", flush=True)
    return mode, files


def drop_cache(fd, path):
    os.posix_fadvise(fd, 0, 0, os.POSIX_FADV_DONTNEED)
    if stat.S_ISBLK(os.fstat(fd).st_mode) and shutil.which("blockdev"):
        subprocess.run(["blockdev", "--flushbufs", path], check=False, capture_output=True)


def sha256_file(path, length=None, on_progress=None):
    digest = hashlib.sha256()
    remaining = length
    done = 0
    with open(path, "rb") as handle:
        while True:
            chunk_n = 1024 * 1024 if remaining is None else min(1024 * 1024, remaining)
            if chunk_n <= 0:
                break
            block = handle.read(chunk_n)
            if not block:
                break
            digest.update(block)
            done += len(block)
            if remaining is not None:
                remaining -= len(block)
            if on_progress:
                on_progress(done)
    if length is not None and done != length:
        refuse(f"short read of {path}: got {done} of {length} bytes")
    return digest.hexdigest()


def assert_writable_target(path, block):
    """Last check before a byte is written. Test mode never opens /dev or a block device."""
    real = canon(path)
    info = os.stat(real)
    under_dev = is_under_dev(real)
    if test_mode() and (block or under_dev or stat.S_ISBLK(info.st_mode)):
        refuse("test mode cannot target /dev")
    if block:
        if not stat.S_ISBLK(info.st_mode) or not under_dev:
            refuse(f"{real} is not a /dev block device")
        return real
    if not test_mode() or under_dev or not stat.S_ISREG(info.st_mode) or not is_under_work(real):
        refuse("test mode cannot target /dev" if under_dev else f"{real} is not a test file under .work")
    return real


def check_media(fd, disk_id):
    # Old kernels without diskseq supply a three-field ID. Keep their existing checks.
    if disk_id and disk_id.count(":") == 3:
        # BLKGETDISKSEQ = _IOR(0x12, 128, __u64).
        seq = fcntl.ioctl(fd, 0x80081280, bytes(8))
        if str(int.from_bytes(seq, sys.byteorder)) != disk_id.rsplit(":", 1)[1]:
            refuse("target changed media since the safety checks (diskseq mismatch)")


@contextmanager
def held_device(path, block, *, exclusive, checked=None, disk_id=None):
    """Keep the checked file descriptor open through writing and verification."""
    real = assert_writable_target(path, block)
    flags = os.O_RDWR | (os.O_EXCL if block and exclusive else 0)
    with os.fdopen(os.open(real, flags), "r+b", buffering=1024 * 1024) as dst:
        fd = dst.fileno()
        if block:
            fcntl.flock(fd, fcntl.LOCK_EX)
        held = os.fstat(fd)
        if not os.path.samestat(held, os.stat(real)) or (
                checked is not None and (not os.path.samestat(held, checked) or held.st_rdev != checked.st_rdev)):
            refuse(f"{path} changed since the safety checks")
        if block:
            check_media(fd, disk_id)
        if block and not exclusive:
            # mkfs needs its own exclusive open. Probe after waiting for udev.
            os.close(os.open(f"/proc/self/fd/{fd}", os.O_RDONLY | os.O_EXCL))
        yield dst


def write_raw(iso, target, block, verify=True, target_size=None, checked=None, disk_id=None):
    written = 0
    source_hash = hashlib.sha256()
    step = 64 * 1024 * 1024
    with held_device(target, block, exclusive=True, checked=checked, disk_id=disk_id) as dst, open(iso, "rb") as src:
        initial = os.fstat(src.fileno())
        total = initial.st_size
        if not total:
            refuse("ISO is empty")
        if target_size is not None and total > target_size:
            refuse(f"ISO is {total} bytes but the target is {target_size} bytes")
        while written < total:
            block_bytes = src.read(min(1024 * 1024, total - written))
            if not block_bytes:
                break
            dst.write(block_bytes)
            source_hash.update(block_bytes)
            previous = written
            written += len(block_bytes)
            if written // step != previous // step:
                # Sync as we go, or the bar races through RAM and then sits at 70%.
                dst.flush()
                os.fdatasync(dst.fileno())
                system.progress(min(70, int(written * 70 / total)), "writing")
        dst.flush()
        os.fsync(dst.fileno())
        if written != total:
            refuse(f"short write: {written} of {total} bytes")

        def check_source():
            current = os.fstat(src.fileno())
            if (current.st_size, current.st_mtime_ns) != (total, initial.st_mtime_ns):
                refuse("ISO changed while writing; flash again with a finished download")

        check_source()
        if not verify:
            system.progress(100, "written")
            return
        drop_cache(dst.fileno(), f"/proc/{os.getpid()}/fd/{dst.fileno()}")
        system.progress(75, "verifying")

        def on_progress(done):
            if done == total or done % (32 * 1024 * 1024) < 1024 * 1024:
                system.progress(75 + int(25 * done / total), "verifying")

        # sha256_file closes its input. Give it a duplicate of the locked descriptor.
        dst.seek(0)
        readback = sha256_file(os.dup(dst.fileno()), length=total, on_progress=on_progress)
        check_source()
        if readback != source_hash.hexdigest():
            refuse("SHA-256 of the target does not match the ISO")
        print(f"flash: verified raw write {readback}", flush=True)
        system.progress(100, "verified")


def make_scratch():
    # /var/tmp because the extract is ISO sized, and /tmp is usually RAM.
    return Path(tempfile.mkdtemp(prefix="tuxutil-flash-", dir=os.environ.get(WORK_ENV) or "/var/tmp"))


def mtools_env():
    env = os.environ.copy()
    env["MTOOLS_SKIP_CHECK"] = "1"
    return env


def partition_and_format(target, block, held=None, disk_id=None):
    """MBR with one FAT32 partition (type 0x0C), formatted in place. No loop device.

    Not an EFI System Partition: Windows does not mount those, so Setup boots
    and then cannot find its own files ("a media driver is missing").
    ponytail: UEFI only, using the ISO's own Secure Boot loader. No BIOS boot
    code, no third-party bootloader. Partitions are capped at 2 TiB by MBR.
    --no-tell-kernel keeps partition nodes from appearing mid-write.
    """
    target = assert_writable_target(target, block)
    if block and held is not None:
        target = f"/proc/{os.getpid()}/fd/{held.fileno()}"
        check_media(held.fileno(), disk_id)
    system.run(
        ["sfdisk", "--wipe", "always", "--wipe-partitions", "always",
         "--no-reread", "--no-tell-kernel", target],
        input="label: dos\nstart=2048, type=c, bootable\n", text=True,
    )
    table = json.loads(capture(["sfdisk", "--json", target]))["partitiontable"]
    parts = table.get("partitions") or []
    if len(parts) != 1:
        refuse(f"expected one partition, sfdisk produced {len(parts)}")
    sector = int(table.get("sectorsize") or 512)
    mkfs_offset, offset = vfat_offset_arg(parts[0]["start"], sector)
    length = int(parts[0]["size"]) * sector
    # -I: the kernel still lists the old partitions (--no-tell-kernel), and mkfs would
    # refuse a disk with children. We already checked this target ourselves.
    if block and held is not None:
        check_media(held.fileno(), disk_id)
    system.run(["mkfs.vfat", "-I", "-F", "32", "-n", "TUXUTIL", f"--offset={mkfs_offset}",
                target, str(length // 1024)])
    return offset, length


def vfat_offset_arg(start, sector_size):
    """Return (mkfs.vfat --offset, byte offset).

    sfdisk's start and mkfs.vfat --offset both count the disk's logical
    sectors. --offset is not a count of 512-byte sectors: mkfs multiplies it
    by the sector size, so on a 4096-byte disk that conversion formats 56 MiB
    past the partition. mtools still needs the byte offset.
    """
    sector_size = int(sector_size or 512)
    start = int(start)
    if sector_size < 512 or sector_size % 512:
        refuse(f"unexpected sector size {sector_size}")
    return start, start * sector_size


def image_spec(target, offset):
    return f"{target}@@{offset}"


def copy_tree(src, target, offset, held=None, disk_id=None):
    entries = sorted(path for path in Path(src).iterdir())
    # -o: don't prompt when a name already exists. stdin is closed so mtools
    # cannot fall back to an interactive question.
    cmd = ["mcopy", "-b", "-s", "-n", "-o", "-i", image_spec(target, offset), *map(str, entries), "::/"]
    if held is not None:
        check_media(held.fileno(), disk_id)
    system.run(cmd, env=mtools_env(), stdin=subprocess.DEVNULL)


def tree_files(src):
    # Path.rglob can silently skip unreadable directories.
    def visit(folder):
        with os.scandir(folder) as entries:
            for entry in entries:
                if entry.is_dir(follow_symlinks=False):
                    yield from visit(entry.path)
                elif entry.is_file(follow_symlinks=False):
                    yield Path(entry.path)

    files = list(visit(src))
    if not files:
        refuse("ISO extract has no files")
    return files


def verify_tree(src, target, offset, files):
    spec = image_spec(target, offset)
    if not files:
        refuse("ISO extract has no files")
    total = sum(path.stat().st_size for path in files) or 1
    done = 0
    for path in files:
        rel = path.relative_to(src).as_posix()
        # mtools reads [..] as a wildcard, and "[[]" as a plain "[".
        name = rel.replace("[", "[[]")
        proc = subprocess.Popen(
            ["mcopy", "-n", "-i", spec, f"::/{name}", "-"],
            stdout=subprocess.PIPE, stderr=subprocess.PIPE, env=mtools_env(),
        )
        digest = hashlib.sha256()
        assert proc.stdout is not None
        while True:
            chunk = proc.stdout.read(1024 * 1024)
            if not chunk:
                break
            digest.update(chunk)
        _out, err = proc.communicate()
        if proc.returncode != 0:
            refuse(f"could not read back {rel}: {err.decode(errors='replace').strip()}")
        want = sha256_file(path)
        if digest.hexdigest() != want:
            refuse(f"verify failed for {rel}")
        done += path.stat().st_size
        system.progress(80 + int(20 * done / total), "verifying")
    print(f"flash: verified {len(files)} files", flush=True)


def find_named(root, relative):
    current = Path(root)
    for part in relative.split("/"):
        if not current.is_dir():
            return None
        match = next((child for child in current.iterdir() if child.name.lower() == part.lower()), None)
        if match is None:
            return None
        current = match
    return current


def split_oversized_wims(tree):
    sources = find_named(tree, "sources")
    if sources is None:
        refuse("Windows ISO has no sources directory")
    wim = find_named(sources, "install.wim")
    if wim is None or not wim.is_file() or wim.stat().st_size <= FAT32_MAX_FILE:
        esd = find_named(sources, "install.esd")
        if esd is not None and esd.is_file() and esd.stat().st_size > FAT32_MAX_FILE:
            refuse(f"{esd.name} is {esd.stat().st_size} bytes, over the FAT32 limit, and is not a split WIM")
    else:
        system.require_tools(["wimlib-imagex"])
        dest = wim.parent / "install.swm"
        print(f"flash: splitting {wim.name} ({wim.stat().st_size} bytes) into 4000 MiB SWM parts", flush=True)
        system.run(["wimlib-imagex", "split", str(wim), str(dest), "4000"])
        wim.unlink()
        parts = sorted(wim.parent.glob("install*.swm"))
        if not parts:
            refuse("wimlib-imagex split produced no .swm files")
        for part in parts:
            if part.stat().st_size > FAT32_MAX_FILE:
                refuse(f"{part.name} is still over the FAT32 limit")
            print(f"flash: {part.name} {part.stat().st_size} bytes", flush=True)
        system.run(["wimlib-imagex", "info", str(parts[0])])
    files = tree_files(tree)
    for path in files:
        if path.stat().st_size > FAT32_MAX_FILE:
            refuse(f"{path} is over the FAT32 4 GiB limit")
    return files


def extract_iso(iso, dest):
    system.require_tools(["7z"])
    if dest.exists():
        shutil.rmtree(dest)
    dest.mkdir(parents=True)
    system.progress(5, "extracting ISO")
    system.run(["7z", "x", "-y", f"-o{dest}", iso], stdin=subprocess.DEVNULL)


def extracted_root(dest):
    """7z usually extracts the ISO root directly. Sometimes it adds one directory."""
    if find_named(dest, "sources") is not None or find_named(dest, "efi") is not None:
        return dest
    dirs = [path for path in dest.iterdir() if path.is_dir()]
    if len(dirs) == 1 and (find_named(dirs[0], "sources") is not None or find_named(dirs[0], "efi") is not None):
        return dirs[0]
    return dest


def write_windows(iso, device, confirm, verify=True, expect_id=None):
    system.require_tools(["7z", "sfdisk", "mkfs.vfat", "mcopy", "wimlib-imagex"])
    work = make_scratch()
    try:
        tree = work / "extract"
        extract_iso(iso, tree)
        root = extracted_root(tree)
        # 7z invents this for the El Torito image. It is not on the ISO's filesystem.
        shutil.rmtree(root / "[BOOT]", ignore_errors=True)
        system.progress(30, "preparing install images")
        files = split_oversized_wims(root)
        # Extract can take a long time. Unmount and check again before touching the disk.
        plan = prepare_for_write(iso, device, confirm, expect_id)
        payload = sum(path.stat().st_size for path in files)
        # ponytail: 5% is a rough allowance for FAT tables and cluster slack.
        if payload > plan["size"] * 0.95:
            refuse(f"files are {payload} bytes and the target is {plan['size']} bytes")
        with held_device(plan["device"], plan["block"], exclusive=False,
                         checked=plan["stat"], disk_id=plan.get("id")) as dst:
            fd = dst.fileno()
            target = f"/proc/{os.getpid()}/fd/{fd}" if plan["block"] else plan["device"]
            system.progress(45, "partitioning")
            offset, _length = partition_and_format(plan["device"], plan["block"], dst, plan.get("id"))
            system.progress(55, "copying files")
            copy_tree(root, target, offset, dst if plan["block"] else None, plan.get("id"))
            os.fsync(fd)
            drop_cache(fd, target)
            if verify:
                system.progress(80, "verifying")
                verify_tree(root, target, offset, files)
        if plan["block"]:
            # The lock is gone, so the kernel can now see the finished table.
            system.run(["blockdev", "--rereadpt", plan["device"]], check=False)
        system.progress(100, "verified" if verify else "written")
    finally:
        shutil.rmtree(work, ignore_errors=True)


def cmd_list(args):
    rows = list_disks(*load_snapshot())
    if getattr(args, "json", False):
        print(json.dumps(rows), flush=True)
    else:
        for row in rows:
            state = "safe" if row["safe"] else "unsafe"
            print(f"{row['path']}\t{row['size_bytes']}\t{row['transport']}\t{state}\t{row['reason']}")
    return 0


def cmd_write(args):
    if test_mode():
        return cmd_write_root(args)
    # Fail closed before the root prompt when the target is obviously wrong.
    plan = prepare(args.iso, args.device, args.confirm, expect_id=args.expect_id)
    system.run(system.as_root(root_argv(args.iso, args.device, args.confirm, args.no_verify, args.cancel_on_eof, plan["id"])))
    return 0


# Seconds a cancel waits for child tools to exit.
STOP_WAIT = 10


def cancel_on_stdin_eof():
    """Stop this process and its children when stdin closes. The GUI cancels this way, as it can't signal a process running as root."""
    # Its own group, so the kill below can't reach the GUI. A session leader already has one, and setpgrp would fail.
    if os.getpgrp() != os.getpid():
        os.setpgrp()

    def stop(*_):
        # A cancel can land while subprocess is still starting a child. Popen then raises and never kills it,
        # so 7z would go on filling the scratch folder. Signals run between bytecodes, so a child started before this is in the group.
        signal.signal(signal.SIGTERM, signal.SIG_IGN)
        os.killpg(0, signal.SIGTERM)
        # They must be gone before the scratch folder is removed.
        # ponytail: a child that outlives the wait keeps running and can leave scratch behind. SIGKILL
        # to the group would take this process too, so it would need its own child list, and a stuck stick ignores SIGKILL anyway.
        deadline = time.monotonic() + STOP_WAIT
        while time.monotonic() < deadline:
            try:
                if os.waitpid(-1, os.WNOHANG)[0] == 0:
                    time.sleep(0.05)
            except ChildProcessError:
                break
        sys.exit(143)

    signal.signal(signal.SIGTERM, stop)

    def watch():
        try:
            while os.read(0, 4096):
                pass
        except OSError:
            pass
        try:
            print("flash: cancelled; flash the stick again before using it.", flush=True)
        except (OSError, ValueError):
            pass  # The GUI may have closed stdout along with stdin.
        # Repeated, as one that lands just before the main thread blocks wouldn't wake it. stop ignores the rest.
        while True:
            os.kill(os.getpid(), signal.SIGTERM)
            time.sleep(0.2)

    threading.Thread(target=watch, daemon=True).start()


def cmd_write_root(args):
    plan = prepare(args.iso, args.device, args.confirm, expect_id=args.expect_id)
    if system.DRY_RUN:
        print(f"flash: dry-run; not unmounting or writing {plan['device']}", flush=True)
        return 0
    # Turn SIGTERM into an exception so the scratch extract is cleaned up.
    signal.signal(signal.SIGTERM, lambda *_: sys.exit(143))
    # Opt-in only: stdin is /dev/null under cron or a script, and that must not abort the flash.
    if args.cancel_on_eof:
        cancel_on_stdin_eof()
    try:
        mode, _files = detect_mode(plan["iso"])
        if mode == "windows":
            write_windows(args.iso, args.device, args.confirm, verify=not args.no_verify, expect_id=plan["id"])
        else:
            plan = prepare_for_write(args.iso, args.device, args.confirm, plan["id"])
            write_raw(plan["iso"], plan["device"], plan["block"], verify=not args.no_verify,
                      target_size=plan["size"], checked=plan["stat"], disk_id=plan["id"])
    except subprocess.CalledProcessError as err:
        refuse(f"command failed ({err.returncode}): {shlex.join(str(part) for part in err.cmd)}")
    except OSError as err:
        # For example the stick was pulled out. The stick is not usable after this.
        raise SystemExit(f"write failed: {err}")
    return 0


def register(sub):
    parser = sub.add_parser("flash", help="write an ISO to a USB stick")
    commands = parser.add_subparsers(dest="flash_cmd", required=True)

    listing = commands.add_parser("list", help="list whole disks and whether they are safe to flash")
    listing.add_argument("--json", action="store_true")
    listing.set_defaults(func=cmd_list)

    write = commands.add_parser("write", help="write an ISO to a whole disk")
    write.add_argument("iso")
    write.add_argument("device")
    write.add_argument("--confirm", required=True, help="must exactly equal DEVICE")
    write.add_argument("--no-verify", action="store_true", help="skip the read-back check")
    write.add_argument("--cancel-on-eof", action="store_true", help=argparse.SUPPRESS)
    write.add_argument("--expect-id", help="refuse unless DEVICE is still this disk (the id from `flash list --json`)")
    write.set_defaults(func=cmd_write)

    internal = commands.add_parser("_write", help=argparse.SUPPRESS)
    internal.add_argument("iso")
    internal.add_argument("device")
    internal.add_argument("--confirm", required=True)
    internal.add_argument("--no-verify", action="store_true")
    internal.add_argument("--cancel-on-eof", action="store_true")
    internal.add_argument("--expect-id")
    internal.set_defaults(func=cmd_write_root)
