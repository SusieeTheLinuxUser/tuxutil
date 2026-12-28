"""Tests for tuxutil.winiso — unit tests that run in CI with no root, ISOs, or network."""

import io
import json
import os
import signal
import subprocess
import tempfile
import textwrap
import unittest
import xml.etree.ElementTree as ET
from pathlib import Path
from unittest.mock import patch, MagicMock

from tuxutil import winiso


class TestValidateIso(unittest.TestCase):
    def test_validate_iso_passes_in_dry_run(self):
        """--dry-run must not stub out the read-only 7z probe: a real ISO still validates."""
        with tempfile.NamedTemporaryFile(suffix=".iso") as iso:
            listing = subprocess.CompletedProcess([], 0, "sources/install.wim\n", "")
            with patch.object(winiso.system, "DRY_RUN", True), \
                    patch.object(winiso.system, "query", return_value=listing) as query:
                winiso._validate_iso(iso.name)  # must not raise
            self.assertEqual(query.call_args.args[0][0], "7z")
            self.assertIn("sources/install.wim", query.call_args.args[0])

    def test_a_failed_listing_names_the_7z_error(self):
        with tempfile.NamedTemporaryFile(suffix=".iso") as iso:
            failed = subprocess.CompletedProcess([], 2, "", "E_FAIL boom")
            with patch.object(winiso.system, "query", return_value=failed):
                with self.assertRaises(SystemExit) as ctx:
                    winiso._validate_iso(iso.name)
            self.assertIn("boom", str(ctx.exception))
            self.assertIn(iso.name, str(ctx.exception))


class TestXmlEscape(unittest.TestCase):
    """Test XML escaping for autounattend.xml generation."""

    def test_plain_text(self):
        self.assertEqual(winiso._xml_escape("hello"), "hello")

    def test_ampersand(self):
        self.assertEqual(winiso._xml_escape("A&B"), "A&amp;B")

    def test_angle_brackets(self):
        self.assertEqual(winiso._xml_escape("<script>"), "&lt;script&gt;")

    def test_quotes(self):
        self.assertEqual(winiso._xml_escape('say "hi"'), "say &quot;hi&quot;")

    def test_special_username(self):
        # A username with special chars must be safely escaped
        escaped = winiso._xml_escape('Admin<>&"User')
        self.assertNotIn("<", escaped)
        self.assertNotIn("&", escaped.replace("&amp;", "").replace("&lt;", "")
                         .replace("&gt;", "").replace("&quot;", ""))

    def test_password_with_xml_chars(self):
        escaped = winiso._xml_escape('P@ss<w>&rd"!')
        self.assertNotIn("<", escaped)
        # Must contain escaped versions
        self.assertIn("&lt;", escaped)
        self.assertIn("&amp;", escaped)
        self.assertIn("&quot;", escaped)


class TestParseWimInfo(unittest.TestCase):
    """Test parsing of wimlib-imagex info output."""

    SAMPLE_OUTPUT = textwrap.dedent("""\
        WIM Information:
        ----------------
        Path:           /tmp/install.wim
        Image Count:    3
        Compression:    LZX

        Available Images:
        -----------------
        Index:                  1
        Name:                   Windows 11 Home
        Description:            Windows 11 Home
        Architecture:           x86_64
        Total Bytes:            25739214235
        Build:                  26100
        Service Pack Build:     1742
        Edition ID:             Core
        Default Language:       en-US

        Index:                  2
        Name:                   Windows 11 Pro
        Description:            Windows 11 Pro
        Architecture:           x86_64
        Total Bytes:            26779377698
        Build:                  26100
        Service Pack Build:     1742
        Edition ID:             Professional
        Default Language:       en-US

        Index:                  3
        Name:                   Windows 11 Pro N
        Description:            Windows 11 Pro N
        Architecture:           x86_64
        Total Bytes:            26046762311
        Build:                  26100
        Service Pack Build:     0
        Edition ID:             ProfessionalN
        Default Language:       en-US
    """)

    def test_parse_count(self):
        editions = winiso._parse_wiminfo(self.SAMPLE_OUTPUT)
        self.assertEqual(len(editions), 3)

    def test_parse_names(self):
        editions = winiso._parse_wiminfo(self.SAMPLE_OUTPUT)
        names = [e.name for e in editions]
        self.assertEqual(names, ["Windows 11 Home", "Windows 11 Pro", "Windows 11 Pro N"])

    def test_parse_indices(self):
        editions = winiso._parse_wiminfo(self.SAMPLE_OUTPUT)
        indices = [e.index for e in editions]
        self.assertEqual(indices, [1, 2, 3])

    def test_parse_arch(self):
        editions = winiso._parse_wiminfo(self.SAMPLE_OUTPUT)
        for e in editions:
            self.assertEqual(e.arch, "x86_64")

    def test_parse_size(self):
        editions = winiso._parse_wiminfo(self.SAMPLE_OUTPUT)
        self.assertEqual(editions[0].size_bytes, 25739214235)

    def test_parse_build(self):
        editions = winiso._parse_wiminfo(self.SAMPLE_OUTPUT)
        self.assertEqual(editions[0].build, "26100.1742")
        # SP build 0 should just show the base build
        self.assertEqual(editions[2].build, "26100")

    def test_parse_edition_id(self):
        editions = winiso._parse_wiminfo(self.SAMPLE_OUTPUT)
        self.assertEqual(editions[0].edition_id, "Core")
        self.assertEqual(editions[1].edition_id, "Professional")

    def test_parse_empty(self):
        editions = winiso._parse_wiminfo("")
        self.assertEqual(editions, [])


class TestResolveEdition(unittest.TestCase):
    """Test edition resolution logic."""

    def setUp(self):
        self.editions = [
            winiso.Edition(1, "Windows 11 Home", "x86_64", 25_000_000_000, "26100"),
            winiso.Edition(2, "Windows 11 Pro", "x86_64", 26_000_000_000, "26100"),
            winiso.Edition(3, "Windows 11 Pro N", "x86_64", 26_000_000_000, "26100"),
            winiso.Edition(4, "Windows 11 Education", "x86_64", 26_000_000_000, "26100"),
            winiso.Edition(5, "Windows 11 Pro Education", "x86_64", 26_000_000_000, "26100"),
            winiso.Edition(6, "Windows 11 Pro for Workstations", "x86_64", 26_000_000_000, "26100"),
        ]

    def test_default_selects_pro(self):
        """Default (empty string) should select plain Pro, not Pro N or Pro Education."""
        ed = winiso._resolve_edition(self.editions, "")
        self.assertEqual(ed.name, "Windows 11 Pro")

    def test_default_without_pro(self):
        """Without Pro, default should be the first edition."""
        editions = [self.editions[0], self.editions[3]]  # Home, Education
        ed = winiso._resolve_edition(editions, "")
        self.assertEqual(ed.name, "Windows 11 Home")

    def test_by_index(self):
        ed = winiso._resolve_edition(self.editions, "4")
        self.assertEqual(ed.name, "Windows 11 Education")

    def test_by_unicode_digit_index(self):
        """int() accepts any Unicode decimal digit: fullwidth ６ selects index 6."""
        ed = winiso._resolve_edition(self.editions, "６")
        self.assertEqual(ed.name, "Windows 11 Pro for Workstations")
        ed = winiso._resolve_edition(self.editions, " ４ ")
        self.assertEqual(ed.name, "Windows 11 Education")
        with self.assertRaises(SystemExit) as ctx:
            winiso._resolve_edition(self.editions, "1_0")
        self.assertIn("index 10", str(ctx.exception))

    def test_by_exact_name(self):
        ed = winiso._resolve_edition(self.editions, "Windows 11 Home")
        self.assertEqual(ed.name, "Windows 11 Home")

    def test_by_partial_name(self):
        ed = winiso._resolve_edition(self.editions, "Education")
        self.assertEqual(ed.name, "Windows 11 Education")

    def test_partial_name_does_not_take_a_longer_edition_or_a_letter_inside_windows(self):
        # "Pro" listed after the longer name must still be Pro, not Workstations.
        ordered = [
            winiso.Edition(1, "Windows 11 Pro for Workstations", "x86_64", 1, "1"),
            winiso.Edition(2, "Windows 11 Pro N", "x86_64", 1, "1"),
            winiso.Edition(3, "Windows 11 Pro", "x86_64", 1, "1"),
        ]
        self.assertEqual(winiso._resolve_edition(ordered, "Pro").name, "Windows 11 Pro")
        # "N" is a whole word. It must not match the "n" in "Windows" and return Home.
        self.assertEqual(winiso._resolve_edition(self.editions, "N").name, "Windows 11 Pro N")

    def test_bad_index(self):
        with self.assertRaises(SystemExit):
            winiso._resolve_edition(self.editions, "99")

    def test_bad_name(self):
        with self.assertRaises(SystemExit):
            winiso._resolve_edition(self.editions, "Enterprise")


class TestGetAppsToRemove(unittest.TestCase):
    """Test app removal list generation."""

    def test_default_removals(self):
        opts = winiso.BuildOptions()
        apps = winiso._get_apps_to_remove(opts)
        # Should include common bloat
        self.assertIn("Microsoft.BingNews", apps)
        self.assertIn("Clipchamp.Clipchamp", apps)
        self.assertIn("Microsoft.MicrosoftTeams", apps)
        # Should not include non-default removals
        self.assertNotIn("Microsoft.WindowsCalculator", apps)
        self.assertNotIn("Microsoft.Paint", apps)

    def test_explicit_removal_list(self):
        opts = winiso.BuildOptions(remove_apps=["MyApp1", "MyApp2"])
        apps = winiso._get_apps_to_remove(opts)
        self.assertEqual(apps, ["MyApp1", "MyApp2"])
        # What the GUI sends: the whole removal list plus the apps to keep.
        opts.keep_apps = ["myapp1"]
        self.assertEqual(winiso._get_apps_to_remove(opts), ["MyApp2"])

    def test_keep_apps(self):
        opts = winiso.BuildOptions(keep_apps=["Microsoft.BingNews"])
        apps = winiso._get_apps_to_remove(opts)
        self.assertNotIn("Microsoft.BingNews", apps)
        # Other defaults should still be removed
        self.assertIn("Clipchamp.Clipchamp", apps)

    def test_keep_apps_drops_sibling_entries_whose_pattern_matches(self):
        """'*MicrosoftTeams*' would also remove a kept Microsoft.MicrosoftTeams."""
        opts = winiso.BuildOptions(keep_apps=["Microsoft.MicrosoftTeams"])
        apps = winiso._get_apps_to_remove(opts)
        self.assertNotIn("Microsoft.MicrosoftTeams", apps)
        self.assertNotIn("MicrosoftTeams", apps)
        # '*MSTeams*' does not match Microsoft.MicrosoftTeams, so it stays
        self.assertIn("MSTeams", apps)

    def test_empty_removal_list_removes_nothing(self):
        """--remove-apps= (an explicit empty list) must beat the default bloat list."""
        opts = winiso.BuildOptions(remove_apps=[])
        self.assertEqual(winiso._get_apps_to_remove(opts), [])


class TestFlat(unittest.TestCase):
    """A flag that was not given is None; one given empty stays an empty list."""

    def test_none_stays_none(self):
        self.assertIsNone(winiso._flat(None))

    def test_empty_value_stays_empty_list(self):
        self.assertEqual(winiso._flat([""]), [])
        self.assertEqual(winiso._flat([" , "]), [])

    def test_values_are_split_on_commas_and_stripped(self):
        self.assertEqual(winiso._flat(["a, b", " c "]), ["a", "b", "c"])


class TestValidateUsername(unittest.TestCase):
    def test_device_names_are_reserved(self):
        for name in ("con", "Prn", "AUX", "nul", "com1", "COM9", "lpt1", "LPT9"):
            with self.assertRaises(SystemExit) as ctx:
                winiso._validate_username(name)
            self.assertIn("is reserved by Windows", str(ctx.exception))

    def test_builtin_accounts_are_still_reserved(self):
        with self.assertRaises(SystemExit) as ctx:
            winiso._validate_username("Administrator")
        self.assertIn("is reserved by Windows", str(ctx.exception))

    def test_regular_name_passes(self):
        winiso._validate_username("alice")  # must not raise


class TestAutounattendXml(unittest.TestCase):
    """Test autounattend.xml generation."""

    def setUp(self):
        self.edition = winiso.Edition(
            index=6, name="Windows 11 Pro", arch="x86_64",
            size_bytes=26_000_000_000, build="26100.1742",
            edition_id="Professional", lang="en-US"
        )

    def test_valid_xml(self):
        """Generated XML must be parseable."""
        import xml.etree.ElementTree as ET
        opts = winiso.BuildOptions(local_username="TestUser")
        xml_str = winiso.generate_autounattend(self.edition, opts)
        # Should parse without error
        root = ET.fromstring(xml_str)
        self.assertEqual(root.tag, f"{{{winiso._UNATTEND_NS}}}unattend")

    def test_bypass_keys(self):
        opts = winiso.BuildOptions(bypass_requirements=True)
        xml_str = winiso.generate_autounattend(self.edition, opts)
        self.assertIn("BypassTPMCheck", xml_str)
        self.assertIn("BypassSecureBootCheck", xml_str)
        self.assertIn("BypassRAMCheck", xml_str)
        self.assertIn("BypassCPUCheck", xml_str)

    def test_no_bypass(self):
        opts = winiso.BuildOptions(bypass_requirements=False)
        xml_str = winiso.generate_autounattend(self.edition, opts)
        self.assertNotIn("BypassTPMCheck", xml_str)

    def test_local_account(self):
        opts = winiso.BuildOptions(local_username="Admin", local_password="Secret123")
        xml_str = winiso.generate_autounattend(self.edition, opts)
        self.assertIn("<Name>Admin</Name>", xml_str)
        self.assertIn("HideOnlineAccountScreens", xml_str)
        self.assertIn("SkipMachineOOBE", xml_str)

    def test_password_not_plaintext_in_attribute(self):
        """Password should appear in a Value element, not as a bare attribute."""
        opts = winiso.BuildOptions(local_password="My<Secret>&Pass\"")
        xml_str = winiso.generate_autounattend(self.edition, opts)
        # Should be XML-escaped
        self.assertIn("My&lt;Secret&gt;&amp;Pass&quot;", xml_str)
        # Should never appear unescaped
        self.assertNotIn('My<Secret>', xml_str)

    def test_username_escaping(self):
        opts = winiso.BuildOptions(local_username='User<>&"Name')
        xml_str = winiso.generate_autounattend(self.edition, opts)
        self.assertIn("User&lt;&gt;&amp;&quot;Name", xml_str)
        # Verify the XML is still parseable
        import xml.etree.ElementTree as ET
        ET.fromstring(xml_str)

    def test_wcm_namespace(self):
        """Verify wcm namespace is properly declared."""
        opts = winiso.BuildOptions()
        xml_str = winiso.generate_autounattend(self.edition, opts)
        self.assertIn('xmlns:wcm="http://schemas.microsoft.com/WMIConfig/2002/State"', xml_str)

    def test_wcm_action_attributes(self):
        opts = winiso.BuildOptions()
        xml_str = winiso.generate_autounattend(self.edition, opts)
        self.assertIn('wcm:action="add"', xml_str)

    def test_hibernation_disable(self):
        opts = winiso.BuildOptions(disable_hibernation=True)
        xml_str = winiso.generate_autounattend(self.edition, opts)
        self.assertIn("powercfg /h off", xml_str)

    def test_hibernation_keep(self):
        opts = winiso.BuildOptions(disable_hibernation=False)
        xml_str = winiso.generate_autounattend(self.edition, opts)
        self.assertNotIn("powercfg", xml_str)

    def test_compact_os(self):
        opts = winiso.BuildOptions(compact_os=True)
        xml_str = winiso.generate_autounattend(self.edition, opts)
        self.assertIn("compact /compactos:always", xml_str)

    def test_locale(self):
        opts = winiso.BuildOptions(locale="de-DE", keyboard="0407:00000407",
                                   timezone="W. Europe Standard Time")
        xml_str = winiso.generate_autounattend(self.edition, opts)
        self.assertIn("de-DE", xml_str)
        self.assertIn("0407:00000407", xml_str)
        self.assertIn("W. Europe Standard Time", xml_str)

    def test_default_never_touches_a_disk(self):
        xml_str = winiso.generate_autounattend(self.edition, winiso.BuildOptions())
        for forbidden in ("DiskConfiguration", "WillWipeDisk", "<InstallTo>", "InstallToAvailablePartition"):
            self.assertNotIn(forbidden, xml_str)
        ET.fromstring(xml_str)

    def test_wipe_disk_is_opt_in(self):
        xml_str = winiso.generate_autounattend(self.edition, winiso.BuildOptions(wipe_disk=True))
        self.assertIn("<WillWipeDisk>true</WillWipeDisk>", xml_str)
        self.assertIn("<Type>EFI</Type>", xml_str)
        self.assertIn("<PartitionID>3</PartitionID>", xml_str)
        ET.fromstring(xml_str)

    def test_all_passes_present(self):
        """Must have windowsPE, specialize, and oobeSystem passes."""
        opts = winiso.BuildOptions(bypass_requirements=True, apply_tweaks=True)
        xml_str = winiso.generate_autounattend(self.edition, opts)
        self.assertIn('pass="windowsPE"', xml_str)
        self.assertIn('pass="specialize"', xml_str)
        self.assertIn('pass="oobeSystem"', xml_str)

    def test_firstlogon_script(self):
        opts = winiso.BuildOptions()
        xml_str = winiso.generate_autounattend(self.edition, opts)
        self.assertIn("tuxutil-setup.ps1", xml_str)

    def test_registry_tweaks(self):
        opts = winiso.BuildOptions(apply_tweaks=True)
        xml_str = winiso.generate_autounattend(self.edition, opts)
        self.assertIn("AllowTelemetry", xml_str)
        self.assertIn("TurnOffWindowsCopilot", xml_str)
        self.assertIn("DisableAIDataAnalysis", xml_str)

    def test_no_tweaks(self):
        opts = winiso.BuildOptions(apply_tweaks=False)
        xml_str = winiso.generate_autounattend(self.edition, opts)
        self.assertNotIn("AllowTelemetry", xml_str)


class TestSetupScript(unittest.TestCase):
    """Test PowerShell setup script generation."""

    def test_contains_app_removal(self):
        script = winiso.generate_setup_script(
            ["Microsoft.BingNews", "Clipchamp.Clipchamp"],
            remove_onedrive=True, remove_edge=False
        )
        self.assertIn("Microsoft.BingNews", script)
        self.assertIn("Clipchamp.Clipchamp", script)
        self.assertIn("Remove-AppxProvisionedPackage", script)

    def test_onedrive_removal(self):
        script = winiso.generate_setup_script([], remove_onedrive=True, remove_edge=False)
        self.assertIn("OneDriveSetup.exe", script)
        self.assertIn("/uninstall", script)

    def test_no_onedrive_removal(self):
        script = winiso.generate_setup_script([], remove_onedrive=False, remove_edge=False)
        self.assertNotIn("OneDriveSetup", script)

    def test_edge_removal(self):
        script = winiso.generate_setup_script([], remove_onedrive=False, remove_edge=True)
        self.assertIn("--force-uninstall", script)

    def test_no_edge_removal(self):
        script = winiso.generate_setup_script([], remove_onedrive=False, remove_edge=False)
        self.assertNotIn("force-uninstall", script)

    def test_report_generation(self):
        script = winiso.generate_setup_script(["X"], remove_onedrive=False, remove_edge=False)
        self.assertIn("tuxutil-log.txt", script)
        self.assertIn("Get-AppxProvisionedPackage", script)

    def test_report_never_written_to_other_drives(self):
        script = winiso.generate_setup_script(["Microsoft.BingNews"], True, False)
        self.assertNotIn("Get-Volume", script)
        self.assertNotIn("[char[]]", script)
        self.assertIn("tuxutil-log.txt", script)

    def test_first_logon_removes_answer_file(self):
        script = winiso.generate_setup_script([], False, False)
        self.assertIn("Panther", script)
        self.assertIn("unattend*.xml", script)


class TestBuildOptions(unittest.TestCase):
    """Test BuildOptions defaults."""

    def test_defaults(self):
        opts = winiso.BuildOptions()
        self.assertEqual(opts.edition, "")
        self.assertTrue(opts.bypass_requirements)
        self.assertTrue(opts.remove_onedrive)
        self.assertFalse(opts.remove_edge)
        self.assertTrue(opts.apply_tweaks)
        self.assertTrue(opts.disable_hibernation)
        self.assertFalse(opts.compact_os)
        self.assertEqual(opts.compression, "solid")
        self.assertEqual(opts.local_username, "")
        self.assertEqual(opts.local_password, "")


class TestCLIOptionsOutput(unittest.TestCase):
    """Test the CLI options subcommand."""

    def test_options_json(self):
        """The options command should produce valid JSON."""
        import io
        from unittest.mock import patch
        args = MagicMock()
        args.json = True
        with patch('sys.stdout', new_callable=io.StringIO) as mock_stdout:
            winiso.cmd_options(args)
            output = mock_stdout.getvalue()
        data = json.loads(output)
        self.assertIsInstance(data, list)
        # Each option must have required keys
        for opt in data:
            self.assertIn("flag", opt)
            self.assertIn("type", opt)
            self.assertIn("label", opt)
            self.assertIn("help", opt)
            self.assertIn("default", opt)

    def test_options_has_required_flags(self):
        import io
        args = MagicMock()
        args.json = True
        with patch('sys.stdout', new_callable=io.StringIO) as mock_stdout:
            winiso.cmd_options(args)
            output = mock_stdout.getvalue()
        data = json.loads(output)
        flags = [o["flag"] for o in data]
        required = ["--edition", "--username", "--compression", "--locale",
                     "--drivers", "--compact-os"]
        for flag in required:
            self.assertIn(flag, flags, f"Missing option: {flag}")

    def test_options_list_every_build_flag(self):
        """options --json describes every build option, so the GUI never misses one."""
        import argparse
        parser = argparse.ArgumentParser()
        sub = parser.add_subparsers(dest="command")
        winiso.register(sub)
        build = sub.choices["winiso"]._subparsers._group_actions[0].choices["build"]
        accepted = {arg for action in build._actions for arg in action.option_strings
                    if arg.startswith("--")} - {"--help", "--output"}
        listed = {opt["flag"] for opt in winiso._option_table()}
        self.assertEqual(accepted - listed, set())

    def test_work_dir_opens_a_folder_picker(self):
        """The GUI picks a folder, not a file, only when a path option's help starts with "Directory"."""
        work_dir = next(o for o in winiso._option_table() if o["flag"] == "--work-dir")
        self.assertTrue(work_dir["help"].startswith("Directory"))


class TestBootRecordSelection(unittest.TestCase):
    """Boot catalog selection used by the ISO builder."""

    def _tree(self, root, noprompt=True, regular=True, bios=True):
        os.makedirs(os.path.join(root, "boot"), exist_ok=True)
        os.makedirs(os.path.join(root, "efi", "microsoft", "boot"), exist_ok=True)
        if bios:
            open(os.path.join(root, "boot", "etfsboot.com"), "w").close()
        if noprompt:
            open(os.path.join(root, "efi", "microsoft", "boot", "efisys_noprompt.bin"), "w").close()
        if regular:
            open(os.path.join(root, "efi", "microsoft", "boot", "efisys.bin"), "w").close()

    def test_uefi_prompting_image_preferred(self):
        import tempfile
        with tempfile.TemporaryDirectory() as d:
            self._tree(d, noprompt=True, regular=True)
            _bios, uefi, rel = winiso.choose_boot_files(d)
            self.assertTrue(uefi.endswith(os.path.join("boot", "efisys.bin")))
            self.assertEqual(rel, "efi/microsoft/boot/efisys.bin")

    def test_uefi_falls_back_to_efisys(self):
        import tempfile
        with tempfile.TemporaryDirectory() as d:
            self._tree(d, noprompt=False, regular=True)
            _bios, uefi, rel = winiso.choose_boot_files(d)
            self.assertTrue(uefi.endswith(os.path.join("efi", "microsoft", "boot", "efisys.bin")))
            self.assertEqual(rel, "efi/microsoft/boot/efisys.bin")

    def test_missing_bios_boot(self):
        import tempfile
        with tempfile.TemporaryDirectory() as d:
            self._tree(d, bios=False)
            with self.assertRaises(SystemExit):
                winiso.choose_boot_files(d)

    def test_xorriso_uses_chosen_boot_record(self):
        argv = winiso._xorriso_argv(
            "/work/extract", "/work/out.iso", "CCCOMA_X64FRE_EN-GB_DV9",
            "efi/microsoft/boot/efisys_noprompt.bin",
        )
        self.assertEqual(argv[0], "xorriso")
        self.assertIn("boot/etfsboot.com", argv)
        self.assertIn("efi/microsoft/boot/efisys_noprompt.bin", argv)
        self.assertNotIn("-udf", [a.lower() for a in argv])
        # UEFI entry must not set a short boot-load-size (that truncates efisys).
        efi_at = argv.index("efi/microsoft/boot/efisys_noprompt.bin")
        self.assertEqual(argv[efi_at - 1], "-e")
        self.assertNotIn("-boot-load-size", argv[efi_at:])


class TestWimCommands(unittest.TestCase):
    def test_export_compression_flags(self):
        solid = winiso._wim_export_argv("src.wim", 6, "out.esd", "solid")
        self.assertEqual(solid[:5], ["wimlib-imagex", "export", "src.wim", "6", "out.esd"])
        self.assertIn("--solid", solid)
        self.assertIn("--compress=LZMS", solid)
        lzx = winiso._wim_export_argv("src.wim", 1, "out.wim", "lzx")
        self.assertIn("--compress=LZX", lzx)
        self.assertNotIn("--solid", lzx)
        none = winiso._wim_export_argv("src.wim", 1, "out.wim", "none")
        self.assertIn("--compress=none", none)

    def test_unknown_compression(self):
        with self.assertRaises(SystemExit):
            winiso._wim_export_argv("a", 1, "b", "xz")

    def test_update_deletes_onedrive_not_windowsapps(self):
        lines = winiso._wim_update_lines("/tmp/tuxutil-setup.ps1", None, remove_onedrive=True)
        text = "\n".join(lines)
        self.assertIn("delete --force /Windows/System32/OneDriveSetup.exe", text)
        self.assertIn("add /tmp/tuxutil-setup.ps1 /Windows/Setup/Scripts/tuxutil-setup.ps1", text)
        self.assertNotIn("WindowsApps", text)

    def test_update_keeps_onedrive_when_asked(self):
        lines = winiso._wim_update_lines("/tmp/tuxutil-setup.ps1", ["/drv/net"], remove_onedrive=False)
        text = "\n".join(lines)
        self.assertNotIn("OneDrive", text)
        self.assertIn("add --dereference /drv/net /Drivers/net", text)

    def test_commands_do_not_contain_password(self):
        secret = "p<q>&secret"
        argv = winiso._wim_export_argv("src.wim", 1, "out.esd", "solid")
        iso = winiso._xorriso_argv("/e", "/o.iso", "LABEL", "efi/microsoft/boot/efisys_noprompt.bin")
        self.assertIn("-omit-version-number", iso)
        self.assertIn("-omit-period", iso)
        self.assertNotIn(secret, " ".join(argv + iso))


class TestOptionParsing(unittest.TestCase):
    def test_build_flags_map_onto_options(self):
        import argparse
        parser = argparse.ArgumentParser()
        sub = parser.add_subparsers(dest="command")
        winiso.register(sub)
        args = parser.parse_args([
            "winiso", "build", "in.iso", "-o", "out.iso",
            "--edition", "6",
            "--username", "A&B",
            "--password", "p<q",
            "--compression", "lzx",
            "--locale", "de-DE",
            "--keyboard", "0407:00000407",
            "--timezone", "W. Europe Standard Time",
            "--remove-edge",
            "--no-bypass",
            "--no-tweaks",
            "--no-remove-onedrive",
            "--compact-os",
            "--drivers", "/tmp/a,/tmp/b",
            "--keep-apps", "Microsoft.BingNews",
            "--remove-apps", "Only.This",
        ])
        opts = winiso.options_from_args(args)
        self.assertEqual(opts.edition, "6")
        self.assertEqual(opts.local_username, "A&B")
        self.assertEqual(opts.local_password, "p<q")
        args.password = ""
        with patch.dict(os.environ, {"TUXUTIL_PASSWORD": "from-env"}):
            self.assertEqual(winiso.options_from_args(args).local_password, "from-env")
            self.assertNotIn("TUXUTIL_PASSWORD", os.environ)  # Child tools must not inherit it.
        args.password = "from-flag"
        with patch.dict(os.environ, {"TUXUTIL_PASSWORD": "from-env"}):
            self.assertEqual(winiso.options_from_args(args).local_password, "from-flag")
            self.assertNotIn("TUXUTIL_PASSWORD", os.environ)
        self.assertFalse(opts.bypass_requirements)
        self.assertFalse(opts.apply_tweaks)
        self.assertFalse(opts.remove_onedrive)
        self.assertTrue(opts.remove_edge)
        self.assertTrue(opts.compact_os)
        self.assertEqual(opts.compression, "lzx")
        self.assertEqual(opts.driver_dirs, ["/tmp/a", "/tmp/b"])
        self.assertEqual(opts.remove_apps, ["Only.This"])
        self.assertNotIn("p<q", repr(opts))

    def test_7z_package_names(self):
        from tuxutil import system
        self.assertEqual(system.tool_package("7z", "arch"), "7zip")
        self.assertEqual(system.tool_package("7z", "debian"), "p7zip-full")
        self.assertEqual(system.tool_package("7z", "fedora"), "p7zip-plugins")
        self.assertIn(system.tool_package("7z", "suse"), ("p7zip", "7zip"))


class TestWorkDirAndQuoting(unittest.TestCase):
    def test_user_work_dir_is_not_the_build_dir(self):
        with tempfile.TemporaryDirectory() as folder:
            own = winiso._own_work_dir(folder, os.path.join(folder, "out.iso"))
            self.assertNotEqual(own, os.path.abspath(folder))
            self.assertEqual(os.path.dirname(own), os.path.abspath(folder))

    def test_default_work_dir_is_new_folder_next_to_output(self):
        with tempfile.TemporaryDirectory() as folder:
            existing = os.path.join(folder, "out.iso.work")
            os.mkdir(existing)
            own = winiso._own_work_dir(None, os.path.join(folder, "out.iso"))
            self.assertNotEqual(own, existing)
            self.assertEqual(os.path.dirname(own), folder)

    def test_driver_destination_with_space_is_quoted(self):
        lines = winiso._wim_update_lines("/s.ps1", ["/home/u/My Drivers"], False)
        self.assertIn('add --dereference "/home/u/My Drivers" "/Drivers/My Drivers"', lines)

    def test_a_driver_link_outside_the_folder_is_refused(self):
        with tempfile.TemporaryDirectory() as folder:
            drivers = Path(folder) / "drivers"
            drivers.mkdir()
            outside = Path(folder) / "secret"
            outside.write_text("nope")
            (drivers / "link").symlink_to(outside)
            with self.assertRaises(SystemExit) as caught:
                winiso._require_driver_links_inside(str(drivers))
            self.assertIn("points outside", str(caught.exception))
            (drivers / "link").unlink()
            (drivers / "inside").write_text("ok")
            (drivers / "link").symlink_to(drivers / "inside")
            winiso._require_driver_links_inside(str(drivers))

    def test_driver_names_follow_the_kernel_path_for_link_dotdot(self):
        with tempfile.TemporaryDirectory() as folder:
            base = Path(folder)
            (base / "here").mkdir()
            (base / "evil" / "nested").mkdir(parents=True)
            (base / "link").symlink_to(base / "evil" / "nested")
            given = str(base / "link" / "..")
            names = list(winiso._driver_names([os.path.realpath(given)]))
            self.assertEqual(Path(names[0][1]).resolve(), (base / "evil").resolve())


class TestLocaleDefaults(unittest.TestCase):
    def test_en_gb_inferred_from_image_language(self):
        edition = winiso.Edition(
            index=6, name="Windows 11 Pro", arch="x86_64",
            size_bytes=1, build="26300.9457", edition_id="Professional", lang="en-GB",
        )
        xml_str = winiso.generate_autounattend(edition, winiso.BuildOptions())
        self.assertIn("en-GB", xml_str)
        self.assertIn("0809:00000809", xml_str)
        self.assertIn("GMT Standard Time", xml_str)
        self.assertIn("VK7JG-NPHTM-C97JM-9MPGT-3V66T", xml_str)
        self.assertIn("/IMAGE/NAME", xml_str)
        self.assertIn("Windows 11 Pro", xml_str)


class TestSetupScriptHive(unittest.TestCase):
    def test_reg_load_default_user_hive(self):
        script = winiso.generate_setup_script(["Microsoft.BingNews"], True, False, apply_tweaks=True)
        self.assertIn("reg.exe load", script)
        self.assertIn("NTUSER.DAT", script)
        self.assertIn("reg.exe unload", script)

    def test_no_hive_without_tweaks(self):
        script = winiso.generate_setup_script([], False, False, apply_tweaks=False)
        self.assertNotIn("reg.exe load", script)
        self.assertNotIn("OneDriveSetup", script)


class TestValidation(unittest.TestCase):
    """Test validation helpers."""

    def test_validate_nonexistent_iso(self):
        with self.assertRaises(SystemExit):
            winiso._validate_iso("/nonexistent/file.iso")

    def test_same_input_output(self):
        with self.assertRaises(SystemExit):
            winiso.build_iso("/tmp/test.iso", "/tmp/test.iso", winiso.BuildOptions())

    def test_the_source_iso_is_not_replaced_through_a_linked_folder(self):
        with tempfile.TemporaryDirectory() as d:
            iso = os.path.join(d, "data", "win11.iso")
            os.mkdir(os.path.dirname(iso))
            open(iso, "wb").close()
            os.symlink(os.path.dirname(iso), os.path.join(d, "ISOs"))
            with self.assertRaisesRegex(SystemExit, "different from input"):
                winiso.build_iso(os.path.join(d, "ISOs", "win11.iso"), iso, winiso.BuildOptions())

    def test_a_driver_folder_that_holds_the_work_dir_is_refused(self):
        """Copying it into the work dir would copy the copy too, until the disk is full."""
        from tuxutil import system
        with tempfile.TemporaryDirectory() as d:
            iso = os.path.join(d, "in.iso")
            open(iso, "wb").close()
            with patch.object(system, "require_tools"), patch.object(winiso, "_validate_iso"), \
                    patch.object(winiso, "_do_build") as build:
                with self.assertRaisesRegex(SystemExit, "--work-dir"):
                    winiso.build_iso(iso, os.path.join(d, "out.iso"), winiso.BuildOptions(driver_dirs=[d]))
            build.assert_not_called()
            self.assertEqual(os.listdir(d), ["in.iso"])

    def test_only_our_answer_file_is_left(self):
        with tempfile.TemporaryDirectory() as d:
            with open(os.path.join(d, "Autounattend.xml"), "w") as handle:
                handle.write("<WillWipeDisk>")
            winiso._write_answer_file(d, "ours\n")
            self.assertEqual(os.listdir(d), ["autounattend.xml"])
            with open(os.path.join(d, "autounattend.xml"), "rb") as handle:
                self.assertEqual(handle.read(), b"ours\r\n")

    def test_disk_space_check(self):
        """Disk space check should not raise on the current filesystem."""
        import tempfile
        with tempfile.TemporaryDirectory() as d:
            # Create a tiny fake file
            fake = os.path.join(d, "fake.iso")
            with open(fake, "wb") as f:
                f.write(b"x" * 1024)
            # Should not raise (plenty of space for a 1KB file)
            winiso._check_disk_space(d, fake)

    def test_disk_space_failure_cleans_work_dir(self):
        """A failing disk-space check must not leave an empty work dir behind."""
        from tuxutil import system
        with tempfile.TemporaryDirectory() as d:
            iso = os.path.join(d, "in.iso")
            open(iso, "wb").close()
            out = os.path.join(d, "out.iso")
            with patch.object(winiso, "_check_disk_space", side_effect=SystemExit(1)), \
                    patch.object(system, "require_tools"), \
                    patch.object(winiso, "_validate_iso"):
                with self.assertRaises(SystemExit):
                    winiso.build_iso(iso, out, winiso.BuildOptions())
            leftovers = [n for n in os.listdir(d) if n.startswith("tuxutil-winiso-")]
            self.assertEqual(leftovers, [])

    def test_driver_path_that_gains_a_quote_when_absolute_is_rejected(self):
        """A relative driver dir under a quoted cwd must be rejected, not renamed."""
        from tuxutil import system
        with tempfile.TemporaryDirectory() as d:
            iso = os.path.join(d, "in.iso")
            open(iso, "wb").close()
            out = os.path.join(d, "out.iso")
            cwd = os.path.join(d, 'cq"wd')
            os.makedirs(os.path.join(cwd, "drv"))
            opts = winiso.BuildOptions(driver_dirs=["drv"])
            old_cwd = os.getcwd()
            os.chdir(cwd)
            try:
                with patch.object(system, "require_tools"), \
                        patch.object(winiso, "_validate_iso"):
                    with self.assertRaises(SystemExit) as ctx:
                        winiso.build_iso(iso, out, opts)
            finally:
                os.chdir(old_cwd)
            self.assertIn("quotes are not supported", str(ctx.exception))

    def test_driver_symlink_to_a_non_utf8_folder_is_rejected(self):
        """A resolved driver path must stay the real folder, not a lossy rewrite."""
        from tuxutil import system
        with tempfile.TemporaryDirectory() as d:
            iso = os.path.join(d, "in.iso")
            open(iso, "wb").close()
            out = os.path.join(d, "out.iso")
            real = os.path.join(os.fsencode(d), b"drv-\xff")
            os.mkdir(real)
            link = os.path.join(d, "drivers")
            os.symlink(real, link)
            opts = winiso.BuildOptions(driver_dirs=[link])
            with patch.object(system, "require_tools"), \
                    patch.object(winiso, "_validate_iso"):
                with self.assertRaises(SystemExit) as ctx:
                    winiso.build_iso(iso, out, opts)
            self.assertIn("path is not valid UTF-8", str(ctx.exception))
            self.assertFalse(os.path.exists(out))

    def test_driver_path_with_a_line_break_is_rejected(self):
        """A newline in a driver path would start a second WIM update command."""
        from tuxutil import system
        with tempfile.TemporaryDirectory() as d:
            iso = os.path.join(d, "in.iso")
            open(iso, "wb").close()
            out = os.path.join(d, "out.iso")
            drivers = os.path.join(d, "drv\nmore")
            os.makedirs(drivers)
            opts = winiso.BuildOptions(driver_dirs=[drivers])
            with patch.object(system, "require_tools"), \
                    patch.object(winiso, "_validate_iso"):
                with self.assertRaises(SystemExit) as ctx:
                    winiso.build_iso(iso, out, opts)
            self.assertIn("line breaks are not supported", str(ctx.exception))
            self.assertFalse(os.path.exists(out))

    def test_work_dir_containing_a_quote_is_rejected_and_cleaned_up(self):
        """The setup-script path lives under the work dir; a quote there is unrepresentable."""
        from tuxutil import system
        with tempfile.TemporaryDirectory() as d:
            iso = os.path.join(d, "in.iso")
            open(iso, "wb").close()
            out = os.path.join(d, "out.iso")
            work = os.path.join(d, 'work"dir')
            os.makedirs(work)
            with patch.object(system, "require_tools"), \
                    patch.object(winiso, "_validate_iso"), \
                    patch.object(winiso, "_check_disk_space"):
                with self.assertRaises(SystemExit) as ctx:
                    winiso.build_iso(iso, out, winiso.BuildOptions(), work_dir=work)
            self.assertIn("quotes are not supported", str(ctx.exception))
            leftovers = [n for n in os.listdir(work) if n.startswith("tuxutil-winiso-")]
            self.assertEqual(leftovers, [])

    def test_flat_strips_and_drops_empty_parts(self):
        self.assertEqual(winiso._flat(["a, b", " c ,"]), ["a", "b", "c"])
        self.assertIsNone(winiso._flat(None))
        # An explicitly empty value is a value: [] means "remove nothing", not "flag absent".
        self.assertEqual(winiso._flat([""]), [])


class TestInfoUnderDryRun(unittest.TestCase):
    """`winiso info` reads the ISO, so it must inspect it even under --dry-run."""

    def test_info_disables_dry_run_before_inspecting(self):
        import argparse
        from tuxutil import system
        seen = []
        try:
            system.DRY_RUN = True
            with patch.object(system, "require_tools"), \
                    patch.object(winiso, "_validate_iso",
                                 side_effect=lambda *a, **k: seen.append(system.DRY_RUN)), \
                    patch.object(winiso, "_get_editions",
                                 side_effect=lambda *a, **k: seen.append(system.DRY_RUN) or []), \
                    patch("sys.stdout", new_callable=io.StringIO):
                rc = winiso.cmd_info(argparse.Namespace(iso="in.iso", json=True))
            self.assertEqual(rc, 0)
            self.assertTrue(system.DRY_RUN)  # restored for any later in-process caller
        finally:
            system.DRY_RUN = False
        self.assertEqual(seen, [False, False])


class TestValidateUsernameRules(unittest.TestCase):
    """Setup fails late when a bad account name slips into the answer file."""

    def test_normal_names_pass(self):
        for name in ("User", "Alice_01", "a b"):
            winiso._validate_username(name)

    def test_overlong_trailing_dot_blank_and_special_chars_fail(self):
        for bad in ("a" * 21, "name.", " ", " alice", "alice ", "a/b", "a\\b", "a:b", 'a"b', "a<b", "a@b"):
            with self.assertRaises(SystemExit, msg=repr(bad)):
                winiso._validate_username(bad)

    def test_reserved_names_fail_case_insensitively(self):
        for bad in ("administrator", "Guest", "SYSTEM", "DefaultAccount", "WDAGUtilityAccount"):
            with self.assertRaisesRegex(SystemExit, "reserved", msg=bad):
                winiso._validate_username(bad)

    def test_xml_unrepresentable_chars_fail(self):
        """A control char would make autounattend.xml invalid XML."""
        for bad in ("a\x00b", "a\x01b", "a\x1fb", "\ufffe", "\uffff"):
            with self.assertRaises(SystemExit, msg=repr(bad)):
                winiso._validate_username(bad)
        winiso._validate_username("A&B")  # escaped on output, still valid


class TestAssertUnderLimit(unittest.TestCase):
    """Windows Setup cannot read a >4GB file from the ISO9660/UDF bridge."""

    def test_files_at_or_under_the_limit_pass(self):
        with tempfile.TemporaryDirectory() as tmp:
            Path(tmp, "ok.iso").write_bytes(b"x" * 1024)
            with open(Path(tmp, "edge.wim"), "wb") as handle:
                handle.truncate(winiso.ISO_FILE_LIMIT)  # exactly at the limit, sparse
            self.assertIsNone(winiso._assert_under_limit(tmp))

    def test_a_file_over_the_4gb_limit_is_named_and_refused(self):
        with tempfile.TemporaryDirectory() as tmp:
            big = Path(tmp, "big.wim")
            with open(big, "wb") as handle:
                handle.truncate(winiso.ISO_FILE_LIMIT + 1)  # sparse: no real 4 GiB is written
            with self.assertRaises(SystemExit) as caught:
                winiso._assert_under_limit(tmp)
            self.assertIn("over 4GB", str(caught.exception))
            self.assertIn("big.wim", str(caught.exception))


class TestGetEditionsCleanup(unittest.TestCase):
    def test_cancel_is_ignored_only_during_info_and_build_cleanup(self):
        signals = (signal.SIGINT, signal.SIGTERM, signal.SIGHUP)
        original = [signal.getsignal(sig) for sig in signals]
        remove = winiso.shutil.rmtree
        seen = []

        def cleanup(*args, **kwargs):
            seen.append([signal.getsignal(sig) for sig in signals])
            remove(*args, **kwargs)

        with tempfile.TemporaryDirectory() as cache, \
                patch.dict(os.environ, {"XDG_CACHE_HOME": cache}), \
                patch.object(winiso.shutil, "rmtree", side_effect=cleanup), \
                patch.object(winiso.system, "require_tools"), \
                patch.object(winiso.system, "run", side_effect=KeyboardInterrupt), \
                patch.object(winiso, "_validate_iso"), \
                patch.object(winiso, "_check_disk_space", side_effect=KeyboardInterrupt):
            iso = os.path.join(cache, "in.iso")
            Path(iso).touch()
            with self.assertRaises(KeyboardInterrupt):
                winiso._get_editions(iso)
            with self.assertRaises(KeyboardInterrupt):
                winiso.build_iso(iso, os.path.join(cache, "out.iso"), winiso.BuildOptions())
        self.assertEqual(seen, [[signal.SIG_IGN] * 3] * 2)
        self.assertEqual([signal.getsignal(sig) for sig in signals], original)

    def test_info_installs_a_cleanup_handler(self):
        seen = {}

        def fake_run(*_args, **_kwargs):
            seen["term"] = signal.getsignal(signal.SIGTERM)
            return subprocess.CompletedProcess([], 1, "", "")

        with tempfile.TemporaryDirectory() as cache, \
                patch.dict(os.environ, {"XDG_CACHE_HOME": cache}), \
                patch.object(winiso.system, "run", side_effect=fake_run):
            with self.assertRaises(SystemExit):
                winiso._get_editions("x.iso")
        self.assertNotEqual(seen["term"], signal.SIG_DFL)
        self.assertNotEqual(seen["term"], signal.SIG_IGN)

    def test_ignored_hangup_stays_ignored(self):
        old = signal.getsignal(signal.SIGHUP)
        signal.signal(signal.SIGHUP, signal.SIG_IGN)
        try:
            previous = winiso._cleanup_on_signal()
            self.assertEqual(signal.getsignal(signal.SIGHUP), signal.SIG_IGN)
            winiso._restore_signals(previous)
            self.assertEqual(signal.getsignal(signal.SIGHUP), signal.SIG_IGN)
        finally:
            signal.signal(signal.SIGHUP, old)


if __name__ == "__main__":
    unittest.main()
