# TuxUtil: rules for every agent

TuxUtil is winutil for Linux. Priorities, in order: custom Windows 11 ISO, custom Linux ISO, USB flash, then apps/tweaks/updates.

## Architecture
- Python 3.10+, stdlib only outside `gui.py` (PySide6, lazily imported).
- `tuxutil/system.py`: distro detection, `run()`, `as_root()`, `require_tools()`, `progress()`. Reuse it. Never call `subprocess` with a shell.
- One module per feature, each exposing `register(subparsers)`, already wired in `cli.py`. Stay in your own module and its test file so parallel work doesn't conflict.
- The GUI is a frontend over the CLI: it runs `python -m tuxutil ...` as a subprocess and reads stdout. All logic lives behind the CLI.

## CLI contract (the GUI depends on it; change only with the owner's OK)
Global: `tuxutil --dry-run ...` prints commands instead of running them (handled by `system.run`).
Long jobs print `@progress <0-100> <message>` lines via `system.progress()`.
```
tuxutil doctor [--json] [--install]
tuxutil update
tuxutil apps list --json | apps install ID... | apps remove ID...
tuxutil tweaks list --json | tweaks apply ID... | tweaks undo ID...
tuxutil winiso info ISO --json
tuxutil winiso build ISO -o OUT.iso [options]
tuxutil linuxiso info ISO --json
tuxutil linuxiso build ISO -o OUT.iso [options]
tuxutil flash list --json
tuxutil flash write ISO DEVICE --confirm DEVICE [--no-verify] [--expect-id ID]
tuxutil iso list --json
tuxutil iso download [TARGET] [-o FILE | --dir DIR] [--sha256 HEX]    (no TARGET: reads $TUXUTIL_DOWNLOAD_URL)
tuxutil gui
```
Listing commands print exactly this JSON (extra keys are fine):
```
apps list:     [{"id","name","category","description","installed":bool,"available":bool}]
tweaks list:   [{"id","name","category","description","risk":"low|medium|high","applied":bool|null,"available":bool}]
winiso info:   {"editions":[{"index":int,"name","arch","size_bytes":int,"build"}]}
linuxiso info: {"family","squashfs","label","arch","supported":bool,"notes"}
flash list:    [{"path","id","model","size_bytes":int,"transport","removable":bool,"safe":bool,"reason","mounted":[...]}]
               id = "size:model:serial:diskseq" (":diskseq" left out on kernels without /sys/block/X/diskseq). Pass it as
               --expect-id (the GUI does) so a stick or card swapped onto the same /dev path is refused.
               mounted = every mount point on the disk; a safe disk may still have data mounts, which the GUI warns about and never pre-selects.
iso list:      [{"id","name","kind":"linux|windows","direct":bool,"page","notes"}]
winiso options --json, linuxiso options --json:
               [{"flag":"--name","type":"bool|str|path|list|choice","label","help","default","choices":[...]}]
```
`options --json` describes every `build` option, so the GUI generates its forms from data and new options never need GUI changes.

## Rust port

- The Rust crate at the repo root (`Cargo.toml`, `src/`, `tests/*.rs`) is the port described in [docs/rust-port-plan.md](docs/rust-port-plan.md). Until the cutover PR the Python package above stays the shipping app and both live side by side; `apps.json`/`tweaks.json`/`isodl.json` are shared data files read by both. Port status: phases 0-2 and phase 4 (`flash list/write`, writer included, `TUXUTIL_FLASH_TEST_FILE` test mode) are merged in `dev` (#82, #84); phase 3 `linuxiso info/options/build` (`src/linuxiso.rs`, including the `unshare --map-auto --map-root-user` re-exec) is merged too (#83). Phase 5 is done: app/tweak actions (`apps install/remove`, `tweaks apply/undo`, 5a) and `iso download` (`src/isodl.rs`, 5b: newest ISO from the official listing, resumable download into a locked `.part`, SHA-256 check before the rename) are ported and tested for real runs, not only `--dry-run`. Phase 6, the egui GUI (`src/gui/`, `tuxutil gui` and bare `tuxutil`), has all 7 tabs; it runs its own binary as a subprocess with CLI args (never Python) and reads `@progress`/`@saved` lines. Phase 7, the cutover: step (a) is done (both apps compared command by command, release steps and the CI `binary` job added). Steps (b) and (c) need the owner's OK; the plan lists what each one takes.
- CI runs both suites (`python -m unittest ...` and `cargo test` + clippy + fmt) and builds the release file (job `binary`); `ci-ok` requires all three. CI also sets `TUXUTIL_FLASH_REAL_FAT_TEST=1`: one test then partitions, formats and fills a disk image file with the real `sfdisk`, `mkfs.vfat` and `mcopy`. Without it that test passes without doing anything. Locally: `nice -n 19 env -u LD_LIBRARY_PATH CARGO_BUILD_JOBS=4 cargo test` and `cargo clippy --all-targets -- -D warnings`.
- App, tweak, `update` and `doctor --install` commands go through one seam, the `Runner` trait in `src/runner.rs`. Never call `system::run`/`query` from those modules. Unit tests pass a `FakeRunner`, which records each command and starts nothing; assert on `executed()`. In unit tests the real spawn panics on pkexec, sudo, package managers, flatpak and systemctl (`refuse_system_changers` in `system.rs`), because a "dry-run" test once started a real `pkexec pacman -Syu`. The ISO and flash modules still call `system::run` directly.
- `tests/test_isodl.rs` downloads from a fake HTTP server on 127.0.0.1 inside the test (Range, 416, cut-off bodies, redirects), never the internet. `TUXUTIL_ISO_CATALOG=<file.json>` swaps the embedded catalog for one whose sources point at that server.
- GUI (`src/gui/`, cargo feature `gui`, default on; `cargo check --no-default-features` keeps a CLI-only build working): eframe with the glow backend, `rfd` on its xdg-portal backend (no GTK headers to build). Each tab is a plain state struct plus a thin `ui()`; tabs ask the App for work only through `Cx` (`query`, `start_job`, `open_url`). While the window is minimized or covered, eframe runs only `App::logic`, so whatever must go on then (noticing that a job ended, refusing to close) belongs there and not in `ui`. Tests are headless: unit tests on the state structs and `egui_kittest` clicks on the real widgets, in `window(&stub)` from `gui/mod.rs`, whose stub script records argv/env. A `#[cfg(test)]` guard in `gui/job.rs` refuses to spawn the test binary itself, `xdg-open`, `tuxutil` or system changers. Never run `cargo run`, `tuxutil gui` or bare `tuxutil` as an agent: it opens a window on the owner's screen.
- `tests/test_tweak_scripts.rs` runs the file-editing tweak scripts on a scratch `/etc`, with only text tools on `PATH`.
- Rust integration tests in `tests/test_*.rs` drive the compiled binary (`env!("CARGO_BIN_EXE_tuxutil")`); pure logic gets unit tests in the modules. Same constraint: no root, no ISOs, no network, stub executables on `PATH` only. Write those stubs with `write_stub` from `tests/common/mod.rs`, which the unit tests share: a script the test process writes itself sometimes can't start ("Text file busy"). A test that cancels a program starts it with `allow_cancel` from there, or it fails when a script runs the tests in the background (`cargo test &`). `TUXUTIL_OS_RELEASE` points `system::detect` at a fixture file (the Python tests mock `detect()` instead).

## Code style
Smallest thing that works. No unrequested abstractions, no new dependencies, no scaffolding for later. Mark deliberate shortcuts with a `ponytail:` comment naming the limit. Non-trivial logic gets a small `unittest` in `tests/test_<module>.py`. Tests must pass in CI with no root, no ISOs and no network.

## Machine safety: hard rules, no exceptions
Agents run on the owner's daily PC, often unattended.
- Never reboot, shut down, suspend, or log out. Never change system config or install system packages.
- Never run sudo, pkexec, su, or doas. They would prompt on the owner's desktop. If something truly needs root, write down what, and test it another way.
- Never write to any `/dev/*` block device, and never attach host disks or USB devices to a VM. `sda` and `sr0` here are real devices. Test flashing against regular image files only.
- Write only inside this repo or your worktree. All large scratch output goes in `.work/<your-task>/` in the main checkout (gitignored). Don't use `/tmp` for ISOs, it is RAM. Delete your scratch when finished, except anything the PR says to keep.
- ISOs in `~/Documents/ISOs/` and `~/Torrents/` are read-only inputs. Never modify, move, rename, or delete them.
- VMs: QEMU with KVM on image files, at most 4 vCPU and 8 GB RAM each, no host passthrough, always killed when done. Kill only processes you started.
- Never touch another project, dotfiles, or `~/.claude`, `~/.codex`, `~/.grok`, `~/.gemini`.

## Git workflow
- `main`: stable. `dev`: integration. Never push to either directly: a local pre-push hook blocks it, and since 2026-11-28 the GitHub ruleset "Protect dev and prod" does too (no deletion, no force push, PR required, CI `ci-ok` must pass). `dev` is the default branch.
- Work on `feat/<name>` or `fix/<name>` branched from `origin/dev` (not `main`: squash releases mean the two share no history, so a `main`-based branch can't rebase onto `dev`; cherry-pick instead), open a PR into `dev`. Don't merge; the orchestrator reviews and merges. Squash merges only, so one PR is one revertable commit.
- Never force-push a branch you don't own. Never commit ISOs, disk images, or secrets.
- To undo a merged change: `git revert <sha>` in a new PR. Every merge to `main` gets a `v0.x.y` tag as a known-good restore point.

## Releasing
- Bump `version` in `pyproject.toml`, `__version__` in `tuxutil/__init__.py`, and `version` in `Cargo.toml` (the Rust port's version source) in a "Release vX.Y.Z" PR into `main`. Then run `cargo update --workspace`, which writes the new version into `Cargo.lock` and leaves every dependency alone; without it the `binary` job fails, because it builds with `--locked`. The update check (`selfupdate.py`) reads `pyproject.toml` and compares it with GitHub's latest release, so a missed bump makes the app say the new version "is out" forever.
- `run.sh` downloads the `main` branch tarball, not a tag, so whatever is on `main` ships the moment it merges.
- After the PR merges, wait until CI on `main` is green. Its `binary` job built the file to ship from that exact commit, in Ubuntu 22.04, so it runs on x86_64 distros with glibc 2.35 or newer. The job also pins the Rust version (`--default-toolchain`); raise it in a PR of its own. Never ship a binary built on your own PC: it would need that PC's newer glibc. Fetch it and check it:
  ```sh
  git fetch origin
  sha=$(git rev-parse origin/main)
  run=$(gh run list --workflow CI --branch main --commit "$sha" --event push --status success --json databaseId -q '.[0].databaseId')
  rm -rf dist && gh run download "${run:?no green CI run for this commit}" -n tuxutil-x86_64-linux -D dist &&
    (cd dist && sha256sum -c tuxutil-x86_64-linux.sha256 && chmod +x tuxutil-x86_64-linux && ./tuxutil-x86_64-linux --version)
  ```
  It must end with the new version number. GitHub keeps that download for 90 days.
- Then tag that same commit, even if `main` has moved on (`git tag -a vX.Y.Z -m vX.Y.Z "$sha"`), push the tag, and publish with short user-facing notes in the same style as the last release (the `curl … run.sh | sh` line, "New in this release", "Not tested yet"). The draft for the next release is `docs/next-release-notes.md`; once the release is out, delete what you used from it. A part you left out stays for the release that needs it. Until the owner has OK'd step (b) of the cutover, the first release with the binary, leave out the two `dist/` files and the draft's part about the single file:
  ```sh
  gh release create vX.Y.Z --verify-tag --title vX.Y.Z --notes-file notes.md dist/tuxutil-x86_64-linux dist/tuxutil-x86_64-linux.sha256
  ```
  Keep the two file names: `releases/latest/download/<name>` is the link that `run.sh` and `install.sh` will use after the cutover. Check that the release shows as Latest and, if you uploaded the two files, that both links download.
- `dev` and `main` drift: some fixes land on `main` directly and some only on `dev`. The repo allows squash merges only, so their histories never match and `git log origin/main..origin/dev` always lists old commits. Compare content instead: `git diff origin/main origin/dev --stat`.
- To sync (as done for v0.2.5): one PR into `main` that cherry-picks (`git cherry-pick -x`) the dev-only PR commits plus the version bump, and one PR into `dev` that cherry-picks the main-only commits plus the same bump. Done when `git diff origin/main origin/dev` is empty. Flash files (`flash.py`, the flash part of `gui.py`) need a real read on conflict, never "take one side".

## Definition of done
Run the real thing, not only unit tests. Report in the PR what you actually ran and what you saw, including what failed or wasn't tested. Never claim a boot or install you didn't watch happen.
