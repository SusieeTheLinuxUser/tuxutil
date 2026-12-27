"""Unit and integration tests for PySide6 desktop GUI."""
import argparse
import io
import json
import os
import shlex
import sys
import unittest
from pathlib import Path
from unittest.mock import MagicMock, patch

from tuxutil import flash, gui, linuxiso, winiso

try:
    import PySide6
    from PySide6.QtCore import Qt, QTimer
    from PySide6.QtGui import QCloseEvent
    from PySide6.QtWidgets import QApplication, QLineEdit, QMessageBox, QStyle, QStyleOptionGroupBox, QWidget
    HAS_PYSIDE6 = True
except ImportError:
    HAS_PYSIDE6 = False

FAKE_CLI_PATH = Path(__file__).parent / "fake_cli.py"


def get_qapp():
    os.environ["QT_QPA_PLATFORM"] = "offscreen"
    app = QApplication.instance()
    if app is None:
        app = QApplication(["tuxutil-test"])
    return app


def pump_events(ms=80):
    """Pump Qt event loop to let asynchronous QProcess and signals resolve."""
    app = get_qapp()
    timer = QTimer()
    timer.setSingleShot(True)
    done = False

    def on_timeout():
        nonlocal done
        done = True

    timer.timeout.connect(on_timeout)
    timer.start(ms)
    while not done:
        app.processEvents()


def wait_until(condition_fn, timeout_ms=15000, step_ms=25):
    """Poll a condition function while pumping Qt events."""
    elapsed = 0
    while elapsed < timeout_ms:
        pump_events(step_ms)
        elapsed += step_ms
        try:
            if condition_fn():
                return True
        except Exception:
            pass
    return False


class TestGuiNoPySide6(unittest.TestCase):
    """Test behavior when PySide6 is missing."""

    def test_pyside6_absent_fallback(self):
        with patch.object(gui, "HAS_PYSIDE6", False), patch.object(gui, "PYSIDE6_ERROR", "libGL.so.1: cannot open"):
            stderr_capture = io.StringIO()
            with patch("sys.stderr", stderr_capture):
                exit_code = gui.cmd_gui()
            self.assertEqual(exit_code, 1)
            self.assertIn("libGL.so.1: cannot open", stderr_capture.getvalue())
            self.assertIn("pip install PySide6", stderr_capture.getvalue())

    def test_mask_command_for_log(self):
        cmd = [
            "python3", "-m", "tuxutil", "winiso", "build", "src.iso",
            "-o", "out.iso", "--unattend-password", "SuperSecret123",
            "--root-password=TopSecret456",
        ]
        masked = gui.mask_command_for_log(cmd)
        self.assertNotIn("SuperSecret123", masked)
        self.assertNotIn("TopSecret456", masked)
        self.assertIn("******", masked)

    def test_a_path_containing_secret_is_not_masked_but_a_secret_flag_is(self):
        cmd = ["winiso", "build", "/x/my-secret.iso", "-o", "/x/out.iso"]
        self.assertEqual(gui.mask_command_for_log(cmd), shlex.join(cmd))
        masked = gui.mask_command_for_log(["x", "--password", "hunter2"])
        self.assertNotIn("hunter2", masked)
        self.assertIn("******", masked)

    def test_signed_link_is_masked_in_the_log(self):
        masked = gui.mask_command_for_log(["tuxutil", "iso", "download", "https://example.test/a.iso?sig=abc&t=1"])
        self.assertNotIn("abc", masked)
        self.assertIn("https://example.test/a.iso", masked)
        masked = gui.mask_command_for_log(["iso", "download", "https://alice:hunter2@example.test:8080/a.iso"])
        self.assertNotIn("hunter2", masked)
        self.assertNotIn("alice", masked)
        self.assertIn("https://example.test:8080/a.iso", masked)
        self.assertNotIn("sig", gui.mask_command_for_log(["https://[bad/a.iso?sig=abc"]))

    def test_format_size(self):
        self.assertEqual(gui.format_size(0), "0 B")
        self.assertEqual(gui.format_size(1024), "1 KB")
        self.assertIn("MB", gui.format_size(1024 * 1024 * 5))
        self.assertIn("GB", gui.format_size(32010928128))

    def test_split_password_takes_every_flag_shape_out_of_argv(self):
        self.assertEqual(gui.split_password(["winiso", "build", "--password", "hunter2"]),
                         (["winiso", "build"], "hunter2"))
        # The =-form must leave argv too, or the password sits in /proc.
        self.assertEqual(gui.split_password(["build", "--password=secret", "-o", "x.iso"]),
                         (["build", "-o", "x.iso"], "secret"))
        # A flag left without a value must not crash and must not eat anything.
        self.assertEqual(gui.split_password(["build", "--password"]), (["build"], ""))
        self.assertEqual(gui.split_password(["build", "--password="]), (["build"], ""))
        # Given twice: every occurrence leaves argv, the last value wins (as argparse reads it).
        self.assertEqual(gui.split_password(["build", "--password", "a", "--password", "b"]), (["build"], "b"))
        self.assertEqual(gui.split_password(["build", "--password", "a", "--password"]), (["build"], ""))
        self.assertEqual(gui.split_password(["build", "--password=a", "--password=b"]), (["build"], "b"))
        self.assertEqual(gui.split_password(["build", "-o", "x.iso"]), (["build", "-o", "x.iso"], ""))

    def test_mask_handles_a_password_flag_twice_at_the_end_and_bare(self):
        self.assertEqual(
            gui.mask_command_for_log(["x", "--password", "a", "--password", "b", "-o", "y.iso"]),
            shlex.join(["x", "--password", "******", "--password", "******", "-o", "y.iso"]),
        )
        self.assertEqual(gui.mask_command_for_log(["x", "--password=s3cret"]),
                         shlex.join(["x", "--password=******"]))
        self.assertEqual(gui.mask_command_for_log(["x", "--password"]), shlex.join(["x", "--password"]))

    def test_format_size_huge_value_does_not_crash(self):
        self.assertEqual(gui.format_size(10**400), f"{10**400} B")


@unittest.skipUnless(HAS_PYSIDE6, "PySide6 not installed; skipping GUI tests")
class TestTuxUtilGui(unittest.TestCase):
    """Test the complete TuxUtil PySide6 desktop GUI offscreen."""

    @classmethod
    def setUpClass(cls):
        os.environ["QT_QPA_PLATFORM"] = "offscreen"
        os.environ["TUXUTIL_CLI"] = f"{sys.executable} {FAKE_CLI_PATH}"
        cls.app = get_qapp()

    def setUp(self):
        self.win = gui.TuxUtilWindow()
        self.win.show()
        pump_events(80)

    def tearDown(self):
        if hasattr(self, "win") and self.win:
            with patch.object(gui.QMessageBox, "warning", return_value=gui.QMessageBox.Yes):
                self.win.close()
            pump_events(80)
            self.win = None

    def test_sidebar_and_pages_stay_in_step(self):
        self.win.nav.setCurrentItem(self.win.nav_items[4])
        self.assertEqual(self.win.tabs.currentIndex(), 4)
        self.win.tabs.setCurrentIndex(2)
        self.assertEqual(self.win.nav.currentItem().text(), "Tweaks")

    def test_group_titles_clear_their_contents(self):
        """Inputs must not sit on a card's title. This misses the Breeze overlap the owner hit, which Fusion replaces."""
        for i in range(self.win.tabs.count()):
            self.win.tabs.setCurrentIndex(i)
            pump_events(50)
            for box in self.win.tabs.currentWidget().findChildren(gui.QGroupBox):
                if not box.isVisible():
                    continue
                opt = QStyleOptionGroupBox()
                opt.initFrom(box)
                opt.text = box.title()
                opt.subControls = QStyle.SC_All
                title = box.style().subControlRect(QStyle.CC_GroupBox, opt, QStyle.SC_GroupBoxLabel, box)
                self.assertTrue(title.isValid())
                for child in box.findChildren(QWidget, options=Qt.FindDirectChildrenOnly):
                    if child.isVisibleTo(box):
                        self.assertLess(title.bottom(), child.geometry().top(), box.title())

    def test_log_stays_out_of_the_way_until_a_job_runs(self):
        self.assertFalse(self.win.log_text.isVisible())
        self.assertFalse(self.win.progress_bar.isVisible())
        self.assertFalse(self.win.btn_cancel_job.isVisible())
        self.win.run_cli_job(["apps", "install", "x"], "Job")
        self.assertTrue(self.win.log_text.isVisible())
        self.assertTrue(self.win.progress_bar.isVisible())
        self.assertTrue(self.win.btn_cancel_job.isVisible())
        self.assertTrue(wait_until(lambda: self.win.active_process is None))
        self.assertFalse(self.win.progress_bar.isVisible())
        self.assertFalse(self.win.btn_cancel_job.isVisible())
        self.assertTrue(self.win.log_text.isVisible())

    def test_optional_choice_sends_nothing_until_picked(self):
        form = gui.DynamicFormWidget([
            {"flag": "--compression", "type": "choice", "label": "C", "default": [], "choices": ["gzip", "xz"]},
            {"flag": "--mode", "type": "choice", "label": "M", "default": "b", "choices": ["a", "b"]},
        ])
        self.assertEqual(form.collect_args(), ["--mode", "b"])
        form.fields["--compression"][1].setCurrentText("xz")
        self.assertEqual(form.collect_args(), ["--compression", "xz", "--mode", "b"])

    def test_an_emptied_list_with_a_non_empty_default_sends_an_explicit_empty_value(self):
        # "Remove no apps" has to reach the CLI as --remove-apps=, not as no flag at all.
        form = gui.DynamicFormWidget([
            {"flag": "--remove-apps", "type": "list", "label": "R", "default": ["BloatA"], "choices": []},
            {"flag": "--keep-apps", "type": "list", "label": "K", "default": [], "choices": []},
        ])
        self.assertEqual(form.collect_args(), ["--remove-apps", "BloatA"])
        lw = form.fields["--remove-apps"][1]
        while lw.count():
            lw.takeItem(0)
        self.assertEqual(form.collect_args(), ["--remove-apps="])

    def test_an_emptied_list_with_an_empty_default_still_sends_nothing(self):
        form = gui.DynamicFormWidget([
            {"flag": "--keep-apps", "type": "list", "label": "K", "default": [], "choices": []},
        ])
        self.assertEqual(form.collect_args(), [])
        form.fields["--keep-apps"][1].addItem("X")
        self.assertEqual(form.collect_args(), ["--keep-apps", "X"])
        form.fields["--keep-apps"][1].takeItem(0)
        self.assertEqual(form.collect_args(), [])

    def test_a_password_reaches_the_cli_exactly_as_typed(self):
        # Other fields lose stray whitespace; a password must not be silently altered.
        form = gui.DynamicFormWidget([{"flag": "--password", "type": "str", "label": "Local Password"}])
        form.fields["--password"][1].setText("  hunt er2  ")
        self.assertEqual(form.collect_args(), ["--password", "  hunt er2  "])

    def test_clicking_an_edition_fills_the_edition_option(self):
        tab = self.win.tab_winiso
        tab.dynamic_form = gui.DynamicFormWidget([{"flag": "--edition", "type": "str", "label": "E"}])
        tab.editions_tree.addTopLevelItem(gui.QTreeWidgetItem(["6", "Windows 11 Pro"]))
        tab.editions_tree.setCurrentItem(tab.editions_tree.topLevelItem(0))
        self.assertEqual(tab.dynamic_form.collect_args(), ["--edition", "6"])

    def test_clicking_an_edition_fills_a_choice_typed_edition_combo(self):
        # A schema may type --edition as "choice" (the fake CLI does); that builds a
        # non-editable combo listing edition names, so a click must select by name.
        tab = self.win.tab_winiso
        tab.dynamic_form = gui.DynamicFormWidget([
            {"flag": "--edition", "type": "choice", "label": "Target Windows Edition",
             "default": "Windows 11 Home",
             "choices": ["Windows 11 Home", "Windows 11 Pro", "Windows 11 Enterprise"]},
        ])
        tab.editions_tree.addTopLevelItem(gui.QTreeWidgetItem(["2", "Windows 11 Pro"]))
        tab.editions_tree.setCurrentItem(tab.editions_tree.topLevelItem(0))
        self.assertEqual(tab.dynamic_form.collect_args(), ["--edition", "Windows 11 Pro"])

    def test_changing_the_iso_clears_the_stale_edition(self):
        tab = self.win.tab_winiso
        tab.dynamic_form = gui.DynamicFormWidget([{"flag": "--edition", "type": "str", "label": "E"}])
        tab.dynamic_form.fields["--edition"][1].setText("6")
        tab.iso_path_edit.setText("/fake/other.iso")
        self.assertEqual(tab.dynamic_form.fields["--edition"][1].text(), "")

    def test_retry_loads_options_when_the_form_is_empty(self):
        tab = self.win.tab_winiso
        tab.dynamic_form = None
        with patch.object(tab, "load_options") as load_options:
            tab.on_retry()
        load_options.assert_called_once()

    def test_retry_refreshes_info_when_the_form_is_there(self):
        tab = self.win.tab_linuxiso
        tab.dynamic_form = gui.DynamicFormWidget([{"flag": "--pkg", "type": "str", "label": "P"}])
        with patch.object(tab, "load_options") as load_options, \
                patch.object(tab, "on_refresh_info") as refresh:
            tab.on_retry()
        load_options.assert_not_called()
        refresh.assert_called_once()

    def test_download_catalog_is_split_by_kind(self):
        self.win.tabs.setCurrentIndex(5)
        tab = self.win.tab_linuxiso
        self.assertTrue(wait_until(lambda: tab.download_combo.count() == 1))
        self.assertEqual(tab.download_combo.itemText(0), "Arch Linux")
        self.assertTrue(tab.download_row.isVisible())

    def test_download_fills_the_source_iso(self):
        self.win.tabs.setCurrentIndex(5)
        tab = self.win.tab_linuxiso
        self.assertTrue(wait_until(lambda: tab.download_combo.count() == 1))
        tab.download_combo.setCurrentIndex(0)
        self.assertEqual(tab.btn_download.text(), "Download")
        tab.on_download_clicked()
        self.assertTrue(wait_until(lambda: tab.iso_path_edit.text() == "/fake/path/archlinux-live.iso"))
        self.assertIn("iso download arch", self.win.log_text.toPlainText())

    def test_page_only_entry_opens_the_browser_and_shows_its_note(self):
        self.win.tabs.setCurrentIndex(4)
        tab = self.win.tab_winiso
        self.assertTrue(wait_until(lambda: tab.download_combo.count() == 1))
        tab.download_combo.setCurrentIndex(0)
        self.assertEqual(tab.btn_download.text(), "Open Download Page")
        self.assertEqual(tab.lbl_download_note.text(), "Links expire.")
        # Without Qt WebEngine the page goes to the system browser.
        with patch.dict(sys.modules, {"PySide6.QtWebEngineWidgets": None}), \
                patch.object(gui.QDesktopServices, "openUrl") as open_url, patch.object(self.win, "run_cli_job") as job:
            tab.on_download_clicked()
        self.assertEqual(open_url.call_args[0][0].toString(), "https://example.test/win")
        job.assert_not_called()

    def test_a_caught_iso_goes_to_the_cli_outside_argv_and_anything_else_does_not(self):
        tab = self.win.tab_winiso
        dialog, item = MagicMock(), MagicMock()
        item.url.return_value = gui.QUrl("https://dl.example.test/Win11.iso?sig=a%2Bb")
        with patch.object(self.win, "run_cli_job") as job, patch.object(gui.QMessageBox, "warning") as warn:
            tab.catch_download(item, "Windows 11", dialog)
            item.cancel.assert_called_once()
            dialog.close.assert_called_once()
            self.assertEqual(job.call_args[0][:2], (["iso", "download"], "Downloading Windows 11"))
            self.assertEqual(job.call_args[1]["env"], {"TUXUTIL_DOWNLOAD_URL": "https://dl.example.test/Win11.iso?sig=a%2Bb"})
            job.reset_mock()
            item.url.return_value = gui.QUrl("https://dl.example.test/setup.exe")
            tab.catch_download(item, "Windows 11", dialog)
        job.assert_not_called()
        warn.assert_called_once()

    def test_a_caught_iso_keeps_the_page_open_while_another_job_runs(self):
        tab = self.win.tab_winiso
        dialog, item = MagicMock(), MagicMock()
        item.url.return_value = gui.QUrl("https://dl.example.test/Win11.iso")
        with patch.object(self.win, "active_process", MagicMock()), patch.object(self.win, "run_cli_job") as job, \
                patch.object(gui.QMessageBox, "warning") as warn:
            tab.catch_download(item, "Windows 11", dialog)
        job.assert_not_called()
        dialog.close.assert_not_called()
        warn.assert_called_once()

    def test_pasted_link_goes_to_the_cli_and_junk_does_not(self):
        tab = self.win.tab_linuxiso
        with patch.object(self.win, "run_cli_job") as job, patch.object(gui.QMessageBox, "warning") as warn:
            tab.download_combo.setEditText("file:///etc/passwd")
            tab.on_download_clicked()
            job.assert_not_called()
            warn.assert_called_once()
            tab.download_combo.setEditText("https://example.test/a.iso?sig=abc")
            tab.on_download_clicked()
        self.assertEqual(job.call_args[0][0], ["iso", "download"])
        self.assertEqual(job.call_args[1]["env"], {"TUXUTIL_DOWNLOAD_URL": "https://example.test/a.iso?sig=abc"})
        self.assertEqual(job.call_args[0][1], "Downloading ISO")

    def test_cancel_says_cancelled_not_failed(self):
        self.win.run_cli_job(["test-long"], "Long job")
        self.assertTrue(wait_until(lambda: self.win.active_process and self.win.active_process.state() == gui.QProcess.Running))
        self.win.on_cancel_active_job()
        self.assertTrue(wait_until(lambda: self.win.active_process is None))
        self.assertEqual(self.win.lbl_job_status.text(), "Long job cancelled")
        self.assertFalse(self.win.progress_bar.isVisible())

    def test_window_properties_and_tabs(self):
        self.assertEqual(self.win.windowTitle(), "TuxUtil")
        self.assertGreaterEqual(self.win.minimumWidth(), 900)
        self.assertGreaterEqual(self.win.minimumHeight(), 600)
        # Cancel button must be disabled when idle
        self.assertFalse(self.win.btn_cancel_job.isEnabled())

        tab_names = [self.win.tabs.tabText(i) for i in range(self.win.tabs.count())]
        expected_tabs = ["Doctor", "Apps", "Tweaks", "Updates", "Windows ISO", "Linux ISO", "Flash USB"]
        self.assertEqual(tab_names, expected_tabs)

    def test_doctor_tab(self):
        self.assertTrue(wait_until(lambda: self.win.lbl_distro_name.text() != "Detecting..."))
        self.assertEqual(self.win.lbl_distro_name.text(), "Arch Linux")
        self.assertEqual(self.win.lbl_distro_family.text(), "arch")
        self.assertEqual(self.win.tools_list.count(), 2)
        self.assertTrue(self.win.btn_install_missing.isEnabled())

    def test_doctor_tab_shows_the_update_label(self):
        self.assertTrue(wait_until(lambda: self.win.lbl_update.isVisible()))
        self.assertIn("tuxutil 0.2.4 is out", self.win.lbl_update.text())
        self.assertIn("https://example.test/tuxutil/releases/latest", self.win.lbl_update.text())

    def test_apps_tab(self):
        self.win.tabs.setCurrentIndex(1)
        self.assertTrue(wait_until(lambda: self.win.tab_apps.tree.topLevelItemCount() > 0))

        # Check catalog items
        self.assertGreater(self.win.tab_apps.tree.topLevelItemCount(), 0)
        self.assertGreaterEqual(len(self.win.tab_apps.raw_data), 5)

        # Search filter
        self.win.tab_apps.search_edit.setText("firefox")
        pump_events(50)
        found_firefox = False
        for i in range(self.win.tab_apps.tree.topLevelItemCount()):
            cat = self.win.tab_apps.tree.topLevelItem(i)
            if not cat.isHidden():
                for j in range(cat.childCount()):
                    c = cat.child(j)
                    if not c.isHidden() and "firefox" in c.text(0).lower():
                        found_firefox = True
        self.assertTrue(found_firefox)

        self.win.tab_apps.search_edit.clear()
        pump_events(50)

        # Selecting items
        self.win.tab_apps.set_all_checked(True)
        sel = self.win.tab_apps.get_selected_ids()
        self.assertIn("firefox", sel)
        self.assertIn("vlc", sel)

    def test_tweaks_tab(self):
        self.win.tabs.setCurrentIndex(2)
        self.assertTrue(wait_until(lambda: self.win.tab_tweaks.tree.topLevelItemCount() > 0))

        risks = set()
        for i in range(self.win.tab_tweaks.tree.topLevelItemCount()):
            cat = self.win.tab_tweaks.tree.topLevelItem(i)
            for j in range(cat.childCount()):
                risks.add(cat.child(j).text(1))
        self.assertTrue({"LOW", "MEDIUM", "HIGH"}.issubset(risks))

        self.win.tab_tweaks.set_all_checked(True)
        sel = self.win.tab_tweaks.get_selected_ids()
        self.assertIn("bbr", sel)

    def test_updates_tab(self):
        self.win.tabs.setCurrentIndex(3)
        self.assertTrue(self.win.btn_run_update.isEnabled())
        self.win.btn_run_update.click()
        self.assertTrue(wait_until(lambda: "Update complete" in self.win.log_text.toPlainText()))
        # The log line arrives before the process-finished signal sets the status.
        self.assertTrue(wait_until(lambda: "completed successfully" in self.win.lbl_job_status.text()))

    def test_winiso_tab_form_generation_and_build(self):
        self.win.tabs.setCurrentIndex(4)
        self.assertTrue(wait_until(lambda: self.win.tab_winiso.dynamic_form is not None))
        form = self.win.tab_winiso.dynamic_form

        self.assertIn("--bypass-tpm", form.fields)
        self.assertIn("--unattend-password", form.fields)
        self.assertIn("--drivers", form.fields)

        _, pwd_w = form.fields["--unattend-password"]
        self.assertEqual(pwd_w.echoMode(), QLineEdit.Password)

        self.win.tab_winiso.iso_path_edit.setText("/fake/path/win11.iso")
        self.assertTrue(wait_until(lambda: self.win.tab_winiso.editions_tree.topLevelItemCount() > 0))
        self.assertEqual(self.win.tab_winiso.editions_tree.topLevelItemCount(), 4)

        self.win.tab_winiso.btn_build.click()
        self.assertTrue(wait_until(lambda: "Windows ISO build complete" in self.win.log_text.toPlainText()))
        out_path = self.win.tab_winiso.out_path_edit.text()
        self.assertTrue(wait_until(lambda: self.win.flash_iso_edit.text() == out_path))

    def test_linuxiso_tab_supported_and_unsupported(self):
        self.win.tabs.setCurrentIndex(5)
        self.assertTrue(wait_until(lambda: self.win.tab_linuxiso.dynamic_form is not None))

        # Supported ISO
        self.win.tab_linuxiso.iso_path_edit.setText("/fake/path/archlinux-live.iso")
        self.assertTrue(wait_until(lambda: "Supported" in self.win.tab_linuxiso.lbl_supported.text()))
        self.assertTrue(self.win.tab_linuxiso.btn_build.isEnabled())
        self.assertIn("Arch Linux", self.win.tab_linuxiso.lbl_notes.text())

        # Unsupported ISO: must block Build and show notes
        self.win.tab_linuxiso.iso_path_edit.setText("/fake/path/unsupported-live.iso")
        self.assertTrue(wait_until(lambda: "Unsupported" in self.win.tab_linuxiso.lbl_supported.text()))
        self.assertFalse(self.win.tab_linuxiso.btn_build.isEnabled())
        self.assertIn("Unsupported ISO layout", self.win.tab_linuxiso.lbl_notes.text())

    def test_flash_tab_safety_and_destructive_confirm(self):
        self.win.tabs.setCurrentIndex(6)
        self.assertTrue(wait_until(lambda: len(self.win.raw_devices) > 0))

        # 1. Flash button must be disabled with no ISO chosen
        self.assertFalse(self.win.btn_flash_write.isEnabled())

        # Select safe device /dev/sdb
        sdb_idx = next(i for i, d in enumerate(self.win.raw_devices) if d["path"] == "/dev/sdb")
        self.win.device_combo.setCurrentIndex(sdb_idx)
        pump_events(50)

        # 2. Confirm text must state device model and size
        prompt = self.win.lbl_confirm_prompt.text()
        self.assertIn("SanDisk Ultra", prompt)
        self.assertIn("29.8 GB", prompt)
        self.assertIn("/dev/sdb", prompt)

        # 3. Flash button must remain disabled if exact path typed but no ISO exists
        self.win.confirm_input.setText("/dev/sdb")
        pump_events(20)
        self.assertFalse(self.win.btn_flash_write.isEnabled())

        # 4. Confirm text must reset whenever device selection changes
        sdc_idx = next(i for i, d in enumerate(self.win.raw_devices) if d["path"] == "/dev/sdc")
        self.win.device_combo.setCurrentIndex(sdc_idx)
        pump_events(20)
        self.assertEqual(self.win.confirm_input.text(), "")
        self.assertFalse(self.win.btn_flash_write.isEnabled())

        # 5. Confirm text must reset after Refresh
        self.win.device_combo.setCurrentIndex(sdb_idx)
        self.win.confirm_input.setText("/dev/sdb")
        self.win.load_flash_devices()
        self.assertTrue(wait_until(lambda: self.win.confirm_input.text() == ""))
        self.assertFalse(self.win.btn_flash_write.isEnabled())
        pump_events(200)

        # 6. Unsafe device (/dev/sda) cannot be enabled for flashing
        sda_idx = next(i for i, d in enumerate(self.win.raw_devices) if d["path"] == "/dev/sda")
        self.win.device_combo.setCurrentIndex(sda_idx)
        self.assertTrue(wait_until(lambda: not self.win.confirm_input.isEnabled()))
        self.assertFalse(self.win.btn_flash_write.isEnabled())

        # 7. With safe device + valid ISO + exact path -> Flash button enables
        self.win.device_combo.setCurrentIndex(sdb_idx)
        pump_events(20)
        self.win.flash_iso_edit.setText("/fake/path/live.iso")
        self.win.confirm_input.setText("/dev/sdb")
        pump_events(20)
        self.assertTrue(self.win.btn_flash_write.isEnabled())

        # Test flash execution
        self.win.btn_flash_write.click()
        self.assertTrue(wait_until(lambda: "Flash completed" in self.win.log_text.toPlainText()))

    def test_flash_button_stays_disabled_while_a_job_runs(self):
        self.win.tabs.setCurrentIndex(6)
        self.assertTrue(wait_until(lambda: len(self.win.raw_devices) > 0))
        sdb_idx = next(i for i, d in enumerate(self.win.raw_devices) if d["path"] == "/dev/sdb")
        self.win.device_combo.setCurrentIndex(sdb_idx)
        pump_events(20)
        self.win.flash_iso_edit.setText("/fake/path/live.iso")
        self.win.confirm_input.setText("/dev/sdb")
        pump_events(20)
        self.assertTrue(self.win.btn_flash_write.isEnabled())

        # While any job runs, the destructive button and Refresh Devices stay disabled,
        # however valid the ISO, device and typed confirmation are.
        self.win.run_cli_job(["test-long", "0.01"], "Some Job")
        pump_events(80)
        self.assertIsNotNone(self.win.active_process)
        self.assertFalse(self.win.btn_flash_write.isEnabled())
        self.assertFalse(self.win.btn_refresh_devices.isEnabled())

        # And both come back once the job has ended.
        self.assertTrue(wait_until(lambda: self.win.active_process is None))
        pump_events(20)
        self.assertTrue(self.win.btn_flash_write.isEnabled())
        self.assertTrue(self.win.btn_refresh_devices.isEnabled())

    def test_a_refresh_during_a_flash_does_not_touch_the_device_list(self):
        self.win.tabs.setCurrentIndex(6)
        self.assertTrue(wait_until(lambda: len(self.win.raw_devices) > 0))
        before_devices = self.win.raw_devices
        before_texts = [self.win.device_combo.itemText(i) for i in range(self.win.device_combo.count())]

        self.win.active_process = object()  # a dummy; only None-ness matters
        self.win.active_job_is_flash = True
        try:
            self.win.load_flash_devices()
            # The fake CLI answers; the stale refresh must not have replaced anything.
            self.assertTrue(wait_until(lambda: not self.win._active_queries))
            pump_events(50)
            self.assertIs(self.win.raw_devices, before_devices)
            after_texts = [self.win.device_combo.itemText(i) for i in range(self.win.device_combo.count())]
            self.assertEqual(after_texts, before_texts)
        finally:
            self.win.active_process = None
            self.win.active_job_is_flash = False

    def test_a_mounted_disk_is_flagged_and_never_preselected(self):
        self.win.tabs.setCurrentIndex(6)
        self.assertTrue(wait_until(lambda: len(self.win.raw_devices) > 0))
        # /dev/sdb is the first safe disk but has a mounted data partition: /dev/sdc is picked instead.
        self.assertEqual(self.win.raw_devices[self.win.device_combo.currentIndex()]["path"], "/dev/sdc")
        sdb_idx = next(i for i, d in enumerate(self.win.raw_devices) if d["path"] == "/dev/sdb")
        self.assertIn("mounted at /run/media/user/BACKUP", self.win.device_combo.itemText(sdb_idx))
        self.win.device_combo.setCurrentIndex(sdb_idx)
        pump_events(20)
        self.assertIn("is mounted at /run/media/user/BACKUP. Everything on it will be erased",
                      self.win.lbl_confirm_prompt.text())

    def test_root_package_job_cannot_be_cancelled_or_closed(self):
        self.win.run_cli_job(["test-long", "0.05"], "Update", is_root=True)
        pump_events(80)
        self.assertFalse(self.win.btn_cancel_job.isEnabled())
        with patch.object(gui.QMessageBox, "information") as info:
            self.win.on_cancel_active_job()
            self.assertFalse(self.win.close())
        self.assertEqual(info.call_count, 2)
        self.assertIsNotNone(self.win.active_process)
        self.assertFalse(self.win.job_cancelled)
        self.assertTrue(wait_until(lambda: self.win.active_process is None, timeout_ms=10000))

    def test_app_remove_asks_first_and_lists_the_apps(self):
        tab = self.win.tab_apps
        self.win.tabs.setCurrentIndex(1)
        self.assertTrue(wait_until(lambda: tab.tree.topLevelItemCount() > 0))
        with patch.object(tab, "get_selected_ids", return_value=["firefox"]), \
                patch.object(self.win, "run_cli_job") as run, \
                patch.object(gui.QMessageBox, "warning", return_value=gui.QMessageBox.No) as ask:
            tab.run_batch_action("remove")
            run.assert_not_called()
            self.assertIn("Firefox", ask.call_args[0][2])
            ask.return_value = gui.QMessageBox.Yes
            tab.run_batch_action("remove")
            run.assert_called_once()
            self.assertTrue(run.call_args.kwargs["is_root"])

    def test_long_job_progress_and_cancel(self):
        self.win.run_cli_job(["test-long", "0.05"], "Slow Job")
        pump_events(80)
        self.assertTrue(self.win.btn_cancel_job.isEnabled())
        self.assertFalse(self.win.btn_run_update.isEnabled())

        self.win.btn_cancel_job.click()
        self.assertTrue(wait_until(lambda: self.win.active_process is None, timeout_ms=3000))
        self.assertIn("Terminating job", self.win.log_text.toPlainText())
        self.assertTrue(self.win.btn_run_update.isEnabled())
        self.assertFalse(self.win.btn_cancel_job.isEnabled())

    def test_closing_during_job_asks_first(self):
        self.win.run_cli_job(["test-long", "0.05"], "Slow Job")
        pump_events(80)
        with patch.object(gui.QMessageBox, "warning", return_value=gui.QMessageBox.No) as ask:
            self.win.show()
            self.assertFalse(self.win.close())
        ask.assert_called_once()
        self.assertIsNotNone(self.win.active_process)
        self.assertTrue(self.win.isVisible())
        with patch.object(gui.QMessageBox, "warning", return_value=gui.QMessageBox.Yes):
            self.assertTrue(self.win.close())
        self.assertIsNone(self.win.active_process)

    def test_failing_job(self):
        self.win.run_cli_job(["test-fail"], "Failing Job")
        self.assertTrue(wait_until(lambda: "failed with exit code 42" in self.win.lbl_job_status.text()))

    def test_shutdown_during_running_job(self):
        # Verify that closing the window during a running job does not crash or dump core
        self.win.run_cli_job(["test-long", "0.2"], "Background Job")
        pump_events(50)
        with patch.object(gui.QMessageBox, "warning", return_value=gui.QMessageBox.Yes):
            self.win.close()
        pump_events(100)
        self.assertIsNone(self.win.active_process)


@unittest.skipUnless(HAS_PYSIDE6, "PySide6 not installed; skipping screenshot generation")
class TestRenderScreenshots(unittest.TestCase):
    """Render all tabs to PNG under .work/gui/ and verify image artifacts."""

    @classmethod
    def setUpClass(cls):
        os.environ["QT_QPA_PLATFORM"] = "offscreen"
        os.environ["TUXUTIL_CLI"] = f"{sys.executable} {FAKE_CLI_PATH}"
        cls.app = get_qapp()

        cls.scratch_dirs = [
            Path(__file__).parent.parent / ".work" / "gui",
        ]
        for d in cls.scratch_dirs:
            d.mkdir(parents=True, exist_ok=True)

    def save_screenshot(self, widget, filename):
        for out_dir in self.scratch_dirs:
            target = out_dir / filename
            pixmap = widget.grab()
            saved = pixmap.save(str(target), "PNG")
            self.assertTrue(saved, f"Failed to save screenshot {target}")
            self.assertTrue(target.is_file(), f"File does not exist: {target}")
            self.assertGreater(target.stat().st_size, 1000, f"Screenshot file too small: {target}")

    def test_render_all_views(self):
        win = gui.TuxUtilWindow()
        win.show()
        pump_events(80)

        # 1. Doctor tab
        self.assertTrue(wait_until(lambda: win.lbl_distro_name.text() != "Detecting..."))
        win.tabs.setCurrentIndex(0)
        pump_events(80)
        self.save_screenshot(win, "01_doctor_tab.png")

        # 2. Apps tab
        win.tabs.setCurrentIndex(1)
        self.assertTrue(wait_until(lambda: win.tab_apps.tree.topLevelItemCount() > 0))
        pump_events(80)
        self.save_screenshot(win, "02_apps_tab.png")

        # 3. Tweaks tab
        win.tabs.setCurrentIndex(2)
        self.assertTrue(wait_until(lambda: win.tab_tweaks.tree.topLevelItemCount() > 0))
        pump_events(80)
        self.save_screenshot(win, "03_tweaks_tab.png")

        # 4. Updates tab
        win.tabs.setCurrentIndex(3)
        pump_events(80)
        self.save_screenshot(win, "04_updates_tab.png")

        # 5. Windows ISO tab
        win.tabs.setCurrentIndex(4)
        self.assertTrue(wait_until(lambda: win.tab_winiso.dynamic_form is not None))
        win.tab_winiso.iso_path_edit.setText("/fake/path/win11_23h2.iso")
        self.assertTrue(wait_until(lambda: win.tab_winiso.editions_tree.topLevelItemCount() > 0))
        pump_events(80)
        self.save_screenshot(win, "05_winiso_tab.png")

        # 6. Linux ISO tab
        win.tabs.setCurrentIndex(5)
        self.assertTrue(wait_until(lambda: win.tab_linuxiso.dynamic_form is not None))
        win.tab_linuxiso.iso_path_edit.setText("/fake/path/archlinux-live.iso")
        self.assertTrue(wait_until(lambda: "Supported" in win.tab_linuxiso.lbl_supported.text()))
        pump_events(80)
        self.save_screenshot(win, "06_linuxiso_tab.png")

        # 7. Flash USB tab (clean state: safe device selected, no confirm typed, button disabled, cancel disabled)
        win.tabs.setCurrentIndex(6)
        self.assertTrue(wait_until(lambda: len(win.raw_devices) > 0))
        sdb_idx = next(i for i, d in enumerate(win.raw_devices) if d["path"] == "/dev/sdb")
        win.device_combo.setCurrentIndex(sdb_idx)
        pump_events(80)
        self.save_screenshot(win, "07_flash_tab.png")

        # 8. Running long job view
        win.run_cli_job(["test-long", "0.03"], "Customizing Live Image")
        pump_events(120)
        self.save_screenshot(win, "08_job_running.png")

        # 9. Finished successful job view
        self.assertTrue(wait_until(lambda: win.active_process is None, timeout_ms=5000))
        pump_events(80)
        self.save_screenshot(win, "09_job_success.png")

        # 10. Failed job view
        win.run_cli_job(["test-fail"], "Failing Diagnostic Job")
        self.assertTrue(wait_until(lambda: win.active_process is None, timeout_ms=3000))
        pump_events(80)
        self.save_screenshot(win, "10_job_failed.png")

        win.close()
        pump_events(80)


@unittest.skipUnless(HAS_PYSIDE6, "PySide6 not installed")
class ProcessFailureTest(unittest.TestCase):
    def setUp(self):
        get_qapp()
        patcher = patch.dict(os.environ, {"TUXUTIL_CLI": f"{sys.executable} {FAKE_CLI_PATH}"})
        patcher.start()
        self.addCleanup(patcher.stop)
        self.win = gui.TuxUtilWindow()
        self.addCleanup(self.win.close)
        wait_until(lambda: not self.win._active_queries)

    def test_program_that_cannot_start_reports_and_recovers(self):
        results = []
        with patch.dict(os.environ, {"TUXUTIL_CLI": "/nonexistent/tuxutil"}):
            self.win.run_cli_query(["doctor"], lambda code, out, err: results.append((code, err)))
            self.assertTrue(wait_until(lambda: results))
            self.assertEqual(results[0][0], -1)
            self.assertTrue(results[0][1])
            self.assertFalse(self.win._active_queries)
            self.win.run_cli_job(["update"], "Update")
            self.assertTrue(wait_until(lambda: self.win.active_process is None))
        self.assertFalse(self.win.btn_cancel_job.isEnabled())
        self.assertIn("failed", self.win.lbl_job_status.text())

    def test_a_query_that_cannot_start_answers_exactly_once(self):
        # on_error synthesizes one on_finish for FailedToStart; Qt must not deliver a second one.
        calls = []
        with patch.dict(os.environ, {"TUXUTIL_CLI": "/nonexistent/tuxutil"}):
            self.win.run_cli_query(["doctor"], lambda code, out, err: calls.append((code, err)))
            self.assertTrue(wait_until(lambda: bool(calls)))
            pump_events(150)
        self.assertEqual(len(calls), 1)
        self.assertEqual(calls[0][0], -1)
        self.assertTrue(calls[0][1])

    def test_a_killed_query_answers_once_and_a_killed_job_reports_failed(self):
        code = "import os, signal; os.kill(os.getpid(), signal.SIGKILL)"
        with patch.dict(os.environ, {"TUXUTIL_CLI": shlex.join([sys.executable, "-c", code])}):
            calls = []
            self.win.run_cli_query(["x"], lambda *a: calls.append(a))
            self.assertTrue(wait_until(lambda: bool(calls)))
            pump_events(100)
            self.assertEqual(len(calls), 1)  # CrashExit still delivers finished, exactly once
            self.win.run_cli_job(["x"], "Killed Job")
            self.assertTrue(wait_until(lambda: self.win.active_process is None))
            pump_events(100)
        self.assertIn("failed", self.win.lbl_job_status.text())
        self.assertFalse(self.win.btn_cancel_job.isEnabled())

    def test_a_progress_line_split_across_reads_never_reaches_the_log(self):
        # One @progress line written a character at a time: the line buffer must reassemble it.
        # chr(64) keeps the literal '@progress' out of the echoed command line in the log.
        code = (
            "import sys, time\n"
            "line = chr(64) + 'progress 50 half-way\\n'\n"
            "for ch in line:\n"
            "    sys.stdout.write(ch); sys.stdout.flush(); time.sleep(0.002)\n"
            "sys.stdout.write('all done\\n'); sys.stdout.flush()\n"
        )
        with patch.dict(os.environ, {"TUXUTIL_CLI": shlex.join([sys.executable, "-c", code])}):
            self.win.run_cli_job(["x"], "Chunked Job")
            self.assertTrue(wait_until(lambda: self.win.active_process is None))
            pump_events(100)
        self.assertEqual(self.win.progress_bar.value(), 50)
        self.assertNotIn("@progress", self.win.log_text.toPlainText())
        self.assertIn("all done", self.win.log_text.toPlainText())

    def test_rejected_flash_does_not_mark_a_flash_as_running(self):
        with patch.dict(os.environ, {"TUXUTIL_CLI": f"{sys.executable} -c"}), \
                patch("PySide6.QtWidgets.QMessageBox.warning") as warned:
            self.win.run_cli_job(["import time; time.sleep(30)"], "Other")
            proc = self.win.active_process
            self.win.run_cli_job(["pass"], "Flash", is_flash=True)
            warned.assert_called_once()
            self.assertFalse(self.win.active_job_is_flash)
            proc.kill()
            self.assertTrue(wait_until(lambda: self.win.active_process is None))

    def test_flash_cancel_closes_stdin_and_never_signals(self):
        # This fake writer exits only on stdin EOF, and ignores SIGTERM as a root process effectively does.
        code = "import signal,sys; signal.signal(signal.SIGTERM, signal.SIG_IGN); sys.stdin.read(); sys.exit(143)"
        with patch.dict(os.environ, {"TUXUTIL_CLI": f"{sys.executable} -c"}):
            self.win.run_cli_job([code], "Flash", is_flash=True)
            proc = self.win.active_process
            self.assertTrue(proc.waitForStarted(5000))
            self.assertTrue(self.win.btn_cancel_job.isEnabled())
            with patch.object(proc, "terminate") as terminate, patch.object(proc, "kill") as kill:
                self.win.on_cancel_active_job()
                self.assertFalse(self.win.btn_cancel_job.isEnabled())
                self.assertTrue(wait_until(lambda: self.win.active_process is None))
            terminate.assert_not_called()
            kill.assert_not_called()
        self.assertEqual(self.win.lbl_job_status.text(), "Flash cancelled")

    def test_flash_that_finishes_despite_cancel_reports_success(self):
        with patch.dict(os.environ, {"TUXUTIL_CLI": f"{sys.executable} -c"}):
            self.win.run_cli_job(["import sys; sys.stdin.read()"], "Flash", is_flash=True)
            self.assertTrue(self.win.active_process.waitForStarted(5000))
            self.win.on_cancel_active_job()
            self.assertTrue(wait_until(lambda: self.win.active_process is None))
        self.assertIn("completed successfully", self.win.lbl_job_status.text())

    def test_window_stays_open_during_a_flash(self):
        with patch.dict(os.environ, {"TUXUTIL_CLI": f"{sys.executable} -c"}), \
                patch("PySide6.QtWidgets.QMessageBox.information") as told:
            self.win.run_cli_job(["import time; time.sleep(30)"], "Flash", is_flash=True)
            proc = self.win.active_process
            self.assertTrue(proc.waitForStarted(5000))
            event = MagicMock()
            self.win.closeEvent(event)
            event.ignore.assert_called_once()
            told.assert_called_once()
            self.assertEqual(proc.state(), type(proc).ProcessState.Running)
            proc.kill()
            self.assertTrue(wait_until(lambda: self.win.active_process is None))

    def test_a_second_cancel_click_does_not_signal_again(self):
        with patch.dict(os.environ, {"TUXUTIL_CLI": f"{sys.executable} -c"}):
            self.win.run_cli_job(["import time; time.sleep(30)"], "Slow")
            proc = self.win.active_process
            self.assertTrue(proc.waitForStarted(5000))
            with patch("os.killpg") as killpg, patch.object(proc, "terminate") as terminate:
                self.win.on_cancel_active_job()
                self.assertFalse(self.win.btn_cancel_job.isEnabled())
                self.win.on_cancel_active_job()
                if self.win._job_new_session:
                    self.assertEqual(killpg.call_count, 1)
                    terminate.assert_not_called()
                else:
                    self.assertEqual(terminate.call_count, 1)
                    killpg.assert_not_called()
            proc.kill()
            self.assertTrue(wait_until(lambda: self.win.active_process is None))
            self.win.run_cli_job(["import time; time.sleep(30)"], "Next")
            self.assertTrue(self.win.btn_cancel_job.isEnabled())
            self.win.active_process.kill()
            self.assertTrue(wait_until(lambda: self.win.active_process is None))

    def test_close_anyway_cancels_before_killing(self):
        with patch.dict(os.environ, {"TUXUTIL_CLI": f"{sys.executable} -c"}), \
                patch("PySide6.QtWidgets.QMessageBox.warning", return_value=QMessageBox.Yes):
            self.win.run_cli_job(["import time; time.sleep(30)"], "Slow")
            proc = self.win.active_process
            self.assertTrue(proc.waitForStarted(5000))
            event = QCloseEvent()
            with patch.object(self.win, "on_cancel_active_job", wraps=self.win.on_cancel_active_job) as cancel:
                self.win.closeEvent(event)
            cancel.assert_called_once()
            self.assertTrue(wait_until(lambda: proc.state() == type(proc).ProcessState.NotRunning, timeout_ms=12000))

    def test_cancel_timer_does_not_kill_the_next_job(self):
        with patch.dict(os.environ, {"TUXUTIL_CLI": f"{sys.executable} -c"}):
            self.win.run_cli_job(["import time; time.sleep(30)"], "First")
            first = self.win.active_process
            self.assertTrue(first.waitForStarted(5000))
            self.win.on_cancel_active_job()
            self.assertTrue(wait_until(lambda: self.win.active_process is None))
            self.win.run_cli_job(["import time; time.sleep(30)"], "Second")
            second = self.win.active_process
            self.assertTrue(second.waitForStarted(5000))
            pump_events(1300)
            self.assertIs(self.win.active_process, second)
            self.assertEqual(second.state(), type(second).ProcessState.Running)
            second.kill()
            self.assertTrue(wait_until(lambda: self.win.active_process is None))

    def test_pasted_link_reaches_the_process_by_environment_only(self):
        code = "import os, sys; print('ARGV', sys.argv[1:], 'ENV', os.environ.get('TUXUTIL_DOWNLOAD_URL'))"
        with patch.dict(os.environ, {"TUXUTIL_CLI": shlex.join([sys.executable, "-c", code])}):
            self.win.run_cli_job(["iso", "download"], "Download", env={"TUXUTIL_DOWNLOAD_URL": "https://x.test/a?sig=1"})
            self.assertTrue(wait_until(lambda: self.win.active_process is None))
        self.assertIn("ARGV ['iso', 'download'] ENV https://x.test/a?sig=1", self.win.log_text.toPlainText())

    def test_password_goes_through_the_environment(self):
        code = "import os, sys; print('ARGV', sys.argv[1:], 'ENV', os.environ.get('TUXUTIL_PASSWORD'))"
        with patch.dict(os.environ, {"TUXUTIL_CLI": shlex.join([sys.executable, "-c", code])}):
            self.win.run_cli_job(["winiso", "build", "--password", "hunter2", "--username", "tux"], "Build")
            self.assertTrue(wait_until(lambda: self.win.active_process is None))
        log = self.win.log_text.toPlainText()
        self.assertIn("ARGV ['winiso', 'build', '--username', 'tux'] ENV hunter2", log)

    def test_a_password_given_twice_leaves_argv_once_with_the_last_value(self):
        code = "import os, sys; print('ARGV', sys.argv[1:], 'ENV', os.environ.get('TUXUTIL_PASSWORD'))"
        with patch.dict(os.environ, {"TUXUTIL_CLI": shlex.join([sys.executable, "-c", code])}):
            self.win.run_cli_job(["winiso", "build", "--password", "a", "--password", "b"], "Build")
            self.assertTrue(wait_until(lambda: self.win.active_process is None))
        log = self.win.log_text.toPlainText()
        self.assertIn("ARGV ['winiso', 'build'] ENV b", log)
        self.assertNotIn("'a'", log)

    def test_stale_linux_info_cannot_enable_build(self):
        tab = self.win.tab_linuxiso
        tab.iso_path_edit.setText("/fake/path/archlinux-live.iso")
        tab.iso_path_edit.setText("/fake/path/unsupported-live.iso")
        self.assertTrue(wait_until(lambda: "Unsupported" in tab.lbl_supported.text()))
        wait_until(lambda: not self.win._active_queries)
        self.assertFalse(tab.btn_build.isEnabled())
        tab.iso_path_edit.setText("/fake/path/archlinux-live.iso")
        self.assertTrue(wait_until(lambda: "Supported" in tab.lbl_supported.text() and "Un" not in tab.lbl_supported.text()))
        self.assertTrue(tab.btn_build.isEnabled())
        tab.iso_path_edit.setText("")
        self.win.set_actions_enabled(True)
        self.assertFalse(tab.btn_build.isEnabled())


class DryRunTest(unittest.TestCase):
    def test_gui_passes_dry_run_to_the_cli(self):
        with patch.dict(os.environ) as env, patch("tuxutil.system.DRY_RUN", True):
            env.pop("TUXUTIL_CLI", None)
            self.assertIn("--dry-run", gui.get_cli_base_cmd())
        with patch.dict(os.environ) as env, patch("tuxutil.system.DRY_RUN", False):
            env.pop("TUXUTIL_CLI", None)
            self.assertNotIn("--dry-run", gui.get_cli_base_cmd())


@unittest.skipUnless(HAS_PYSIDE6, "PySide6 not installed")
class GuiCallbackShapeTests(unittest.TestCase):
    """Wrong-shaped CLI answers show the screen's error banner instead of half-filling it.

    Each test drives an on_done callback directly with a crafted (exit_code, stdout, stderr),
    the way run_cli_query would deliver it.
    """

    @classmethod
    def setUpClass(cls):
        os.environ["QT_QPA_PLATFORM"] = "offscreen"
        os.environ["TUXUTIL_CLI"] = f"{sys.executable} {FAKE_CLI_PATH}"
        cls.app = get_qapp()

    def setUp(self):
        self.win = gui.TuxUtilWindow()
        self.win.show()
        pump_events(50)
        self.captured = []
        self.win.run_cli_query = lambda args, cb: self.captured.append(cb)

    def tearDown(self):
        self.win.close()
        pump_events(30)

    def drive(self, starter, exit_code=0, stdout="", stderr=""):
        """Start one query and answer its callback with a crafted CLI result."""
        del self.captured[:]
        starter()
        self.assertEqual(len(self.captured), 1, "expected exactly one CLI query")
        self.captured[0](exit_code, stdout, stderr)

    # --- Doctor tab (load_doctor_info)
    def test_doctor_with_a_list_instead_of_an_object_shows_the_banner(self):
        self.drive(self.win.load_doctor_info, 0, "[]")
        self.assertFalse(self.win.doctor_banner.isHidden())

    def test_doctor_with_null_shows_the_banner(self):
        self.drive(self.win.load_doctor_info, 0, "null")
        self.assertFalse(self.win.doctor_banner.isHidden())

    def test_doctor_missing_as_a_string_is_not_split_into_letters(self):
        self.win.tools_list.clear()
        self.drive(self.win.load_doctor_info, 0, '{"name": "X", "missing": "git"}')
        self.assertFalse(self.win.doctor_banner.isHidden())
        self.assertEqual(self.win.tools_list.count(), 0)

    def test_doctor_labels_survive_non_string_values(self):
        self.drive(self.win.load_doctor_info, 0, '{"name": 42, "family": null, "missing": []}')
        self.assertEqual(self.win.lbl_distro_name.text(), "42")
        self.assertEqual(self.win.lbl_distro_family.text(), "Unknown")

    def test_doctor_tuxutil_that_is_not_an_object_is_ignored(self):
        self.drive(self.win.load_doctor_info, 0, '{"name": "X", "tuxutil": "nope", "missing": []}')
        self.assertTrue(self.win.lbl_update.isHidden())

    def test_doctor_update_url_cannot_inject_html(self):
        # The update label renders rich text, so a crafted update_url must not break out of the href.
        payload = {"name": "X", "missing": [],
                   "tuxutil": {"update_available": True, "latest": "1.0",
                               "update_url": "https://x.test/'><b>hi</b>"}}
        self.drive(self.win.load_doctor_info, 0, json.dumps(payload))
        self.assertNotIn("<b>", self.win.lbl_update.text())
        self.assertIn("release page", self.win.lbl_update.text())

    # --- Apps/Tweaks catalog (load_catalog / populate_tree)
    def test_catalog_with_a_dict_instead_of_a_list_shows_the_banner(self):
        self.drive(self.win.tab_apps.load_catalog, 0, '{"a": 1}')
        self.assertFalse(self.win.tab_apps.banner.isHidden())

    def test_catalog_with_null_shows_the_banner(self):
        self.drive(self.win.tab_apps.load_catalog, 0, "null")
        self.assertFalse(self.win.tab_apps.banner.isHidden())

    def test_catalog_items_that_are_not_objects_show_the_banner(self):
        self.drive(self.win.tab_apps.load_catalog, 0, '["git"]')
        self.assertFalse(self.win.tab_apps.banner.isHidden())

    def test_catalog_fields_of_the_wrong_type_do_not_crash_the_tree(self):
        items = [
            {"id": "a", "name": "A", "category": None, "description": 42, "installed": False, "available": True},
            {"id": "b", "name": None, "category": "c", "description": "", "installed": False, "available": True},
        ]
        self.drive(self.win.tab_apps.load_catalog, 0, json.dumps(items))
        self.assertEqual(self.win.tab_apps.tree.topLevelItemCount(), 2)  # General (null) and C ("c")
        for i in range(2):
            self.assertEqual(self.win.tab_apps.tree.topLevelItem(i).childCount(), 1)

    def test_tweak_fields_of_the_wrong_type_do_not_crash_the_tree(self):
        items = [{"id": "t", "name": "T", "category": "C", "description": 42,
                  "risk": 5, "applied": None, "available": True}]
        self.drive(self.win.tab_tweaks.load_catalog, 0, json.dumps(items))
        cat = self.win.tab_tweaks.tree.topLevelItem(0)
        self.assertEqual(cat.childCount(), 1)
        self.assertEqual(cat.child(0).text(4), "42")  # description str()-ed into the cell
        self.assertEqual(cat.child(0).text(1), "5")   # risk str()-ed, not crashed

    # --- ISO tab download catalog (load_download_catalog)
    def test_download_catalog_with_a_wrong_shape_leaves_a_usable_empty_picker(self):
        iso = self.win.tab_linuxiso
        self.drive(iso.load_download_catalog, 0, '{"a": 1}')
        self.assertFalse(iso.download_row.isHidden())  # the picker must still appear
        self.assertEqual(iso.download_combo.count(), 0)

    def test_download_catalog_skips_entries_that_are_not_objects(self):
        iso = self.win.tab_linuxiso
        entries = [{"id": "arch", "name": "Arch", "kind": "linux", "direct": True, "page": "", "notes": ""}, "junk"]
        self.drive(iso.load_download_catalog, 0, json.dumps(entries))
        self.assertEqual(iso.download_combo.count(), 1)

    # --- ISO tab options form (load_options)
    def test_options_with_a_dict_instead_of_a_list_shows_the_banner(self):
        tab = self.win.tab_linuxiso
        tab.download_combo.addItem("seed")  # skip the download-catalog load an empty combo would trigger
        self.drive(tab.load_options, 0, '{"a": 1}')
        self.assertFalse(tab.banner.isHidden())
        self.assertIsNone(tab.dynamic_form)

    def test_options_with_a_wrong_shape_keeps_the_previous_form(self):
        tab = self.win.tab_linuxiso
        tab.download_combo.addItem("seed")
        form = gui.DynamicFormWidget([{"flag": "--pkg", "type": "str", "label": "P"}])
        tab.options_layout.addWidget(form)  # as load_options does for the form it builds
        tab.dynamic_form = form
        self.drive(tab.load_options, 0, '{"a": 1}')
        self.assertFalse(tab.banner.isHidden())
        self.assertIs(tab.dynamic_form, form)
        self.assertGreaterEqual(tab.options_layout.indexOf(form), 0)  # the old form survives

    def test_options_entries_that_are_not_objects_show_the_banner(self):
        tab = self.win.tab_linuxiso
        tab.download_combo.addItem("seed")
        self.drive(tab.load_options, 0, '["git"]')
        self.assertFalse(tab.banner.isHidden())
        self.assertIsNone(tab.dynamic_form)

    def test_options_whose_form_cannot_be_built_keep_the_old_form_and_retry_reloads(self):
        tab = self.win.tab_linuxiso
        tab.download_combo.addItem("seed")
        self.drive(tab.load_options, 0, json.dumps([{"flag": "--pkg", "type": "str", "label": "P"}]))
        form = tab.dynamic_form
        self.assertIsNotNone(form)
        self.drive(tab.load_options, 0, json.dumps([{"flag": "--overlay", "type": "path", "help": 42}]))
        self.assertFalse(tab.banner.isHidden())
        self.assertIs(tab.dynamic_form, form)
        self.assertGreaterEqual(tab.options_layout.indexOf(form), 0)
        with patch.object(tab, "load_options") as reload:
            tab.on_retry()
        reload.assert_called_once()  # the banner was an options failure, so Retry reloads them

    def test_a_schema_row_without_a_flag_is_skipped(self):
        form = gui.DynamicFormWidget(
            [{"type": "str", "label": "No Flag"}, {"flag": "--pkg", "type": "str", "label": "P"}])
        self.assertEqual(form.collect_args(), [])
        form.fields["--pkg"][1].setText("x")
        self.assertEqual(form.collect_args(), ["--pkg", "x"])

    # --- ISO tab info (on_refresh_info)
    def test_iso_info_with_a_list_instead_of_an_object_shows_the_banner(self):
        tab = self.win.tab_winiso
        tab.iso_path_edit.setText("/fake/path/win11.iso")  # fires its own query; drive() clears it
        self.drive(tab.on_refresh_info, 0, "[]")
        self.assertFalse(tab.banner.isHidden())
        self.assertTrue(tab.info_group.isHidden())  # nothing half-filled

    def test_linuxiso_info_labels_survive_non_string_values(self):
        tab = self.win.tab_linuxiso
        tab.iso_path_edit.setText("/fake/path/archlinux-live.iso")
        payload = {"family": 42, "arch": None, "notes": 7, "supported": True}
        self.drive(tab.on_refresh_info, 0, json.dumps(payload))
        self.assertEqual(tab.lbl_family.text(), "42")
        self.assertEqual(tab.lbl_arch.text(), "Unknown")
        self.assertEqual(tab.lbl_notes.text(), "7")
        self.assertTrue(tab.btn_build.isEnabled())

    def test_winiso_editions_that_are_not_a_list_show_the_banner(self):
        tab = self.win.tab_winiso
        tab.iso_path_edit.setText("/fake/path/win11.iso")
        self.drive(tab.on_refresh_info, 0, '{"editions": "nope"}')
        self.assertFalse(tab.banner.isHidden())

    def test_winiso_bad_editions_for_a_new_iso_keep_the_old_rows_hidden(self):
        tab = self.win.tab_winiso
        tab.iso_path_edit.setText("/fake/path/a.iso")
        self.drive(tab.on_refresh_info, 0, json.dumps({"editions": [{"index": 1, "name": "A"}]}))
        tab.info_group.setVisible(False)  # what changing the source does
        tab.iso_path_edit.setText("/fake/path/b.iso")
        self.drive(tab.on_refresh_info, 0, '{"editions": "bad"}')
        self.assertFalse(tab.banner.isHidden())
        self.assertTrue(tab.info_group.isHidden())  # A's rows must not show for B

    def test_winiso_editions_skip_non_object_rows_and_bad_sizes(self):
        tab = self.win.tab_winiso
        tab.iso_path_edit.setText("/fake/path/win11.iso")
        payload = {"editions": [{"index": 1, "name": "X", "arch": "x64", "size_bytes": "big", "build": "1"}, "junk"]}
        self.drive(tab.on_refresh_info, 0, json.dumps(payload))
        self.assertEqual(tab.editions_tree.topLevelItemCount(), 1)
        self.assertEqual(tab.editions_tree.topLevelItem(0).text(4), "big B")

    def test_format_size_with_a_non_numeric_value_does_not_crash(self):
        self.assertEqual(gui.format_size("abc"), "abc B")
        self.assertEqual(gui.format_size(None), "0 B")
        self.assertEqual(gui.format_size(""), "0 B")
        self.assertEqual(gui.format_size(False), "0 B")
        self.assertEqual(gui.format_size(10**400), f"{10**400} B")

    # --- Flash tab device list (load_flash_devices)
    def test_flash_list_with_a_dict_instead_of_a_list_shows_the_banner(self):
        self.drive(self.win.load_flash_devices, 0, '{"a": 1}')
        self.assertFalse(self.win.flash_banner.isHidden())
        self.assertEqual(self.win.raw_devices, [])  # the old list is not corrupted

    def test_flash_device_path_that_is_not_text_keeps_the_old_list(self):
        good = [{"path": "/dev/sdz", "model": "Stick", "size_bytes": 1000, "safe": True, "reason": ""}]
        self.drive(self.win.load_flash_devices, 0, json.dumps(good))
        self.drive(self.win.load_flash_devices, 0, json.dumps([{"path": 42, "safe": True}]))
        self.assertFalse(self.win.flash_banner.isHidden())
        self.assertEqual(self.win.raw_devices, good)

    def test_flash_devices_that_are_not_objects_show_the_banner(self):
        self.drive(self.win.load_flash_devices, 0, '["sda"]')
        self.assertFalse(self.win.flash_banner.isHidden())
        self.assertEqual(self.win.raw_devices, [])

    def test_flash_device_fields_of_the_wrong_type_do_not_crash_the_list(self):
        devices = [{"path": None, "model": None, "size_bytes": None, "safe": True, "reason": None}]
        self.drive(self.win.load_flash_devices, 0, json.dumps(devices))
        self.assertEqual(len(self.win.raw_devices), 1)
        self.assertIn("Drive", self.win.device_combo.itemText(0))
        self.win.device_combo.setCurrentIndex(0)
        pump_events(20)
        # a device without a usable path can never pass the typed confirmation
        self.assertFalse(self.win.btn_flash_write.isEnabled())

    # --- Part C: catalog screens
    def test_an_empty_catalog_leaves_an_empty_usable_tree(self):
        self.drive(self.win.tab_apps.load_catalog, 0, "[]")
        self.assertEqual(self.win.tab_apps.tree.topLevelItemCount(), 0)
        self.assertEqual(self.win.tab_apps.cat_combo.count(), 1)  # just "All Categories"
        self.win.tab_apps.set_all_checked(True)
        self.assertEqual(self.win.tab_apps.get_selected_ids(), [])

    def test_catalog_items_missing_category_or_name_still_render(self):
        items = [{"id": "no-cat", "name": "No Cat", "description": "", "installed": False, "available": True},
                 {"id": "no-name", "category": "C", "description": "", "installed": False, "available": True}]
        self.drive(self.win.tab_apps.load_catalog, 0, json.dumps(items))
        texts = []
        for i in range(self.win.tab_apps.tree.topLevelItemCount()):
            cat = self.win.tab_apps.tree.topLevelItem(i)
            for j in range(cat.childCount()):
                texts.append(cat.child(j).text(0))
        joined = " ".join(texts)
        self.assertEqual(len(texts), 2)
        self.assertIn("no-cat", joined)
        self.assertIn("no-name", joined)

    def test_duplicate_ids_are_sent_once_even_when_two_rows_are_checked(self):
        items = [{"id": "dup", "name": "First", "category": "C", "description": "", "installed": False, "available": True},
                 {"id": "dup", "name": "Second", "category": "D", "description": "", "installed": False, "available": True}]
        self.drive(self.win.tab_apps.load_catalog, 0, json.dumps(items))
        self.win.tab_apps.set_all_checked(True)
        self.assertEqual(self.win.tab_apps.get_selected_ids(), ["dup"])

    def test_a_non_string_id_is_skipped_not_crashing_the_batch(self):
        items = [{"id": ["git"], "name": "Bad", "category": "C", "description": "", "installed": False, "available": True},
                 {"id": "ok", "name": "Good", "category": "C", "description": "", "installed": False, "available": True}]
        self.drive(self.win.tab_apps.load_catalog, 0, json.dumps(items))
        self.win.tab_apps.set_all_checked(True)
        self.assertEqual(self.win.tab_apps.get_selected_ids(), ["ok"])

    def test_a_category_that_disappears_after_a_reload_drops_the_stale_selection(self):
        first = [{"id": "a", "name": "A", "category": "Graphics", "description": "", "installed": False, "available": True}]
        self.drive(self.win.tab_apps.load_catalog, 0, json.dumps(first))
        self.win.tab_apps.cat_combo.setCurrentText("Graphics")
        second = [{"id": "b", "name": "B", "category": "Sound", "description": "", "installed": False, "available": True}]
        self.drive(self.win.tab_apps.load_catalog, 0, json.dumps(second))
        self.assertEqual(self.win.tab_apps.cat_combo.currentText(), "All Categories")
        self.assertEqual(self.win.tab_apps.tree.topLevelItemCount(), 1)  # Sound with its item, nothing hidden away

    def test_names_with_ampersand_or_markup_are_stored_verbatim(self):
        items = [{"id": "a&b", "name": "Fish & Chips <b>bold</b>", "category": "Media",
                  "description": "", "installed": False, "available": True}]
        self.drive(self.win.tab_apps.load_catalog, 0, json.dumps(items))
        cat = self.win.tab_apps.tree.topLevelItem(0)
        self.assertEqual(cat.text(0), "Media")  # category is capitalize()d on purpose
        node = cat.child(0)
        self.assertEqual(node.text(0), "Fish & Chips <b>bold</b> (a&b)")
        self.win.tab_apps.search_edit.setText("a&b")  # the filter still finds it
        pump_events(30)
        self.assertFalse(node.isHidden())

    def test_two_thousand_items_load_and_select(self):
        items = [{"id": f"app-{i}", "name": f"App {i}", "category": f"Cat {i % 40}",
                  "description": "", "installed": False, "available": True} for i in range(2000)]
        self.drive(self.win.tab_apps.load_catalog, 0, json.dumps(items))
        total = sum(self.win.tab_apps.tree.topLevelItem(i).childCount()
                    for i in range(self.win.tab_apps.tree.topLevelItemCount()))
        self.assertEqual(total, 2000)
        self.win.tab_apps.set_all_checked(True)
        self.assertEqual(len(self.win.tab_apps.get_selected_ids()), 2000)

    # --- Part D: how option values become CLI arguments
    def test_collect_args_sends_dash_leading_values_in_equals_form(self):
        # argparse reads a space-separated value starting with '-' as a flag ('expected one argument');
        # the =-form binds it. Everything else keeps the plain two-token form.
        form = gui.DynamicFormWidget([
            {"flag": "--work-dir", "type": "path", "label": "W"},
            {"flag": "--username", "type": "str", "label": "U"},
            {"flag": "--drivers", "type": "list", "label": "D"},
        ])
        form.fields["--work-dir"][1].setText("-weird dir")
        form.fields["--username"][1].setText("-bob")
        form.fields["--drivers"][1].addItem("-x")
        self.assertEqual(form.collect_args(), ["--work-dir=-weird dir", "--username=-bob", "--drivers=-x"])
        form.fields["--work-dir"][1].setText("/work dir")
        form.fields["--username"][1].setText("ad=min")
        form.fields["--drivers"][1].clear()
        form.fields["--drivers"][1].addItem("/x")
        self.assertEqual(form.collect_args(), ["--work-dir", "/work dir", "--username", "ad=min", "--drivers", "/x"])

    def test_empty_optional_fields_send_nothing(self):
        form = gui.DynamicFormWidget([
            {"flag": "--work-dir", "type": "path", "label": "W"},
            {"flag": "--username", "type": "str", "label": "U"},
            {"flag": "--drivers", "type": "list", "label": "D"},
            {"flag": "--compression", "type": "choice", "label": "C", "default": [], "choices": ["gzip"]},
        ])
        self.assertEqual(form.collect_args(), [])

    def test_the_real_cli_parser_accepts_the_forms_the_gui_sends(self):
        parser = argparse.ArgumentParser(prog="tuxutil")
        parser.add_argument("--dry-run", action="store_true")
        sub = parser.add_subparsers(dest="command")
        winiso.register(sub)
        linuxiso.register(sub)
        form = gui.DynamicFormWidget([
            {"flag": "--work-dir", "type": "path", "label": "W"},
            {"flag": "--username", "type": "str", "label": "U"},
            {"flag": "--drivers", "type": "list", "label": "D"},
        ])
        form.fields["--work-dir"][1].setText("-weird dir")
        form.fields["--username"][1].setText("ad=min")
        form.fields["--drivers"][1].addItem("-x")
        argv = ["winiso", "build", "./-a.iso", "-o=-out.iso", *form.collect_args()]
        ns = parser.parse_args(argv)  # parse only; nothing runs
        self.assertEqual(ns.work_dir, "-weird dir")
        self.assertEqual(ns.username, "ad=min")
        self.assertEqual(ns.drivers, ["-x"])
        self.assertEqual(ns.output, "-out.iso")

    def test_build_command_survives_dash_leading_paths(self):
        tab = self.win.tab_winiso
        tab.dynamic_form = None
        with patch.object(self.win, "run_cli_job") as job:
            tab.iso_path_edit.setText("-x.iso")
            tab.out_path_edit.setText("-out.iso")
            tab.on_build_clicked()
        self.assertEqual(job.call_args[0][0][:4], ["winiso", "build", "./-x.iso", "-o=-out.iso"])

    def test_flash_write_names_the_selected_disk_and_survives_a_dash_leading_iso(self):
        dev = {"path": "/dev/sdb", "model": "Stick", "size_bytes": 1000, "safe": True,
               "reason": "", "id": "1000:Stick:ABC"}
        self.win.raw_devices = [dev]
        self.win.device_combo.addItem("Stick — /dev/sdb (1000 B)", dev)
        self.win.flash_iso_edit.setText("-x.iso")
        self.win.confirm_input.setText("/dev/sdb")
        self.assertTrue(self.win.btn_flash_write.isEnabled())
        with patch.object(self.win, "run_cli_job") as job:
            self.win.on_flash_write()
        cmd = job.call_args[0][0]
        self.assertEqual(cmd, ["flash", "write", "./-x.iso", "/dev/sdb", "--confirm", "/dev/sdb",
                               "--cancel-on-eof", "--expect-id", "1000:Stick:ABC"])
        parser = argparse.ArgumentParser(prog="tuxutil")
        sub = parser.add_subparsers(dest="command")
        flash.register(sub)
        ns = parser.parse_args(cmd)  # parse only; nothing runs
        self.assertEqual((ns.iso, ns.device, ns.confirm, ns.expect_id),
                         ("./-x.iso", "/dev/sdb", "/dev/sdb", "1000:Stick:ABC"))


SLOW_FAKE_CLI = shlex.join([sys.executable, "-c",
    "import os, sys, time; time.sleep(float(os.environ.get('R4_DELAY', '0'))); "
    "sys.stdout.write(os.environ.get('R4_OUT', '')); "
    "sys.exit(int(os.environ.get('R4_EXIT', '0')))"])


@unittest.skipUnless(HAS_PYSIDE6, "PySide6 not installed")
class StaleQueryOverwriteTests(unittest.TestCase):
    """Two queries started on one screen: the newer must win even if the older answers later.

    The fake CLI answers whatever R4_OUT holds, after R4_DELAY seconds; the test
    rewrites those between the two query starts, so the children see different answers.
    """

    @classmethod
    def setUpClass(cls):
        os.environ["QT_QPA_PLATFORM"] = "offscreen"
        os.environ["TUXUTIL_CLI"] = SLOW_FAKE_CLI
        cls.app = get_qapp()

    def setUp(self):
        self.win = gui.TuxUtilWindow()
        self.win.show()
        self.assertTrue(wait_until(lambda: not self.win._active_queries, timeout_ms=5000))
        pump_events(30)

    def tearDown(self):
        for key in ("R4_DELAY", "R4_OUT", "R4_EXIT"):
            os.environ.pop(key, None)
        self.win.close()
        pump_events(30)

    def answer(self, out, delay="0", exit_code="0"):
        os.environ["R4_OUT"] = out
        os.environ["R4_DELAY"] = delay
        os.environ["R4_EXIT"] = exit_code

    def test_an_older_flash_list_answer_cannot_overwrite_a_newer_one(self):
        list_a = json.dumps([{"path": "/dev/sdA", "model": "Stick A", "size_bytes": 1000,
                              "transport": "usb", "removable": True, "safe": True, "reason": ""}])
        list_b = json.dumps([{"path": "/dev/sdB", "model": "Stick B", "size_bytes": 2000,
                              "transport": "usb", "removable": True, "safe": True, "reason": ""}])
        self.answer(list_a, delay="0.35")
        self.win.load_flash_devices()
        self.answer(list_b)
        self.win.load_flash_devices()
        self.assertTrue(wait_until(lambda: not self.win._active_queries, timeout_ms=4000))
        pump_events(50)
        texts = [self.win.device_combo.itemText(i) for i in range(self.win.device_combo.count())]
        self.assertTrue(any("/dev/sdB" in t for t in texts), texts)
        self.assertFalse(any("/dev/sdA" in t for t in texts), texts)

    def test_a_late_failed_flash_refresh_cannot_show_a_stale_error_banner(self):
        good = json.dumps([{"path": "/dev/sdB", "model": "Stick B", "size_bytes": 2000,
                            "transport": "usb", "removable": True, "safe": True, "reason": ""}])
        self.answer("", exit_code="1", delay="0.35")
        self.win.load_flash_devices()  # slow failing refresh starts
        self.answer(good)
        self.win.load_flash_devices()  # fast successful refresh
        self.assertTrue(wait_until(lambda: not self.win._active_queries, timeout_ms=4000))
        pump_events(50)
        self.assertTrue(self.win.flash_banner.isHidden())  # the late failure is not shown
        self.assertGreater(self.win.device_combo.count(), 0)  # the newer good answer survived

    def test_an_older_apps_list_answer_cannot_overwrite_a_newer_one(self):
        list_a = json.dumps([{"id": "app-a", "name": "Old App", "category": "C",
                              "description": "", "installed": False, "available": True}])
        list_b = json.dumps([{"id": "app-b", "name": "New App", "category": "C",
                              "description": "", "installed": False, "available": True}])
        self.answer(list_a, delay="0.35")
        self.win.tab_apps.load_catalog()
        self.answer(list_b)
        self.win.tab_apps.load_catalog()
        self.assertTrue(wait_until(lambda: not self.win._active_queries, timeout_ms=4000))
        pump_events(50)
        self.assertEqual([it["id"] for it in self.win.tab_apps.raw_data], ["app-b"])

    def test_a_late_failed_apps_refresh_cannot_show_a_stale_error_banner(self):
        good = json.dumps([{"id": "app-b", "name": "New App", "category": "C",
                            "description": "", "installed": False, "available": True}])
        self.answer("boom", delay="0.35", exit_code="1")
        self.win.tab_apps.load_catalog()
        self.answer(good)
        self.win.tab_apps.load_catalog()
        self.assertTrue(wait_until(lambda: not self.win._active_queries, timeout_ms=4000))
        pump_events(50)
        self.assertTrue(self.win.tab_apps.banner.isHidden())

    def test_an_older_doctor_answer_cannot_overwrite_a_newer_one(self):
        self.answer(json.dumps({"name": "OldName", "family": "x", "missing": []}), delay="0.35")
        self.win.load_doctor_info()
        self.answer(json.dumps({"name": "NewName", "family": "x", "missing": []}))
        self.win.load_doctor_info()
        self.assertTrue(wait_until(lambda: not self.win._active_queries, timeout_ms=4000))
        pump_events(50)
        self.assertEqual(self.win.lbl_distro_name.text(), "NewName")


@unittest.skipUnless(HAS_PYSIDE6, "PySide6 not installed")
class ThemeTests(unittest.TestCase):
    def test_dark_unless_asked_for_light(self):
        app = get_qapp()
        self.addCleanup(gui.apply_theme, app)
        with patch.dict(os.environ):
            os.environ.pop("TUXUTIL_THEME", None)
            gui.apply_theme(app)
            self.assertEqual(gui.C["bg"], gui.THEMES["dark"]["bg"])
            os.environ["TUXUTIL_THEME"] = "light"
            gui.apply_theme(app)
            self.assertEqual(gui.C["bg"], gui.THEMES["light"]["bg"])


if __name__ == "__main__":
    unittest.main()
