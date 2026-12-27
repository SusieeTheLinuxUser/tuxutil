import io
import json
import os
import shlex
import signal
import subprocess
import tempfile
import unittest
from pathlib import Path
from contextlib import redirect_stderr, redirect_stdout
from unittest import mock

from tuxutil import cli, system


def distro_from(text):
    with tempfile.NamedTemporaryFile("w", suffix="os-release") as f:
        f.write(text)
        f.flush()
        return system.detect(f.name)


class DetectTest(unittest.TestCase):
    def test_quoted_values_and_comments(self):
        got = system.parse_os_release('# c\nNAME="Foo Bar"\nID=foo\nEMPTY=\n')
        self.assertEqual(got, {"NAME": "Foo Bar", "ID": "foo", "EMPTY": ""})

    def test_families(self):
        for text, family in [
            ('ID=cachyos\nID_LIKE=arch\n', "arch"),
            ('ID=ubuntu\nID_LIKE=debian\n', "debian"),
            ('ID=somederivative\nID_LIKE="ubuntu debian"\n', "debian"),
            ('ID=nobara\nID_LIKE="rhel fedora"\n', "fedora"),
            ('ID="opensuse-tumbleweed"\nID_LIKE="opensuse suse"\n', "suse"),
            ('ID=nixos\n', "nixos"),
        ]:
            self.assertEqual(distro_from(text).family, family, text)

    def test_unbalanced_quote_is_skipped(self):
        # A broken os-release line must not take down every command.
        got = system.parse_os_release('ID=arch\nPRETTY_NAME="Foo\n')
        self.assertEqual(got, {"ID": "arch"})

    def test_tool_package(self):
        self.assertEqual(system.tool_package("wimlib-imagex", "debian"), "wimtools")
        self.assertEqual(system.tool_package("mksquashfs", "arch"), "squashfs-tools")
        self.assertEqual(system.tool_package("xorriso", "fedora"), "xorriso")

    def test_every_family_can_update_install_remove(self):
        self.assertEqual(set(system.INSTALL_CMD), set(system.REMOVE_CMD))
        self.assertEqual(set(system.INSTALL_CMD), set(system.UPDATE_CMDS))


class RootAndErrorsTest(unittest.TestCase):
    def test_as_root_all_joins_commands(self):
        with mock.patch("tuxutil.system.as_root", side_effect=lambda cmd: ["sudo", *cmd]):
            got = system.as_root_all([["ufw", "allow", "22/tcp"], ["ufw", "--force", "enable"]])
        self.assertEqual(got, ["sudo", "sh", "-c", "ufw allow 22/tcp && ufw --force enable"])

    def test_update_is_one_root_command(self):
        distro = system.Distro("debian", "Debian", "debian")
        out = io.StringIO()
        try:
            with mock.patch("tuxutil.system.detect", return_value=distro), \
                    mock.patch("tuxutil.system.in_terminal", return_value=False), \
                    mock.patch("tuxutil.cli.shutil.which", return_value=None), \
                    redirect_stdout(out):
                rc = cli.main(["--dry-run", "update"])
        finally:
            system.DRY_RUN = False
        self.assertEqual(rc, 0)
        lines = [line[2:] for line in out.getvalue().splitlines() if line.startswith("$ ")]
        self.assertEqual(len(lines), 1)
        argv = shlex.split(lines[0])
        if argv[0] in {"sudo", "pkexec", "doas"}:
            argv = argv[1:]
        self.assertEqual(argv[0], "sh")
        self.assertIn("apt-get update && env DEBIAN_FRONTEND=noninteractive apt-get dist-upgrade -y", argv[2])

    def test_apt_never_stops_at_a_config_file_question(self):
        # The window has nobody to answer it: the update would hang, or fail every time.
        for cmd in (system.INSTALL_CMD["debian"], system.REMOVE_CMD["debian"], system.UPDATE_CMDS["debian"][1]):
            # dpkg's own question, and the ones packages ask through debconf (GRUB does).
            self.assertIn("Dpkg::Options::=--force-confdef,confold", cmd)
            self.assertIn("DEBIAN_FRONTEND=noninteractive", cmd)

    def test_packages_can_ask_in_a_terminal(self):
        install, update = system.INSTALL_CMD["debian"], system.UPDATE_CMDS["debian"]
        keep = "-o Dpkg::Options::=--force-confdef,confold"
        for terminal, env in ((True, ""), (False, "env DEBIAN_FRONTEND=noninteractive ")):
            with mock.patch("tuxutil.system.in_terminal", return_value=terminal), \
                    mock.patch("tuxutil.system.os.geteuid", return_value=0):
                self.assertEqual(" ".join(system.as_root(install)), f"{env}apt-get install -y {keep}")
                self.assertEqual(system.as_root_all(update)[2],
                                 f"apt-get update && {env}apt-get dist-upgrade -y {keep}")
                flash = ["tuxutil", "flash", "/env DEBIAN_FRONTEND=noninteractive x.iso"]
                self.assertEqual(system.as_root(flash), flash)

    def test_nixos_update_does_not_pretend_it_ran(self):
        # Family is recognized, but there is no native update command. Exit 0
        # with no output used to look like a finished update.
        distro = system.Distro("nixos", "NixOS", "nixos")
        err = io.StringIO()
        out = io.StringIO()
        try:
            with mock.patch("tuxutil.system.detect", return_value=distro), \
                    mock.patch("tuxutil.cli.shutil.which", return_value=None), \
                    redirect_stdout(out), redirect_stderr(err):
                rc = cli.main(["update"])
        finally:
            system.DRY_RUN = False
        self.assertEqual(rc, 1)
        self.assertIn("nixos", err.getvalue())
        self.assertNotIn("$ ", out.getvalue())

    def test_command_failure_is_one_line(self):
        def boom(args):
            raise subprocess.CalledProcessError(2, ["ufw", "allow", "22/tcp"])

        err = io.StringIO()
        try:
            with mock.patch("tuxutil.tweaks.cmd_apply", boom), redirect_stderr(err), redirect_stdout(io.StringIO()):
                rc = cli.main(["--dry-run", "tweaks", "apply", "enable-ufw"])
        finally:
            system.DRY_RUN = False
        self.assertEqual(rc, 2)
        text = err.getvalue()
        self.assertEqual(text.strip().count("\n"), 0)
        self.assertIn("Command failed (exit 2): ufw allow 22/tcp", text)
        self.assertNotIn("Traceback", text)

    def test_missing_command_is_one_line(self):
        def boom(args):
            raise FileNotFoundError(2, "No such file or directory", "ufw")

        err = io.StringIO()
        try:
            with mock.patch("tuxutil.tweaks.cmd_apply", boom), redirect_stderr(err), redirect_stdout(io.StringIO()):
                rc = cli.main(["--dry-run", "tweaks", "apply", "enable-ufw"])
        finally:
            system.DRY_RUN = False
        self.assertEqual(rc, 127)
        text = err.getvalue()
        self.assertEqual(text.strip().count("\n"), 0)
        self.assertIn("Command not found (exit 127): ufw", text)
        self.assertNotIn("Traceback", text)


class ProgressTest(unittest.TestCase):
    def test_progress_is_clamped_to_the_contract_range(self):
        # The GUI parses "@progress <0-100> <message>"; out-of-range values break the bar.
        out = io.StringIO()
        with redirect_stdout(out):
            system.progress(150, "high")
            system.progress(-5, "low")
            system.progress(42, "mid")
        self.assertEqual(out.getvalue(), "@progress 100 high\n@progress 0 low\n@progress 42 mid\n")


class AtomicOutputTest(unittest.TestCase):
    def test_keeps_the_old_file_until_the_new_one_is_complete(self):
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp) / "out.iso"
            out.write_text("old")
            with self.assertRaises(RuntimeError), system.atomic_output(out) as partial:
                Path(partial).write_text("half")
                self.assertEqual(out.read_text(), "old")
                raise RuntimeError
            self.assertEqual(out.read_text(), "old")
            self.assertEqual([p.name for p in Path(tmp).iterdir()], ["out.iso"])
            with system.atomic_output(out) as partial:
                Path(partial).write_text("new")
            self.assertEqual(out.read_text(), "new")
            self.assertEqual([p.name for p in Path(tmp).iterdir()], ["out.iso"])


class DetectFallbackTest(unittest.TestCase):
    def test_unknown_id_falls_back_to_a_probed_package_manager(self):
        with tempfile.NamedTemporaryFile("w", suffix="os-release") as f:
            f.write('ID=weirddistro\nPRETTY_NAME="Weird Linux"\n')
            f.flush()
            with mock.patch("tuxutil.system.shutil.which",
                            side_effect=lambda b: "/usr/bin/apt-get" if b == "apt-get" else None):
                got = system.detect(f.name)
        self.assertEqual((got.id, got.name, got.family), ("weirddistro", "Weird Linux", "debian"))

    def test_missing_os_release_and_no_package_manager_is_unknown(self):
        with mock.patch("tuxutil.system.shutil.which", return_value=None):
            got = system.detect("/nonexistent-os-release")
        self.assertEqual((got.id, got.family), ("unknown", "unknown"))


class AsRootTest(unittest.TestCase):
    def _as_root(self, euid, env, binaries, cmd=("cmd", "--flag")):
        with mock.patch("tuxutil.system.os.geteuid", return_value=euid), \
                mock.patch.dict(os.environ, env, clear=True), \
                mock.patch("tuxutil.system.shutil.which", side_effect=lambda name: binaries.get(name)):
            return system.as_root(list(cmd))

    def test_root_needs_no_prefix(self):
        self.assertEqual(self._as_root(0, {}, {}), ["cmd", "--flag"])

    def test_desktop_with_pkexec_uses_pkexec_not_sudo(self):
        got = self._as_root(1000, {"DISPLAY": ":0"},
                            {"pkexec": "/usr/bin/pkexec", "sudo": "/usr/bin/sudo"})
        self.assertEqual(got, ["pkexec", "cmd", "--flag"])

    def test_headless_falls_back_to_sudo_then_doas(self):
        self.assertEqual(self._as_root(1000, {}, {"sudo": "/usr/bin/sudo"}), ["sudo", "cmd", "--flag"])
        self.assertEqual(self._as_root(1000, {}, {"doas": "/usr/bin/doas"}), ["doas", "cmd", "--flag"])

    def test_no_escalation_available_exits_unless_dry_run(self):
        with self.assertRaises(SystemExit):
            self._as_root(1000, {}, {})
        system.DRY_RUN = True
        try:
            self.assertEqual(self._as_root(1000, {}, {}), ["cmd", "--flag"])
        finally:
            system.DRY_RUN = False


    def test_query_replaces_invalid_utf8(self):
        with tempfile.TemporaryDirectory() as tmp:
            script = Path(tmp) / "bad"
            script.write_text("#!/bin/sh\nprintf '\\377\\n'\n")
            script.chmod(0o755)
            got = system.query([str(script)])
            self.assertEqual(got.returncode, 0)
            self.assertIn("\ufffd", got.stdout)

    def _doctor_json_install(self, stub_body):
        status = {"version": "0", "latest": None, "update_available": False, "update_url": ""}
        stdout = io.StringIO()
        with tempfile.TemporaryDirectory() as tmp:
            stub = Path(tmp) / "install"
            stub.write_text("#!/bin/sh\n" + stub_body)
            stub.chmod(0o755)
            err_path = Path(tmp) / "stderr"
            with err_path.open("w") as err, \
                    mock.patch.object(system, "missing_tools", return_value=["7z"]), \
                    mock.patch.object(system, "detect", return_value=system.Distro("arch", "Arch", "arch")), \
                    mock.patch.object(cli.selfupdate, "status", return_value=status), \
                    mock.patch.object(system, "as_root", return_value=[str(stub)]), \
                    redirect_stdout(stdout), redirect_stderr(err):
                code = cli.main(["doctor", "--json", "--install"])
            return code, stdout.getvalue(), err_path.read_text()

    def test_doctor_json_install_still_installs(self):
        code, out, err = self._doctor_json_install("echo installer-output\n")
        self.assertEqual(code, 0)
        json.loads(out)
        self.assertNotIn("installer-output", out)
        self.assertIn("installer-output", err)

    def test_cli_keeps_ignored_sigint_except_for_the_window(self):
        old = signal.getsignal(signal.SIGINT)
        signal.signal(signal.SIGINT, signal.SIG_IGN)
        try:
            with mock.patch.object(system, "missing_tools", return_value=[]), \
                    mock.patch.object(system, "detect", return_value=system.Distro("arch", "Arch", "arch")), \
                    mock.patch.object(cli.selfupdate, "status", return_value={
                        "version": "0", "latest": None, "update_available": False, "update_url": ""}), \
                    redirect_stdout(io.StringIO()):
                self.assertEqual(cli.main(["doctor"]), 0)
            self.assertEqual(signal.getsignal(signal.SIGINT), signal.SIG_IGN)
            with mock.patch.object(cli.gui, "cmd_gui", return_value=0):
                self.assertEqual(cli.main(["gui"]), 0)
            self.assertEqual(signal.getsignal(signal.SIGINT), signal.SIG_DFL)
        finally:
            signal.signal(signal.SIGINT, old)

    def test_doctor_json_install_keeps_a_failed_installer_off_stdout(self):
        code, out, err = self._doctor_json_install("echo installer-output\nexit 2\n")
        self.assertEqual(code, 2)
        json.loads(out)
        self.assertNotIn("installer-output", out)
        self.assertIn("installer-output", err)


if __name__ == "__main__":
    unittest.main()
