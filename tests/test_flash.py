import hashlib
import io
import json
import os
import shutil
import signal
import stat
import subprocess
import sys
import tempfile
import unittest
from contextlib import redirect_stdout
from pathlib import Path
from unittest import mock

from tuxutil import __version__
from tuxutil import flash, system
from tuxutil.cli import main

ROOT = Path(__file__).resolve().parents[1]


def disk(name, path, size, tran, rm, children=None, model="Disk", fstype=None, mountpoints=None):
    node = {
        "name": name, "path": path, "pkname": None, "type": "disk", "size": size,
        "tran": tran, "rm": rm, "model": model, "fstype": fstype,
        "mountpoints": mountpoints or [],
    }
    if children:
        node["children"] = children
    return node


def part(name, path, parent, size=1024, fstype=None, mountpoints=None, children=None):
    node = {
        "name": name, "path": path, "pkname": parent, "type": "part", "size": size,
        "tran": None, "rm": False, "model": None, "fstype": fstype,
        "mountpoints": mountpoints or [],
    }
    if children:
        node["children"] = children
    return node


def snap(devices, mounts=None, swaps="", zram=()):
    return {"blockdevices": devices}, {"blockdevices": []}, {"filesystems": mounts or []}, swaps, zram


def held(reason):
    if not reason.startswith("holds "):
        return []
    return reason.removeprefix("holds ").split(", ")


class SafetyTest(unittest.TestCase):
    def test_swapfile_on_a_data_mount_blocks_its_disk(self):
        usb = disk("sdx", "/dev/sdx", 8 << 30, "usb", True)
        other = disk("sdy", "/dev/sdy", 8 << 30, "usb", True)
        snapshot = snap([usb, other], [
            {"target": "/", "source": "/dev/sdy"},
            {"target": "/mnt/My Disk", "source": "/dev/sdx[/data]"},
        ], "Filename Type Size Used Priority\n/mnt/My\\040Disk/swap file 128 1 -2\n")
        self.assertIn("swap", flash.reason_for("/dev/sdx", *snapshot))
        self.assertNotIn("swap", flash.reason_for("/dev/sdy", *snapshot))

    def test_nvme_system_disk_refused(self):
        normal, inverse, mounts, swaps, _zram = snap([
            disk("nvme0n1", "/dev/nvme0n1", 4000787030016, "nvme", False, model="Samsung SSD 990", children=[
                part("nvme0n1p1", "/dev/nvme0n1p1", "nvme0n1", fstype="vfat", mountpoints=["/boot"]),
                part("nvme0n1p2", "/dev/nvme0n1p2", "nvme0n1", fstype="ext4", mountpoints=["/", "/home", "/var"]),
            ]),
        ])
        rows = {row["path"]: row for row in flash.list_disks(normal, inverse, mounts, swaps)}
        self.assertFalse(rows["/dev/nvme0n1"]["safe"])
        self.assertEqual(held(rows["/dev/nvme0n1"]["reason"]), ["/", "/boot", "/home", "/var"])
        self.assertFalse(rows["/dev/nvme0n1"]["removable"])
        self.assertEqual(rows["/dev/nvme0n1"]["transport"], "nvme")

    def test_btrfs_subvolumes_refused(self):
        # Mounts come only from findmnt, with the btrfs [subvol] suffix. The
        # partition nodes have no mountpoints, so string-matching the disk is not enough.
        normal, inverse, _mounts, swaps, _zram = snap([
            disk("nvme0n1", "/dev/nvme0n1", 4000, "nvme", False, children=[
                part("nvme0n1p1", "/dev/nvme0n1p1", "nvme0n1", fstype="vfat"),
                part("nvme0n1p2", "/dev/nvme0n1p2", "nvme0n1", fstype="btrfs"),
            ]),
        ])
        mounts = {"filesystems": [{
            "target": "/", "source": "/dev/nvme0n1p2[/@]", "fstype": "btrfs",
            "children": [
                {"target": "/home", "source": "/dev/nvme0n1p2[/@home]", "fstype": "btrfs"},
                {"target": "/var", "source": "/dev/nvme0n1p2[/@var]", "fstype": "btrfs"},
                {"target": "/boot", "source": "/dev/nvme0n1p1", "fstype": "vfat"},
            ],
        }]}
        reason = flash.reason_for("/dev/nvme0n1", normal, inverse, mounts, swaps)
        self.assertCountEqual(held(reason), ["/", "/boot", "/home", "/var"])

    def test_luks_lvm_root_on_usb_refused(self):
        # Normal lsblk shows a bare USB disk. The root mount is on a LUKS/LVM
        # child that only `lsblk -s` connects back to that disk.
        normal = {"blockdevices": [
            disk("sdb", "/dev/sdb", 32_000_000_000, "usb", True, model="Cruzer"),
        ]}
        inverse = {"blockdevices": [{
            "name": "vg-root", "path": "/dev/mapper/vg-root", "type": "lvm", "size": 1000,
            "children": [{
                "name": "luks", "path": "/dev/mapper/luks", "type": "crypt",
                "children": [{
                    "name": "sdb1", "path": "/dev/sdb1", "type": "part",
                    "children": [{
                        "name": "sdb", "path": "/dev/sdb", "type": "disk",
                        "size": 32_000_000_000, "tran": "usb", "rm": True,
                    }],
                }],
            }],
        }]}
        mounts = {"filesystems": [{"target": "/", "source": "/dev/mapper/vg-root", "fstype": "ext4"}]}
        reason = flash.reason_for("/dev/sdb", normal, inverse, mounts, "")
        self.assertEqual(held(reason), ["/"])
        rows = flash.list_disks(normal, inverse, mounts, "")
        self.assertEqual(len(rows), 1)
        self.assertFalse(rows[0]["safe"])

    def test_empty_card_reader_refused(self):
        normal, inverse, mounts, swaps, _zram = snap([
            disk("sda", "/dev/sda", 0, "usb", True, model="Mass-Storage"),
        ])
        row = flash.list_disks(normal, inverse, mounts, swaps)[0]
        self.assertFalse(row["safe"])
        self.assertIn("zero-size", row["reason"])
        self.assertEqual(row["size_bytes"], 0)

    def test_usb_stick_allowed_with_data_mount(self):
        normal, inverse, _mounts, swaps, _zram = snap([
            disk("sdc", "/dev/sdc", 16_000_000_000, "usb", True, model="Ultra", children=[
                part("sdc1", "/dev/sdc1", "sdc", fstype="vfat", mountpoints=["/run/media/user/STICK"]),
            ]),
        ])
        mounts = {"filesystems": [
            {"target": "/run/media/user/STICK", "source": "/dev/sdc1", "fstype": "vfat"},
        ]}
        row = flash.list_disks(normal, inverse, mounts, swaps)[0]
        self.assertTrue(row["safe"], row)
        self.assertEqual(row["reason"], "")
        self.assertTrue(row["removable"])
        self.assertEqual(row["model"], "Ultra")
        # Still safe, but the list says where it is mounted so the GUI can warn and not pre-select it.
        self.assertEqual(row["mounted"], ["/run/media/user/STICK"])
        required = {"path", "model", "size_bytes", "transport", "removable", "safe", "reason", "mounted"}
        self.assertTrue(required <= set(row))
        self.assertIsInstance(row["size_bytes"], int)

    def test_usb_transport_without_removable_flag_allowed(self):
        normal, inverse, mounts, swaps, _zram = snap([
            disk("sdd", "/dev/sdd", 8_000_000_000, "usb", False, model="Enclosure"),
        ])
        row = flash.list_disks(normal, inverse, mounts, swaps)[0]
        self.assertTrue(row["safe"], row)
        self.assertFalse(row["removable"])

    def test_internal_disk_at_run_media_refused(self):
        normal, inverse, mounts, swaps, _zram = snap([
            disk("nvme1n1", "/dev/nvme1n1", 4000, "nvme", False, children=[
                part("nvme1n1p1", "/dev/nvme1n1p1", "nvme1n1", mountpoints=["/run/media/user/storage"]),
            ]),
        ])
        row = flash.list_disks(normal, inverse, mounts, swaps)[0]
        self.assertFalse(row["safe"])
        self.assertIn("not removable", row["reason"])

    def test_usb_mounted_at_opt_refused(self):
        normal, inverse, mounts, swaps, _zram = snap([
            disk("sde", "/dev/sde", 8000, "usb", True, children=[
                part("sde1", "/dev/sde1", "sde", mountpoints=["/opt"]),
            ]),
        ])
        self.assertEqual(
            flash.reason_for("/dev/sde", normal, inverse, mounts, swaps),
            "holds /opt",
        )

    def test_swap_on_usb_refused(self):
        normal, inverse, mounts, swaps, _zram = snap(
            [disk("sdf", "/dev/sdf", 8000, "usb", True, children=[
                part("sdf1", "/dev/sdf1", "sdf", fstype="swap"),
            ])],
            swaps="Filename Type Size Used Priority\n/dev/sdf1 partition 100 0 -2\n",
        )
        self.assertIn("swap", held(flash.reason_for("/dev/sdf", normal, inverse, mounts, swaps)))

    def test_partition_and_rom_are_not_targets(self):
        normal, inverse, mounts, swaps, _zram = snap([
            disk("sdc", "/dev/sdc", 16_000_000_000, "usb", True, children=[
                part("sdc1", "/dev/sdc1", "sdc"),
            ]),
            {"name": "sr0", "path": "/dev/sr0", "type": "rom", "size": 100, "tran": "usb", "rm": True,
             "model": "DVD", "mountpoints": []},
        ])
        rows = flash.list_disks(normal, inverse, mounts, swaps)
        self.assertEqual([row["path"] for row in rows], ["/dev/sdc"])
        self.assertEqual(flash.reason_for("/dev/sdc1", normal, inverse, mounts, swaps), "not a whole disk")

    def test_iso_on_target_refused(self):
        normal, inverse, _mounts, swaps, _zram = snap([
            disk("sdc", "/dev/sdc", 16_000_000_000, "usb", True, children=[
                part("sdc1", "/dev/sdc1", "sdc"),
            ]),
            disk("nvme0n1", "/dev/nvme0n1", 4000, "nvme", False, children=[
                part("nvme0n1p2", "/dev/nvme0n1p2", "nvme0n1"),
            ]),
        ])
        mounts = {"filesystems": [
            {"target": "/", "source": "/dev/nvme0n1p2", "fstype": "ext4", "children": [
                {"target": "/run/media/user/STICK", "source": "/dev/sdc1", "fstype": "vfat"},
            ]},
        ]}
        on_stick = flash.reason_for(
            "/dev/sdc", normal, inverse, mounts, swaps, iso="/run/media/user/STICK/os.iso",
        )
        self.assertIn("ISO file resides", on_stick)
        elsewhere = flash.reason_for(
            "/dev/sdc", normal, inverse, mounts, swaps, iso="/home/user/os.iso",
        )
        self.assertEqual(elsewhere, "")

    def test_raid_across_two_disks_blocks_both(self):
        inverse = {"blockdevices": [{
            "name": "md0", "path": "/dev/md0", "type": "raid1", "size": 100,
            "children": [
                {"name": "nvme0n1", "path": "/dev/nvme0n1", "type": "disk", "size": 100, "tran": "nvme", "rm": False},
                {"name": "sdb", "path": "/dev/sdb", "type": "disk", "size": 100, "tran": "usb", "rm": True},
            ],
        }]}
        normal = {"blockdevices": [
            disk("nvme0n1", "/dev/nvme0n1", 100, "nvme", False),
            disk("sdb", "/dev/sdb", 100, "usb", True),
        ]}
        mounts = {"filesystems": [{"target": "/", "source": "/dev/md0", "fstype": "ext4"}]}
        self.assertEqual(flash.reason_for("/dev/sdb", normal, inverse, mounts, ""), "holds /")

    def test_unplaceable_root_mount_blocks_every_disk(self):
        normal, inverse, _mounts, swaps, _zram = snap([disk("sdb", "/dev/sdb", 100, "usb", True)])
        mounts = {"filesystems": [{"target": "/", "source": "/dev/root", "fstype": "ext4"}]}
        self.assertFalse(flash.list_disks(normal, inverse, mounts, swaps)[0]["safe"])

    def test_loop_mount_does_not_block(self):
        normal, inverse, _mounts, swaps, _zram = snap([
            disk("sdb", "/dev/sdb", 100, "usb", True),
            {"name": "loop0", "path": "/dev/loop0", "type": "loop", "size": 10},
        ])
        mounts = {"filesystems": [{"target": "/opt/iso", "source": "/dev/loop0", "fstype": "iso9660"}]}
        self.assertTrue(flash.list_disks(normal, inverse, mounts, swaps)[0]["safe"])

    def test_cli_list_json(self):
        normal, inverse, mounts, swaps, _zram = snap([
            disk("sdc", "/dev/sdc", 100, "usb", True, model="Ultra"),
        ])
        buf = io.StringIO()
        with mock.patch.object(flash, "load_snapshot", return_value=(normal, inverse, mounts, swaps)):
            with redirect_stdout(buf):
                code = main(["flash", "list", "--json"])
        self.assertEqual(code, 0)
        rows = json.loads(buf.getvalue())
        self.assertEqual(rows[0]["path"], "/dev/sdc")
        self.assertTrue(rows[0]["safe"])


class ZramBackingTest(unittest.TestCase):
    """zram can back its writeback store with a real partition: /sys/block/zramN/backing_dev.

    That partition shows no mount and no swap, so without this check its disk
    reads as safe and flashing it destroys the live store.
    """

    def test_backing_partition_blocks_its_disk(self):
        rows = flash.list_disks(*snap(
            [disk("sdb", "/dev/sdb", 16_000_000_000, "usb", True, model="Ultra", children=[
                part("sdb2", "/dev/sdb2", "sdb"),
            ])],
            zram=("/dev/sdb2",),
        ))
        self.assertFalse(rows[0]["safe"], rows)
        self.assertIn("zram writeback", rows[0]["reason"])

    def test_backing_whole_disk_blocks_itself(self):
        rows = flash.list_disks(*snap(
            [disk("sdc", "/dev/sdc", 32_000_000_000, "usb", True, model="Big")],
            zram=("/dev/sdc",),
        ))
        self.assertFalse(rows[0]["safe"], rows)
        self.assertIn("zram writeback", rows[0]["reason"])

    def test_backing_by_id_symlink_resolves_to_its_disk(self):
        # /dev/disk/by-id/... is a symlink to the partition node. canon (realpath)
        # must resolve it, or the label lands nowhere and blocks every disk.
        mapping = {"/dev/disk/by-id/usb-Ultra_0001-part2": "/dev/sdb2"}
        with mock.patch.object(flash.os.path, "realpath", side_effect=lambda p, *a, **k: mapping.get(p, p)):
            rows = flash.list_disks(*snap(
                [disk("sdb", "/dev/sdb", 16_000_000_000, "usb", True, model="Ultra", children=[
                    part("sdb2", "/dev/sdb2", "sdb"),
                ]), disk("sdc", "/dev/sdc", 8000, "usb", True, model="Other")],
                zram=("/dev/disk/by-id/usb-Ultra_0001-part2",),
            ))
        by_disk = {row["path"]: row for row in rows}
        self.assertFalse(by_disk["/dev/sdb"]["safe"], by_disk["/dev/sdb"])
        self.assertIn("zram writeback", by_disk["/dev/sdb"]["reason"])
        self.assertTrue(by_disk["/dev/sdc"]["safe"], by_disk["/dev/sdc"])

    def test_loop_backing_blocks_every_disk(self):
        # A loop store's file may live on a stick mounted under /mnt, which is
        # only a data mount, so an unplaceable loop store must block every disk.
        rows = flash.list_disks(*snap(
            [disk("sdb", "/dev/sdb", 16_000_000_000, "usb", True, model="Ultra"),
             {"name": "loop0", "path": "/dev/loop0", "type": "loop", "size": 10}],
            zram=("/dev/loop0",),
        ))
        self.assertFalse(rows[0]["safe"], rows)
        self.assertIn("zram writeback", rows[0]["reason"])

    def test_without_zram_backing_nothing_is_blocked(self):
        rows = flash.list_disks(*snap(
            [disk("sdb", "/dev/sdb", 16_000_000_000, "usb", True, model="Ultra", children=[
                part("sdb2", "/dev/sdb2", "sdb"),
            ])],
        ))
        self.assertTrue(rows[0]["safe"], rows)

    def test_backing_partition_refused_at_the_write_recheck(self):
        with tempfile.TemporaryDirectory() as tmp:
            iso = Path(tmp, "x.iso")
            iso.write_bytes(b"x" * 1024)
            real_stat = os.stat
            fake = lambda p, *a, **k: os.stat_result((stat.S_IFBLK,) + (0,) * 9) if p == "/dev/sdb" else real_stat(p, *a, **k)
            snapshot = snap([disk("sdb", "/dev/sdb", 8 << 30, "usb", True, children=[
                part("sdb2", "/dev/sdb2", "sdb"),
            ])], zram=("/dev/sdb2",))
            with mock.patch.object(flash, "canon", side_effect=lambda p: p), \
                    mock.patch.object(flash.os, "stat", side_effect=fake):
                with self.assertRaises(SystemExit) as caught:
                    flash.prepare(str(iso), "/dev/sdb", "/dev/sdb", snapshot=snapshot)
            self.assertIn("zram writeback", str(caught.exception))

    def test_backing_dev_read_skips_missing_none_and_unreadable(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "zram0").mkdir()
            (root / "zram0" / "backing_dev").write_text("/dev/sdb2\n")
            (root / "zram1").mkdir()  # no backing_dev file: no writeback configured
            (root / "zram2").mkdir()
            (root / "zram2" / "backing_dev").write_text("none\n")
            (root / "zram3").mkdir()
            (root / "zram3" / "backing_dev").write_text("")  # empty value
            (root / "sdaa").mkdir()  # not a zram device
            (root / "sdaa" / "backing_dev").write_text("/dev/sdb3")
            self.assertEqual(flash.zram_backing_devs(root=root), ["/dev/sdb2"])
            locked = root / "zram4" / "backing_dev"
            locked.parent.mkdir()
            locked.write_text("/dev/sdz9")
            real_read = Path.read_text

            def read_text(path, *args, **kwargs):
                # A mock, not chmod: root reads a mode-000 file anyway.
                if path == locked:
                    raise PermissionError(13, "Permission denied", str(path))
                return real_read(path, *args, **kwargs)

            with mock.patch.object(Path, "read_text", read_text):
                self.assertEqual(flash.zram_backing_devs(root=root), ["/dev/sdb2", flash.UNREADABLE_ZRAM])
        self.assertEqual(flash.zram_backing_devs(root="nonexistent-root"), [])

    def test_an_unreadable_backing_dev_blocks_every_disk(self):
        rows = flash.list_disks(*snap(
            [disk("sdb", "/dev/sdb", 16_000_000_000, "usb", True, model="Ultra"),
             disk("sdc", "/dev/sdc", 32_000_000_000, "usb", True, model="Big")],
            zram=(flash.UNREADABLE_ZRAM,),
        ))
        self.assertTrue(rows)
        for row in rows:
            self.assertFalse(row["safe"], row)
            self.assertIn("zram writeback", row["reason"])


class WriteGuardTest(unittest.TestCase):
    def setUp(self):
        self._env = os.environ.copy()
        self._dry = system.DRY_RUN
        system.DRY_RUN = False
        os.environ.pop(flash.TEST_ENV, None)

    def tearDown(self):
        os.environ.clear()
        os.environ.update(self._env)
        system.DRY_RUN = self._dry

    def test_a_stick_swapped_on_the_same_path_is_refused(self):
        # Picked stick A at /dev/sdb, then B was plugged in and got /dev/sdb.
        picked = flash.list_disks(*snap([dict(disk("sdb", "/dev/sdb", 8 << 30, "usb", True, model="A"), serial="1")])[:2],
                                  {"filesystems": []}, "")[0]["id"]
        swapped = snap([dict(disk("sdb", "/dev/sdb", 8 << 30, "usb", True, model="B"), serial="2")])
        real_stat = os.stat
        with tempfile.TemporaryDirectory() as tmp:
            iso = Path(tmp, "x.iso")
            iso.write_bytes(b"x" * 1024)
            fake = lambda p, *a, **k: os.stat_result((stat.S_IFBLK,) + (0,) * 9) if p == "/dev/sdb" else real_stat(p, *a, **k)
            with mock.patch.object(flash, "canon", side_effect=lambda p: p), mock.patch.object(flash.os, "stat", side_effect=fake):
                with self.assertRaises(SystemExit) as caught:
                    flash.prepare(str(iso), "/dev/sdb", "/dev/sdb", snapshot=swapped, expect_id=picked)
                self.assertIn("no longer the disk you picked", str(caught.exception))
                # The same stick still passes.
                same = snap([dict(disk("sdb", "/dev/sdb", 8 << 30, "usb", True, model="A"), serial="1")])
                self.assertEqual(flash.prepare(str(iso), "/dev/sdb", "/dev/sdb", snapshot=same, expect_id=picked)["device"], "/dev/sdb")

    def test_disk_id_tells_sticks_apart(self):
        ident = lambda model, serial, size=500: flash.disk_id({"size": size, "model": model, "serial": serial})
        self.assertEqual(ident("A", "1"), ident(" A ", "1 "))  # whitespace from lsblk is trimmed
        self.assertNotEqual(ident("A", ""), ident("A", "123"))  # a missing serial is not a wildcard
        self.assertNotEqual(ident("A", "1"), ident("A", "1", size=16))
        # Colons in a model or serial are escaped, so they can't shift the fields.
        self.assertNotEqual(ident("A:B", ""), ident("A", "B:"))

    def test_the_same_stick_is_recognised_without_its_serial(self):
        # Homebrew's lsblk, first in the user's PATH, can't read serials. Root's can.
        self.assertTrue(flash.same_disk("8:Ultra Fit:S1:7", "8:Ultra::7"))
        self.assertFalse(flash.same_disk("8:Ultra:S1:8", "8:Ultra:S1:7"))
        # An id saved before a reboot: the kernel's numbers start again.
        self.assertFalse(flash.same_disk("8:Ultra:S2:7", "8:Ultra:S1:7"))
        self.assertFalse(flash.same_disk("9:Ultra:S1:7", "8:Ultra:S1:7"))
        # Without the kernel's number, everything has to match.
        self.assertTrue(flash.same_disk("8:Ultra:S1", "8:Ultra:S1"))
        self.assertFalse(flash.same_disk("8:Ultra:S1", "8:Ultra:"))
        self.assertFalse(flash.same_disk("8:Ultra:S1:7", "8:Ultra:S1"))
        self.assertFalse(flash.same_disk("8:Ultra:7", "8:Other:7"))

    def test_diskseq_tells_a_swapped_card_apart(self):
        # Same reader, same size: only the kernel's diskseq changes when the card is swapped.
        doc = lambda: {"blockdevices": [disk("sdb", "/dev/sdb", 8 << 30, "usb", True, model="Reader")]}
        with tempfile.TemporaryDirectory() as root:
            no_file = flash.disk_id(flash.add_diskseq(doc(), root)["blockdevices"][0])
            self.assertEqual(no_file, flash.disk_id(doc()["blockdevices"][0]))  # missing file: left out
            Path(root, "sdb").mkdir()
            Path(root, "sdb", "diskseq").write_text("17\n")
            first = flash.disk_id(flash.add_diskseq(doc(), root)["blockdevices"][0])
            Path(root, "sdb", "diskseq").write_text("18\n")
            second = flash.disk_id(flash.add_diskseq(doc(), root)["blockdevices"][0])
        self.assertTrue(first.endswith(":17"), first)
        self.assertNotEqual(first, second)

    def test_unmount_refuses_a_replacement_or_new_system_mount(self):
        dev = "/dev/tuxutiltest0"
        picked = disk("tuxutiltest0", dev, 8 << 30, "usb", True)
        for mount, model in [("/boot", "Disk"), ("/mnt/photos", "Replacement")]:
            with self.subTest(mount=mount):
                current = snap([dict(picked, model=model, mountpoints=[mount])])
                with mock.patch.object(flash, "prepare", return_value={
                        "block": True, "device": dev, "id": flash.disk_id(picked)}), \
                        mock.patch.object(flash, "load_snapshot", return_value=current), \
                        mock.patch.object(flash, "unmount_one") as unmount:
                    with self.assertRaises(SystemExit):
                        flash.prepare_for_write("image.iso", dev, dev)
                    unmount.assert_not_called()

    def test_unmount_never_falls_back_to_a_different_mount(self):
        def fake(cmd, **kwargs):
            return subprocess.CompletedProcess(cmd, 0, "/dev/other\n", "")
        with mock.patch.object(flash.subprocess, "run", side_effect=fake) as run:
            self.assertFalse(flash.unmount_one("/dev/tuxutiltest0", "/mnt/photos"))
            self.assertEqual([c.args[0][0] for c in run.call_args_list], ["findmnt"])

    def test_a_swap_during_unmount_is_refused_by_the_recheck(self):
        stick = lambda model, serial: snap([dict(disk("sdb", "/dev/sdb", 8 << 30, "usb", True, model=model), serial=serial)])
        picked = flash.disk_id(dict(disk("sdb", "/dev/sdb", 8 << 30, "usb", True, model="A"), serial="1"))
        real_stat = os.stat
        with tempfile.TemporaryDirectory() as tmp:
            iso = Path(tmp, "x.iso")
            iso.write_bytes(b"x" * 1024)
            fake = lambda p, *a, **k: os.stat_result((stat.S_IFBLK,) + (0,) * 9) if p == "/dev/sdb" else real_stat(p, *a, **k)
            # Without --expect-id, the disk that passed the first check counts.
            for expect in (picked, None):
                with mock.patch.object(flash, "canon", side_effect=lambda p: p), \
                        mock.patch.object(flash.os, "stat", side_effect=fake), \
                        mock.patch.object(flash, "load_snapshot", side_effect=[stick("A", "1"), stick("B", "2")]), \
                        mock.patch.object(flash, "unmount_target") as unmount:
                    with self.assertRaises(SystemExit) as caught:
                        flash.prepare_for_write(str(iso), "/dev/sdb", "/dev/sdb", expect)
                unmount.assert_called_once()  # the first check passed; the one after unmount refused
                self.assertIn("no longer the disk you picked", str(caught.exception))

    def test_the_root_side_holds_on_to_the_disk_it_checked(self):
        # Unpacking a Windows ISO takes minutes, enough to swap the stick.
        plan = {"iso": "x.iso", "device": "/dev/sdb", "id": "8:A:1"}
        with mock.patch.object(flash, "prepare", return_value=plan), \
                mock.patch.object(flash.signal, "signal"), \
                mock.patch.object(flash, "detect_mode", return_value=("windows", [])), \
                mock.patch.object(flash, "write_windows") as write:
            flash.cmd_write_root(argparse_ns("x.iso", "/dev/sdb", "/dev/sdb"))
        self.assertEqual(write.call_args.kwargs["expect_id"], "8:A:1")

    def test_cmd_write_hands_the_checked_disk_to_the_root_side(self):
        args = argparse_ns("x.iso", "/dev/sdb", "/dev/sdb")
        with mock.patch.object(flash, "test_mode", return_value=False), \
                mock.patch.object(flash, "prepare", return_value={"id": "8:A:1"}), \
                mock.patch.object(system, "as_root", side_effect=lambda argv: argv), \
                mock.patch.object(system, "run") as run:
            flash.cmd_write(args)
        argv = run.call_args.args[0]
        self.assertEqual(argv[argv.index("--expect-id") + 1], "8:A:1")

    def test_root_argv_passes_the_picked_disk(self):
        argv = flash.root_argv("/tmp/x.iso", "/dev/sdb", "/dev/sdb", expect_id="8:A:1")
        self.assertEqual(argv[-2:], ["--expect-id", "8:A:1"])

    def test_confirm_must_match_exactly(self):
        with self.assertRaises(SystemExit) as caught:
            flash.prepare("missing.iso", "/dev/sdb", "/dev/sdc")
        self.assertIn("confirm", str(caught.exception))
        with mock.patch.object(system, "as_root", side_effect=AssertionError("escalated")):
            with self.assertRaises(SystemExit):
                flash.cmd_write(argparse_ns("missing.iso", "/dev/sdb", "/dev/sdc"))

    def test_test_mode_refuses_dev_and_does_not_escalate(self):
        os.environ[flash.TEST_ENV] = "1"
        with mock.patch.object(system, "as_root", side_effect=AssertionError("escalated")):
            with self.assertRaises(SystemExit) as caught:
                flash.cmd_write(argparse_ns("missing.iso", "/dev/sda", "/dev/sda"))
        self.assertIn("/dev", str(caught.exception))
        with tempfile.TemporaryDirectory() as tmp:
            link = Path(tmp) / ".work" / "stick"
            link.parent.mkdir()
            link.symlink_to("/dev/sda")
            iso = link.parent / "tiny.iso"
            iso.write_bytes(b"iso")
            with self.assertRaises(SystemExit) as caught:
                flash.prepare(str(iso), str(link), str(link))
            self.assertIn("/dev", str(caught.exception))

    def test_test_mode_refuses_file_outside_work_and_zero_size(self):
        os.environ[flash.TEST_ENV] = "1"
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            iso = root / "tiny.iso"
            iso.write_bytes(b"iso-bytes")
            outside = root / "disk.img"
            outside.write_bytes(b"\0" * 64)
            with self.assertRaises(SystemExit) as caught:
                flash.prepare(str(iso), str(outside), str(outside))
            self.assertIn(".work", str(caught.exception))
            target = root / ".work" / "empty.img"
            target.parent.mkdir()
            target.write_bytes(b"")
            with self.assertRaises(SystemExit) as caught:
                flash.prepare(str(iso), str(target), str(target))
            self.assertIn("zero-size", str(caught.exception))

    def test_oversized_image_refused(self):
        os.environ[flash.TEST_ENV] = "1"
        with tempfile.TemporaryDirectory() as tmp:
            work = Path(tmp) / ".work"
            work.mkdir()
            iso = work / "big.iso"
            iso.write_bytes(b"x" * 200)
            target = work / "small.img"
            target.write_bytes(b"\0" * 100)
            with self.assertRaises(SystemExit) as caught:
                flash.prepare(str(iso), str(target), str(target))
            self.assertIn("200", str(caught.exception))

    def test_file_target_does_not_escalate(self):
        os.environ[flash.TEST_ENV] = "1"
        with tempfile.TemporaryDirectory() as tmp:
            work = Path(tmp) / ".work"
            work.mkdir()
            iso = work / "tiny.iso"
            iso.write_bytes(b"x" * 32)
            target = work / "disk.img"
            target.write_bytes(b"\0" * 64)
            with mock.patch.object(system, "as_root", side_effect=AssertionError("escalated")):
                with mock.patch.object(flash, "detect_mode", return_value=("raw", [])):
                    with mock.patch.object(flash, "write_raw") as write_raw:
                        code = flash.cmd_write(argparse_ns(str(iso), str(target), str(target)))
            self.assertEqual(code, 0)
            write_raw.assert_called_once()

    def run_real_writer(self, stdin, *flags):
        """Start the real CLI on a large sparse ISO and a regular file. Returns its process and the file."""
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        work = Path(tmp.name) / ".work"
        work.mkdir()
        iso, target = work / "big.iso", work / "disk.img"
        size = 64 * 1024 * 1024
        with open(iso, "wb") as handle:
            handle.truncate(size - 3)
            handle.seek(0, os.SEEK_END)
            handle.write(b"END")
        with open(target, "wb") as handle:
            handle.truncate(size)
        # 7z may be missing in CI and can't read this file anyway, so only the mode check is faked.
        code = ("import sys; from unittest import mock; from tuxutil import flash; from tuxutil.cli import main;"
                "mock.patch.object(flash, 'detect_mode', return_value=('raw', [])).start(); sys.exit(main(sys.argv[1:]))")
        proc = subprocess.Popen(
            [sys.executable, "-c", code, "flash", "write", str(iso), str(target), "--confirm", str(target), "--no-verify", *flags],
            stdin=stdin, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, cwd=ROOT,
            env={**os.environ, flash.TEST_ENV: "1"},
        )
        self.addCleanup(proc.stdout.close)
        return proc, target

    def test_cancel_with_broken_stdout(self):
        with mock.patch.object(flash.os, "getpgrp", return_value=os.getpid()), \
                mock.patch.object(flash.signal, "signal"), mock.patch.object(flash.threading, "Thread") as thread:
            flash.cancel_on_stdin_eof()
        with mock.patch.object(flash.os, "read", return_value=b""), \
                mock.patch("builtins.print", side_effect=BrokenPipeError), \
                mock.patch.object(flash.os, "kill", side_effect=SystemExit) as kill:
            with self.assertRaises(SystemExit):
                thread.call_args.kwargs["target"]()
            kill.assert_called_once_with(os.getpid(), signal.SIGTERM)

    def test_closing_stdin_stops_the_real_writer(self):
        proc, target = self.run_real_writer(subprocess.PIPE, "--cancel-on-eof")
        output, _ = proc.communicate(timeout=60)  # Closes stdin.
        self.assertEqual(proc.returncode, 143, output)
        self.assertIn("cancelled", output)
        self.assertFalse(target.read_bytes().endswith(b"END"))

    def test_cancel_also_stops_a_child_nobody_is_waiting_for(self):
        # What a cancel leaves behind if it lands while subprocess is still starting 7z.
        code = ("import subprocess, time; from tuxutil import flash; flash.cancel_on_stdin_eof();"
                "print(subprocess.Popen(['sleep', '60']).pid, flush=True); time.sleep(60)")
        proc = subprocess.Popen([sys.executable, "-c", code], stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True, cwd=ROOT)
        self.addCleanup(proc.stdout.close)
        child = int(proc.stdout.readline())
        proc.stdin.close()
        self.assertEqual(proc.wait(timeout=20), 143)
        with self.assertRaises(ProcessLookupError):
            os.kill(child, 0)

    def test_cancel_gives_up_on_a_child_that_ignores_sigterm(self):
        code = ("import subprocess, time; from tuxutil import flash; flash.STOP_WAIT = 0.3; flash.cancel_on_stdin_eof();"
                "subprocess.Popen(['sh', '-c', 'trap \"\" TERM; echo up; exec sleep 60']); time.sleep(60)")
        proc = subprocess.Popen([sys.executable, "-c", code], stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True, cwd=ROOT)
        self.addCleanup(proc.stdout.close)
        self.addCleanup(os.killpg, proc.pid, signal.SIGKILL)
        self.assertEqual(proc.stdout.readline().strip(), "up")
        proc.stdin.close()
        self.assertEqual(proc.wait(timeout=20), 143)

    def test_closed_stdin_cannot_stop_a_flash_unless_asked(self):
        proc, target = self.run_real_writer(subprocess.DEVNULL)
        output, _ = proc.communicate(timeout=60)
        self.assertEqual(proc.returncode, 0, output)
        self.assertNotIn("cancelled", output)
        self.assertTrue(target.read_bytes().endswith(b"END"))

    def test_failed_inspector_never_starts_a_write(self):
        os.environ[flash.TEST_ENV] = "1"
        with tempfile.TemporaryDirectory() as tmp:
            work = Path(tmp, ".work")
            work.mkdir()
            iso, target = work / "x.iso", work / "disk.img"
            iso.write_bytes(b"new")
            for tool, status in (("7z", -signal.SIGKILL), ("xorriso", -signal.SIGKILL), ("xorriso", 5)):
                target.write_bytes(b"keep")
                def fake(cmd, **kwargs):
                    code = status if cmd[0] == tool else 0
                    return subprocess.CompletedProcess(cmd, code, "System area summary: MBR\n", "")
                with self.subTest(tool=tool, status=status), mock.patch.object(system, "require_tools"), \
                        mock.patch.object(flash.signal, "signal"), \
                        mock.patch.object(flash.subprocess, "run", side_effect=fake):
                    with self.assertRaisesRegex(SystemExit, tool):
                        flash.cmd_write_root(argparse_ns(str(iso), str(target), str(target)))
                    self.assertEqual(target.read_bytes(), b"keep")

    def test_iso_grown_while_waiting_for_the_disk_does_not_overwrite_it(self):
        os.environ[flash.TEST_ENV] = "1"
        with tempfile.TemporaryDirectory() as tmp:
            work = Path(tmp, ".work")
            work.mkdir()
            iso, target = work / "x.iso", work / "disk.img"
            iso.write_bytes(b"new")
            target.write_bytes(b"keep")
            check = flash.prepare_for_write
            def grow(*args):
                plan = check(*args)
                iso.write_bytes(b"too big")
                return plan
            with mock.patch.object(flash, "prepare_for_write", side_effect=grow), \
                    mock.patch.object(flash.signal, "signal"), \
                    mock.patch.object(flash, "detect_mode", return_value=("raw", [])):
                with self.assertRaisesRegex(SystemExit, "7 bytes"):
                    flash.cmd_write_root(argparse_ns(str(iso), str(target), str(target)))
            self.assertEqual(target.read_bytes(), b"keep")

    def test_raw_write_refuses_a_replacement_during_lock_wait(self):
        with tempfile.TemporaryDirectory() as tmp:
            work = Path(tmp, ".work")
            work.mkdir()
            iso, target = work / "x.iso", work / "disk.img"
            iso.write_bytes(b"new")
            target.write_bytes(b"old")

            def swap(fd, operation):
                target.rename(work / "unplugged")
                target.write_bytes(b"keep")

            # Exercise the block-device lock path on regular files only.
            with mock.patch.object(flash, "assert_writable_target", return_value=str(target)), \
                    mock.patch.object(flash.fcntl, "flock", side_effect=swap) as lock:
                with self.assertRaisesRegex(SystemExit, "changed"):
                    flash.write_raw(str(iso), str(target), True, verify=False)
            lock.assert_called_once()
            self.assertEqual(target.read_bytes(), b"keep")
            self.assertEqual((work / "unplugged").read_bytes(), b"old")

    def test_recheck_card_before_each_windows_write(self):
        with tempfile.TemporaryDirectory() as tmp:
            work = Path(tmp, ".work")
            work.mkdir()
            os.environ[flash.WORK_ENV] = str(work)
            target = work / "disk.img"
            target.write_bytes(b"old" * 1000)
            plan = {"block": True, "size": 3000, "device": str(target), "stat": target.stat(), "id": "3000:R:S:17"}
            table = {"partitiontable": {"partitions": [{"start": 2048, "size": 4096}]}}

            def extract(_iso, dest):
                (dest / "sources").mkdir(parents=True)
                (dest / "sources/install.wim").write_bytes(b"wim")

            def tool(cmd, **kwargs):
                if cmd[0] in ("sfdisk", "mkfs.vfat", "mcopy"):
                    writes.append(cmd[0])

            def sequence(fd, request, buf):
                return (18 if len(writes) == swap_after else 17).to_bytes(8, sys.byteorder)

            with mock.patch.object(flash, "assert_writable_target", return_value=str(target)), \
                    mock.patch.object(flash, "prepare_for_write", return_value=plan), \
                    mock.patch.object(flash, "extract_iso", extract), mock.patch.object(system, "require_tools"), \
                    mock.patch.object(flash, "capture", return_value=json.dumps(table)), \
                    mock.patch.object(flash.fcntl, "ioctl", side_effect=sequence), \
                    mock.patch.object(system, "run", side_effect=tool):
                for swap_after in (1, 2, None):
                    writes = []
                    with self.subTest(swap_after=swap_after):
                        if swap_after:
                            with self.assertRaisesRegex(SystemExit, "diskseq"):
                                flash.write_windows("win.iso", str(target), str(target), verify=False)
                        else:
                            flash.write_windows("win.iso", str(target), str(target), verify=False)
                        self.assertEqual(writes, ["sfdisk", "mkfs.vfat", "mcopy"][:swap_after])

    def test_windows_tools_keep_the_same_target_after_partitioning(self):
        with tempfile.TemporaryDirectory() as tmp:
            work = Path(tmp, ".work")
            work.mkdir()
            os.environ[flash.WORK_ENV] = str(work)
            target = work / "disk.img"
            target.write_bytes(b"old" * 1000)
            plan = {"block": True, "size": 3000, "device": str(target), "stat": target.stat()}

            def extract(_iso, dest):
                (dest / "sources").mkdir(parents=True)
                (dest / "sources/install.wim").write_bytes(b"wim")

            def tool(cmd, **kwargs):
                if cmd[0] == "sfdisk":
                    target.rename(work / "unplugged")
                    target.write_bytes(b"keep")
                if cmd[0] in {"sfdisk", "mkfs.vfat", "mcopy"}:
                    path = cmd[-1] if cmd[0] == "sfdisk" else cmd[-2]
                    if cmd[0] == "mcopy":
                        path = cmd[cmd.index("-i") + 1].split("@@")[0]
                    self.assertTrue(os.path.samefile(path, work / "unplugged"), cmd)

            table = {"partitiontable": {"partitions": [{"start": 2048, "size": 4096}]}}
            with mock.patch.object(flash, "assert_writable_target", return_value=str(target)), \
                    mock.patch.object(flash, "prepare_for_write", return_value=plan), \
                    mock.patch.object(flash, "extract_iso", extract), \
                    mock.patch.object(flash, "capture", return_value=json.dumps(table)), \
                    mock.patch.object(system, "require_tools"), mock.patch.object(system, "run", side_effect=tool):
                flash.write_windows("win.iso", str(target), str(target), verify=False)
            self.assertEqual(target.read_bytes(), b"keep")

    def test_changed_raw_source_is_not_verified(self):
        os.environ[flash.TEST_ENV] = "1"
        with tempfile.TemporaryDirectory() as tmp:
            work = Path(tmp, ".work")
            work.mkdir()
            iso, target = work / "x.iso", work / "stick"
            for verify in (True, False):
                iso.write_bytes(b"new")
                target.write_bytes(b"keep")
                def change(_fd):
                    if verify:
                        iso.write_bytes(b"new data")
                    else:
                        os.utime(iso, ns=(0, 0))
                with mock.patch.object(os, "fsync", side_effect=change), self.assertRaisesRegex(SystemExit, "changed"):
                    flash.write_raw(str(iso), str(target), False, verify)
                self.assertEqual(target.read_bytes(), b"newp")

    def test_tree_listing_error_is_fatal(self):
        with mock.patch.object(os, "scandir", side_effect=PermissionError):
            with self.assertRaises(PermissionError):
                flash.tree_files("extract")

    def test_empty_extract_is_refused_before_copy(self):
        with tempfile.TemporaryDirectory() as tmp:
            tree = Path(tmp)
            (tree / "sources").mkdir()
            with self.assertRaisesRegex(SystemExit, "no files"):
                flash.split_oversized_wims(tree)

    def test_missing_scratch_file_cannot_pass_verification(self):
        os.environ[flash.TEST_ENV] = "1"
        with tempfile.TemporaryDirectory() as tmp:
            work = Path(tmp, ".work")
            work.mkdir()
            os.environ[flash.WORK_ENV] = str(work)
            iso, target = work / "x.iso", work / "stick"
            iso.write_bytes(b"iso")
            target.write_bytes(b"disk")

            def extract(_iso, tree):
                (tree / "sources").mkdir(parents=True)
                (tree / "sources/install.wim").write_bytes(b"x")

            def copy(tree, *_):
                (tree / "sources/install.wim").unlink()

            with mock.patch.object(system, "require_tools"), mock.patch.object(flash, "extract_iso", extract), \
                    mock.patch.object(flash, "partition_and_format", return_value=(0, 4)), \
                    mock.patch.object(flash, "copy_tree", copy), self.assertRaises(FileNotFoundError):
                flash.write_windows(str(iso), str(target), str(target))

    def test_same_reader_new_card_is_refused_after_lock(self):
        with tempfile.TemporaryDirectory() as tmp:
            target = Path(tmp, "disk.img")
            target.write_bytes(b"keep")
            plan = {"block": True, "stat": target.stat(), "id": "4:Reader:S:17",
                    "size": 4, "device": str(target), "iso": str(Path(tmp, "x.iso"))}
            Path(plan["iso"]).write_bytes(b"new")
            with mock.patch.object(flash, "prepare", return_value=plan), \
                    mock.patch.object(flash, "prepare_for_write", return_value=plan), \
                    mock.patch.object(flash, "assert_writable_target", return_value=str(target)), \
                    mock.patch.object(flash, "detect_mode", return_value=("raw", [])), \
                    mock.patch.object(flash.signal, "signal"), mock.patch.object(flash.fcntl, "flock") as lock, \
                    mock.patch.object(flash.fcntl, "ioctl") as ioctl:
                def read_seq(fd, request, buf):
                    lock.assert_called_once_with(fd, flash.fcntl.LOCK_EX)
                    self.assertEqual(request, 0x80081280)
                    return (18).to_bytes(8, sys.byteorder)
                ioctl.side_effect = read_seq
                with self.assertRaisesRegex(SystemExit, "diskseq"):
                    flash.cmd_write_root(argparse_ns(plan["iso"], str(target), str(target)))
                self.assertEqual(target.read_bytes(), b"keep")

    def test_raw_write_round_trip(self):
        os.environ[flash.TEST_ENV] = "1"
        with tempfile.TemporaryDirectory() as tmp:
            work = Path(tmp) / ".work"
            work.mkdir()
            payload = os.urandom(64 * 1024)
            iso = work / "payload.iso"
            iso.write_bytes(payload)
            target = work / "disk.img"
            target.write_bytes(b"\0" * len(payload))
            flash.write_raw(str(iso), str(target), False, verify=True)
            self.assertEqual(target.read_bytes(), payload)

    def test_dry_run_root_side_never_unmounts_or_writes(self):
        system.DRY_RUN = True
        plan = {"device": "/dev/sdz", "block": True}
        with mock.patch.object(flash, "prepare", return_value=plan), \
                mock.patch.object(flash, "unmount_target", side_effect=AssertionError("unmounted")), \
                mock.patch.object(flash, "write_raw", side_effect=AssertionError("wrote")):
            with redirect_stdout(io.StringIO()):
                self.assertEqual(flash.cmd_write_root(argparse_ns("a.iso", "/dev/sdz", "/dev/sdz")), 0)

    def test_dry_run_list_still_reads_disks(self):
        system.DRY_RUN = True
        with mock.patch.object(system, "query") as query:
            query.return_value = subprocess.CompletedProcess([], 0, '{"blockdevices": []}', "")
            self.assertEqual(flash.capture(["lsblk"]), '{"blockdevices": []}')

    def test_too_small_target_refused_before_it_is_wiped(self):
        os.environ[flash.TEST_ENV] = "1"
        with tempfile.TemporaryDirectory() as tmp:
            work = Path(tmp) / ".work"
            work.mkdir()
            os.environ[flash.WORK_ENV] = str(work)
            iso = work / "win.iso"
            iso.write_bytes(b"x" * 8)
            target = work / "stick.img"
            target.write_bytes(b"\0" * 1024)

            def fake_extract(_iso, dest):
                (dest / "sources").mkdir(parents=True)
                (dest / "sources" / "boot.wim").write_bytes(b"x" * 4096)

            with mock.patch.object(flash, "extract_iso", fake_extract), \
                    mock.patch.object(flash, "partition_and_format", side_effect=AssertionError("wiped")), \
                    mock.patch.object(system, "require_tools"), redirect_stdout(io.StringIO()):
                with self.assertRaises(SystemExit) as caught:
                    flash.write_windows(str(iso), str(target), str(target))
            self.assertIn("4096", str(caught.exception))
            self.assertEqual([p.name for p in work.glob("tuxutil-flash-*")], [])

    def test_root_argv_embeds_package_path_and_imports(self):
        argv = flash.root_argv("/tmp/x.iso", "/dev/sdb", "/dev/sdb", no_verify=True)
        parent = str(Path(flash.__file__).resolve().parent.parent)
        self.assertEqual(argv[0], system.self_cmd()[0])
        self.assertEqual(argv[1:3], ["-I", "-c"])
        self.assertIn(parent, argv[3])
        self.assertNotIn("PYTHONPATH", " ".join(argv))
        self.assertNotIn(flash.TEST_ENV, " ".join(argv))
        self.assertEqual(argv[4:7], ["flash", "_write", str(Path("/tmp/x.iso").resolve())])
        self.assertIn("--confirm", argv)
        self.assertIn("--no-verify", argv)
        self.assertEqual(argv.count("/dev/sdb"), 2)
        wrapped = system.as_root(argv)
        self.assertIsInstance(wrapped, list)
        self.assertNotIn("sh", wrapped)
        self.assertNotIn("-c", [wrapped[0]])
        self.assertTrue(all(isinstance(part, str) for part in wrapped))
        env = os.environ.copy()
        env.pop("PYTHONPATH", None)
        proc = subprocess.run(
            [*argv[:4], "--version"], cwd="/", env=env, capture_output=True, text=True, check=False,
        )
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertIn(__version__, proc.stdout)

    def test_root_argv_ignores_hostile_files_in_the_current_folder(self):
        """sudo and doas keep the caller's folder, so a json.py there would otherwise run as root."""
        argv = flash.root_argv("/tmp/x.iso", "/dev/sdb", "/dev/sdb")
        with tempfile.TemporaryDirectory() as tmp:
            marker = Path(tmp) / "ran"
            (Path(tmp) / "json.py").write_text(f"open({str(marker)!r}, 'w').close()\n")
            (Path(tmp) / "argparse.py").write_text(f"open({str(marker)!r}, 'w').close()\n")
            # PYTHONPATH=. reaches the child under sudo -E or env_keep, and comes back as an absolute path.
            for pythonpath in (None, ".", tmp):
                env = os.environ.copy()
                env.pop("PYTHONPATH", None)
                if pythonpath:
                    env["PYTHONPATH"] = pythonpath
                proc = subprocess.run([*argv[:4], "--version"], cwd=tmp, env=env, capture_output=True, text=True, check=False)
                self.assertEqual(proc.returncode, 0, proc.stderr)
                self.assertIn(__version__, proc.stdout)
                self.assertFalse(marker.exists(), pythonpath)

    def test_mode_prefers_hybrid_raw(self):
        self.assertEqual(flash.mode_from_flags(True, True), "raw")
        self.assertEqual(flash.mode_from_flags(True, False), "raw")
        self.assertEqual(flash.mode_from_flags(False, True), "windows")
        self.assertEqual(flash.mode_from_flags(False, False), "raw")

    def test_vfat_offset_stays_in_logical_sectors_on_a_4k_disk(self):
        # mkfs.vfat --offset uses the disk's logical sectors, same as sfdisk start.
        # On a 4096-byte disk, start 2048 is 8 MiB. Telling mkfs 16384 would
        # format 64 MiB in, 56 MiB past the partition, while mtools copies at 8 MiB.
        self.assertEqual(flash.vfat_offset_arg(2048, 512), (2048, 2048 * 512))
        self.assertEqual(flash.vfat_offset_arg(2048, 4096), (2048, 2048 * 4096))

    def test_windows_install_names(self):
        records = [
            {"Path": "README.TXT", "Size": "10"},
            {"Path": "sources/install.wim", "Size": "8158846937"},
            {"Path": "sources/boot.wim", "Size": "100"},
            {"Path": "sources/install.swm", "Size": "20", "Folder": "-"},
        ]
        found = flash.windows_install_files(records)
        self.assertEqual([item[0] for item in found], ["sources/install.wim", "sources/install.swm"])
        self.assertGreater(found[0][1], flash.FAT32_MAX_FILE)


@unittest.skipUnless(
    all(shutil.which(tool) for tool in ("sfdisk", "mkfs.vfat", "mcopy")),
    "sfdisk, mkfs.vfat and mcopy are required",
)
class FatCopyTest(unittest.TestCase):
    def test_copy_and_verify_on_image_file(self):
        os.environ[flash.TEST_ENV] = "1"
        try:
            with tempfile.TemporaryDirectory() as tmp:
                root = Path(tmp)
                work = root / ".work"
                src = work / "tree"
                (src / "efi" / "boot").mkdir(parents=True)
                (src / "sources").mkdir()
                (src / "efi" / "boot" / "bootx64.efi").write_bytes(b"signed-bootloader")
                (src / "sources" / "boot.wim").write_bytes(b"boot-wim-bytes")
                (src / "setup.exe").write_bytes(b"setup")
                (src / "sources" / "net [RTL8111].inf").write_bytes(b"driver")
                target = work / "disk.img"
                target.write_bytes(b"\0" * (64 * 1024 * 1024))
                with mock.patch.object(system, "run", wraps=system.run) as run:
                    _offset, length = flash.partition_and_format(str(target), False)
                # A stick with old partitions has child nodes, which image files never show.
                self.assertIn("-I", next(c.args[0] for c in run.call_args_list if c.args[0][0] == "mkfs.vfat"))
                self.assertGreater(length, 32 * 1024 * 1024)
                # Windows does not mount an EFI System Partition, so Setup would fail.
                table = json.loads(subprocess.check_output(["sfdisk", "--json", str(target)]))
                self.assertEqual(table["partitiontable"]["label"], "dos")
                self.assertEqual(table["partitiontable"]["partitions"][0]["type"], "c")
                files = flash.tree_files(src)
                flash.copy_tree(src, str(target), _offset)
                flash.verify_tree(src, str(target), _offset, files)
                self.assertTrue(stat.S_ISREG(target.stat().st_mode))
        finally:
            os.environ.pop(flash.TEST_ENV, None)


def argparse_ns(iso, device, confirm, no_verify=False, json=False):
    return mock.Mock(iso=iso, device=device, confirm=confirm, no_verify=no_verify, json=json, cancel_on_eof=False,
                     expect_id=None)


class HybridBootTest(unittest.TestCase):
    """Summaries are xorriso's real output for the ISO named."""

    def test_summaries(self):
        for text, want in (
            ("System area summary: MBR isohybrid cyl-align-off GPT\n", True),  # Arch
            ("System area summary: MBR protective-msdos-label grub2-mbr cyl-align-off GPT\n", True),  # Ubuntu
            ("System area summary: MBR grub2-mbr cyl-align-off\n", True),  # Manjaro
            ("xorriso : NOTE : No System Area was loaded\n", False),  # Windows 11, Tails
        ):
            done = subprocess.CompletedProcess([], 0, text, "")
            with mock.patch.object(flash.subprocess, "run", return_value=done):
                self.assertEqual(flash.hybrid_boot("x.iso"), want, text)


class PureParserTest(unittest.TestCase):
    """The small parsers and path guards that decide what is safe to touch."""

    def test_device_from_source_strips_btrfs_subvol_and_ignores_non_devices(self):
        self.assertEqual(flash.device_from_source("/dev/nvme0n1p2[/@home]"), "/dev/nvme0n1p2")
        self.assertEqual(flash.device_from_source("/dev/sdb1"), "/dev/sdb1")
        for not_a_device in ("", None, "tmpfs", "dev/sda", "/proc"):
            self.assertIsNone(flash.device_from_source(not_a_device), repr(not_a_device))

    def test_parse_swaps_keeps_only_devices(self):
        text = ("Filename\t\t\tType\t\tSize\tUsed\tPriority\n"
                "/dev/sdf1                               partition\t100\t0\t-2\n"
                "tmpfs                                   tmpfs\t50\t0\t5\n")
        self.assertEqual(flash.parse_swaps(text), ["/dev/sdf1"])
        self.assertEqual(flash.parse_swaps(""), [])
        self.assertEqual(flash.parse_swaps("Filename Type Size Used Priority\n"), [])

    def test_is_under_dev_catches_dotdot_and_symlinks(self):
        self.assertTrue(flash.is_under_dev("/dev"))
        self.assertTrue(flash.is_under_dev("/dev/sda"))
        self.assertTrue(flash.is_under_dev("/dev/../dev/sda"))
        self.assertFalse(flash.is_under_dev("/devx"))
        self.assertFalse(flash.is_under_dev("/home/user"))
        self.assertFalse(flash.is_under_dev(""))
        with tempfile.TemporaryDirectory() as tmp:
            link = Path(tmp) / "stick"
            link.symlink_to("/dev")
            self.assertTrue(flash.is_under_dev(str(link)))


class WriteTargetGuardTest(unittest.TestCase):
    """assert_writable_target is the last check before a byte is written."""

    def setUp(self):
        self._env = os.environ.copy()
        os.environ.pop(flash.TEST_ENV, None)

    def tearDown(self):
        os.environ.clear()
        os.environ.update(self._env)

    def test_block_target_must_be_a_dev_block_device(self):
        with tempfile.TemporaryDirectory() as tmp:
            fake_disk = Path(tmp) / "disk.img"
            fake_disk.write_bytes(b"\0" * 64)
            with self.assertRaises(SystemExit) as caught:
                flash.assert_writable_target(str(fake_disk), True)
            self.assertIn("not a /dev block device", str(caught.exception))

    def test_test_mode_regular_file_must_live_under_work(self):
        os.environ[flash.TEST_ENV] = "1"
        with tempfile.TemporaryDirectory() as tmp:
            work = Path(tmp) / ".work"
            work.mkdir()
            allowed = work / "disk.img"
            allowed.write_bytes(b"\0" * 64)
            self.assertEqual(flash.assert_writable_target(str(allowed), False), flash.canon(str(allowed)))
            outside = Path(tmp) / "disk.img"
            outside.write_bytes(b"\0" * 64)
            with self.assertRaises(SystemExit) as caught:
                flash.assert_writable_target(str(outside), False)
            self.assertIn("is not a test file under .work", str(caught.exception))

    def test_non_test_mode_never_writes_a_regular_file(self):
        with tempfile.TemporaryDirectory() as tmp:
            work = Path(tmp) / ".work"
            work.mkdir()
            target = work / "disk.img"
            target.write_bytes(b"\0" * 64)
            with self.assertRaises(SystemExit) as caught:
                flash.assert_writable_target(str(target), False)
            self.assertIn("is not a test file under .work", str(caught.exception))


class Sha256FileTest(unittest.TestCase):
    def test_hashes_the_whole_file_and_reports_progress(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "data.bin"
            data = os.urandom(1000)
            path.write_bytes(data)
            seen = []
            got = flash.sha256_file(str(path), length=len(data), on_progress=seen.append)
            self.assertEqual(got, hashlib.sha256(data).hexdigest())
            self.assertEqual(seen, [len(data)])

    def test_a_short_read_is_refused(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "data.bin"
            path.write_bytes(b"x" * 100)
            with self.assertRaises(SystemExit) as caught:
                flash.sha256_file(str(path), length=101)
            self.assertIn("short read", str(caught.exception))


class SplitOversizedWimsTest(unittest.TestCase):
    def test_missing_sources_dir_is_refused(self):
        with tempfile.TemporaryDirectory() as tmp:
            with self.assertRaises(SystemExit) as caught:
                flash.split_oversized_wims(Path(tmp))
            self.assertIn("no sources directory", str(caught.exception))

    def test_oversized_esd_is_refused_because_it_is_not_a_split_wim(self):
        with tempfile.TemporaryDirectory() as tmp:
            tree = Path(tmp)
            sources = tree / "sources"
            sources.mkdir()
            esd = sources / "install.esd"
            with open(esd, "wb") as handle:
                handle.truncate(flash.FAT32_MAX_FILE + 1)  # sparse: no real 4 GiB is written
            with self.assertRaises(SystemExit) as caught:
                flash.split_oversized_wims(tree)
            self.assertIn("not a split WIM", str(caught.exception))

    def test_any_other_file_over_the_fat32_limit_is_refused(self):
        with tempfile.TemporaryDirectory() as tmp:
            tree = Path(tmp)
            sources = tree / "sources"
            sources.mkdir()
            (sources / "install.wim").write_bytes(b"w" * 100)
            big = tree / "bigfile.bin"
            with open(big, "wb") as handle:
                handle.truncate(flash.FAT32_MAX_FILE + 1)
            with self.assertRaises(SystemExit) as caught:
                flash.split_oversized_wims(tree)
            self.assertIn("over the FAT32 4 GiB limit", str(caught.exception))

    def test_a_small_install_image_is_left_alone(self):
        with tempfile.TemporaryDirectory() as tmp:
            tree = Path(tmp)
            sources = tree / "Sources"  # find_named matches case-insensitively
            sources.mkdir()
            wim = sources / "install.wim"
            wim.write_bytes(b"w" * 100)
            with mock.patch.object(system, "require_tools") as require:
                flash.split_oversized_wims(tree)
            require.assert_not_called()  # no wimlib split was needed
            self.assertTrue(wim.is_file())


if __name__ == "__main__":
    unittest.main()
