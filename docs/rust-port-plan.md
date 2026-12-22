# Rust port plan for TuxUtil

Status: phases 0-6 (every command and the egui GUI) are merged into `dev` (#82, #83,
#84, #86, #87, #89), and so is step (a) of phase 7, the cutover: the Rust version is
ready to replace the Python one. Steps (b), the first release with the binary, and (c),
the switch, are left; section 6 lists what each one takes.
The Python app stays the shipping app until (c).

Why: TuxUtil is the only Python app left, and the rule for this user's apps is
"no Python; Rust first". A Rust port also removes the PySide6/system-Qt dependency
and the venv that `install.sh` has to build today: one binary, no interpreter.

## 1. What the app is today (the map)

Plain Python 3.10+, standard library only outside `tuxutil/gui.py` (PySide6, lazily
imported). 6,955 lines in the package (`tuxutil/*.py`), 6,043 in `tests/*.py`.
Entry: `python -m tuxutil`
(`tuxutil/__main__.py` -> `cli.main`), installed as the `tuxutil` console script
(`pyproject.toml`).

### CLI contract (the GUI and scripts depend on it)

- Global: `tuxutil --dry-run ...` prints commands instead of running them
  (handled once in `system.run`). Long jobs print `@progress <0-100> <message>`
  lines on stdout (`system.progress`). `system.run`/`system.query` never use a shell —
  argv arrays only. One deliberate exception: `as_root_all` joins several root commands
  into a single `sh -c "a && b"` so only one password prompt happens (used by `update`,
  `apps install/remove`, `tweaks apply/undo`; `apps` also appends `sh -c "apt-get update || true"`
  on Debian).
- Subcommands, each registered by its own module:
  - `doctor [--json] [--install]` — distro, missing external tools, update status; `--install` installs them via the family package manager as root.
  - `update` — family update commands as root (joined with `&&`), plus `flatpak update -y`.
  - `apps list --json | install ID... | remove ID...`
  - `tweaks list --json | apply ID... | undo ID...`
  - `winiso info ISO --json | options --json | build ISO -o OUT [options]`
  - `linuxiso info ISO --json | options --json | build ISO -o OUT [options]`
  - `flash list --json | write ISO DEVICE --confirm DEVICE [--no-verify] [--expect-id ID]` (plus hidden `_write` root re-exec)
  - `iso list --json | download [TARGET] [-o FILE | --dir DIR] [--sha256 HEX]`
  - `gui` (also the default when no subcommand is given)
- Listing commands print fixed JSON shapes (documented in AGENTS.md); `options --json`
  describes every `build` flag so the GUI generates its forms from data.

### Modules and what they do

| Module | Lines | Feature |
|---|---|---|
| `tuxutil/system.py` | 206 | Distro detection (`/etc/os-release` ID/ID_LIKE -> family, then package-manager probing; families: arch, debian, fedora, suse, void, alpine, solus, gentoo, nixos, unknown). `INSTALL_CMD`/`REMOVE_CMD`/`UPDATE_CMDS` per family, `TOOL_PACKAGES` tool->package map. `run()` (echo, dry-run, never a shell), `query()` (read-only, never raises), `as_root()` (pkexec on desktop, else sudo/doas), `as_root_all()` (one escalation, `&&`-joined), `atomic_output()`, `progress()`, `self_cmd()` (root re-exec without cwd on sys.path). |
| `tuxutil/cli.py` | 87 | argparse tree, `--dry-run`, `--version`, no-args -> `gui`, uniform error mapping for failed/missing commands. |
| `tuxutil/apps.py` + `apps.json` | 259 + 1843 | 99 apps in 8 categories. Catalog entries: `{id,name,category,description,packages:{family:[...]},flatpak?}`. Installed-state via one native query (`pacman -Qq`, `dpkg-query -W`, `rpm -qa`) or `flatpak --columns`. Install/remove via the family manager as root, flatpak fallback (Ubuntu Firefox case). |
| `tuxutil/tweaks.py` + `tweaks.json` | 180 + 1083 | 32 tweaks in 10 categories, risk low/medium. Entries: `{id,name,category,description,risk,families,apply:[[cmd]...],undo:[[cmd]...],check:[cmd]}`. `apply`/`undo` run as root via `as_root_all`; `applied` comes from the `check` command; `available` from `families`. |
| `tuxutil/winiso.py` | 1229 | Custom Windows 11 ISO (MicroWin equivalent), rootless: `7z x` the ISO (UDF), `wimlib-imagex info/export/update` on `sources/install.{wim,esd}`, inject a generated `tuxutil-setup.ps1` + `autounattend.xml`, remove bloat apps/OneDrive/Edge, bypass TPM/SecureBoot/RAM/CPU, local account (username, password via `TUXUTIL_PASSWORD` env), locale/keyboard/timezone, driver dirs, compact-os, `--wipe-disk` danger flag, compression; write with `xorriso` (El Torito, 4 GiB file limit, split WIM at 3800 MiB). |
| `tuxutil/linuxiso.py` | 1474 | Remaster a Linux live ISO, rootless: detect layout (squashfs/erofs/ext4, casper layers, arch), unpack with `unsquashfs`/erofs reader, edit rootfs inside `unshare --map-auto --map-root-user` + `chroot` (package add/remove per family, hostname, first-boot script, resolv.conf), repack with `mksquashfs` or `mkfs.erofs`, patch grub/syslinux boot config, md5sums, appended partitions, FAT boot image (mtools), rebuild with `xorriso -boot_image any replay` to keep hybrid MBR/GPT/El Torito. |
| `tuxutil/flash.py` | 1072 | Write an ISO to a USB stick, safely. Whole disks only; target must be removable/USB and hold no system mount, swap, or zram writeback (via `lsblk -J`, `findmnt -J`, `swapon --show`, `/sys/block` zram scan). `--confirm` must equal DEVICE exactly; `--expect-id` ("size:model:serial") refuses a swapped stick; checks re-run immediately before writing and again in the root re-exec (`flash _write` under pkexec), so they can't be skipped. Unmount, raw write in 1 MiB blocks with sha256 read-back verify, `blockdev --rereadpt`; FAT hybrid path via `mkfs.vfat`/`mcopy` for Windows ISOs. Test mode: `TUXUTIL_FLASH_TEST_FILE` targets a regular file. |
| `tuxutil/isodl.py` | 386 | Download supported ISOs: catalog of Linux ISOs (Arch, CachyOS, ...) with sha256 verification from official checksum pages, scraped Windows download pages, resumable downloads with lock files, `--sha256`, default target from `$TUXUTIL_DOWNLOAD_URL`. stdlib `urllib` only. |
| `tuxutil/selfupdate.py` | 86 | Version check: GitHub `releases/latest` redirect -> tag, compared with `pyproject.toml` version. No API, nothing downloaded. |
| `tuxutil/gui.py` | 1972 | PySide6 GUI, a thin frontend over the CLI: runs `python -m tuxutil ...` via QProcess and parses stdout/`@progress`. Tabs: Doctor, Apps, Tweaks, Updates, Windows ISO, Linux ISO, Flash USB. ISO builder forms are generated from `options --json`. |

### External commands the app runs (contract stays external in Rust)

Package managers: `pacman`, `apt-get`, `dpkg-query`, `dnf`, `zypper`, `xbps-install`,
`apk`, `eopkg`, `emerge`, `rpm`; `flatpak`; `systemctl`.
ISO tooling: `7z`, `wimlib-imagex`, `xorriso`, `unsquashfs`, `mksquashfs`, `mkfs.erofs`,
`unshare`, `chroot`, `newuidmap`/`newgidmap`, `mcopy`/`mdir` (mtools), `sfdisk`.
Block/device: `lsblk`, `findmnt`, `swapon`, `blockdev`, `mkfs.vfat`.
Packaging scripts: `install.sh` (user-local venv + `.desktop` + `~/.local/bin/tuxutil`),
`run.sh` (`curl|sh`: downloads the `main` tarball into `~/.cache/tuxutil`, runs with
system `python3`; curl/wget/tar only).

### Tests and CI

- `tests/`: `unittest`, ~5.5k lines, incl. `fake_cli.py` (a fake CLI that emits the
  JSON/`@progress` contract for GUI tests). Must pass with no root, no ISOs, no network;
  flashing is tested against regular files via `TUXUTIL_FLASH_TEST_FILE`.
- `.github/workflows/ci.yml`: ubuntu-latest, Python 3.10 and 3.13,
  `python -m unittest discover -s tests -v` + `python -m tuxutil --version`;
  required check `ci-ok` gates merges.

## 2. UI options for the Rust version

The GUI is a desktop app with 7 tabs, data-driven forms (from `options --json`), file
pickers, and live progress bars fed by long-running jobs. Four candidates:

- **egui (immediate mode, eframe)**
  - Pure Rust, no system libraries: wgpu or glow backend, so `install.sh` no longer
    needs system Qt/PySide6 libs — one static-ish binary is realistic.
  - Immediate mode makes the current "spawn job, stream `@progress`, update widgets"
    pattern trivial: run the job on a `std::thread`, send `(percent, msg)` over an
    `mpsc` channel, repaint on receive. Forms built from `options --json` are just
    generated `ui.horizontal` rows.
  - Fast to port the existing 7-tab layout 1:1; widget set covers everything used
    (tables, checkboxes, combo boxes, text fields, progress bars, log view).
  - Downside: less "native" look than GTK, and wgpu builds are heavy (compile time,
    binary size); glow is the lighter fallback.
- **iced (retained mode, Elm architecture)**
  - Nicer long-term architecture for a growing UI (Message/Update/View), pure Rust,
    good async story for streaming job progress.
  - Heavier mental model and bigger dependency tree than the app needs today; porting
    the current tabbed forms takes more scaffolding than egui.
  - Good upgrade path if the GUI grows beyond forms+logs.
- **gtk4-rs**
  - Most native on the user's KDE/GNOME Linux desktop and matches the platform.
  - Requires system GTK4 dev libraries and links dynamically — exactly the packaging
    pain PySide6 has today (`install.sh` must not install system packages), and the
    GUI feature would not be pure-Rust-portable. Rejected for that reason.
- **ratatui TUI** — rejected as the primary UI: the app is a desktop GUI today
  (file dialogs, rich tables), and a TUI would be a downgrade. Could be a later
  `tuxutil tui` extra for headless/SSH use, reusing the same library.

**Pick: egui/eframe** (glow backend by default, wgpu optional), because it keeps the
build pure Rust with no build-time GUI dev packages — the main packaging win of the
port (unlike PySide6, `install.sh` never has to install system Qt libraries). Runtime
qualifier: winit/glutin still load the desktop's Wayland/X11 client libraries,
`libxkbcommon`, and GL/EGL at runtime, so a window needs a normal desktop session —
but no GUI packages are needed to compile or install. It also maps most directly onto
the existing "CLI contract + progress stream" design. Keep the CLI as the primary interface. Phase 6 decision (recorded): the egui app runs
its own binary as a subprocess (`system::self_cmd()`, plus `--dry-run` when the GUI was
started with it), exactly like the Python GUI runs the CLI, with reader threads feeding
lines into a channel. In-process calls were dropped because pkexec re-exec, uncancellable
root jobs, flash cancel-by-stdin-EOF (`--cancel-on-eof`) and the `@progress` stream all
already work through the CLI, so there is still one implementation of every feature.

## 3. Crate list (keep it lean)

- `clap` (derive) — CLI tree, same subcommands/flags/defaults as argparse.
- `serde` + `serde_json` — catalogs (`apps.json`, `tweaks.json` stay the single source
  of truth, embedded with `include_str!` until cutover) and all `--json` output.
- `regex-lite` (picked for isodl; small, no dependencies) — isodl page/checksum patterns, winiso WIM info parsing, boot-text patching.
- `sha2` — ISO download checksums, flash write/verify hashing.
- `reqwest` (blocking, rustls, the system's certificate store, SOCKS proxies) — isodl
  downloads + selfupdate version check, no system OpenSSL.
- `libc` (or `nix` for just the fcntl/ioctl bits) — `O_EXCL` device open, block-device
  checks, zram `/sys` parsing stays plain file reads.
- `eframe`/`egui` (feature `gui`, default on) — the desktop GUI; `rfd` for native file
  pickers (ISO/device/output paths); `egui_kittest` (dev-dependency) for headless GUI
  tests (see section 7).
- Everything else is `std`: process spawning (`std::process::Command`, argv arrays,
  never a shell), threads + `std::sync::mpsc` for progress, os-release parsing
  (trivial key=value), file I/O for flashing (1 MiB blocks, read-back verify), work dirs
  and atomic output (write `.partial`, rename), errors.

No Rust-native ISO/WIM/squashfs libraries: `7z`, `wimlib-imagex`, `xorriso`,
`unsquashfs`, `mksquashfs`, `mkfs.erofs`, `unshare`, `chroot`, `lsblk`, `findmnt`,
`swapon`, `blockdev`, `mkfs.vfat`, `mcopy`, the package managers — all stay external
exactly as today, with the same `doctor --install` tool->package mapping. Reimplementing
any of them in Rust would be a huge risk for zero user benefit.

## 4. Module layout

One crate, library + binary, mirroring the Python package 1:1 so parallel work stays
conflict-free (same rule as today: one module per feature):

```
Cargo.toml               # version lives here after cutover (replaces pyproject + __init__)
src/
  main.rs                # -> cli::main()
  lib.rs
  runner.rs              # the seam app/tweak/update commands go through, with a fake for tests
  system.rs              # distro detect, run() with dry-run, query() always runs, as_root(), progress()
  cli.rs                 # clap tree: doctor, update, apps, tweaks, winiso, linuxiso, flash, iso, gui
  apps.rs   (+ apps.json via include_str!)
  tweaks.rs (+ tweaks.json)
  winiso.rs  linuxiso.rs  flash.rs  isodl.rs  selfupdate.rs
  gui/
    mod.rs               # eframe app, sidebar, job panel, close handling, Cx (query/start_job/open_url)
    job.rs               # CLI subprocess jobs: @progress/@saved parsing, cancel, password-to-env
    form.rs              # build-option forms generated from options --json
    doctor.rs            # Doctor + Updates tabs
    catalog.rs           # shared apps/tweaks tab
    iso_builder.rs       # shared winiso/linuxiso tab (download row with browser handoff)
    flash.rs             # Flash USB tab
tests/                   # integration tests driving the compiled binary (CARGO_BIN_EXE_tuxutil)
  test_system.rs  test_apps.rs  test_tweaks.rs  test_tweak_scripts.rs  test_catalog.rs  test_winiso.rs
  test_linuxiso.rs  test_flash.rs  test_flash_write.rs  test_isodl.rs  test_cli.rs  common/
install.sh  run.sh       # reworked at cutover (see phase 7)
```

The CLI contract is preserved verbatim — same subcommands, flags, `--dry-run`
semantics, `@progress <n> <msg>` stdout lines, and JSON shapes — because scripts, the
GUI contract, and the test suite all key off it. The Rust GUI (`src/gui/`) runs its own binary
with CLI arguments and renders the same progress events (see §2).

## 5. Keeping dangerous operations safe and testable

The safety architecture is ported as-is, not redesigned:

- **No shell except the one documented exception.** Every external command is an argv
  array via `std::process::Command`. `run` echoes `$ ...` and honors the global
  `--dry-run` (prints instead of executing); `query` (read-only probes like `lsblk`)
  **always executes**, even under `--dry-run` — exactly like Python's `system.query`
  ("never dry-runs"), so e.g. `--dry-run flash list --json` still lists real disks.
  Note on test coverage: the existing `test_dry_run_list_still_reads_disks` mocks
  `system.query`, so it only pins that `flash.capture` forwards query output under
  dry-run; it would not catch a `query` that started honoring dry-run. The Rust port
  must therefore add a unit test that calls the real `query` with dry-run enabled
  (against a stub tool on `PATH`) and asserts it still executes and returns output.
  Captures stay off stdout so `--json` stays clean. The single shell exception is
  ported verbatim: `as_root_all`'s one
  `sh -c "a && b"` wrapper under a single `pkexec`/`sudo`/`doas` escalation, because
  running each command with its own escalation would prompt for the password once per
  command. Its argv comes only from the repo-controlled catalogs/update tables, each
  argument shell-quoted when joined, and `--dry-run` must print the exact same argv
  (including the `sh -c` wrapper) the Python app prints, so existing dry-run tests and
  the GUI contract hold.
- **Root only when needed.** ISO building stays rootless (user namespaces via
  `unshare --map-auto --map-root-user`); package installs/tweaks use one `pkexec`/
  `sudo`/`doas` escalation (`system::sh_all`); flashing re-execs
  `tuxutil flash _write` under `pkexec` — and the child *repeats every safety check*,
  so calling the writer directly skips nothing.
- **Flashing.** Whole disks only; must be removable/USB; refuse if the disk holds a
  system mount, swap, or zram writeback (lsblk/findmnt/swapon + `/sys/block` scan);
  `--confirm` must equal the device path exactly; `--expect-id` ("size:model:serial")
  refuses a stick swapped onto the same path; checks run again immediately before the
  write; target opened `O_RDWR|O_EXCL` where applicable; unmount first; raw write in
  1 MiB blocks; sha256 read-back verify unless `--no-verify`; `blockdev --rereadpt`
  after. In Rust the write/verify is native `std::fs` I/O with `sha2` — no `dd`.
- **Testability.** The same tricks carry over: `--dry-run` makes every dangerous
  command assertable as printed text; flash tests run against regular files via the
  `TUXUTIL_FLASH_TEST_FILE` equivalent; all external tools are faked with stub
  executables on `PATH` (the `fake_cli.py` pattern); tests never need root, ISOs, or
  network. `winiso`/`linuxiso` build logic is split into pure "build the argv/plan"
  functions (unit-tested: xorriso command lines, boot-text patches, md5sum updates,
  WIM update lines) and thin "execute" wrappers — same split the Python code already
  has, which is what makes its 800-line test files work.

## 6. Phased migration

Each phase is its own PR into `dev`, CI green (Python tests + `cargo test` both run
until cutover). Parity order follows the project's stated priorities: custom Windows
ISO, custom Linux ISO, USB flash, then apps/tweaks/updates.

1. **Phase 0 — skeleton.** `Cargo.toml`, `system.rs` (distro detect, `run`/`query`/
   dry-run/progress), `cli.rs` with `--version`/`--dry-run`. CI gains a Rust job
   (`cargo test`, `clippy`, `fmt --check`) next to the Python job; `ci-ok` requires
   both. Python app untouched.
2. **Phase 1 — smallest useful Rust binary.** `doctor [--json] [--install]`,
   `update`, and all read-only listings: `apps list --json`, `tweaks list --json`,
   `flash list --json`, `iso list --json`, plus `--dry-run` plans for the mutating
   commands. Immediately useful (inspect the machine, preview any command) and the
   safest possible first slice — no ISO or block-device writes. Note `doctor --install`
   and `update` do modify installed packages, exactly as the Python app does today;
   like everything else they honor `--dry-run`.
3. **Phase 2 — `winiso info/options/build`** (priority 1), with the test file ported
   alongside. Implemented in `src/winiso.rs`.
4. **Phase 3 — `linuxiso info/options/build`**, same approach; the `unshare`/`chroot`
   rootfs editing is ported carefully with its tests. Implemented in `src/linuxiso.rs`.
5. **Phase 4 — `flash list/write`** (most safety-critical): port `tests/test_flash.py`
   first, then the writer; test-mode env var keeps tests on regular files.
6. **Phase 5 — mutations and downloads**, in two steps:
   - **5a (done):** `apps install/remove`, `tweaks apply/undo`, `selfupdate`. Every
     app and tweak command goes through the `Runner` trait in `src/runner.rs`;
     tests use its `FakeRunner`, which records commands and starts nothing.
     `selfupdate` starts no command: it makes one web request itself, which tests
     keep offline with `TUXUTIL_RELEASES_URL`.
   - **5b (done):** `iso download` in `src/isodl.rs` (reqwest + sha2 + regex-lite for
     the catalog's patterns). Same behaviour as `isodl.py`: the newest ISO and its
     SHA-256 from the official listing, every URL and redirect checked (http(s), no
     user name or password), download into a flock'ed `NAME.part` that resumes with
     `Range` (416 and ignored-Range handled), free-space check, SHA-256 check, and a
     rename only after it passes; a mismatch deletes the `.part`, a cut-off download
     keeps it for the next run. Python never checked signatures, so neither does this.
     Tests use a fake HTTP server on 127.0.0.1 and `TUXUTIL_ISO_CATALOG`.
7. **Phase 6 — egui GUI** with all 7 tabs, forms generated from `options --json`,
   jobs on worker threads with channel-driven progress bars, `rfd` for file pickers.
   One recorded workflow change: the current GUI embeds a `QWebEngineView` to capture
   the ISO URL from Microsoft's Windows download page (`downloadRequested` ->
   `TUXUTIL_DOWNLOAD_URL`); egui has no web view, so the Windows 11 download becomes a
   browser handoff — the GUI opens the download page in the system browser
   (`xdg-open`, the same fallback the current code already uses when WebEngine is
   missing) and the user pastes the ISO URL into a URL field. A pasted URL has no
   catalog entry, so it carries no checksum of its own: the GUI adds a SHA-256 field
   next to the URL and keeps the download button disabled until a valid 64-hex
   checksum is entered, passing it as `--sha256` so the download is verified like
   every catalog one (verify by default). The CLI still allows a bare
   `iso download URL` without `--sha256`, which is unverified — the GUI does not
   offer that path. Linux ISO downloads from the catalog are unchanged.
8. **Phase 7 — cutover, in this order.** The order matters because `main` ships the
   moment it merges, but release files only exist after a release.
   - **(a) Prepare: done (2026-12-22).** Both apps were compared command by command
     (options, `--json`, exit codes, error text, `--dry-run` plans, progress lines, GUI
     tabs). The differences that mattered are fixed in the Rust code, and the full list
     is in that PR. AGENTS.md "Releasing" now describes shipping the binary with its
     checksum, and the CI job `binary` builds that file without publishing it.
   - **(b) First release with the binary. Needs the owner's OK.**
     1. Someone opens the binary on a real desktop first: click through the tabs, pick a
        file, copy and paste, run one job that asks for the password. Minimize the window
        during that job and close it from the taskbar: it must stay open. Agents only ever
        ran the window headless. The file is the `tuxutil-x86_64-linux` artifact of the
        newest CI run on `dev`.
     2. Sync `dev` to `main` with the version bump, then follow "Releasing". That brings
        the Rust code to `main`, if an earlier release didn't. On its own it changes
        nothing for users: `run.sh` and `install.sh` still start the Python app.
     3. The release notes are drafted in [next-release-notes.md](next-release-notes.md).
   - **(c) The switch, in one PR, only after (b) is out. Needs the owner's OK.**
     - `run.sh`: download `releases/latest/download/tuxutil-x86_64-linux` and its
       `.sha256`, check it, cache it, start it. Keep today's fallback to the cached copy
       when offline. Delete the old `~/.cache/tuxutil/app` and `venv` (about 680 MB).
     - `install.sh`: put that file at `~/.local/bin/tuxutil`, or build it from the
       checkout with `--from-local`. Delete the old `~/.local/share/tuxutil/venv`. Keep
       the name `tuxutil.desktop`: the window finds its icon by it.
     - Both scripts: where the file can't run (ARM, musl distros such as Alpine, NixOS),
       build from source with `cargo build --release --locked` (Rust 1.95 or newer and a
       C compiler) or stop with a clear message. Tried in containers on 2026-12-22, as
       debug builds: Alpine 3.25 with its own `cargo` package builds it and the window
       opens; for 64-bit ARM it was cross-built, and `--version` and `doctor` run. Rust
       from rustup makes a static program on musl by default. That can't load libraries
       at run time, which the window needs, so set
       `RUSTFLAGS="-C target-feature=-crt-static"` there. NixOS was not tried.
     - Move `apps.json`, `tweaks.json` and `isodl.json` out of `tuxutil/` (the
       `include_str!` lines in `src/apps.rs`, `src/tweaks.rs`, `src/isodl.rs`). Reword
       the Windows 11 note in `isodl.json`: the Rust window opens Microsoft's page in
       the browser, so it doesn't take the file from there.
     - Port `tests/test_run_sh.py` (offline copy, broken download), the only Python test
       file without a Rust twin. In the other files 48 checks have none, or only half
       of one; PR #93 lists them. First the ones that guard people's data:
       `test_gui_passes_dry_run_to_the_cli`,
       `test_cmd_write_hands_the_picked_disk_to_the_root_side`,
       `test_backing_partition_refused_at_the_write_recheck`,
       `test_loop_backing_blocks_every_disk`,
       `test_file_created_during_the_download_is_not_replaced` and `test_valid_xml`.
       `test_copy_and_verify_on_image_file` has a twin that only runs with
       `TUXUTIL_FLASH_REAL_FAT_TEST=1`: let CI set that.
     - Remove the Python package, `tests/*.py`, `pyproject.toml` and the CI job `test`
       (also in `ci-ok`). `Cargo.toml` is then the only place with the version.
     - Text: README ("Start it", the Windows 11 download, the screenshots, "What has
       been tested"), CONTRIBUTING "Build and test", and AGENTS.md (Architecture, Rust
       port, Code style, Releasing: a merge into `main` then no longer ships by itself).

     Done when `cargo test` is the only test suite and `ci-ok` is green.

## 7. Tests and CI carryover

- `tests/test_*.py` port to `tests/test_*.rs` integration tests that run the compiled
  binary (`env!("CARGO_BIN_EXE_tuxutil")`) and assert on stdout/stderr/exit codes —
  the same assertions the Python tests make, including exact JSON shapes and
  `--dry-run` output. Pure logic (argv building, boot-text patching, md5sums, WIM
  parsing, flash safety decisions) gets unit tests in the modules.
- GUI-level tests, two layers: (a) the egui widgets stay thin — all tab state and
  actions (start job, ingest an `@progress` line, enable/disable buttons) live in a
  plain non-egui state struct that is unit-tested directly; (b) `egui_kittest`
  headless snapshot tests drive the real widgets to cover callback wiring and progress
  rendering (a broken button handler must fail a test, not just a manual check).
  Library-level tests with stub tools on `PATH` (the `fake_cli.py` pattern: GUI tests build the `App` with a stub script as its CLI and
  browser opener and assert on the argv/env the stub recorded) stay on top of both.
- Same hard constraint: tests pass with no root, no real ISOs, no network, no block
  devices — fixtures and stub executables only.
- CI: keep the existing Python matrix until cutover; add a stable-toolchain Rust job
  running `cargo test` (plus `clippy -- -D warnings` and `fmt --check`), and the job
  `binary`, which builds the release file in Ubuntu 22.04 and starts it on Debian 12,
  Fedora and Arch; `ci-ok` requires all of them. Nothing here touches the owner's local
  toolchain — CI runners only.

## 8. Risks

- **Flash safety regression** — the highest-stakes risk. Mitigated by porting
  `test_flash.py` first, keeping the re-exec-and-recheck architecture, `O_EXCL` open,
  verify-by-default, and never testing against real `/dev/*`.
- **Dual maintenance** — Python and Rust live side by side for many PRs. Mitigated by
  keeping `apps.json`/`tweaks.json`/`isodl.json` as shared data files (no drift; the isodl
  catalog moved from a Python literal to `tuxutil/isodl.json` when the Rust port needed it)
  and by cutting over in one final PR instead of deleting Python early.
- **GUI rewrite cost** — `gui.py` is 1972 lines. egui keeps it straightforward, but
  expect phase 6 to be the biggest single PR; split it by tab if it exceeds review
  size.
- **egui binary size/compile time** — wgpu is heavy; default to the glow backend and
  make `gui` a default-on cargo feature so headless builds can drop it.
- **External tool contract unchanged** — `7z`/`wimlib`/`xorriso`/etc. must still be
  installed; `doctor --install` keeps covering that, and the tool->package map ports
  verbatim.
- **Subtle linuxiso logic** — uid-mapping in `unshare --map-auto`, SELinux contexts,
  appended-partition patching, casper layers. Port function-by-function with its
  existing unit tests; don't "simplify".
- **Install/run model change** — `run.sh` currently downloads a source tarball and
  needs `python3`; after cutover it must fetch a prebuilt binary (release assets) or
  build with cargo. The release steps in AGENTS.md already cover the binary and its
  checksum; the scripts change in phase 7 (c).
- **Scope** — Linux-only, same as today; no Windows/macOS targets for the Rust port.
