Start it with one command:

```sh
curl -fsSL https://raw.githubusercontent.com/SusieeTheLinuxUser/tuxutil/main/run.sh | sh
```

**New in this release**
- USB flashing: a drive that is in use now says where, such as "mounted at /run/media/you/BACKUP". TuxUtil warns that everything on it will be erased, and no longer picks it for you. A drive that is plugged in but not opened can still be picked, so always check the name and size.
- USB flashing: right before it writes, TuxUtil checks that the stick or memory card is still the one you picked. If it was swapped, nothing is written, even when the new one is the same model and size. On Linux kernels older than 5.15 (October 2021) TuxUtil can't always tell those two apart, so check the drive again before you start.
- In the window, updates, installs, removals and tweaks can no longer be cancelled halfway, and it stays open until they finish. Stopping them could leave your system half-updated, so don't close the terminal you started TuxUtil from, or press Ctrl-C in it.
- Updates and installs on Debian and Ubuntu: a question about a settings file you changed no longer stops them. Your version is kept. If GRUB can't be updated because its disk was replaced, run `tuxutil update` in a terminal: there it can ask you which disk to use.
- The window asks before it removes apps, and lists them. Python, PipeWire and GnuPG can't be removed here any more: on some systems most of the desktop or the package manager went with them.
- Windows ISO: an answer file that is already in your ISO is now always replaced. Before, one with other capitals could stay, and Windows Setup might have followed that one.
- Windows ISO: "Apps to Keep" now wins over "Apps to Remove". Before, those apps were removed anyway. Use the names from the removal list, such as `MSTeams`.
- Linux ISO: saving to an exFAT, FAT or (with some drivers) NTFS drive is refused, because the ISO that came out didn't work.
- Linux ISO: a volume label can only have letters, digits, `_`, `.` and `-`, because a space in it made a stick that didn't boot. A boot menu timeout of 0 now starts right away on BIOS PCs instead of waiting forever. The rebuilt system keeps the compression type of the original ISO; before, some were switched to xz, which loads slower.

**TuxUtil as a single file (new, optional)**

This is the same app, rewritten in Rust. It needs no Python and no big download on the first start. It is newer and less tested: the test list in the README is about the Python app, which the command at the top still starts.

It runs on 64-bit Intel and AMD PCs with glibc 2.35 or newer: for example Ubuntu 22.04, Debian 12, Fedora and Arch. Download `tuxutil-x86_64-linux` and `tuxutil-x86_64-linux.sha256` below, then run this in the same folder:

```sh
sha256sum -c tuxutil-x86_64-linux.sha256 &&
  chmod +x tuxutil-x86_64-linux &&
  ./tuxutil-x86_64-linux
```

It doesn't update itself. The Doctor page says when a new version is out.

Two things work differently:
- For Windows 11 it opens Microsoft's page in your browser. Download the ISO there, then pick it with **Browse...**.
- A download link you paste also needs its SHA-256, the code that proves you got the right file. For Windows 11 it is on Microsoft's page, under "Verify your download".

**Known problem, in both versions:** most custom Linux ISOs can't be built on Ubuntu 22.04, Linux Mint 21 and Debian 12, because the system tools there are too old.

This is still an early release. **Not tested yet:** a real USB stick, installing a custom ISO on a real PC or disk, Secure Boot, and building a Linux ISO on Ubuntu. The [README](https://github.com/SusieeTheLinuxUser/tuxutil#what-has-been-tested) has the full list.
