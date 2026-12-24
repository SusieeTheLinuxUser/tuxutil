# TuxUtil: rules for every agent

TuxUtil is winutil for Linux: a command-line app with a window on top. Priorities, in order: custom Windows 11 ISO, custom Linux ISO, USB flash, then apps/tweaks/updates.

Keep this file short: only what the next agent would get wrong without it. Delete what's outdated. No progress logs; git and PRs have those.

## Machine safety: hard rules, no exceptions
Agents run on the owner's daily PC, often unattended.
- Never reboot, shut down, suspend, or log out. Never change system config or install system packages.
- Never run sudo, pkexec, su, or doas. They would prompt on the owner's desktop. If something truly needs root, write down what, and test it another way.
- Never write to any `/dev/*` block device, and never attach host disks or USB devices to a VM. `sda` and `sr0` here are real devices. Test flashing against regular image files only: with `TUXUTIL_FLASH_TEST_FILE=1`, `flash write` takes a file inside a `.work` folder and refuses `/dev`.
- Never run `cargo run`, `tuxutil gui` or bare `tuxutil` (Python or Rust): it opens a window on the owner's screen.
- Write only inside this repo or your worktree. All large scratch output goes in `.work/<your-task>/` in the main checkout (gitignored). Don't use `/tmp` for ISOs, it is RAM. Delete your scratch when finished, except anything the PR says to keep.
- ISOs in `~/Documents/ISOs/` and `~/Torrents/` are read-only inputs. Never modify, move, rename, or delete them.
- VMs: QEMU with KVM on image files, at most 4 vCPU and 8 GB RAM each, no host passthrough, always killed when done. Kill only processes you started.
- Never touch another project, dotfiles, or `~/.claude`, `~/.codex`, `~/.grok`, `~/.gemini`.

## Two versions side by side
- Users run the Python app (`tuxutil/`). The Rust version (`src/`) has every command and the window too, and will replace it. Until then both stay and behave the same, so a change in behaviour goes into both.
- The port is done up to step (a) of phase 7. Left are step (b), the first release with the Rust binary, and step (c), the switch itself. **Both need the owner's OK.** What each one takes: section 6 of [docs/rust-port-plan.md](docs/rust-port-plan.md).

## Working on X? Read this first
| Working on | Read |
|---|---|
| Commands, options, JSON output, `@progress` lines | [docs/cli-contract.md](docs/cli-contract.md) |
| Flashing | `flash list` in [docs/cli-contract.md](docs/cli-contract.md), and section 5 of [docs/rust-port-plan.md](docs/rust-port-plan.md) |
| Rust code, its window, a Rust test | [docs/rust-code.md](docs/rust-code.md) |
| A release, or syncing `dev` and `main` | [docs/releasing.md](docs/releasing.md) |
| The switch from Python to Rust | [docs/rust-port-plan.md](docs/rust-port-plan.md) |

## Code map
- `system.py`, `src/system.rs`: distro detection, `run()`, `query()`, `as_root()`, `require_tools()`, `progress()`. Reuse them.
- One module per feature, with the same name in both versions, wired in `cli.py` and `src/cli.rs`. Stay in your own module and its test file so parallel work doesn't conflict.
- `apps.json`, `tweaks.json`, `isodl.json` in `tuxutil/`: the app, tweak and ISO lists. Both versions read them.
- `gui.py`, `src/gui/`: the window. It runs the CLI as a subprocess and reads stdout. All logic lives behind the CLI.
- `run.sh`, `install.sh`: how users start or install the Python app.

## Rules for the code
- The CLI is a contract: commands, options, JSON and `@` lines. Change it only with the owner's OK.
- Python 3.10+, standard library only outside `gui.py` (PySide6, lazily imported).
- Never start a command through a shell. The exception: `as_root_all()` (Rust: `sh_all()`) joins the root commands of a job into one `sh -c`, so the password is asked once. Only commands from the repo's own lists go in there, never user input. Fixed `sh -c` commands in `tweaks.json` are fine too.
- TuxUtil starts itself through `system.self_cmd()`, never `python -m tuxutil`: `python -m` looks in the current folder first, so a stray `json.py` there would run, even as root.
- `--dry-run` stops `run()`. `query()` always runs, also in a dry run.
- Rust: app, tweak, `update` and `doctor --install` commands go only through the `Runner` trait (`src/runner.rs`), never `system::run` or `system::query`. Unit tests pass a `FakeRunner`: a "dry-run" test once started a real `pkexec pacman -Syu`.
- Smallest thing that works. No unrequested abstractions, no new dependencies, no scaffolding for later. Mark deliberate shortcuts with a `ponytail:` comment naming the limit.

## Build and test
```sh
python -m unittest discover -s tests
nice -n 19 env -u LD_LIBRARY_PATH CARGO_BUILD_JOBS=4 cargo test
cargo clippy --all-targets -- -D warnings
cargo fmt --check
cargo check --no-default-features   # the version without a window
```
- Non-trivial logic gets a small test: `tests/test_<module>.py`, and in Rust a unit test in the module or `tests/test_<module>.rs`.
- Tests must pass in CI with no root, no ISOs and no network: fixtures and stub executables only. Exception: the FAT test, which CI turns on with `TUXUTIL_FLASH_REAL_FAT_TEST=1`, runs the real `sfdisk`, `mkfs.vfat` and `mcopy` on an image file.
- CI runs all of this and builds the release file. A PR can only merge when `ci-ok` is green, and that needs every job.
- Green CI says little about `gui.py`: CI has no PySide6, so it skips nearly all tests of the Python window. They run only where PySide6 is installed.

## Git workflow
- `dev` is the default branch, `main` is what users get. Never push to either directly: a local pre-push hook and a GitHub ruleset block it.
- Work on `feat/<name>` or `fix/<name>` branched from `origin/dev`, and open a PR into `dev`. Not from `main`: the two share no history, so such a branch can't rebase onto `dev`; cherry-pick instead.
- Don't merge; the orchestrator reviews and merges. Squash merges only, so one PR is one revertable commit. To undo a merged change: `git revert <sha>` in a new PR.
- Never force-push a branch you don't own. Never commit ISOs, disk images, or secrets.

## Releasing
- Whatever is on `main` ships the moment it merges: `run.sh` downloads that branch, not a tag. Follow [docs/releasing.md](docs/releasing.md) step by step.
- Every merge to `main` gets a `v0.x.y` tag as a known-good restore point.
- No Rust binary in a release until the owner has OK'd step (b). Never ship a binary built on your own PC; CI builds it.
- A conflict in the flash code needs a real read, never "take one side".

## Definition of done
Run the real thing, not only unit tests. Report in the PR what you actually ran and what you saw, including what failed or wasn't tested. Never claim a boot or install you didn't watch happen.
