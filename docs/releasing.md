# Releasing

`run.sh` downloads the `main` branch tarball, not a tag, so whatever is on `main` ships the moment it merges.

**No Rust binary in a release yet.** That is step (b) of the switch to Rust ([rust-port-plan.md](rust-port-plan.md), phase 7), and it needs the owner's OK. Until then, leave out the two `dist/` files in step 4 and the part about the single file in the release notes.

## 1. Two PRs

`dev` and `main` drift: some fixes land on `main` directly and some only on `dev`. The repo allows squash merges only, so their histories never match and `git log origin/main..origin/dev` always lists old commits. Compare content instead: `git diff origin/main origin/dev --stat`.

So a release takes two PRs, as done for v0.2.5:
- "Release vX.Y.Z" into `main`: cherry-picks (`git cherry-pick -x`) the dev-only PR commits, plus the version bump.
- One into `dev`: cherry-picks the main-only commits, plus the same bump.

Done when `git diff origin/main origin/dev` is empty.

The flash code (`flash.py` and the flash part of `gui.py`, and in Rust `src/flash.rs` and `src/gui/flash.rs`) needs a real read on conflict, never "take one side".

## 2. The version bump

- Change it in three places: `version` in `pyproject.toml`, `__version__` in `tuxutil/__init__.py`, and `version` in `Cargo.toml` (the Rust version reads that one).
- Then run `cargo update --workspace`. It writes the new version into `Cargo.lock` and leaves every dependency alone. Without it the CI job `binary` fails, because it builds with `--locked`.
- Don't miss one: the update check (`selfupdate.py`) reads `pyproject.toml` and compares it with GitHub's latest release. After a missed bump the app says the new version "is out" forever.

## 3. Get the file CI built

After the PR into `main` merges, wait until CI on `main` is green. Its `binary` job built the file to ship from that exact commit, in Ubuntu 22.04, so it runs on x86_64 distros with glibc 2.35 or newer. **Never ship a binary built on your own PC**: it would need that PC's newer glibc.

Fetch it and check it:

```sh
git fetch origin
sha=$(git rev-parse origin/main)
run=$(gh run list --workflow CI --branch main --commit "$sha" --event push --status success --json databaseId -q '.[0].databaseId')
rm -rf dist && gh run download "${run:?no green CI run for this commit}" -n tuxutil-x86_64-linux -D dist &&
  (cd dist && sha256sum -c tuxutil-x86_64-linux.sha256 && chmod +x tuxutil-x86_64-linux && ./tuxutil-x86_64-linux --version)
```

It must end with the new version number. GitHub keeps that download for 90 days.

The `binary` job also pins the Rust version (`--default-toolchain`). Raise it in a PR of its own.

## 4. Tag and publish

1. Tag that same commit, even if `main` has moved on: `git tag -a vX.Y.Z -m vX.Y.Z "$sha"`. Push the tag.
2. Write short notes for users, in the same style as the last release: the `curl … run.sh | sh` line, "New in this release", "Not tested yet". The draft is [next-release-notes.md](next-release-notes.md).
3. Publish (without the two `dist/` files until the owner's OK, see the top):

   ```sh
   gh release create vX.Y.Z --verify-tag --title vX.Y.Z --notes-file notes.md dist/tuxutil-x86_64-linux dist/tuxutil-x86_64-linux.sha256
   ```

   Keep the two file names: `releases/latest/download/<name>` is the link that `run.sh` and `install.sh` will use after the switch.
4. Check that the release shows as Latest and, if you uploaded the two files, that both links download.
5. Delete what you used from the draft. A part you left out stays for the release that needs it.
