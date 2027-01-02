"""Remaster a Linux live ISO into a custom one, rootless.

The ISO is rebuilt with ``xorriso -boot_image any replay`` so hybrid MBR, GPT
and El Torito stay as they were. Root filesystem edits run inside
``unshare --map-auto --map-root-user`` so ownership from the source image is
kept. ``unshare -Ur`` is not used: it maps a single uid and would flatten
every owner to the calling user.
"""

import hashlib
import os
import re
import shlex
import shutil
import signal
import subprocess
import sys
import tempfile
from pathlib import Path
from types import SimpleNamespace

from . import system

COMPRESSIONS = ("gzip", "xz", "zstd", "lzo")
# erofs has no lzo. gzip/xz are the squashfs names; erofs calls them deflate/lzma.
EROFS_COMP = {"gzip": "deflate", "xz": "lzma", "zstd": "zstd"}
SQUASH_MAGIC = b"hsqs"
EROFS_MAGIC = bytes.fromhex("e2e1f5e0")  # superblock magic at offset 1024
EXT4_MAGIC_OFF = 0x438

# subuid map on this machine covers namespace uids 1..65536. Higher owners in a
# source image cannot be represented and are left as the overflow uid.
# ponytail: 65536 is the host's /etc/subuid width, not a property of squashfs.


def option_specs():
    """Every build option, in the shape the GUI turns into a form."""
    return [
        {"flag": "--add-pkg", "type": "list", "label": "Add packages",
         "help": "Packages to install with the live system's own package manager. Repeat the flag.",
         "default": [], "choices": []},
        {"flag": "--remove-pkg", "type": "list", "label": "Remove packages",
         "help": "Packages to remove with the live system's own package manager. Repeat the flag.",
         "default": [], "choices": []},
        {"flag": "--overlay", "type": "path", "label": "Root overlay",
         "help": "Directory copied onto the live root filesystem.",
         "default": "", "choices": []},
        {"flag": "--first-boot", "type": "path", "label": "First-boot script",
         "help": "Script run once on the live system's first boot, via a systemd oneshot and a stamp file.",
         "default": "", "choices": []},
        {"flag": "--hostname", "type": "str", "label": "Hostname",
         "help": "Hostname written to /etc/hostname.",
         "default": "", "choices": []},
        {"flag": "--label", "type": "str", "label": "Volume label",
         "help": "ISO volume label. Also rewritten in boot entries that name the old label "
                 "(32 bytes max; letters, digits, _ . - only).",
         "default": "", "choices": []},
        {"flag": "--kernel-arg", "type": "list", "label": "Kernel argument",
         "help": "Added to every boot entry. Repeat the flag.",
         "default": [], "choices": []},
        {"flag": "--default-timeout", "type": "str", "label": "Boot menu timeout",
         "help": "Boot menu timeout in seconds (syslinux stores tenths). Empty keeps the source value.",
         "default": "", "choices": []},
        {"flag": "--compression", "type": "choice", "label": "Compression",
         "help": "Compression for the repacked root image. Empty keeps the source algorithm.",
         "default": "", "choices": list(COMPRESSIONS)},
    ]


def register(sub):
    p = sub.add_parser("linuxiso", help="remaster a Linux live ISO")
    commands = p.add_subparsers(dest="linuxiso_cmd", required=True)

    info = commands.add_parser("info", help="describe a live ISO")
    info.add_argument("iso")
    info.add_argument("--json", action="store_true")
    info.set_defaults(func=cmd_info)

    opt = commands.add_parser("options", help="list build options as JSON for the GUI")
    opt.add_argument("--json", action="store_true")
    opt.set_defaults(func=cmd_options)

    build = commands.add_parser("build", help="build a customized ISO")
    build.add_argument("iso")
    build.add_argument("-o", "--output", required=True)
    build.add_argument("--add-pkg", action="append", default=None)
    build.add_argument("--remove-pkg", action="append", default=None)
    build.add_argument("--overlay")
    build.add_argument("--first-boot")
    build.add_argument("--hostname", default="")
    build.add_argument("--label", default="")
    build.add_argument("--kernel-arg", action="append", default=None)
    build.add_argument("--default-timeout", type=int, default=None)
    build.add_argument("--compression", choices=list(COMPRESSIONS), default="")
    build.set_defaults(func=cmd_build)


def cmd_options(args):
    specs = option_specs()
    if args.json:
        import json
        print(json.dumps(specs))
        return 0
    for spec in specs:
        choices = f" ({', '.join(spec['choices'])})" if spec["choices"] else ""
        print(f"{spec['flag']}: {spec['help']}{choices}")
    return 0


def cmd_info(args):
    import json
    iso = Path(args.iso)
    if not iso.is_file():
        raise SystemExit(f"ISO not found: {iso}")
    system.require_tools(["xorriso"])
    paths = list_iso_files(iso)
    info = describe(
        paths,
        label=volume_label(iso),
        disk_info=_maybe_text(iso, paths, "/.disk/info"),
        treeinfo=_maybe_text(iso, paths, "/.treeinfo"),
        boot_text=_boot_blob(iso, paths),
        image_kind=_primary_kind(iso, paths),
    )
    if args.json:
        print(json.dumps(info))
        return 0
    print(f"family: {info['family']}")
    print(f"squashfs: {info['squashfs']}")
    print(f"label: {info['label']}")
    print(f"arch: {info['arch']}")
    print(f"supported: {str(info['supported']).lower()}")
    print(f"notes: {info['notes']}")
    return 0


def cmd_build(args):
    iso = Path(args.iso)
    out = Path(args.output).resolve()
    if not iso.is_file():
        raise SystemExit(f"ISO not found: {iso}")
    if not out.parent.is_dir():
        raise SystemExit(f"Output directory does not exist: {out.parent}")
    if same_path(iso, out):
        raise SystemExit(f"Refusing to overwrite the input ISO ({iso}).")
    if args.label and len(args.label.encode()) > 32:
        raise SystemExit("Volume label must be at most 32 bytes (ISO 9660).")
    if args.hostname and not re.fullmatch(r"[A-Za-z0-9]([A-Za-z0-9-]{0,61}[A-Za-z0-9])?", args.hostname):
        raise SystemExit("Hostname must be a single DNS label (letters, digits, hyphen).")
    for value in [args.label] + list(args.kernel_arg or []):
        if any(ord(c) < 32 or ord(c) == 127 for c in value):
            raise SystemExit(f"--label and --kernel-arg must not contain control characters: {value!r}")
    # The label lands unquoted on kernel lines (archisolabel=, CDLABEL=) and in grub.cfg,
    # where a space splits it and ; or & breaks the script: the stick would not boot.
    if args.label and not re.fullmatch(r"[A-Za-z0-9_.-]+", args.label):
        raise SystemExit("Volume label may only use letters, digits, _ . and - (no spaces).")
    if args.default_timeout is not None and args.default_timeout < 0:
        raise SystemExit("--default-timeout must be zero or a positive number of seconds.")
    if args.overlay and not Path(args.overlay).is_dir():
        raise SystemExit(f"Overlay directory not found: {args.overlay}")
    if args.first_boot and not Path(args.first_boot).is_file():
        raise SystemExit(f"First-boot script not found: {args.first_boot}")
    system.require_tools(["xorriso", "unsquashfs", "mksquashfs", "unshare", "newuidmap", "newgidmap", "mdir", "mcopy"])
    err = space_error(shutil.disk_usage(out.parent).free, bytes_needed(iso.stat().st_size))
    if err:
        raise SystemExit(err + f" ({out.parent})")

    if os.environ.get("TUXUTIL_LINUXISO_INNER") != "1":
        # Next to the output, the one place the user has said has room. A new folder
        # each time, so nothing already there can be deleted by the cleanup below.
        scratch = Path(tempfile.mkdtemp(prefix=out.name + ".work-", dir=out.parent))
        env = os.environ.copy()
        env["TUXUTIL_LINUXISO_INNER"] = "1"
        env["TUXUTIL_LINUXISO_SCRATCH"] = str(scratch)
        cmd = [*unshare_prefix(), *system.self_cmd()]
        if system.DRY_RUN:
            cmd.append("--dry-run")
        cmd += _build_argv(args)
        previous = _cleanup_on_signal()
        proc = None
        try:
            require_linux_drive(scratch)
            print("$ " + shlex.join(map(str, cmd)), flush=True)
            if not system.DRY_RUN:
                # Keep cancel signals blocked until proc holds the worker.
                mask = _block_inner_signals()
                try:
                    proc = _popen_inner(cmd, env, mask)
                finally:
                    signal.pthread_sigmask(signal.SIG_SETMASK, mask)
                code = proc.wait()
                if code != 0:
                    raise subprocess.CalledProcessError(code, cmd)
            return 0
        finally:
            # A second Ctrl+C during teardown must not skip stopping the worker.
            _defer_cancel_during_cleanup()
            _stop_inner(proc)
            if os.environ.get("TUXUTIL_LINUXISO_KEEP") != "1":
                scrub(scratch)
            _restore_signals(previous)
    if system.DRY_RUN:
        return 0
    inner_build(args, Path(os.environ["TUXUTIL_LINUXISO_SCRATCH"]))
    return 0


def require_linux_drive(folder):
    """unsquashfs goes on when the drive drops links (exFAT, FAT) or permissions (NTFS with
    ntfs-3g), and the finished ISO would not boot or have a broken sudo."""
    test = folder / "mode-test"
    try:
        os.symlink("x", folder / "link-test")
        test.touch()
        kept = True
        for mode in (0o600, 0o755):  # two: a mount option can give every file one of them
            test.chmod(mode)
            kept = kept and test.stat().st_mode & 0o777 == mode
    except OSError:
        kept = False
    if not kept:
        raise SystemExit("Cannot build on this drive: it does not keep Linux links and permissions, so the ISO "
                         "would not work. Save it on a Linux drive, not on exFAT, FAT or NTFS.")


def _cleanup_on_signal():
    """Turn SIGTERM/SIGHUP into SystemExit so the scratch directory is removed."""
    previous = {}

    def stop(signum, _frame):
        raise SystemExit(128 + signum)

    for sig in (signal.SIGTERM, signal.SIGHUP):
        old = signal.getsignal(sig)
        if old == signal.SIG_IGN:
            continue
        previous[sig] = signal.signal(sig, stop)
    return previous


def _block_inner_signals():
    """Hold cancel signals until the caller has stored the worker handle."""
    return signal.pthread_sigmask(
        signal.SIG_BLOCK, (signal.SIGINT, signal.SIGTERM, signal.SIGHUP)
    )


def _popen_inner(cmd, env, mask):
    """Start the namespace build. The caller keeps cancel signals blocked until it stores the handle."""
    return subprocess.Popen(
        [str(c) for c in cmd],
        env=env,
        start_new_session=True,
        # The child must not inherit the blocked mask, or Cancel cannot stop it.
        preexec_fn=lambda restore=mask: signal.pthread_sigmask(signal.SIG_SETMASK, restore),
    )


def _stop_inner(proc):
    """Stop the namespace build and wait, so scratch is not deleted under it."""
    if proc is None or proc.poll() is not None:
        return
    # unshare --fork ignores SIGINT and does not pass it on, so signal the whole group.
    try:
        os.killpg(proc.pid, signal.SIGINT)
    except OSError:
        proc.send_signal(signal.SIGINT)
    try:
        # The GUI SIGKILLs the outer job 10 s after Cancel. Finish first, or the
        # inner build can keep running after the outer process is gone.
        proc.wait(timeout=4)
    except subprocess.TimeoutExpired:
        try:
            os.killpg(proc.pid, signal.SIGKILL)
        except OSError:
            proc.kill()
        proc.wait()


def _restore_signals(previous):
    for sig, handler in previous.items():
        signal.signal(sig, handler)


def _defer_cancel_during_cleanup():
    """Ignore further cancel signals until the worker is stopped and scratch is gone."""
    for sig in (signal.SIGINT, signal.SIGTERM, signal.SIGHUP):
        signal.signal(sig, signal.SIG_IGN)


def _build_argv(args):
    # --flag=value form: a value starting with "-" (say -out.iso) still parses in the inner run.
    # `--` keeps a dash-leading ISO path from being read as a flag.
    cmd = ["linuxiso", "build", f"--output={args.output}"]
    for pkg in args.add_pkg or []:
        cmd.append(f"--add-pkg={pkg}")
    for pkg in args.remove_pkg or []:
        cmd.append(f"--remove-pkg={pkg}")
    for flag, value in (("--overlay", args.overlay), ("--first-boot", args.first_boot),
                        ("--hostname", args.hostname), ("--label", args.label)):
        if value:
            cmd.append(f"{flag}={value}")
    for arg in args.kernel_arg or []:
        cmd.append(f"--kernel-arg={arg}")
    if args.default_timeout is not None:
        cmd.append(f"--default-timeout={args.default_timeout}")
    if args.compression:
        cmd.append(f"--compression={args.compression}")
    cmd += ["--", args.iso]
    return cmd


# --- detection (pure) -------------------------------------------------------

def detect_layout(paths):
    """Map an ISO file list to a live-root layout. Paths are absolute ('/casper/...')."""
    files = [_norm(p) for p in paths]
    have = set(files)
    arch = guess_arch(files)
    windows = [p for p in files if p.lower().endswith(("/sources/install.wim", "/sources/install.esd"))]
    if windows:
        return _layout("unknown", "", [], arch, False,
                       "Windows image, not a Linux live ISO.")
    nix = [p for p in files if p.endswith("/nix-store.squashfs") or p.endswith("nix-store.squashfs")]
    if nix:
        return _layout("nixos", nix[0], [], arch, False,
                       "NixOS stores the system in a Nix store squashfs, which is not a mutable live root.")

    arch_roots = []
    for p in files:
        m = re.match(r"^/arch/([^/]+)/airootfs\.(sfs|erofs)$", p)
        if m:
            arch_roots.append((0 if m.group(1) in ("x86_64", "amd64") else 1, p))
    if arch_roots:
        primary = sorted(arch_roots)[0][1]
        return _layout("arch", primary, [primary], arch, True, "")

    if "/casper/filesystem.squashfs" in have:
        return _layout("ubuntu", "/casper/filesystem.squashfs", ["/casper/filesystem.squashfs"], arch, True, "")
    layers = casper_layers(files)
    if layers:
        return _layout("ubuntu", layers[-1], layers, arch, True,
                       "Layered casper image. The live session stacks "
                       + ", ".join(Path(p).name for p in layers)
                       + ". Changes are written into the top layer.")
    casper_single = sorted(p for p in files if p.endswith("/filesystem.squashfs") and "casper" in p.lower())
    if casper_single:
        return _layout("ubuntu", casper_single[0], [casper_single[0]], arch, True, "")

    if "/live/filesystem.squashfs" in have:
        return _layout("debian", "/live/filesystem.squashfs", ["/live/filesystem.squashfs"], arch, True, "")
    if "/live/filesystem.erofs" in have:
        return _layout("unknown", "/live/filesystem.erofs", [], arch, False,
                       "erofs image at live/filesystem.erofs is not a supported layout "
                       "(supported: casper, debian-live squashfs, archiso, Fedora LiveOS).")

    if "/LiveOS/squashfs.img" in have:
        return _layout("fedora", "/LiveOS/squashfs.img", ["/LiveOS/squashfs.img"], arch, True, "")
    if "/LiveOS/rootfs.squashfs" in have:
        return _layout("fedora", "/LiveOS/rootfs.squashfs", ["/LiveOS/rootfs.squashfs"], arch, True,
                       "Dracut live squashfs at LiveOS/rootfs.squashfs.")

    stacked = sorted(p for p in files if p.endswith("/rootfs.sfs"))
    if stacked:
        return _layout("arch", stacked[0], [stacked[0]], arch, True,
                       "Stacked arch-style live image. Changes apply to rootfs.sfs; "
                       "upper layers such as desktopfs.sfs can hide paths they also ship.")

    return _layout("unknown", "", [], arch, False, "No supported live root filesystem found.")


def describe(paths, *, label="", disk_info="", treeinfo="", boot_text="", image_kind=""):
    """Full info record. Extra text arguments are the contents of small ISO files."""
    layout = detect_layout(paths)
    notes = [layout["notes"]] if layout["notes"] else []
    supported = layout["supported"]
    family = layout["family"]
    if layout["squashfs"]:
        if image_kind == "erofs":
            notes.append("Live root image is erofs.")
        elif image_kind == "ext4":
            supported = False
            notes.append("Live root is an ext4 image. This host has no rootless ext4 writer.")
        elif image_kind == "nested":
            supported = False
            notes.append("Live root is an ext4 LiveOS/rootfs.img nested in the squashfs "
                         "(older Fedora), which isn't supported.")
        elif image_kind == "unknown":
            supported = False
            notes.append("Live root image format is not recognized.")
        elif image_kind == "unchecked":
            supported = False
            notes.append("Couldn't list the squashfs with unsquashfs to check for a nested LiveOS/rootfs.img. "
                         "Check that squashfs-tools is installed and the ISO is readable.")
        if family == "fedora" and _immutable_text(boot_text):
            supported = False
            notes.append("Immutable ostree image (Bazzite, Silverblue, and similar). Not a writable live root.")
        if family == "debian" and boot_text and "boot=live" not in boot_text:
            supported = False
            notes.append("Boots the Debian installer, not a live system, so changes to the live root would not take effect.")
        if label.upper().startswith("TAILS") or "tails" in boot_text.lower():
            notes.append("Tails verifies the live filesystem and may refuse to boot a modified image.")
    else:
        disk = (disk_info or "").strip().splitlines()
        tree_family, tree_name = _treeinfo_names(treeinfo or "")
        if disk and not tree_name:
            family = "debian"
            supported = False
            notes.append(disk[0] + " Installer image; no live root filesystem.")
        elif tree_name:
            family = tree_family or "unknown"
            supported = False
            notes.append(f"{tree_name} installer image; no live root filesystem.")
        elif "No supported" not in " ".join(notes):
            notes.append("Not a Linux live ISO.")
    return {
        "family": family,
        "squashfs": layout["squashfs"],
        "label": label,
        "arch": layout["arch"],
        "supported": supported,
        "notes": " ".join(n.strip() for n in notes if n.strip()),
        "layers": layout["layers"],
    }


def casper_layers(paths):
    """Bottom-to-top casper layers for names like minimal.standard.live.squashfs."""
    names = {}
    for p in paths:
        if p.startswith("/casper/") and p.endswith(".squashfs"):
            names[p.rsplit("/", 1)[-1]] = p
    for top in ("minimal.standard.live.squashfs", "minimal.standard.squashfs",
                "minimal.live.squashfs", "minimal.squashfs"):
        if top not in names:
            continue
        stem = top[: -len(".squashfs")]
        parts = stem.split(".")
        layers = []
        ok = True
        for i in range(1, len(parts) + 1):
            name = ".".join(parts[:i]) + ".squashfs"
            if name not in names:
                ok = False
                break
            layers.append(names[name])
        if ok and layers:
            return layers
    return []


def guess_arch(paths):
    blob = " ".join(paths).lower()
    for token, name in (("x86_64", "x86_64"), ("amd64", "x86_64"), ("aarch64", "aarch64"),
                        ("arm64", "aarch64"), ("i686", "i386"), ("i386", "i386")):
        if token in blob:
            return name
    if "bootx64.efi" in blob:
        return "x86_64"
    if "bootaa64.efi" in blob:
        return "aarch64"
    return "unknown"


def sniff_image(head):
    """Identify a root image from its first bytes."""
    if not head:
        return "unknown"
    if head[:4] == SQUASH_MAGIC:
        return "squashfs"
    if len(head) >= 1028 and head[1024:1028] == EROFS_MAGIC:
        return "erofs"
    if len(head) >= EXT4_MAGIC_OFF + 2 and head[EXT4_MAGIC_OFF:EXT4_MAGIC_OFF + 2] == b"\x53\xef":
        return "ext4"
    return "unknown"


def _immutable_text(text):
    low = (text or "").lower()
    return any(token in low for token in ("ostree=", "bazzite", "silverblue", "kinoite"))


def _treeinfo_names(text):
    family = ""
    name = ""
    for line in text.splitlines():
        if "=" not in line:
            continue
        key, val = (part.strip() for part in line.split("=", 1))
        if key == "family" and not family:
            family = _family_token(val)
            name = name or val
        if key == "name" and not name:
            name = val
    return family, name


def _family_token(val):
    low = val.lower()
    for token, family in (("opensuse", "suse"), ("suse", "suse"), ("fedora", "fedora"),
                          ("debian", "debian"), ("ubuntu", "ubuntu"), ("arch", "arch")):
        if token in low:
            return family
    return ""


def _layout(family, squashfs, layers, arch, supported, notes):
    return {"family": family, "squashfs": squashfs, "layers": list(layers),
            "arch": arch, "supported": supported, "notes": notes}


def _norm(path):
    path = path.strip().strip("'").strip('"')
    if not path.startswith("/"):
        path = "/" + path
    return path


# --- boot config and metadata (pure) ----------------------------------------

def boot_kind(path, text=""):
    low = path.lower()
    if low.endswith("/loader.conf"):
        return "loader"
    if "/loader/entries/" in low:
        return "systemd-boot"
    if "/syslinux/" in low or "/isolinux/" in low:
        return "syslinux"
    return "grub"


def is_boot_config(path):
    low = path.lower()
    name = low.rsplit("/", 1)[-1]
    if any(part in low for part in ("/i386-pc/", "/x86_64-efi/", "/i386-efi/", "/arm64-efi/")):
        return name == "grub.cfg"
    if "/loader/entries/" in low and name.endswith(".conf"):
        return True
    if name in {"grub.cfg", "loopback.cfg", "isolinux.cfg", "syslinux.cfg", "txt.cfg",
                "menu.cfg", "loader.conf", "grub.conf", "kernels.cfg", "variable.cfg"}:
        return True
    if ("/syslinux/" in low or "/isolinux/" in low) and name.endswith(".cfg"):
        return True
    if name.endswith("grub.cfg"):
        return True
    return False


def is_label_carrier(path):
    """Files that may mention the volume label and are small enough to rewrite."""
    low = path.lower()
    base = low.rsplit("/", 1)[-1]
    if base.startswith(("vmlinuz", "initr")) or base.endswith((".sfs", ".squashfs", ".erofs", ".ko", ".mod")):
        return False
    if "squashfs" in base:
        return False
    if is_boot_config(path):
        return True
    if low.endswith((".efi", ".img")) and ("/efi/" in low or "/boot/" in low or base in {"efi.img", "eltorito.img"}):
        return True
    return False


def patch_boot_text(text, *, old_label="", new_label="", kernel_args=(), timeout=None, kind="grub", hostname=""):
    if old_label and new_label and old_label != new_label and old_label in text:
        text = _replace_volume_label(text, old_label, new_label)
    # Our changes invalidate the media checksum, and on Fedora the default entry
    # halts the boot when that check fails.
    text = re.sub(r"[ \t]+rd\.live\.check\b", "", text)
    if hostname:
        # casper's hostname= beats /etc/hostname.
        text = re.sub(r"\bhostname=\S+", f"hostname={hostname}", text)
    if kernel_args:
        text = _add_kernel_args(text, list(kernel_args), kind)
    if timeout is not None and kind in {"grub", "syslinux", "loader"}:
        text = _set_timeout(text, int(timeout), kind)
    return text


def _add_kernel_args(text, args, kind):
    if kind == "syslinux":
        pattern = r"(?im)^(\s*append\s+)(.*)$"
    elif kind == "systemd-boot":
        pattern = r"(?m)^(\s*options\s+)(.*)$"
    else:
        pattern = r"(?m)^(\s*linux(?:efi|16)?\s+\S+)(?:[ \t]+(.*))?$"

    def repl(match):
        body = match.group(2) or ""
        prefix = match.group(1)
        if "memtest" in (prefix + body).lower():
            return match.group(0)
        updated = _append_cmdline(body, args)
        if kind == "grub":
            return prefix + (" " + updated if updated else "")
        return prefix + updated

    return re.sub(pattern, repl, text)


def _is_word_byte(ch):
    return ch.isalnum() or ch == "_"


def _label_boundary(text, start, length):
    prev_ok = start == 0 or not _is_word_byte(text[start - 1])
    end = start + length
    next_ok = end >= len(text) or not _is_word_byte(text[end])
    return prev_ok and next_ok


def _replace_volume_label(text, old, new):
    """Replace a volume label only as a whole word, so OLD in OLDER stays."""
    out = []
    i = 0
    while i < len(text):
        if text.startswith(old, i) and _label_boundary(text, i, len(old)):
            out.append(new)
            i += len(old)
            continue
        out.append(text[i])
        i += 1
    return "".join(out)


def _separator_at(body):
    """A standalone, unquoted `--` or `---`. Quoted text is part of a value."""
    i = 0
    single = double = False
    # Escaped whitespace is part of the token, so `--` after `\ ` is not a separator.
    boundary = True
    while i < len(body):
        ch = body[i]
        # Inside single quotes GRUB keeps a backslash literal, so the next quote still closes.
        if not single and ch == "\\" and i + 1 < len(body):
            boundary = False
            i += 2
            continue
        if not double and ch == "'":
            single = not single
            boundary = False
            i += 1
            continue
        if not single and ch == '"':
            double = not double
            boundary = False
            i += 1
            continue
        if not single and not double and ch.isspace():
            boundary = True
            i += 1
            continue
        if not single and not double and boundary and body.startswith("--", i):
            end = i + 2
            if end < len(body) and body[end] == "-":
                end += 1
            fourth = end < len(body) and body[end] == "-"
            if not fourth and (end == len(body) or body[end].isspace()):
                return i
        boundary = False
        i += 1
    return None


def _append_cmdline(body, args):
    # Tokens after `--` or `---` are not kernel arguments, so they do not count
    # as already present.
    at = _separator_at(body)
    prefix = body if at is None else body[:at]
    present = set(prefix.split())
    extra = [arg for arg in args if arg not in present]
    if not extra:
        return body
    addition = " ".join(extra)
    # The kernel stops reading its own arguments at "--", and "---" marks the same
    # spot for Debian-style installers. Ours have to go before either.
    if at is not None:
        return f"{body[:at].rstrip()} {addition} {body[at:]}".lstrip()
    if body.strip() == "":
        return addition
    return body.rstrip() + " " + addition


def _set_timeout(text, seconds, kind):
    if kind == "syslinux":
        # syslinux TIMEOUT is in tenths of a second, and 0 means "wait forever".
        value = str(max(seconds * 10, 1))
        if re.search(r"(?im)^\s*timeout\s+\S+", text):
            return re.sub(r"(?im)^(\s*timeout\s+)\S+", rf"\g<1>{value}", text)
        return f"TIMEOUT {value}\n" + text
    if kind == "loader":
        if re.search(r"(?m)^\s*timeout\s+\S+", text):
            return re.sub(r"(?m)^(\s*timeout\s+)\S+", rf"\g<1>{seconds}", text)
        return f"timeout {seconds}\n" + text
    # Manjaro's variable.cfg has a bare `timeout=10` that runs after any `set timeout=`.
    if re.search(r"(?m)^\s*(?:set\s+)?timeout=", text):
        return re.sub(r"(?m)^(\s*(?:set\s+)?timeout=)\S+", rf"\g<1>{seconds}", text)
    return f"set timeout={seconds}\n" + text


def device_pseudo(listing):
    """mksquashfs pseudo lines for the device nodes in ``unsquashfs -lln`` output.

    Device nodes cannot be created in a user namespace, so mksquashfs rebuilds
    them from these definitions instead of from the unpacked tree.
    """
    kept = []
    for line in listing.splitlines():
        m = re.match(r"^([cb])(\S{9}) (\d+)/(\d+)\s+(\d+),\s*(\d+) \S+ \S+ squashfs-root/(\S+)$", line)
        if m:
            kind, perms, uid, gid, major, minor, path = m.groups()
            bits = "".join("0" if c in "-ST" else "1" for c in perms)
            kept.append(f"{path} {kind} {int(bits, 2):o} {uid} {gid} {major} {minor}")
    return "\n".join(kept) + "\n" if kept else ""


def render_md5sum(text, updates):
    """md5sum.txt body. A line naming the file itself is left out.

    That digest covers the line it is written on, so it never matches
    `md5sum -c`. Replacing it with a hash of the previous text fails the
    same way once the line changes.
    """
    updates = {key: value for key, value in updates.items() if key != "/md5sum.txt"}
    rendered = update_md5sum(text, updates)
    lines = []
    for line in rendered.splitlines():
        fields = line.split(None, 1)
        if len(fields) == 2 and _md5_key(fields[1]) == "/md5sum.txt":
            continue
        lines.append(line)
    return ("\n".join(lines) + "\n") if lines else ""


def drop_md5_rows(text, deleted):
    """md5sum.txt body without the rows of files that leave the ISO."""
    deleted = set(deleted)
    lines = []
    for line in text.splitlines():
        fields = line.split(None, 1)
        if len(fields) == 2 and _md5_key(fields[1]) in deleted:
            continue
        lines.append(line)
    return ("\n".join(lines) + "\n") if lines else ""


def update_md5sum(text, updates):
    """Replace or add md5 lines. ``updates`` maps ISO paths ('/casper/x') to hex digests."""
    lines = []
    seen = set()
    for line in text.splitlines():
        if not line.strip():
            continue
        fields = line.split(None, 1)
        if len(fields) != 2:
            continue  # a digest with no file name cannot be updated
        digest, rel = fields
        key = _md5_key(rel)
        if key in updates:
            lines.append(_format_md5_row(updates[key], rel))
            seen.add(key)
        else:
            lines.append(line)
    for key, digest in updates.items():
        if key not in seen:
            rel = "./" + key.lstrip("/")
            lines.append(_format_md5_row(digest, rel))
    return ("\n".join(lines) + "\n") if lines else ""


def _format_md5_row(digest, rel):
    """Text mode is two spaces. Binary mode is one space and a `*` that is not part of the name."""
    rel = rel.strip()
    if rel.startswith("*"):
        return f"{digest} *{rel[1:]}"
    return f"{digest}  {rel}"


def format_checksum(digest, basename):
    # `sha512sum`/`md5sum` output: hex, two spaces, filename.
    return f"{digest}  {basename}\n"


def stale_signature_paths(paths, changed):
    """Signatures that no longer match: exactly each changed file's own detached sigs.

    Exact match only. A prefix match would take signatures of files that did not
    change with it: /boot/vmlinuz would also delete /boot/vmlinuz-lts.sig.
    """
    stale = []
    for path in paths:
        for source in changed:
            # .ipxe.sig: archiso signs the same file again for iPXE netboot.
            if path in (source + ".gpg", source + ".sig", source + ".cms.sig", source + ".ipxe.sig"):
                stale.append(path)
        if path.endswith("/md5sum.txt.gpg"):
            stale.append(path)
    return sorted(set(stale))


def _md5_key(rel):
    rel = rel.strip()
    if rel.startswith("*"):
        rel = rel[1:]
    # Only the "./" prefix goes: ./.grub.cfg and ./grub.cfg are different files.
    rel = rel.removeprefix("./").removeprefix("/")
    return "/" + rel


def bytes_needed(iso_size):
    return iso_size * 6 + 2 * 1024**3


def space_error(free, need):
    if free < need:
        return f"Not enough disk space: need {need} bytes, have {free}."
    return None


def same_path(a, b):
    try:
        return Path(a).resolve() == Path(b).resolve()
    except OSError:
        return os.path.abspath(a) == os.path.abspath(b)


def xorriso_rebuild_cmd(src, dst, *, label="", deletes=(), maps=(), partitions=()):
    """Replay the source boot setup after mapping changed files.

    ``-boot_image any replay`` comes after the maps so El Torito sees the
    replaced files, and before ``partitions`` so those replace what it replayed.
    """
    cmd = ["xorriso", "-indev", str(src), "-outdev", str(dst), "-overwrite", "on"]
    if label:
        cmd += ["-volid", label]
    for path in deletes:
        cmd += ["-rm", path, "--"]
    for host, iso_path in maps:
        cmd += ["-map", str(host), iso_path]
    cmd += ["-boot_image", "any", "replay"]
    for number, kind, host in partitions:
        cmd += ["-append_partition", str(number), kind, str(host)]
    return cmd


def unshare_prefix():
    # --map-auto uses /etc/subuid so non-root owners survive. No --net: package
    # managers need the host network stack.
    return ["unshare", "--map-auto", "--map-root-user", "--mount", "--propagation", "private",
            "--fork", "--pid", "--mount-proc"]


def mksquashfs_cmd(src, dst, compression, pseudo_file=None, block=None):
    cmd = ["mksquashfs", str(src), str(dst), "-comp", compression, "-noappend", "-no-progress",
           "-processors", "4"]
    if block:
        cmd += ["-b", str(block)]
    if pseudo_file:
        cmd += ["-pf", str(pseudo_file)]
    return cmd


def mkfs_erofs_cmd(src, dst, algorithm):
    # -C 1 MiB matches how distros build these. The default 4 KiB grows the ISO by a quarter.
    return ["mkfs.erofs", "-z", algorithm, "-C1048576", "--workers=4", "--preserve-mtime", str(dst), str(src)]


# --- ISO reading ------------------------------------------------------------

def list_iso_files(iso):
    result = subprocess.run(["xorriso", "-indev", str(iso), "-find", "/", "-type", "f"],
                            capture_output=True, text=True)
    if result.returncode != 0:
        tail = (result.stderr or result.stdout or "xorriso failed").strip().splitlines()
        raise SystemExit(tail[-1] if tail else "xorriso failed to read the ISO")
    return [_norm(line) for line in result.stdout.splitlines() if line.strip()]


def volume_label(iso):
    result = subprocess.run(["xorriso", "-indev", str(iso), "-pvd_info"], capture_output=True, text=True)
    found = ""
    for line in (result.stdout + "\n" + result.stderr).splitlines():
        if "volume id" not in line.lower() or ":" not in line:
            continue
        val = line.split(":", 1)[1].strip().strip("'")
        if val:
            found = val
    return found


def extract_file(iso, inner, dest):
    dest.parent.mkdir(parents=True, exist_ok=True)
    run(["xorriso", "-osirrox", "on", "-indev", str(iso), "-extract", inner, str(dest)])
    if dest.is_symlink():
        raise SystemExit(f"{inner} is a link in this ISO, not a file.")


def _file_offset(iso, inner):
    """Byte offset of a file's data inside the ISO, or None."""
    result = subprocess.run(["xorriso", "-indev", str(iso), "-find", inner, "-exec", "report_lba"],
                            capture_output=True, text=True)
    match = re.search(r"File data lba:\s*\d+\s*,\s*(\d+)\s*,", result.stdout)
    return int(match.group(1)) * 2048 if match else None


def image_head(iso, inner, size=4096):
    offset = _file_offset(iso, inner)
    if offset is None:
        return b""
    with open(iso, "rb") as handle:
        handle.seek(offset)
        return handle.read(size)


def appended_partitions(report):
    """(number, type, first byte, length) from ``-report_el_torito as_mkisofs``."""
    found = []
    for m in re.finditer(r"^-append_partition (\d+) (\S+) --interval:local_fs:(\d+)d-(\d+)d::", report, re.M):
        number, kind, first, last = m.groups()
        found.append((int(number), kind, int(first) * 512, (int(last) - int(first) + 1) * 512))
    return found


def patch_appended_partitions(iso, work, old_label, new_label, kernel_args, timeout, hostname=""):
    """UEFI menus often live on a FAT partition that is not in the ISO tree."""
    report = subprocess.run(["xorriso", "-indev", str(iso), "-report_el_torito", "as_mkisofs"],
                            capture_output=True, text=True, check=False).stdout
    changed = []
    for number, kind, first, length in appended_partitions(report):
        host = work / f"partition{number}.img"
        with open(iso, "rb") as src, open(host, "wb") as dst:
            src.seek(first)
            dst.write(src.read(length))
        if _is_fat(host.read_bytes()[:512]) and _patch_fat(
                host, old_label=old_label, new_label=new_label, kernel_args=kernel_args,
                timeout=timeout, hostname=hostname):
            changed.append((number, kind, host))
    return changed


def _maybe_text(iso, paths, inner):
    if inner not in paths and _norm(inner) not in {_norm(p) for p in paths}:
        return ""
    return _read_small(iso, inner)


def _boot_blob(iso, paths):
    chunks = []
    for path in paths:
        if not is_boot_config(path):
            continue
        if not path.lower().endswith(("grub.cfg", "isolinux.cfg", "syslinux.cfg", "loader.conf")):
            continue
        text = _read_small(iso, path)
        if text:
            chunks.append(text)
        if sum(len(c) for c in chunks) > 200_000:
            break
    return "\n".join(chunks)


def _primary_kind(iso, paths):
    layout = detect_layout(paths)
    if not layout["squashfs"]:
        return ""
    kind = sniff_image(image_head(iso, layout["squashfs"]))
    if kind == "squashfs" and layout["family"] == "fedora":
        # Older Fedora (before the 42 switch to erofs) wraps an ext4 LiveOS/rootfs.img in the squashfs. List it in place.
        if not shutil.which("unsquashfs"):
            return "unchecked"
        listing = subprocess.run(["unsquashfs", "-o", str(_file_offset(iso, layout["squashfs"])),
                                  "-l", "-d", "", str(iso), "LiveOS/rootfs.img"],
                                 capture_output=True, text=True, errors="replace")
        if listing.returncode != 0:
            _warn(f"unsquashfs failed: {listing.stderr.strip()}")
            return "unchecked"
        if re.search(r"(?m)^/?LiveOS/rootfs\.img$", listing.stdout):
            return "nested"
    return kind


def _read_small(iso, inner):
    with tempfile.TemporaryDirectory() as tmp:
        dest = Path(tmp) / "f"
        result = subprocess.run(
            ["xorriso", "-osirrox", "on", "-indev", str(iso), "-extract", inner, str(dest)],
            capture_output=True, text=True)
        if result.returncode != 0 or dest.is_symlink() or not dest.is_file():
            return ""
        data = dest.read_bytes()[:2_000_000]
        if b"\x00" in data[:512]:
            return ""
        return data.decode("utf-8", "replace")


def _read_manifest(iso, inner):
    """The checksum manifest is rewritten in full. A truncated read would drop rows."""
    with tempfile.TemporaryDirectory() as tmp:
        dest = Path(tmp) / "f"
        result = subprocess.run(
            ["xorriso", "-osirrox", "on", "-indev", str(iso), "-extract", inner, str(dest)],
            capture_output=True, text=True)
        if result.returncode != 0 or dest.is_symlink() or not dest.is_file():
            err = (result.stderr or "").strip() or "xorriso failed"
            raise SystemExit(f"could not read {inner}: {err}")
        data = dest.read_bytes()
        if b"\x00" in data[:512]:
            raise SystemExit(f"could not read {inner}: not a text manifest")
        return data.decode("utf-8", "replace")


# --- build ------------------------------------------------------------------

def inner_build(args, scratch):
    iso = Path(args.iso).resolve()
    out = Path(args.output).resolve()
    mounts = _Mounts()
    try:
        system.progress(2, "reading ISO layout")
        paths = list_iso_files(iso)
        label = volume_label(iso)
        info = describe(paths, label=label, disk_info=_maybe_text(iso, paths, "/.disk/info"),
                        treeinfo=_maybe_text(iso, paths, "/.treeinfo"),
                        boot_text=_boot_blob(iso, paths), image_kind=_primary_kind(iso, paths))
        if not info["supported"]:
            raise SystemExit(f"Unsupported ISO: {info['notes'] or info['family']}")
        if not info["squashfs"]:
            raise SystemExit("No live root filesystem to modify.")
        _warn(f"{info['family']} {info['squashfs']} label={label or '(none)'}")
        if info["notes"]:
            _warn(info["notes"])
        if args.first_boot:
            _warn("First boot is a systemd oneshot. Images without systemd fail when the root is unpacked.")

        system.progress(8, "extracting root filesystem")
        if (args.add_pkg or args.remove_pkg) and len(info.get("layers") or []) > 1:
            raise SystemExit("Adding or removing packages is not supported on layered casper images "
                             "(current Ubuntu). Overlay, hostname, first boot and kernel arguments work.")
        root, repack = _materialize(iso, info, scratch)
        if _is_immutable_root(root):
            raise SystemExit("This live image is an immutable ostree system. Refusing to modify it.")
        # A layered image's top layer holds only its changes, so systemd is in a lower one.
        if args.first_boot and len(info.get("layers") or []) <= 1 and not _has_systemd(root):
            raise SystemExit("This live image has no systemd, so --first-boot cannot be installed. "
                             "info notes should mention that for non-systemd images; this one has no "
                             "/usr/lib/systemd/systemd.")

        upper = [p for p in paths if p.endswith(".sfs") and p != info["squashfs"]
                 and Path(p).parent == Path(info["squashfs"]).parent]
        if upper:
            # ponytail: miso stacks these above the root we edit. The overlay can
            # still be hidden by them; --hostname is written into the top layer.
            _warn(f"Files also in {', '.join(Path(p).name for p in upper)} sit above the root "
                  "being edited and can hide paths they also ship.")

        system.progress(40, "applying overlay, hostname, first boot")
        _apply_identity(root, args)
        pkg_family = _package_family(root, scratch)
        if args.add_pkg or args.remove_pkg:
            if pkg_family not in {"arch", "debian", "fedora", "suse", "alpine"}:
                raise SystemExit(f"Don't know how to install packages for distro family '{pkg_family}'.")
            system.progress(48, "installing packages inside the live root")
            _run_packages(root, pkg_family, args.add_pkg or [], args.remove_pkg or [], mounts)

        _umount_children(root, mounts)
        if args.hostname and info["squashfs"].startswith("/casper"):
            # casper writes its own hostname at boot unless this is set.
            args.kernel_arg = [*(args.kernel_arg or []), f"hostname={args.hostname}"]
        if _selinux_enforcing(root):
            # ponytail: labels can't be written without root and PID 1 dies without them.
            # Restore them with mkfs.erofs --file-contexts where it is built with SELinux.
            _warn("SELinux labels can't be kept without root, so this ISO boots with selinux=0.")
            args.kernel_arg = [*(args.kernel_arg or []), "selinux=0"]

        system.progress(70, "repacking root filesystem")
        built = _repack(repack, scratch, args.compression)
        changed = {repack["iso_path"]: built}
        if args.hostname and upper:
            # miso layers above the root shadow its /etc/hostname at boot.
            changed.update(_patch_upper_hostname(iso, upper, scratch, args))

        system.progress(82, "updating boot entries and metadata")
        deletes, maps = _metadata_and_boot(iso, paths, scratch, info, label, args, root, changed)
        partitions = patch_appended_partitions(iso, scratch / "meta", label, args.label or "",
                                               list(args.kernel_arg or []), args.default_timeout, args.hostname)
        system.progress(90, "writing ISO")
        # Every unshare --pid builder is PID 1. Only its scratch directory is unique.
        partial = scratch / "new.iso"
        run(xorriso_rebuild_cmd(iso, partial, label=args.label or "", deletes=deletes,
                                 maps=[(host, path) for path, host in maps.items()], partitions=partitions))
        os.replace(partial, out)
        system.progress(100, "done")
        print(f"Wrote {out}")
    finally:
        mounts.umount_all()


def _materialize(iso, info, scratch):
    layers = info.get("layers") or [info["squashfs"]]
    if info["family"] == "ubuntu" and len(layers) > 1:
        return _materialize_layered(iso, layers, scratch)
    image = scratch / "image"
    extract_file(iso, info["squashfs"], image)
    with open(image, "rb") as f:
        kind = sniff_image(f.read(4096))
    root = scratch / "root"
    pseudo = None
    iso_path = info["squashfs"]
    comp = ""
    block = None
    if kind == "squashfs":
        pseudo, comp, block = _unpack_squash(image, root)
        inner = root / "LiveOS" / "rootfs.img"
        if inner.is_file() and not (root / "etc" / "os-release").exists() and not (root / "usr" / "lib" / "os-release").exists():
            # ponytail: no ISO we could test nests its root like this, so refuse rather than guess.
            raise SystemExit("The root is nested in LiveOS/rootfs.img, which isn't supported. Refusing to build.")
        return root, {"dir": root, "kind": "squashfs", "iso_path": iso_path, "pseudo": pseudo,
                      "compression": comp, "block": block, "image": image}
    if kind == "erofs":
        _unpack_erofs(image, root)
        return root, {"dir": root, "kind": "erofs", "iso_path": iso_path, "pseudo": None,
                      "compression": _erofs_alg(image), "block": None, "image": image}
    raise SystemExit(f"Unrecognized root image format in {info['squashfs']} ({kind}).")


# miso (Manjaro) stacks these above rootfs, topmost first: the initramfs hook
# builds its overlay lowerdir as livefs:mhwdfs:desktopfs:rootfs.
MISO_UPPER_LAYERS = ("livefs", "mhwdfs", "desktopfs")


def _patch_upper_hostname(iso, upper, scratch, args):
    """--hostname must also land in the top miso layer, not only in rootfs.

    miso stacks livefs above rootfs, and Manjaro's livefs ships /etc/hostname,
    so the copy _apply_identity writes into rootfs.sfs is shadowed on the live
    system and the boot shows "manjaro". Patch the topmost upper layer that
    ships /etc/hostname too. Returns {iso path: new squashfs}, like `changed`.
    """
    by_name = {Path(p).name: p for p in upper}
    for name in MISO_UPPER_LAYERS:
        path = by_name.get(name + ".sfs")
        if not path:
            continue
        image = scratch / name / "image.sfs"
        image.parent.mkdir(parents=True, exist_ok=True)
        extract_file(iso, path, image)
        listing = subprocess.run(["unsquashfs", "-lln", str(image)],
                                  stdout=subprocess.PIPE, errors="replace", check=False).stdout
        if not re.search(r"(?m)etc/hostname\s*$", listing):
            continue
        top = scratch / name / "root"
        pseudo, comp, block = _unpack_squash(image, top)
        _apply_identity(top, SimpleNamespace(overlay=None, first_boot=None, hostname=args.hostname))
        repack = {"dir": top, "kind": "squashfs", "iso_path": path, "pseudo": pseudo,
                  "compression": comp, "block": block, "image": image}
        # A private scratch dir, so this repack cannot overwrite the root one.
        return {path: _repack(repack, scratch / name, args.compression)}
    return {}


def _materialize_layered(iso, layers, scratch):
    """Edit only the top casper layer, the one the live session stacks last.

    ponytail: packages are refused here, since a package manager needs the merged
    layers. Add squashfuse plus an overlay when someone needs them on Ubuntu.
    """
    image = scratch / "top.squashfs"
    extract_file(iso, layers[-1], image)
    top = scratch / "top"
    pseudo, comp, block = _unpack_squash(image, top)
    return top, {"dir": top, "kind": "squashfs", "iso_path": layers[-1], "pseudo": pseudo,
                 "compression": comp, "block": block, "image": image}


def _unpack_squash(image, dest):
    if dest.exists():
        scrub(dest)
    dest.mkdir(parents=True)
    # Exit 2 is "non-fatal": device nodes and some xattrs cannot be created here.
    # trusted.* needs real root. ponytail: this also drops overlay opaque marks, which
    # Ubuntu 26.10's top layer does not use. Its whiteouts are device nodes and do survive.
    run(["unsquashfs", "-q", "-no-progress", "-f", "-xattrs-exclude", r"^trusted\.",
         "-d", str(dest), str(image)], ok=(0, 2))
    listing = subprocess.run(["unsquashfs", "-lln", str(image)], stdout=subprocess.PIPE, errors="replace", check=False)
    comp, block = _squash_info(image)
    return device_pseudo(listing.stdout), comp, block


def _selinux_enforcing(root):
    config = Path(root) / "etc/selinux/config"
    return config.is_file() and bool(re.search(r"(?m)^SELINUX=enforcing\b", config.read_text(errors="replace")))


def _unpack_erofs(image, dest):
    system.require_tools(["fsck.erofs"])
    if dest.exists():
        scrub(dest)
    dest.mkdir(parents=True)
    # ponytail: fsck.erofs turns device nodes into regular files in a user
    # namespace. Live boot mounts devtmpfs on /dev, which hides them.
    # Exit 1 is a fatal extract, even when etc was created before the failure.
    run(["fsck.erofs", f"--extract={dest}", "--preserve", "--overwrite", str(image)], ok=(0,))
    if not (dest / "etc").exists() and not (dest / "usr").exists():
        raise SystemExit("fsck.erofs did not extract a root filesystem.")


def _squash_info(image):
    result = subprocess.run(["unsquashfs", "-s", str(image)], capture_output=True, text=True)
    if result.returncode != 0:
        raise SystemExit(f"unsquashfs -s failed (exit {result.returncode}); the source compressor is unknown.")
    comp, block = None, None
    for line in (result.stdout or "").splitlines():
        low = line.lower()
        # Not the indented "compression-level 19" line of a non-default level.
        if low.startswith("compression "):
            comp = low.split()[1]
        if "block size" in low:
            token = line.split()[-1]
            if token.isdigit():
                block = token
    if not comp:
        raise SystemExit("unsquashfs -s reported no compressor; refusing to guess one.")
    return comp, block


def _erofs_alg(image):
    if not shutil.which("dump.erofs"):
        return "lzma"
    result = subprocess.run(["dump.erofs", "-s", str(image)], capture_output=True, text=True)
    for line in (result.stdout or "").splitlines():
        if "compr_algs" in line and ":" in line:
            alg = line.split(":", 1)[1].strip().split()[0]
            if alg:
                return alg
    return "lzma"


def _repack(repack, scratch, compression):
    kind = repack["kind"]
    if kind == "erofs":
        system.require_tools(["mkfs.erofs"])
        alg = EROFS_COMP.get(compression) if compression else repack["compression"]
        if compression == "lzo":
            raise SystemExit("lzo compression is not available for erofs images. Choose gzip, xz, or zstd.")
        if not alg:
            alg = "lzma"
        dest = scratch / "new-root.img"
        run(mkfs_erofs_cmd(repack["dir"], dest, alg))
        return dest
    dest = scratch / "new.squashfs"
    comp = compression or repack["compression"] or "xz"
    pseudo = None
    if repack.get("pseudo"):
        pseudo = scratch / "devices.pf"
        pseudo.write_text(repack["pseudo"])
    run(mksquashfs_cmd(repack["dir"], dest, comp, pseudo, repack.get("block")))
    return dest


def _apply_identity(root, args):
    if args.overlay:
        _copy_tree(Path(args.overlay), root)
    if args.hostname:
        _inside(root, "etc/hostname").write_text(args.hostname + "\n")
        hosts = root / "etc/hosts"
        if hosts.is_file() and not hosts.is_symlink():
            rows = []
            replaced = False
            for line in hosts.read_text(errors="replace").splitlines():
                fields = line.split()
                if fields[:1] == ["127.0.1.1"]:
                    rows.append(f"127.0.1.1\t{args.hostname}")
                    replaced = True
                elif fields[:1] == ["127.0.0.1"] and args.hostname != "localhost" and args.hostname in fields[1:]:
                    # Left on the loopback line, the hostname would resolve there, not to 127.0.1.1.
                    names = [f for f in fields[1:] if f != args.hostname]
                    if names:
                        rows.append("\t".join([fields[0], " ".join(names)]))
                    else:
                        rows.append(f"{fields[0]}\tlocalhost")
                else:
                    rows.append(line)
            if not replaced:
                rows.append(f"127.0.1.1\t{args.hostname}")
            hosts.write_text("\n".join(rows) + "\n")
    if args.first_boot:
        _install_first_boot(root, Path(args.first_boot))


def _inside(root, rel):
    """Return root/rel, safe to write from the host, where the image's symlinks would otherwise lead out.

    ponytail: resolves on the host, so an absolute link to a folder inside the image is refused too.
    """
    path = root / rel
    if not path.parent.resolve().is_relative_to(root.resolve()):
        raise SystemExit(f"Refusing to write {rel}: a symlink in the image points outside it.")
    path.parent.mkdir(parents=True, exist_ok=True)
    if path.is_symlink():
        path.unlink()
    return path


def _install_first_boot(root, script):
    target = _inside(root, "usr/local/lib/tuxutil/first-boot")
    shutil.copyfile(script, target)
    target.chmod(0o755)
    wrapper = _inside(root, "usr/local/sbin/tuxutil-firstboot")
    # Run it directly so its own #! line (bash, python...) is used; sh still runs one without it.
    wrapper.write_text("#!/bin/sh\nexec /usr/local/lib/tuxutil/first-boot\n")
    wrapper.chmod(0o755)
    _inside(root, "etc/systemd/system/tuxutil-firstboot.service").write_text(
        "[Unit]\n"
        "Description=TuxUtil first boot\n"
        "ConditionPathExists=!/var/lib/tuxutil-firstboot.stamp\n"
        "After=local-fs.target\n"
        "Before=display-manager.service\n"
        "\n"
        "[Service]\n"
        "Type=oneshot\n"
        "ExecStart=/usr/local/sbin/tuxutil-firstboot\n"
        "ExecStartPost=/bin/sh -c 'mkdir -p /var/lib && touch /var/lib/tuxutil-firstboot.stamp'\n"
        "RemainAfterExit=yes\n"
        "\n"
        "[Install]\n"
        "WantedBy=multi-user.target\n"
    )
    link = _inside(root, "etc/systemd/system/multi-user.target.wants/tuxutil-firstboot.service")
    if link.exists():
        link.unlink()
    link.symlink_to("/etc/systemd/system/tuxutil-firstboot.service")
    # Fedora applies presets on first boot, and its default is `disable *`.
    _inside(root, "etc/systemd/system-preset/00-tuxutil.preset").write_text("enable tuxutil-firstboot.service\n")


def _has_systemd(root):
    return any((root / rel).exists() for rel in (
        "usr/lib/systemd/systemd", "lib/systemd/systemd", "usr/bin/systemctl", "bin/systemctl"))


def _is_immutable_root(root):
    if (root / "ostree" / "repo").is_dir() or (root / "sysroot" / "ostree").is_dir():
        return True
    text = _read_os_release(root)
    low = text.lower()
    return any(token in low for token in ('id=bazzite', 'id="bazzite"', "variant_id=ostree",
                                          'id=silverblue', 'id="silverblue"', 'id=kinoite'))


def _read_os_release(root):
    for rel in ("usr/lib/os-release", "etc/os-release"):
        path = root / rel
        if path.is_file() and not path.is_symlink():
            return path.read_text(errors="replace")
    return ""


def _package_family(root, scratch):
    text = _read_os_release(root)
    if text:
        info = system.parse_os_release(text)
        tokens = [info.get("ID", "").lower(), *info.get("ID_LIKE", "").lower().split()]
        for token in tokens:
            if token in system.FAMILY_IDS:
                return system.FAMILY_IDS[token]
    # os-release did not name a family. Look inside the guest, not on the host PATH.
    for binary, family in system.PKG_BINARIES.items():
        for rel in (f"usr/bin/{binary}", f"bin/{binary}", f"usr/sbin/{binary}", f"sbin/{binary}"):
            if (root / rel).is_file():
                return family
    return "unknown"


def _run_packages(root, family, add, remove, mounts):
    # Package managers look "/" up in the mount table to check free space. pacman stops
    # if it isn't there, so make the root a mount point first, as arch-chroot does.
    run(["mount", "--bind", str(root), str(root)])
    mounts.add(root)
    _mount_api(root, mounts)
    saved = _inject_resolv(root)
    policy = None
    try:
        env = _chroot_env()
        if family == "debian":
            _require_policy_parent(root)
            policy = _backup_policy(root)
            blocker = _inside(root, "usr/sbin/policy-rc.d")
            blocker.write_text("#!/bin/sh\nexit 101\n")
            blocker.chmod(0o755)
            apt = ["chroot", str(root), "apt-get", "-y", "-o", "APT::Sandbox::User=root",
                   "-o", "Dpkg::Options::=--force-confdef", "-o", "Dpkg::Options::=--force-confold"]
            run([*apt, "update"], env=env)
            if remove:
                run([*apt, "remove", *remove], env=env)
            if add:
                run([*apt, "install", *add], env=env)
        elif family == "arch":
            lock = root / "var/lib/pacman/db.lck"
            if lock.exists():
                lock.unlink()
            # archiso makes its keyring at boot. One made here must not ship, or everyone
            # booting this ISO would share the same private signing key.
            keyring = root / "etc/pacman.d/gnupg"
            temp_keyring = not (keyring / "pubring.gpg").exists()
            try:
                if temp_keyring:
                    run(["chroot", str(root), "pacman-key", "--init"], env=env)
                    run(["chroot", str(root), "pacman-key", "--populate"], env=env)
                if remove:
                    run(["chroot", str(root), "pacman", "-Rns", "--noconfirm", *remove], env=env)
                if add:
                    run(["chroot", str(root), "pacman", "-Sy", "--needed", "--noconfirm", *add], env=env)
            finally:
                if temp_keyring:
                    run(["chroot", str(root), "gpgconf", "--homedir", "/etc/pacman.d/gnupg", "--kill", "all"],
                        ok=(0, 1, 2), env=env)
                    shutil.rmtree(keyring, ignore_errors=True)
        elif family == "fedora":
            if remove:
                run(["chroot", str(root), "dnf", "remove", "-y", *remove], env=env)
            if add:
                run(["chroot", str(root), "dnf", "install", "-y", *add], env=env)
        elif family == "suse":
            if remove:
                run(["chroot", str(root), "zypper", "-n", "remove", *remove], env=env)
            if add:
                run(["chroot", str(root), "zypper", "-n", "install", *add], env=env)
        elif family == "alpine":
            if remove:
                run(["chroot", str(root), "apk", "del", *remove], env=env)
            if add:
                run(["chroot", str(root), "apk", "add", *add], env=env)
    finally:
        _restore_resolv(root, saved)
        if policy is not None:
            _restore_policy(root, policy)


def _require_inside(root, path):
    if not Path(path).resolve().is_relative_to(Path(root).resolve()):
        raise SystemExit(f"Refusing to use {path}: a symlink in the image points outside it.")


def _require_policy_parent(root):
    """Refuse a guest usr/sbin that resolves outside the image. The policy file itself may be a symlink."""
    parent = Path(root) / "usr/sbin"
    if (parent.exists() or parent.is_symlink()) and not parent.resolve().is_relative_to(Path(root).resolve()):
        raise SystemExit("Refusing to write usr/sbin/policy-rc.d: a symlink in the image points outside it.")


def _backup_policy(root):
    path = root / "usr/sbin/policy-rc.d"
    if path.is_symlink():
        return ("symlink", os.readlink(path))
    if path.is_file():
        return ("file", path.read_bytes(), path.stat().st_mode)
    return ("missing",)


def _restore_policy(root, backup):
    _require_policy_parent(root)
    path = root / "usr/sbin/policy-rc.d"
    if path.exists() or path.is_symlink():
        path.unlink()
    kind = backup[0]
    if kind == "missing":
        return
    path.parent.mkdir(parents=True, exist_ok=True)
    if kind == "symlink":
        path.symlink_to(backup[1])
        return
    path.write_bytes(backup[1])
    path.chmod(backup[2])


def _mount_api(root, mounts):
    proc = root / "proc"
    _require_inside(root, proc)
    proc.mkdir(parents=True, exist_ok=True)
    run(["mount", "-t", "proc", "proc", str(proc)])
    mounts.add(proc)
    dev = root / "dev"
    _require_inside(root, dev)
    dev.mkdir(parents=True, exist_ok=True)
    for name in ("null", "zero", "full", "random", "urandom", "tty", "console", "ptmx", "fuse"):
        src = Path("/dev") / name
        if not src.exists():
            continue
        dest = dev / name
        _require_inside(root, dest.parent)
        if dest.is_symlink():
            dest.unlink()
        if not dest.exists():
            dest.touch()
        run(["mount", "--bind", str(src), str(dest)])
        mounts.add(dest)
    pts = dev / "pts"
    _require_inside(root, pts)
    pts.mkdir(exist_ok=True)
    result = run(["mount", "-t", "devpts", "devpts", str(pts)], ok=(0, 32))
    if result.returncode == 0:
        mounts.add(pts)


def _inject_resolv(root):
    saved = _inside(root, "etc/resolv.conf.tuxutil-saved")
    dest = root / "etc/resolv.conf"
    if dest.is_symlink():
        saved.write_text("symlink:" + os.readlink(dest))
        dest.unlink()
    elif dest.exists():
        shutil.copy2(dest, saved)
    else:
        saved.write_text("missing")
    shutil.copyfile("/etc/resolv.conf", dest)
    return saved


def _restore_resolv(root, saved):
    dest = root / "etc/resolv.conf"
    if not saved or not saved.exists():
        return
    marker = saved.read_text(errors="replace") if saved.is_file() else ""
    if dest.exists() or dest.is_symlink():
        dest.unlink()
    if marker.startswith("symlink:"):
        dest.symlink_to(marker[len("symlink:"):])
        saved.unlink()
    elif marker == "missing":
        saved.unlink()
    else:
        shutil.move(str(saved), str(dest))


def _chroot_env():
    env = os.environ.copy()
    env.update({
        "PATH": "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
        "DEBIAN_FRONTEND": "noninteractive",
        "LANG": "C",
        "LC_ALL": "C",
        "HOME": "/root",
    })
    return env


def _umount_children(root, mounts):
    """Drop API mounts under the root before it is packed. Overlay mounts stay until finally."""
    kept = []
    failed = []
    for point in mounts.points:
        try:
            inside = Path(point).resolve().is_relative_to(root.resolve())
        except (OSError, ValueError):
            inside = str(point).startswith(str(root) + os.sep) or Path(point) == root
        if inside and Path(point) != root:
            if subprocess.run(["umount", "-l", str(point)], check=False).returncode == 0:
                continue
            failed.append(str(point))
        kept.append(point)
    mounts.points = kept
    if failed:
        raise SystemExit(f"Could not unmount {', '.join(failed)} before repacking the live root.")


def _metadata_and_boot(iso, paths, scratch, info, label, args, root, changed):
    """Return (deletes, maps) where maps is {iso path: host file}."""
    maps = {}
    work = scratch / "meta"
    work.mkdir(parents=True, exist_ok=True)
    # `changed` was keyed by iso path already, and every entry is a host file.
    iso_to_host = dict(changed)

    kernel_args = list(args.kernel_arg or [])
    new_label = args.label or ""
    for path in paths:
        if not is_label_carrier(path):
            continue
        dest = work / "boot" / path.lstrip("/")
        try:
            extract_file(iso, path, dest)
        except SystemExit:
            # A later entry may use this scratch path as a parent.
            if dest.is_symlink():
                dest.unlink()
            elif is_boot_config(path):
                raise
            continue
        # A symlink extracted from the ISO could point at any file on this machine.
        if dest.is_symlink() or not dest.is_file():
            continue
        data = dest.read_bytes()
        if _is_fat(data):
            patched = _patch_fat(dest, old_label=label, new_label=new_label, kernel_args=kernel_args,
                                 timeout=args.default_timeout, hostname=args.hostname)
            if patched:
                iso_to_host[path] = dest
            continue
        if is_boot_config(path) and b"\x00" not in data[:200]:
            text = data.decode("utf-8", "replace")
            updated = patch_boot_text(text, old_label=label, new_label=new_label,
                                      kernel_args=kernel_args, timeout=args.default_timeout,
                                      kind=boot_kind(path, text), hostname=args.hostname)
            if updated != text:
                dest.write_text(updated)
                iso_to_host[path] = dest
            continue
        if new_label and label and new_label != label and label.encode() in data:
            # ponytail: a binary can't be resized safely, so this entry may not boot.
            _warn(f"{path} embeds the old label {label!r} and was left unchanged.")

    primary = info["squashfs"]
    # archiso and miso compare these against the image at boot when `checksum=y`.
    # A stale one powers the machine off (Garuda sets checksum=y by default).
    for changed_path, changed_file in changed.items():
        for suffix, kind in ((".sha512", "sha512"), (".md5", "md5")):
            sum_path = _sibling(paths, changed_path, suffix)
            if sum_path:
                host = work / Path(sum_path).name
                host.write_text(format_checksum(_hash_file(changed_file, kind), Path(changed_path).name))
                iso_to_host[sum_path] = host
    size_path = _sibling(paths, primary, ".size")
    if size_path:
        # filesystem.size is the unpacked byte size casper shows while copying.
        host = work / Path(size_path).name
        host.write_text(run(["du", "-sx", "-B1", str(root)], capture=True).stdout.split()[0] + "\n")
        iso_to_host[size_path] = host
    # Before md5sum.txt: a deleted signature must not keep its row there, or `md5sum -c` fails.
    deletes = stale_signature_paths(paths, set(iso_to_host) | {primary, "/md5sum.txt"})
    if "/md5sum.txt" in paths:
        old = _read_manifest(iso, "/md5sum.txt")
        updates = {}
        for iso_path, host in iso_to_host.items():
            if Path(host).is_file():
                updates[iso_path] = _hash_file(host, "md5")
        md5_host = work / "md5sum.txt"
        md5_host.write_text(drop_md5_rows(render_md5sum(old, updates), deletes))
        iso_to_host["/md5sum.txt"] = md5_host

    # Don't delete a file we are also mapping.
    deletes = [path for path in deletes if path not in iso_to_host]
    return deletes, iso_to_host


def _sibling(paths, primary, suffix):
    """casper/minimal.standard.live.squashfs -> casper/minimal.standard.live.size."""
    if not primary.endswith((".squashfs", ".sfs", ".erofs")):
        return ""
    stem = primary[: primary.rfind(".")]
    candidate = stem + suffix
    if candidate in paths:
        return candidate
    return ""


def _patch_fat(image, *, old_label, new_label, kernel_args, timeout, hostname=""):
    env = os.environ.copy()
    env["MTOOLS_SKIP_CHECK"] = "1"
    listed = subprocess.run(["mdir", "-i", str(image), "-s", "-b", "::"], capture_output=True, text=True, env=env)
    if listed.returncode != 0:
        raise SystemExit(f"mdir failed to list {image}: {listed.stderr.strip()}")
    changed = False
    with tempfile.TemporaryDirectory() as tmp:
        for line in listed.stdout.splitlines():
            inner = line.strip()
            if not inner or inner.endswith("/"):
                continue
            low = inner.lower()
            if not any(low.endswith(ext) for ext in (".cfg", ".conf", ".txt")):
                continue
            local = Path(tmp) / Path(inner.replace("::", "").lstrip("/")).name
            if local.exists():
                local.unlink()
            got = subprocess.run(["mcopy", "-i", str(image), "-n", inner, str(local)],
                                 capture_output=True, text=True, env=env)
            if got.returncode != 0 or not local.is_file():
                if is_boot_config(inner):
                    raise SystemExit(f"mcopy failed to extract {inner} from {image}: {got.stderr.strip()}")
                continue
            raw = local.read_bytes()
            if b"\x00" in raw[:80]:
                continue
            text = raw.decode("utf-8", "replace")
            updated = patch_boot_text(text, old_label=old_label, new_label=new_label,
                                      kernel_args=kernel_args,
                                      # A README.txt must not get a "set timeout=" line.
                                      timeout=timeout if is_boot_config(inner) else None,
                                      kind=boot_kind(inner, text), hostname=hostname)
            if updated == text:
                continue
            local.write_text(updated)
            put = subprocess.run(["mcopy", "-i", str(image), "-o", str(local), inner],
                                 capture_output=True, text=True, env=env)
            if put.returncode != 0:
                raise SystemExit(f"mcopy failed to update {inner} inside {image}: {put.stderr.strip()}")
            changed = True
    return changed


def _is_fat(data):
    if len(data) < 0x60:
        return False
    return data[0x36:0x3B] in {b"FAT12", b"FAT16"} or data[0x52:0x58] == b"FAT32 " or data[0x36:0x3A] == b"FAT "


def _hash_file(path, kind):
    digest = hashlib.sha512() if kind == "sha512" else hashlib.md5()
    with open(path, "rb") as handle:
        for chunk in iter(lambda: handle.read(1024 * 1024), b""):
            digest.update(chunk)
    return digest.hexdigest()


def _copy_tree(src, dst):
    dst.mkdir(parents=True, exist_ok=True)
    # --remove-destination replaces a file symlink instead of writing through it. cp refuses to
    # copy a folder over a folder symlink. ponytail: so overlay bin/ fails on usr-merged images.
    run(["cp", "-a", "--remove-destination", "--", str(src) + "/.", str(dst) + "/"])


class _Mounts:
    def __init__(self):
        self.points = []

    def add(self, point):
        self.points.append(point)

    def umount_all(self):
        for point in reversed(self.points):
            subprocess.run(["umount", "-l", str(point)], check=False)
        self.points.clear()


def run(cmd, *, ok=(0,), capture=False, env=None):
    result = system.run(cmd, check=False, capture=capture, env=env)
    if result.returncode not in ok:
        raise SystemExit(f"Command failed ({result.returncode}): {shlex.join(map(str, cmd))}")
    return result


def scrub(path):
    path = Path(path)
    if not path.exists():
        return
    # Files created as non-root inside the user namespace are owned by subuids.
    # The calling user cannot unlink those; root inside a fresh user namespace can.
    try:
        subprocess.run(["unshare", "--map-auto", "--map-root-user", "chmod", "-R", "u+w", str(path)],
                       check=False)
        subprocess.run(["unshare", "--map-auto", "--map-root-user", "rm", "-rf", "--", str(path)],
                       check=False)
    except OSError:
        pass
    # Without user namespaces, nothing in here can be owned by a subuid.
    shutil.rmtree(path, ignore_errors=True)
    if path.exists():
        _warn(f"Could not remove {path}. Delete it yourself; it can hold several GB.")


def _warn(message):
    print(f"linuxiso: {message}", file=sys.stderr)
