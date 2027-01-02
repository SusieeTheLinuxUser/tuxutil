import json
import os
import signal
import subprocess
import sys
import tempfile
import time
import unittest
from contextlib import redirect_stdout
from io import StringIO
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import patch

from tuxutil import linuxiso
from tuxutil.cli import main


class BuildArgvTest(unittest.TestCase):
    def test_dash_values_survive_the_inner_parse(self):
        import argparse
        def parse(argv):
            parser = argparse.ArgumentParser()
            linuxiso.register(parser.add_subparsers())
            return parser.parse_args(argv)
        first = parse(["linuxiso", "build", "./-in.iso", "--output=-out.iso", "--overlay=-ov",
                       "--label=-L", "--kernel-arg=-quiet", "--add-pkg=-p", "--default-timeout=5"])
        second = parse(linuxiso._build_argv(first))
        for key in ("iso", "output", "overlay", "label", "kernel_arg", "add_pkg", "default_timeout"):
            self.assertEqual(getattr(second, key), getattr(first, key), key)

    def test_copy_tree_ends_options_before_paths(self):
        with tempfile.TemporaryDirectory() as tmp, patch.object(linuxiso, "run") as run:
            linuxiso._copy_tree(Path("-ov"), Path(tmp) / "dst")
        argv = run.call_args[0][0]
        self.assertLess(argv.index("--"), argv.index("-ov/."))


class DetectTest(unittest.TestCase):
    def layout(self, *paths):
        return linuxiso.detect_layout(list(paths))

    def test_families(self):
        for path, family in (
            ("/arch/x86_64/airootfs.sfs", "arch"),
            ("/casper/filesystem.squashfs", "ubuntu"),
            ("/live/filesystem.squashfs", "debian"),
            ("/LiveOS/squashfs.img", "fedora"),
        ):
            got = self.layout(path, "/EFI/BOOT/BOOTX64.EFI")
            self.assertEqual((got["family"], got["squashfs"], got["supported"]), (family, path, True))

    def test_layered_ubuntu_edits_the_top_layer(self):
        got = self.layout("/casper/minimal.squashfs", "/casper/minimal.standard.squashfs",
                          "/casper/minimal.standard.live.squashfs")
        self.assertEqual(got["squashfs"], "/casper/minimal.standard.live.squashfs")
        self.assertEqual(len(got["layers"]), 3)

    def test_unsupported(self):
        self.assertFalse(self.layout("/nix-store.squashfs")["supported"])
        self.assertFalse(self.layout("/sources/install.wim")["supported"])
        self.assertFalse(self.layout("/install.amd/vmlinuz")["supported"])

    def test_netinst_is_not_a_live_iso(self):
        info = linuxiso.describe(["/install.amd/vmlinuz"], disk_info="Debian 13 netinst\n")
        self.assertEqual(info["family"], "debian")
        self.assertFalse(info["supported"])

    def test_debian_installer_with_a_stray_squashfs_refused(self):
        paths = ["/live/filesystem.squashfs"]
        self.assertFalse(linuxiso.describe(paths, boot_text="linux /install.amd/vmlinuz")["supported"])
        self.assertTrue(linuxiso.describe(paths, boot_text="linux /live/vmlinuz boot=live")["supported"])

    def test_immutable_fedora_refused(self):
        info = linuxiso.describe(["/LiveOS/squashfs.img"], boot_text="linux /vmlinuz ostree=/x")
        self.assertFalse(info["supported"])

    def test_nested_fedora_rootfs_refused(self):
        # Older Fedora: squashfs.img wraps an ext4 LiveOS/rootfs.img, which build refuses.
        paths = ["/LiveOS/squashfs.img"]
        self.assertFalse(linuxiso.describe(paths, image_kind="nested")["supported"])
        self.assertFalse(linuxiso.describe(paths, image_kind="unchecked")["supported"])
        self.assertTrue(linuxiso.describe(paths, image_kind="squashfs")["supported"])
        self.assertFalse(linuxiso.describe(paths, image_kind="unknown")["supported"])

    def test_primary_kind_lists_inside_fedora_squashfs(self):
        paths = ["/LiveOS/squashfs.img"]

        def kind(stdout, returncode=0):
            done = SimpleNamespace(stdout=stdout, stderr="", returncode=returncode)
            with patch.object(linuxiso, "image_head", return_value=linuxiso.SQUASH_MAGIC), \
                 patch.object(linuxiso, "_file_offset", return_value=4096), \
                 patch.object(linuxiso.shutil, "which", return_value="/usr/bin/unsquashfs"), \
                 patch.object(linuxiso.subprocess, "run", return_value=done) as run:
                result = linuxiso._primary_kind("x.iso", paths)
            self.assertIn("4096", run.call_args.args[0])
            return result

        self.assertEqual(kind("LiveOS/rootfs.img\n"), "nested")
        self.assertEqual(kind(""), "squashfs")
        self.assertEqual(kind("", returncode=1), "unchecked")


class BootTextTest(unittest.TestCase):
    def test_grub_args_go_before_the_separator(self):
        out = linuxiso.patch_boot_text("linux /casper/vmlinuz boot=casper quiet --- splash\n",
                                       kernel_args=["console=ttyS0"], kind="grub")
        self.assertEqual(out, "linux /casper/vmlinuz boot=casper quiet console=ttyS0 --- splash\n")

    def test_grub_args_go_before_mints_double_dash(self):
        out = linuxiso.patch_boot_text("linux /casper/vmlinuz quiet splash --\n",
                                       kernel_args=["console=ttyS0"], kind="grub")
        self.assertEqual(out, "linux /casper/vmlinuz quiet splash console=ttyS0 --\n")

    def test_media_check_removed_and_hostname_param_follows(self):
        out = linuxiso.patch_boot_text("linux /v root=live:CDLABEL=F rd.live.check quiet hostname=mint\n",
                                       kind="grub", hostname="tux")
        self.assertEqual(out, "linux /v root=live:CDLABEL=F quiet hostname=tux\n")

    def test_syslinux_and_systemd_boot(self):
        self.assertIn("APPEND a b", linuxiso.patch_boot_text("  APPEND a\n", kernel_args=["b"], kind="syslinux"))
        self.assertIn("options a b", linuxiso.patch_boot_text("options a\n", kernel_args=["b"], kind="systemd-boot"))

    def test_memtest_left_alone(self):
        text = "linux /boot/memtest86+x64.efi\n"
        self.assertEqual(linuxiso.patch_boot_text(text, kernel_args=["b"], kind="grub"), text)

    def test_arg_not_added_twice(self):
        text = "linux /vmlinuz quiet\n"
        self.assertEqual(linuxiso.patch_boot_text(text, kernel_args=["quiet"], kind="grub"), text)

    def test_timeout_units(self):
        self.assertIn("TIMEOUT 50", linuxiso.patch_boot_text("TIMEOUT 1\n", timeout=5, kind="syslinux"))
        self.assertIn("set timeout=5", linuxiso.patch_boot_text("set timeout=30\n", timeout=5, kind="grub"))
        self.assertIn("timeout 5", linuxiso.patch_boot_text("timeout 15\n", timeout=5, kind="loader"))
        # Zero seconds boots at once; syslinux reads TIMEOUT 0 as "wait forever".
        self.assertEqual(linuxiso.patch_boot_text("TIMEOUT 50\n", timeout=0, kind="syslinux"), "TIMEOUT 1\n")

    def test_compression_level_line_is_not_the_compressor(self):
        report = "Compression zstd\n\tcompression-level 19\nBlock size 131072\n"
        with patch.object(linuxiso.subprocess, "run", return_value=SimpleNamespace(stdout=report, returncode=0)):
            self.assertEqual(linuxiso._squash_info("x"), ("zstd", "131072"))
        with patch.object(linuxiso.subprocess, "run", return_value=SimpleNamespace(stdout="Compression lz4\n", returncode=0)):
            self.assertEqual(linuxiso._squash_info("x")[0], "lz4")

    def test_label_rewrite(self):
        out = linuxiso.patch_boot_text("root=live:CDLABEL=OLD\n", old_label="OLD", new_label="NEW")
        self.assertEqual(out, "root=live:CDLABEL=NEW\n")
        kept = linuxiso.patch_boot_text("root=live:CDLABEL=OLDER\n", old_label="OLD", new_label="NEW")
        self.assertEqual(kept, "root=live:CDLABEL=OLDER\n")


class MisoTest(unittest.TestCase):
    def test_kernels_cfg_gets_args_and_bare_timeout_changes(self):
        self.assertTrue(linuxiso.is_boot_config("/boot/grub/kernels.cfg"))
        text = linuxiso.patch_boot_text("linux /boot/vmlinuz-$2 driver=free\n", kernel_args=["console=ttyS0"])
        self.assertIn("driver=free console=ttyS0", text)
        self.assertEqual(linuxiso.patch_boot_text("timeout=10\n", timeout=2), "timeout=2\n")


class MisoHostnameTest(unittest.TestCase):
    """--hostname must land in the top miso layer: livefs shadows rootfs at boot."""

    def test_linked_layer_is_refused_after_listing_normalization(self):
        layer = "/manjaro/x86_64/livefs.sfs"
        for listing in (layer + '"', "/other\n" + layer):
            with self.subTest(listing=listing), tempfile.TemporaryDirectory() as folder:
                scratch = Path(folder)
                target = scratch / "backup.sfs"
                target.write_bytes(b"hsqs")
                result = subprocess.CompletedProcess([], 0, listing, "")
                with patch.object(linuxiso.subprocess, "run", return_value=result) as probe, \
                        patch.object(linuxiso, "run", side_effect=lambda cmd: Path(cmd[-1]).symlink_to(target)):
                    paths = linuxiso.list_iso_files("in.iso")
                    with self.assertRaises(SystemExit) as caught:
                        linuxiso._patch_upper_hostname("in.iso", paths, scratch, SimpleNamespace())
                    self.assertEqual(str(caught.exception), f"{layer} is a link in this ISO, not a file.")
                    probe.assert_called_once()

    def test_patches_topmost_upper_layer_that_ships_etc_hostname(self):
        upper = ["/manjaro/x86_64/desktopfs.sfs", "/manjaro/x86_64/mhwdfs.sfs",
                 "/manjaro/x86_64/livefs.sfs"]
        # livefs has no /etc/hostname here, so the next layer down must be picked.
        listings = {
            "livefs.sfs": "-rw-r--r-- 0/0 6 2026-01-01 00:00 squashfs-root/etc/hosts\n",
            "mhwdfs.sfs": "-rw-r--r-- 0/0 8 2026-01-01 00:00 squashfs-root/etc/hostname\n",
        }

        def fake_run(cmd, **kw):
            name = Path(cmd[2]).parent.name + ".sfs"
            class Result:
                stdout = listings.get(name, "")
            return Result()

        applied, unpacked = [], []
        args = SimpleNamespace(hostname="tux", overlay=None, first_boot=None, compression="")
        with tempfile.TemporaryDirectory() as folder:
            with patch("tuxutil.linuxiso.subprocess.run", fake_run), \
                    patch.object(linuxiso, "extract_file", lambda *a, **k: None), \
                    patch.object(linuxiso, "_unpack_squash",
                                 lambda image, dest: unpacked.append(dest) or (None, "zstd", None)), \
                    patch.object(linuxiso, "_apply_identity",
                                 lambda root, a: applied.append((root, a))), \
                    patch.object(linuxiso, "_repack", lambda *a: "new.squashfs"):
                changed = linuxiso._patch_upper_hostname("i.iso", upper, Path(folder), args)
        self.assertEqual(list(changed), ["/manjaro/x86_64/mhwdfs.sfs"])
        self.assertEqual(unpacked[0].name, "root")
        self.assertEqual(applied[0][1].hostname, "tux")
        self.assertIsNone(applied[0][1].overlay)

    def test_no_upper_layer_with_hostname_changes_nothing(self):
        upper = ["/manjaro/x86_64/desktopfs.sfs"]

        def fake_run(cmd, **kw):
            class Result:
                stdout = ""
            return Result()

        args = SimpleNamespace(hostname="tux", overlay=None, first_boot=None, compression="")
        with patch("tuxutil.linuxiso.subprocess.run", fake_run), \
                patch.object(linuxiso, "extract_file", lambda *a, **k: None), \
                patch.object(linuxiso, "_unpack_squash", lambda image, dest: (None, "zstd", None)), \
                patch.object(linuxiso, "_apply_identity",
                             lambda root, a: self.fail("nothing should be patched")):
            with tempfile.TemporaryDirectory() as folder:
                self.assertEqual(linuxiso._patch_upper_hostname("i.iso", upper, Path(folder), args), {})


class CmdlineTest(unittest.TestCase):
    def test_args_go_before_separator_at_start_or_middle(self):
        self.assertEqual(linuxiso._append_cmdline("--- quiet", ["a=1"]), "a=1 --- quiet")
        self.assertEqual(linuxiso._append_cmdline("quiet --", ["a=1"]), "quiet a=1 --")
        self.assertEqual(linuxiso._append_cmdline("quiet", ["a=1"]), "quiet a=1")
        self.assertEqual(linuxiso._append_cmdline('quiet test="a -- b"', ["a=1"]),
                         'quiet test="a -- b" a=1')
        self.assertEqual(linuxiso._append_cmdline("quiet -- splash", ["splash"]),
                         "quiet splash -- splash")
        self.assertEqual(linuxiso._append_cmdline("foo='x\\' --", ["debug"]),
                         "foo='x\\' debug --")
        self.assertEqual(linuxiso._append_cmdline("foo='x\\'\\ -- quiet", ["debug"]),
                         "foo='x\\'\\ -- quiet debug")
        self.assertEqual(linuxiso._append_cmdline("foo\\ -- quiet", ["debug"]),
                         "foo\\ -- quiet debug")


class FirstBootTest(unittest.TestCase):
    def test_unit_is_enabled_and_preset(self):
        with tempfile.TemporaryDirectory() as folder:
            root, script = Path(folder, "root"), Path(folder, "s.sh")
            script.write_text("#!/bin/sh\n")
            linuxiso._install_first_boot(root, script)
            self.assertTrue((root / "etc/systemd/system/multi-user.target.wants/tuxutil-firstboot.service").is_symlink())
            self.assertIn("enable tuxutil-firstboot.service",
                          (root / "etc/systemd/system-preset/00-tuxutil.preset").read_text())

    def test_script_runs_with_its_own_interpreter(self):
        with tempfile.TemporaryDirectory() as folder:
            root, script = Path(folder, "root"), Path(folder, "s.sh")
            script.write_text("#!/bin/bash\n")
            linuxiso._install_first_boot(root, script)
            wrapper = (root / "usr/local/sbin/tuxutil-firstboot").read_text()
            self.assertIn("exec /usr/local/lib/tuxutil/first-boot\n", wrapper)
            self.assertNotIn("/bin/sh /usr", wrapper)


class ScratchTest(unittest.TestCase):
    def test_failed_unmount_stops_repack_and_keeps_mount_for_cleanup(self):
        mounts = linuxiso._Mounts()
        with tempfile.TemporaryDirectory() as folder:
            root = Path(folder)
            mounts.add(root / "proc")
            with patch.object(subprocess, "run", return_value=SimpleNamespace(returncode=1)) as run:
                with self.assertRaisesRegex(SystemExit, "proc"):
                    linuxiso._umount_children(root, mounts)
                mounts.umount_all()
                self.assertEqual(run.call_count, 2)

    def test_failed_build_leaves_another_namespace_output_alone(self):
        # Both builders are PID 1 inside their own unshare --pid namespace.
        with tempfile.TemporaryDirectory() as folder:
            scratch = Path(folder, "work")
            scratch.mkdir()
            out = Path(folder, "out.iso")
            out.write_bytes(b"previous")
            other = Path(folder, "out.iso.1.partial")
            other.write_bytes(b"other build")
            image = "/arch/x86_64/airootfs.sfs"
            args = SimpleNamespace(iso=str(Path(folder, "in.iso")), output=str(out),
                                   label="", hostname="", overlay=None, first_boot=None,
                                   add_pkg=[], remove_pkg=[], compression="", kernel_arg=[], default_timeout=None)
            def no_space(cmd):
                Path(cmd[cmd.index("-outdev") + 1]).write_bytes(b"partial")
                raise OSError(28, "No space left on device")
            with patch.object(os, "getpid", return_value=1), \
                    patch.object(linuxiso, "list_iso_files", return_value=[image]), \
                    patch.object(linuxiso, "volume_label", return_value="ARCH"), \
                    patch.object(linuxiso, "_primary_kind", return_value="squashfs"), \
                    patch.object(linuxiso, "_materialize", return_value=(scratch, {"iso_path": image})), \
                    patch.object(linuxiso, "_repack", return_value=scratch / "new.sfs"), \
                    patch.object(linuxiso, "_metadata_and_boot", return_value=([], {})), \
                    patch.object(linuxiso, "patch_appended_partitions", return_value=[]), \
                    patch.object(linuxiso, "run", side_effect=no_space), \
                    self.assertRaisesRegex(OSError, "No space"):
                linuxiso.inner_build(args, scratch)
            self.assertEqual(out.read_bytes(), b"previous")
            self.assertEqual(other.read_bytes(), b"other build")

    def test_existing_work_folder_survives_and_scratch_is_removed(self):
        with tempfile.TemporaryDirectory() as folder:
            tmp = Path(folder)
            (tmp / "in.iso").write_bytes(b"x")
            keep = tmp / "out.iso.work" / "keep"
            keep.parent.mkdir()
            keep.write_text("mine")
            with patch("tuxutil.system.DRY_RUN", False), patch("tuxutil.system.require_tools"), \
                    redirect_stdout(StringIO()):
                main(["--dry-run", "linuxiso", "build", str(tmp / "in.iso"), "-o", str(tmp / "out.iso")])
            self.assertEqual(keep.read_text(), "mine")
            self.assertEqual(sorted(p.name for p in tmp.iterdir()), ["in.iso", "out.iso.work"])


class LinuxDriveTest(unittest.TestCase):
    def test_a_drive_that_cannot_hold_links_is_refused(self):
        with tempfile.TemporaryDirectory() as tmp:
            linuxiso.require_linux_drive(Path(tmp))
        # Like exFAT and FAT, /proc cannot hold a new link.
        with self.assertRaisesRegex(SystemExit, "exFAT"):
            linuxiso.require_linux_drive(Path("/proc"))
        # NTFS mounted with fmask=0177: chmod works, but every file stays 0600.
        real = Path.chmod
        with tempfile.TemporaryDirectory() as tmp, \
                patch.object(Path, "chmod", lambda path, mode: real(path, 0o600)), \
                self.assertRaisesRegex(SystemExit, "NTFS"):
            linuxiso.require_linux_drive(Path(tmp))


class SiblingTest(unittest.TestCase):
    def test_erofs_root_finds_its_checksum(self):
        paths = ["/arch/x86_64/airootfs.erofs", "/arch/x86_64/airootfs.sha512"]
        self.assertEqual(linuxiso._sibling(paths, paths[0], ".sha512"), paths[1])


class ScrubTest(unittest.TestCase):
    def test_removes_folder_when_namespaces_fail_or_unshare_is_missing(self):
        for result in ({"return_value": None}, {"side_effect": FileNotFoundError}):
            with tempfile.TemporaryDirectory() as folder:
                target = Path(folder, "scratch")
                target.mkdir()
                with patch("tuxutil.linuxiso.subprocess.run", **result):
                    linuxiso.scrub(target)
                self.assertFalse(target.exists())


class SelinuxTest(unittest.TestCase):
    def test_only_enforcing_counts(self):
        with tempfile.TemporaryDirectory() as root:
            self.assertFalse(linuxiso._selinux_enforcing(root))
            config = Path(root) / "etc/selinux/config"
            config.parent.mkdir(parents=True)
            config.write_text("# SELINUX=enforcing\nSELINUX=disabled\n")
            self.assertFalse(linuxiso._selinux_enforcing(root))
            config.write_text("SELINUX=enforcing\nSELINUXTYPE=targeted\n")
            self.assertTrue(linuxiso._selinux_enforcing(root))


class IsoMetadataTest(unittest.TestCase):
    def test_extracted_links_are_not_read(self):
        def extract(cmd, **kwargs):
            Path(cmd[-1]).symlink_to(target)
            return subprocess.CompletedProcess(cmd, 0, "", "")

        with tempfile.TemporaryDirectory() as tmp, \
                patch.object(linuxiso.subprocess, "run", side_effect=extract):
            target = Path(tmp) / "outside"
            target.write_text("outside data")
            with self.subTest("boot config"):
                self.assertEqual(linuxiso._read_small("x.iso", "/grub.cfg"), "")
            with self.assertRaisesRegex(SystemExit, "could not read /md5sum.txt"):
                linuxiso._read_manifest("x.iso", "/md5sum.txt")

    def test_device_nodes_become_pseudo_lines(self):
        listing = ("crw-rw-rw- 0/5   1,  3 2024-01-01 00:00 squashfs-root/dev/null\n"
                   "brw-r----- 0/6 8,0 2024-01-01 00:00 squashfs-root/dev/sda\n"
                   "drwxr-xr-x 0/0 3 2024-01-01 00:00 squashfs-root/dev\n"
                   "-rw-r--r-- 0/0 3 2024-01-01 00:00 squashfs-root/etc/hostname\n")
        self.assertEqual(linuxiso.device_pseudo(listing), "dev/null c 666 0 5 1 3\ndev/sda b 640 0 6 8 0\n")

    def test_replay_after_maps_and_partitions_after_replay(self):
        cmd = linuxiso.xorriso_rebuild_cmd("in.iso", "out.iso", deletes=["/a.sig"], maps=[("/host/x", "/iso/x")],
                                           partitions=[(2, "0xef", "/host/efi.img")])
        self.assertLess(cmd.index("-map"), cmd.index("replay"))
        self.assertLess(cmd.index("replay"), cmd.index("-append_partition"))
        self.assertEqual(cmd[cmd.index("-map"):cmd.index("-map") + 3], ["-map", "/host/x", "/iso/x"])

    def test_appended_partition_report(self):
        report = ("-isohybrid-mbr --interval:local_fs:0s-15s:zero_mbrpt:'a.iso'\n"
                  "-append_partition 2 0xef --interval:local_fs:2048d-4095d::'a.iso'\n")
        self.assertEqual(linuxiso.appended_partitions(report), [(2, "0xef", 2048 * 512, 2048 * 512)])

    def test_md5sum_drops_a_line_that_names_itself(self):
        # The stored digest covered the previous text, so md5sum -c failed the
        # moment that line was rewritten.
        old = "aaa  ./md5sum.txt\nbbb  ./casper/filesystem.squashfs\n"
        new = linuxiso.render_md5sum(old, {"/casper/filesystem.squashfs": "ccc", "/md5sum.txt": "ddd"})
        self.assertEqual(new, "ccc  ./casper/filesystem.squashfs\n")

    def test_md5sum_updates_only_changed_lines(self):
        old = "aaa  ./casper/filesystem.squashfs\nbbb  ./boot/grub/grub.cfg\n"
        new = linuxiso.update_md5sum(old, {"/casper/filesystem.squashfs": "ccc"})
        self.assertEqual(new, "ccc  ./casper/filesystem.squashfs\nbbb  ./boot/grub/grub.cfg\n")
        binary = linuxiso.update_md5sum("aaa *./casper/filesystem.squashfs\n",
                                        {"/casper/filesystem.squashfs": "ccc"})
        self.assertEqual(binary, "ccc *./casper/filesystem.squashfs\n")

    def test_md5sum_line_without_a_filename_is_skipped(self):
        # A truncated md5sum.txt (a digest with no file name) must not crash the build.
        old = "aaa  ./casper/filesystem.squashfs\nbbb\n"
        new = linuxiso.update_md5sum(old, {"/casper/filesystem.squashfs": "ccc"})
        self.assertEqual(new, "ccc  ./casper/filesystem.squashfs\n")

    def test_a_deleted_signature_leaves_md5sum_too(self):
        squash = "/casper/filesystem.squashfs"
        old = f"aaa  .{squash}\nbbb  .{squash}.gpg\nccc  ./README\n"
        with tempfile.TemporaryDirectory() as tmp:
            packed = Path(tmp) / "new.squashfs"
            packed.write_bytes(b"new")
            args = SimpleNamespace(kernel_arg=[], label="", default_timeout=None, hostname="")
            with patch.object(linuxiso, "extract_file", side_effect=SystemExit), \
                    patch.object(linuxiso, "_read_manifest", return_value=old):
                deletes, mapped = linuxiso._metadata_and_boot(
                    "x.iso", ["/md5sum.txt", squash, squash + ".gpg"], Path(tmp),
                    {"squashfs": squash}, "", args, Path(tmp), {squash: packed})
            self.assertEqual(deletes, [squash + ".gpg"])
            self.assertEqual(mapped["/md5sum.txt"].read_text(),
                             "22af645d1859cb5ca6da0c484f1f37ea  ./casper/filesystem.squashfs\nccc  ./README\n")

    def test_dropping_a_row_keeps_a_similar_dotfile(self):
        text = "aaa  ./grub.cfg.sig\nbbb  ./.grub.cfg.sig\n"
        self.assertEqual(linuxiso.drop_md5_rows(text, ["/grub.cfg.sig"]), "bbb  ./.grub.cfg.sig\n")

    def test_fat_listing_and_boot_extraction_failures_stop_the_build(self):
        failed = SimpleNamespace(returncode=1, stderr="read failed")
        for name in ("", "::/EFI/BOOT/grub.cfg", "::/README.txt"):
            listed = SimpleNamespace(returncode=0, stdout=name, stderr="") if name else failed
            with self.subTest(name=name), patch.object(linuxiso.subprocess, "run", side_effect=[listed, failed]):
                if name.endswith("README.txt"):
                    self.assertFalse(linuxiso._patch_fat("efi.img", old_label="", new_label="", kernel_args=[], timeout=5))
                else:
                    with self.assertRaisesRegex(SystemExit, "grub.cfg" if name else "mdir"):
                        linuxiso._patch_fat("efi.img", old_label="", new_label="", kernel_args=[], timeout=5)

    def test_the_timeout_goes_only_into_fat_boot_configs(self):
        written = {}

        def fake_run(argv, **_kwargs):
            if argv[0] == "mdir":
                return SimpleNamespace(returncode=0, stdout="::/README.txt\n::/EFI/BOOT/grub.cfg\n", stderr="")
            if "-n" in argv:
                Path(argv[-1]).write_text("hello\n")
            else:
                written[argv[-1]] = Path(argv[-2]).read_text()
            return SimpleNamespace(returncode=0, stdout="", stderr="")

        with patch.object(linuxiso.subprocess, "run", fake_run):
            linuxiso._patch_fat("efi.img", old_label="", new_label="", kernel_args=[], timeout=5)
        self.assertEqual(written, {"::/EFI/BOOT/grub.cfg": "set timeout=5\nhello\n"})

    def test_signatures_of_changed_files_are_dropped(self):
        stale = linuxiso.stale_signature_paths(
            ["/arch/x86_64/airootfs.sfs.cms.sig", "/arch/x86_64/airootfs.sfs", "/other.sig"],
            {"/arch/x86_64/airootfs.sfs"})
        self.assertEqual(stale, ["/arch/x86_64/airootfs.sfs.cms.sig"])

    def test_a_similar_kernel_s_sig_is_kept(self):
        # /boot/vmlinuz changed; /boot/vmlinuz-lts.sig signs the unchanged -lts kernel.
        stale = linuxiso.stale_signature_paths(
            ["/boot/vmlinuz.sig", "/boot/vmlinuz-lts.sig", "/boot/vmlinuz-lts"],
            {"/boot/vmlinuz"})
        self.assertEqual(stale, ["/boot/vmlinuz.sig"])

    def test_the_lz_initrd_s_sig_is_kept(self):
        # /casper/initrd changed; /casper/initrd.lz.sig signs the unchanged initrd.lz.
        stale = linuxiso.stale_signature_paths(
            ["/casper/initrd", "/casper/initrd.lz.sig"],
            {"/casper/initrd"})
        self.assertEqual(stale, [])

    def test_a_changed_file_s_ipxe_sig_is_dropped(self):
        stale = linuxiso.stale_signature_paths(
            ["/arch/x86_64/airootfs.sfs", "/arch/x86_64/airootfs.sfs.ipxe.sig"],
            {"/arch/x86_64/airootfs.sfs"})
        self.assertEqual(stale, ["/arch/x86_64/airootfs.sfs.ipxe.sig"])

    def test_options_json_shape(self):
        out = StringIO()
        with redirect_stdout(out):
            self.assertEqual(main(["linuxiso", "options", "--json"]), 0)
        specs = json.loads(out.getvalue())
        # The GUI has its own output field and passes -o itself.
        self.assertNotIn("-o", [spec["flag"] for spec in specs])
        for spec in specs:
            self.assertLessEqual({"flag", "type", "label", "help", "default", "choices"}, set(spec))

    def test_options_list_every_build_flag(self):
        """options --json describes every build option, so the GUI never misses one."""
        import argparse
        parser = argparse.ArgumentParser()
        sub = parser.add_subparsers(dest="command")
        linuxiso.register(sub)
        build = sub.choices["linuxiso"]._subparsers._group_actions[0].choices["build"]
        accepted = {arg for action in build._actions for arg in action.option_strings
                    if arg.startswith("--")} - {"--help", "--output"}
        listed = {spec["flag"] for spec in linuxiso.option_specs()}
        self.assertEqual(accepted - listed, set())
        self.assertEqual(listed - accepted, set())


class ImageSymlinkTest(unittest.TestCase):
    """A crafted image must not redirect writes from the host onto the user's files."""

    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name) / "root"
        self.root.mkdir()
        self.outside = Path(tmp.name) / "outside"
        self.outside.mkdir()
        self.victim = self.outside / "victim"
        self.victim.write_text("precious")
        self.script = Path(tmp.name) / "first.sh"
        self.script.write_text("#!/bin/sh\n")

    def args(self, **kw):
        return SimpleNamespace(**{"overlay": None, "hostname": None, "first_boot": None, **kw})

    def test_file_symlink_is_replaced(self):
        (self.root / "etc").mkdir()
        (self.root / "etc/hostname").symlink_to(self.victim)
        linuxiso._apply_identity(self.root, self.args(hostname="box"))
        self.assertEqual(self.victim.read_text(), "precious")
        self.assertFalse((self.root / "etc/hostname").is_symlink())
        self.assertEqual((self.root / "etc/hostname").read_text(), "box\n")

    def test_folder_symlink_out_of_the_root_is_refused(self):
        (self.root / "etc").symlink_to(self.outside)
        with self.assertRaises(SystemExit):
            linuxiso._apply_identity(self.root, self.args(hostname="box"))
        (self.root / "usr").symlink_to(self.outside)
        with self.assertRaises(SystemExit):
            linuxiso._install_first_boot(self.root, self.script)
        self.assertEqual([p.name for p in self.outside.iterdir()], ["victim"])

    def test_folder_symlink_inside_the_root_still_works(self):
        (self.root / "real").mkdir()
        (self.root / "etc").symlink_to("real")
        linuxiso._apply_identity(self.root, self.args(hostname="box"))
        self.assertEqual((self.root / "real/hostname").read_text(), "box\n")

    def test_overlay_does_not_write_through_a_file_symlink(self):
        overlay = self.outside / "overlay"
        overlay.mkdir()
        (overlay / "f").write_text("new")
        (self.root / "f").symlink_to(self.victim)
        linuxiso._copy_tree(overlay, self.root)
        self.assertEqual(self.victim.read_text(), "precious")
        self.assertEqual((self.root / "f").read_text(), "new")

    def test_resolv_conf_saved_marker_cannot_escape(self):
        (self.root / "etc").mkdir()
        (self.root / "etc/resolv.conf.tuxutil-saved").symlink_to(self.victim)
        (self.root / "etc/resolv.conf").symlink_to("../run/resolv.conf")
        saved = linuxiso._inject_resolv(self.root)
        self.assertEqual(self.victim.read_text(), "precious")
        linuxiso._restore_resolv(self.root, saved)
        self.assertEqual(os.readlink(self.root / "etc/resolv.conf"), "../run/resolv.conf")

    def test_skipped_boot_link_cannot_become_a_parent(self):
        first = "/boot/grub/grub.cfg"
        paths = [first, first + "/made/grub.cfg"]
        work = self.root / "work"

        def extract(cmd):
            dest = Path(cmd[-1])
            if cmd[-2] == first:
                dest.symlink_to(self.outside)
            else:
                raise SystemExit("missing boot config")

        with patch.object(linuxiso, "run", side_effect=extract) as run, self.assertRaisesRegex(
                SystemExit, "missing boot config"):
            linuxiso._metadata_and_boot("x.iso", paths, work, {"squashfs": "/live/fs.squashfs"},
                                        "L", self.args(kernel_arg=[], label=""), self.root, {})
        self.assertEqual(run.call_count, 2)
        self.assertFalse((self.outside / "made").exists())
        self.assertTrue((work / "meta/boot/boot/grub/grub.cfg/made").is_dir())

    def test_symlinked_boot_config_is_left_alone(self):
        def extract(_iso, _path, dest):
            dest.parent.mkdir(parents=True, exist_ok=True)
            dest.symlink_to(self.victim)
        self.victim.write_text("linux /vmlinuz quiet\n")
        info = {"squashfs": "/live/fs.squashfs"}
        built = self.outside / "built"
        built.write_text("x")
        args = SimpleNamespace(kernel_arg=["console=ttyS0"], label="", default_timeout=2, hostname="")
        with patch.object(linuxiso, "extract_file", extract):
            linuxiso._metadata_and_boot("x.iso", ["/boot/grub/grub.cfg"], self.outside / "work", info, "L", args,
                                        self.root, {"/live/fs.squashfs": built})
        self.assertEqual(self.victim.read_text(), "linux /vmlinuz quiet\n")


class IdentityHostsTest(unittest.TestCase):
    def test_hosts_rewrites_only_matching_ip(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        root = Path(tmp.name) / "root"
        (root / "etc").mkdir(parents=True)
        hosts = root / "etc/hosts"
        hosts.write_text("127.0.0.1\tmint localhost\n127.0.1.10 printer.lan\n127.0.1.1\told\n")
        linuxiso._apply_identity(root, SimpleNamespace(overlay=None, hostname="mint", first_boot=None))
        self.assertEqual(hosts.read_text(), "127.0.0.1\tlocalhost\n127.0.1.10 printer.lan\n127.0.1.1\tmint\n")

    def test_a_loopback_line_with_only_the_hostname_keeps_localhost(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        root = Path(tmp.name) / "root"
        (root / "etc").mkdir(parents=True)
        hosts = root / "etc/hosts"
        hosts.write_text("127.0.0.1\tmint\n::1\tlocalhost\n")
        linuxiso._apply_identity(root, SimpleNamespace(overlay=None, hostname="mint", first_boot=None))
        self.assertEqual(hosts.read_text(), "127.0.0.1\tlocalhost\n::1\tlocalhost\n127.0.1.1\tmint\n")

    def test_hostname_localhost_keeps_the_loopback_line(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        root = Path(tmp.name) / "root"
        (root / "etc").mkdir(parents=True)
        hosts = root / "etc/hosts"
        hosts.write_text("127.0.0.1\tlocalhost box\n")
        linuxiso._apply_identity(root, SimpleNamespace(overlay=None, hostname="localhost", first_boot=None))
        self.assertEqual(hosts.read_text(), "127.0.0.1\tlocalhost box\n127.0.1.1\tlocalhost\n")

    def test_guess_arch_arm64(self):
        self.assertEqual(linuxiso.guess_arch(["/EFI/boot/bootaa64.efi", "/casper/vmlinuz"]), "aarch64")


class SniffImageTest(unittest.TestCase):
    """The live-root image kind comes from its first bytes, before any tool runs."""

    def test_magics(self):
        self.assertEqual(linuxiso.sniff_image(b""), "unknown")
        self.assertEqual(linuxiso.sniff_image(b"random garbage"), "unknown")
        self.assertEqual(linuxiso.sniff_image(linuxiso.SQUASH_MAGIC + b"\0" * 100), "squashfs")
        head = bytearray(1028)
        head[1024:1028] = linuxiso.EROFS_MAGIC
        self.assertEqual(linuxiso.sniff_image(bytes(head)), "erofs")
        # The erofs magic only counts at offset 1024 of a superblock-sized head.
        self.assertEqual(linuxiso.sniff_image(linuxiso.EROFS_MAGIC), "unknown")
        head = bytearray(linuxiso.EXT4_MAGIC_OFF + 2)
        head[linuxiso.EXT4_MAGIC_OFF:linuxiso.EXT4_MAGIC_OFF + 2] = b"\x53\xef"
        self.assertEqual(linuxiso.sniff_image(bytes(head)), "ext4")


class CasperLayersTest(unittest.TestCase):
    def test_full_chain_is_bottom_to_top(self):
        paths = ["/casper/minimal.standard.live.squashfs", "/casper/minimal.squashfs",
                 "/casper/minimal.standard.squashfs", "/casper/other.squashfs"]
        self.assertEqual(linuxiso.casper_layers(paths), [
            "/casper/minimal.squashfs",
            "/casper/minimal.standard.squashfs",
            "/casper/minimal.standard.live.squashfs",
        ])

    def test_an_incomplete_chain_falls_back_to_a_shorter_one(self):
        paths = ["/casper/minimal.standard.live.squashfs", "/casper/minimal.squashfs"]
        self.assertEqual(linuxiso.casper_layers(paths), ["/casper/minimal.squashfs"])

    def test_only_the_top_layer_means_no_chain(self):
        self.assertEqual(linuxiso.casper_layers(["/casper/minimal.standard.live.squashfs"]), [])

    def test_squashfs_outside_casper_is_ignored(self):
        self.assertEqual(linuxiso.casper_layers(["/live/filesystem.squashfs"]), [])


class LabelCarrierTest(unittest.TestCase):
    """Only small boot files may carry the volume label rewrite."""

    def test_boot_configs_and_efi_images_are_carriers(self):
        for path in ("/boot/grub/grub.cfg", "/boot/isolinux/isolinux.cfg",
                     "/boot/syslinux/syslinux.cfg", "/boot/loader/loader.conf",
                     "/boot/loader/entries/boot.conf", "/boot/x86_64-efi/grub.cfg",
                     "/EFI/BOOT/efi.img", "/boot/eltorito.img", "/EFI/BOOT/bootx64.efi"):
            self.assertTrue(linuxiso.is_label_carrier(path), path)

    def test_kernels_images_and_plain_files_are_not(self):
        for path in ("/boot/vmlinuz-6.1", "/boot/initrd.img", "/casper/filesystem.squashfs",
                     "/boot/module.ko", "/docs/readme.txt"):
            self.assertFalse(linuxiso.is_label_carrier(path), path)


class CmdBuildValidationTest(unittest.TestCase):
    """cmd_build rejects control characters in --label and --kernel-arg, and spaces in --label."""

    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.iso = Path(tmp.name) / "in.iso"
        self.iso.write_bytes(b"x")
        self.out = Path(tmp.name) / "out.iso"

    def args(self, **kw):
        return SimpleNamespace(**{"iso": str(self.iso), "output": str(self.out), "label": "",
                                  "hostname": "", "kernel_arg": None, "default_timeout": None,
                                  "overlay": None, "first_boot": None, **kw})

    def test_label_with_a_control_character_is_rejected(self):
        with self.assertRaises(SystemExit) as ctx:
            linuxiso.cmd_build(self.args(label="bad\x07label"))
        self.assertIn("control character", str(ctx.exception))

    def test_kernel_arg_with_del_is_rejected(self):
        with self.assertRaises(SystemExit) as ctx:
            linuxiso.cmd_build(self.args(kernel_arg=["quiet splash\x7f"]))
        self.assertIn("control character", str(ctx.exception))

    def test_label_with_a_space_or_shell_character_is_rejected(self):
        # archisolabel=My Linux splits at the space and the stick won't boot.
        for label in ("my iso", "a;b", "a&b"):
            with self.assertRaises(SystemExit) as ctx:
                linuxiso.cmd_build(self.args(label=label))
            self.assertIn("no spaces", str(ctx.exception))

    def test_guest_policy_and_family_stay_inside_the_image(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "root"
            (root / "usr/sbin").mkdir(parents=True)
            policy = root / "usr/sbin/policy-rc.d"
            policy.write_text("guest policy\n")
            backup = linuxiso._backup_policy(root)
            blocker = linuxiso._inside(root, "usr/sbin/policy-rc.d")
            blocker.write_text("#!/bin/sh\nexit 101\n")
            linuxiso._restore_policy(root, backup)
            self.assertEqual(policy.read_text(), "guest policy\n")

            escaped = Path(tmp) / "escaped"
            (escaped / "usr").mkdir(parents=True)
            host = Path(tmp) / "host-sbin"
            host.mkdir()
            (host / "policy-rc.d").write_text("host policy\n")
            (escaped / "usr/sbin").symlink_to(host)
            with self.assertRaises(SystemExit):
                linuxiso._require_policy_parent(escaped)
            self.assertEqual((host / "policy-rc.d").read_text(), "host policy\n")

            outside = Path(tmp) / "outside"
            outside.mkdir()
            (root / "dev").symlink_to(outside)
            with self.assertRaises(SystemExit):
                linuxiso._require_inside(root, root / "dev")

            # Host PATH must not pick the family when the guest names none.
            self.assertEqual(linuxiso._package_family(root, Path(tmp)), "unknown")
            (root / "usr/bin").mkdir(parents=True)
            (root / "usr/bin/pacman").write_text("")
            self.assertEqual(linuxiso._package_family(root, Path(tmp)), "arch")

    def test_spaces_in_kernel_args_and_a_plain_label_are_allowed(self):
        # Past the label checks the build stops at the (patched) tool check.
        with patch.object(linuxiso.system, "require_tools", side_effect=SystemExit("stop-here")):
            with self.assertRaises(SystemExit) as ctx:
                linuxiso.cmd_build(self.args(label="My_Linux-1.0", kernel_arg=["console=ttyS0 quiet splash"]))
        self.assertEqual(str(ctx.exception), "stop-here")

    def test_ignored_hangup_stays_ignored(self):
        old = signal.getsignal(signal.SIGHUP)
        signal.signal(signal.SIGHUP, signal.SIG_IGN)
        try:
            previous = linuxiso._cleanup_on_signal()
            self.assertEqual(signal.getsignal(signal.SIGHUP), signal.SIG_IGN)
            linuxiso._restore_signals(previous)
            self.assertEqual(signal.getsignal(signal.SIGHUP), signal.SIG_IGN)
        finally:
            signal.signal(signal.SIGHUP, old)

    def test_inner_worker_does_not_inherit_blocked_cancel_signals(self):
        with tempfile.TemporaryDirectory() as folder:
            marker = Path(folder) / "mask"
            inner = (
                "import signal, pathlib\n"
                "blocked = signal.pthread_sigmask(signal.SIG_BLOCK, [])\n"
                f"pathlib.Path({str(marker)!r}).write_text("
                "f'{int(signal.SIGINT in blocked)} {int(signal.SIGTERM in blocked)}')\n"
            )
            mask = linuxiso._block_inner_signals()
            try:
                proc = linuxiso._popen_inner(
                    [sys.executable, "-c", inner],
                    os.environ.copy(),
                    mask,
                )
            finally:
                signal.pthread_sigmask(signal.SIG_SETMASK, mask)
            try:
                self.assertEqual(proc.wait(timeout=5), 0)
            finally:
                if proc.poll() is None:
                    proc.kill()
                    proc.wait()
            self.assertEqual(marker.read_text(), "0 0")

    def test_stop_inner_reaps_the_namespace_job(self):
        proc = subprocess.Popen(["sleep", "30"], start_new_session=True)
        linuxiso._stop_inner(proc)
        self.assertIsNotNone(proc.poll())

    def test_an_inner_job_that_ignores_sigint_dies_before_the_gui_kill(self):
        inner = (
            "import signal, sys, time\n"
            "signal.signal(signal.SIGINT, signal.SIG_IGN)\n"
            "print('ready', flush=True)\n"
            "time.sleep(30)\n"
        )
        outer = (
            "import subprocess, sys\n"
            "from tuxutil import linuxiso\n"
            f"proc = subprocess.Popen([sys.executable, '-c', {inner!r}], start_new_session=True,\n"
            "                       stdout=subprocess.PIPE, text=True)\n"
            "proc.stdout.readline()\n"
            "try:\n"
            "    print(proc.pid, flush=True)\n"
            "    proc.wait()\n"
            "except KeyboardInterrupt:\n"
            "    pass\n"
            "finally:\n"
            "    linuxiso._stop_inner(proc)\n"
        )
        proc = subprocess.Popen(
            [sys.executable, "-c", outer],
            stdout=subprocess.PIPE,
            text=True,
            cwd=str(Path(__file__).resolve().parents[1]),
        )
        try:
            inner_pid = int(proc.stdout.readline())
            os.kill(proc.pid, signal.SIGINT)
            deadline = time.monotonic() + 6
            while time.monotonic() < deadline:
                try:
                    state = Path(f"/proc/{inner_pid}/stat").read_text().split()[2]
                except OSError:
                    break
                if state == "Z":
                    break
                time.sleep(0.05)
            else:
                self.fail("inner job still running after the outer SIGINT")
            proc.wait(timeout=2)
        finally:
            if proc.stdout:
                proc.stdout.close()
            if proc.poll() is None:
                proc.kill()
                proc.wait()

    def test_a_second_sigint_during_teardown_still_stops_the_inner_job(self):
        inner = (
            "import signal, sys, time\n"
            "signal.signal(signal.SIGINT, signal.SIG_IGN)\n"
            "print('ready', flush=True)\n"
            "time.sleep(30)\n"
        )
        outer = (
            "import subprocess, sys\n"
            "from tuxutil import linuxiso\n"
            f"proc = subprocess.Popen([sys.executable, '-c', {inner!r}], start_new_session=True,\n"
            "                       stdout=subprocess.PIPE, text=True)\n"
            "proc.stdout.readline()\n"
            "try:\n"
            "    print(proc.pid, flush=True)\n"
            "    proc.wait()\n"
            "except KeyboardInterrupt:\n"
            "    pass\n"
            "finally:\n"
            "    linuxiso._defer_cancel_during_cleanup()\n"
            "    linuxiso._stop_inner(proc)\n"
        )
        proc = subprocess.Popen(
            [sys.executable, "-c", outer],
            stdout=subprocess.PIPE,
            text=True,
            cwd=str(Path(__file__).resolve().parents[1]),
        )
        try:
            inner_pid = int(proc.stdout.readline())
            os.kill(proc.pid, signal.SIGINT)
            time.sleep(0.2)
            os.kill(proc.pid, signal.SIGINT)
            deadline = time.monotonic() + 6
            while time.monotonic() < deadline:
                try:
                    state = Path(f"/proc/{inner_pid}/stat").read_text().split()[2]
                except OSError:
                    break
                if state == "Z":
                    break
                time.sleep(0.05)
            else:
                self.fail("inner job still running after a second SIGINT")
            proc.wait(timeout=2)
        finally:
            if proc.stdout:
                proc.stdout.close()
            if proc.poll() is None:
                proc.kill()
                proc.wait()

    def test_a_manifest_that_cannot_be_read_fails_the_build(self):
        failed = subprocess.CompletedProcess([], 1, "", "extract failed")
        with patch.object(linuxiso.subprocess, "run", return_value=failed):
            with self.assertRaises(SystemExit) as caught:
                linuxiso._read_manifest("x.iso", "/md5sum.txt")
        self.assertIn("could not read /md5sum.txt", str(caught.exception))


if __name__ == "__main__":
    unittest.main()
