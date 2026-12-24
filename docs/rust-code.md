# Rust code: commands, window, tests

The Rust version is the crate at the repo root: `Cargo.toml`, `src/`, `tests/*.rs`. Why it is built this way: [rust-port-plan.md](rust-port-plan.md).

## Commands that change the system

- App, tweak, `update` and `doctor --install` commands go through one seam, the `Runner` trait in `src/runner.rs`. Never call `system::run` or `system::query` from those modules.
- Unit tests pass a `FakeRunner`. It records each command and starts nothing. Assert on `executed()`.
- In unit tests the real spawn panics on pkexec, sudo, package managers, flatpak and systemctl (`refuse_system_changers` in `src/system.rs`), because a "dry-run" test once started a real `pkexec pacman -Syu`. It has limits: it sees only the program's name, not what an `sh -c` script calls, and it misses the few spawns in `src/linuxiso.rs` that skip `spawn_tracked`.
- The ISO and flash modules still call `system::run` directly.

## The window (`src/gui/`)

- Cargo feature `gui`, on by default. `cargo check --no-default-features` must keep building the version without a window.
- eframe uses the glow backend and `rfd` its xdg-portal backend, so building needs no GTK headers.
- It runs its own binary as a subprocess with CLI arguments, never Python, and reads the `@progress` and `@saved` lines.
- Each tab is a plain state struct plus a thin `ui()`. Tabs ask the App for work only through `Cx` (`query`, `start_job`, `open_url`).
- While the window is minimized or covered, eframe runs only `App::logic`. Whatever must go on then (noticing that a job ended, refusing to close) belongs there and not in `ui`.
- Different from the Python window on purpose: for Windows 11 it opens Microsoft's page in the browser, and a pasted download link needs its SHA-256.
- Tests are headless: unit tests on the state structs, and `egui_kittest` clicks on the real widgets in `window(&stub)` from `src/gui/mod.rs`. The stub script records its arguments and, with `Stub::new_recording_url_env`, `TUXUTIL_DOWNLOAD_URL` too.
- A `#[cfg(test)]` guard in `src/gui/job.rs` refuses to start the test binary itself, `xdg-open`, `tuxutil`, or anything that changes the system.

## Tests

- `tests/test_*.rs` drive the compiled binary (`env!("CARGO_BIN_EXE_tuxutil")`). Pure logic gets unit tests in the module.
- Same limits as in Python: no root, no ISOs, no network, and only stub executables on `PATH`. The FAT test, last in the table below, is an exception.
- Write stubs with `write_stub` from `tests/common/mod.rs`. A script the test process writes itself sometimes can't start ("Text file busy").
- A test that cancels a program starts it with `allow_cancel` from the same file. Without it the test fails when a script runs the tests in the background (`cargo test &`).
- `tests/test_isodl.rs` downloads from a fake HTTP server on 127.0.0.1 inside the test, never from the internet.
- `tests/test_tweak_scripts.rs` runs the file-editing tweak scripts on a scratch `/etc`, with only text tools on `PATH`.

These variables point the app at test data:

| Variable | What it does |
|---|---|
| `TUXUTIL_OS_RELEASE` | `system::detect` reads this file. The Python tests mock `detect()` instead. |
| `TUXUTIL_ISO_CATALOG` | A JSON file that replaces the built-in ISO list, so its sources can point at the fake server. |
| `TUXUTIL_RELEASES_URL` | Where the update check looks. |
| `TUXUTIL_PROC_SWAPS`, `TUXUTIL_SYS_BLOCK` | Stand in for `/proc/swaps` and `/sys/block` in the flash checks. |
| `TUXUTIL_FLASH_TEST_FILE=1` | `flash write` takes a regular file under a `.work` folder as its target, and refuses `/dev`. |
| `TUXUTIL_FLASH_REAL_FAT_TEST=1` | CI sets it. One test then partitions, formats and fills a disk image file with the real `sfdisk`, `mkfs.vfat` and `mcopy`. Without it that test passes without doing anything. The Python twin needs no variable: it runs wherever the three tools are installed, so not in CI. |
