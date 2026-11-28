"""Data rules for both catalogs. One bad entry fails here, not at runtime."""
import json
import unittest
from pathlib import Path

from tuxutil import system

APPS = Path(__file__).resolve().parents[1] / "tuxutil" / "apps.json"
TWEAKS = Path(__file__).resolve().parents[1] / "tuxutil" / "tweaks.json"


class CatalogDataTest(unittest.TestCase):
    def test_every_entry_follows_the_data_rules(self):
        apps = json.loads(APPS.read_text())
        tweaks = json.loads(TWEAKS.read_text())
        problems = []

        def unique_ids(entries, label):
            seen = set()
            for entry in entries:
                if entry.get("id") in seen:
                    problems.append(f"{label}: duplicate id {entry.get('id')!r}")
                seen.add(entry.get("id"))

        def text_keys(entry, label, keys):
            for key in keys:
                value = entry.get(key)
                if not isinstance(value, str) or not value.strip():
                    problems.append(f"{label} {entry.get('id', '?')!r}: missing/empty {key}")

        unique_ids(apps, "apps")
        for app in apps:
            text_keys(app, "apps", ("id", "name", "category", "description"))
            packages = app.get("packages")
            if not isinstance(packages, dict):
                problems.append(f"apps {app.get('id')!r}: packages is not an object")
                continue
            for family, names in packages.items():
                if family != "ubuntu" and family not in system.INSTALL_CMD:
                    problems.append(f"apps {app.get('id')!r}: unknown family {family!r}")
                if not isinstance(names, list) or not all(
                        isinstance(name, str) and name.strip() for name in names):
                    problems.append(f"apps {app.get('id')!r}: bad package list for {family!r}")
                elif family != "ubuntu" and not names:
                    problems.append(f"apps {app.get('id')!r}: empty package list for {family!r}")
            flatpak = app.get("flatpak")
            if flatpak is not None and (not isinstance(flatpak, str) or not flatpak.strip()):
                problems.append(f"apps {app.get('id')!r}: flatpak must be a non-empty string")
            if not any(packages.get(f) for f in system.INSTALL_CMD) and not flatpak:
                problems.append(f"apps {app.get('id')!r}: neither packages nor flatpak anywhere")

        unique_ids(tweaks, "tweaks")
        for tweak in tweaks:
            text_keys(tweak, "tweaks", ("id", "name", "category", "description"))
            if tweak.get("risk") not in ("low", "medium", "high"):
                problems.append(f"tweaks {tweak.get('id', '?')!r}: risk outside low|medium|high: {tweak.get('risk')!r}")
            for section in ("apply", "undo"):
                steps = tweak.get(section)
                if not isinstance(steps, list) or not steps:
                    problems.append(f"tweaks {tweak.get('id', '?')!r}: {section} missing/empty")
                    continue
                for step in steps:
                    if not (isinstance(step, list) and step
                            and all(isinstance(part, str) and part for part in step)):
                        problems.append(f"tweaks {tweak.get('id', '?')!r}: {section} step is not a non-empty argv list")
            check = tweak.get("check")
            if not (isinstance(check, list) and check
                    and all(isinstance(part, str) and part for part in check)):
                problems.append(f"tweaks {tweak.get('id', '?')!r}: check is not a flat argv list")
            families = tweak.get("families")
            if not isinstance(families, list) or not families:
                problems.append(f"tweaks {tweak.get('id', '?')!r}: families missing/empty")
            else:
                for family in families:
                    if family not in system.INSTALL_CMD:
                        problems.append(f"tweaks {tweak.get('id', '?')!r}: unknown family {family!r}")
            if not isinstance(tweak.get("root", True), bool):
                problems.append(f"tweaks {tweak.get('id', '?')!r}: root must be a bool")
            for need in tweak.get("requires") or []:
                kind, _, name = str(need).partition(":")
                if kind not in ("unit", "cmd") or not name:
                    problems.append(f"tweaks {tweak.get('id', '?')!r}: odd requires entry {need!r}")

        self.assertEqual(problems, [])


if __name__ == "__main__":
    unittest.main()
