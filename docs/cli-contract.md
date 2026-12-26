# CLI contract

The window reads this output, and so may other people's scripts. It holds for both versions, Python and Rust. **Change it only with the owner's OK.**

## Commands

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

- Global: `tuxutil --dry-run ...` prints commands instead of running them (handled by `system.run`). Read-only checks (`system.query`) still run, so `tuxutil --dry-run flash list --json` lists the real disks.
- Long jobs print `@progress <0-100> <message>` lines via `system.progress()`.
- `iso download` prints `@saved <path>` for the finished file. The window then fills that path in.

## JSON output

Listing commands print exactly this JSON (extra keys are fine):

```
apps list:     [{"id","name","category","description","installed":bool,"available":bool}]
tweaks list:   [{"id","name","category","description","risk":"low|medium|high","applied":bool|null,"available":bool}]
winiso info:   {"editions":[{"index":int,"name","arch","size_bytes":int,"build"}]}
linuxiso info: {"family","squashfs","label","arch","supported":bool,"notes"}
flash list:    [{"path","id","model","size_bytes":int,"transport","removable":bool,"safe":bool,"reason","mounted":[...]}]
               id = "size:model:serial:diskseq" (":diskseq" left out on kernels without /sys/block/X/diskseq). Pass it as
               --expect-id (the GUI does) so a stick or card swapped onto the same /dev path is refused.
               Don't save it: the kernel's diskseq starts again after a reboot.
               Without it, `flash write` holds on to the disk that was there when it started.
               mounted = every mount point on the disk; a safe disk may still have data mounts, which the GUI warns about and never pre-selects.
iso list:      [{"id","name","kind":"linux|windows","direct":bool,"page","notes"}]
winiso options --json, linuxiso options --json:
               [{"flag":"--name","type":"bool|str|path|list|choice","label","help","default","choices":[...]}]
```

`options --json` describes every `build` option, so the GUI generates its forms from data and new options never need GUI changes.
