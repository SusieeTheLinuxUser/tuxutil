# Contributing to TuxUtil

TuxUtil is winutil for Linux: it detects your distro and gives you one place to install apps, apply tweaks, update the system, build custom Windows 11 and Linux ISOs, and flash them to a USB stick, from a GUI or the command line.

## Build and test

There is no build step: TuxUtil is plain Python 3.10+, standard library only (PySide6 is only for the GUI). From a checkout, run the tests and a smoke check exactly as CI does:

```sh
python -m unittest discover -s tests -v
python -m tuxutil --version
```

To install it from your checkout, see the README: `sh install.sh --from-local .`

The Rust version that will replace the Python app ([plan](docs/rust-port-plan.md)) lives in `src/`. A change to it also has to pass:

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test
```

CI runs all of this (the Python part on 3.10 and 3.13) and builds the Rust release binary for every pull request and every push to `dev` or `main`. A push to another branch runs CI only once it has an open PR. The required check for merging is `ci-ok`, which passes only if every job succeeded. Tests must pass with no root, no ISOs, and no network.

## Branches

`dev` is the default branch. Branch from `dev` (use `feat/<name>` or `fix/<name>`) and open your PR into `dev`. `main` is prod. `dev` and `main` share no history, so a release cherry-picks the dev-only commits into `main` and syncs the bump back to `dev` (see [docs/releasing.md](docs/releasing.md)). Don't open other PRs into `main`.

## Commits

Keep commits and PRs small and focused. Say what changed and why in the commit message and PR description. Merges are squash-only, so one PR is one revertable commit.

## AI-assisted PRs

AI-assisted PRs are welcome. Say so in the PR description, and name the tool or model you used.

## Reporting bugs

Open an issue at https://github.com/SusieeTheLinuxUser/tuxutil/issues with steps to reproduce, what you expected, what happened, and your distro and version. For security problems, open an issue without exploit details, or say so in the issue, and wait to be contacted.

## License

Contributions are under the repo's license, MIT. See [LICENSE](LICENSE).
