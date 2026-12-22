Start it with one command:

```sh
curl -fsSL https://raw.githubusercontent.com/SusieeTheLinuxUser/tuxutil/main/run.sh | sh
```

**New in this release**
- USB flashing: a drive that is in use now says where, such as "mounted at /run/media/you/BACKUP". TuxUtil never picks it for you, and warns that everything on it will be erased. Before, a plugged-in backup drive could already be picked when you opened the page.
- USB flashing: if the stick or memory card was swapped after you picked it, nothing is written, even when the new one is the same model and size.
- Updates, installs, removals and tweaks can no longer be cancelled halfway, and the window stays open until they finish. Stopping them could leave your system half-updated.
- Removing apps asks first, and lists the apps.
- Windows ISO: "Apps to Keep" now wins over "Apps to Remove". Before, those apps were removed anyway.
- Linux ISO: a volume label can only have letters, digits, `_`, `.` and `-`, because a space in it made a stick that didn't boot. A boot menu timeout of 0 now starts right away on BIOS PCs instead of waiting forever. The rebuilt system keeps the compression type of the original ISO; before, some were switched to xz, which loads slower.

**TuxUtil as a single file (new, optional)**

This is the same app, rewritten in Rust. It needs no Python and no big download on the first start. The command at the top still starts the Python app.

It runs on 64-bit Intel and AMD PCs with glibc 2.35 or newer: for example Ubuntu 22.04, Debian 12, Fedora and Arch. Download `tuxutil-x86_64-linux` and `tuxutil-x86_64-linux.sha256` below, then run this in the same folder:

```sh
sha256sum -c tuxutil-x86_64-linux.sha256
chmod +x tuxutil-x86_64-linux
./tuxutil-x86_64-linux
```

One thing works differently: for Windows 11 it opens Microsoft's page in your browser, and you paste the download link and its SHA-256.

This is still an early release. **Not tested yet:** a real USB stick, installing a custom ISO on a real PC or disk, and Secure Boot. The [README](https://github.com/SusieeTheLinuxUser/tuxutil#what-has-been-tested) has the full list.
