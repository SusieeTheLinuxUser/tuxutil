//! Remaster a Linux live ISO, rootless.
//! Port of `tuxutil/linuxiso.py`. The ISO is rebuilt with
//! `xorriso -boot_image any replay`. Root filesystem edits run inside
//! `unshare --map-auto --map-root-user` so ownership from the source image is
//! kept. `unshare -Ur` is not used: it maps a single uid and would flatten
//! every owner to the calling user.

use std::collections::{HashMap, HashSet};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::unix::process::CommandExt;
use std::path::{Component, Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};

use serde_json::{json, Value};

use crate::cli::CliErr;
use crate::system::{self, Output};

const COMPRESSIONS: &[&str] = &["gzip", "xz", "zstd", "lzo"];
/// erofs has no lzo. gzip/xz are the squashfs names; erofs calls them deflate/lzma.
const EROFS_COMP: &[(&str, &str)] = &[("gzip", "deflate"), ("xz", "lzma"), ("zstd", "zstd")];
const SQUASH_MAGIC: &[u8] = b"hsqs";
const EROFS_MAGIC: [u8; 4] = [0xe2, 0xe1, 0xf5, 0xe0];
const EXT4_MAGIC_OFF: usize = 0x438;

/// miso (Manjaro) stacks these above rootfs, topmost first.
const MISO_UPPER_LAYERS: &[&str] = &["livefs", "mhwdfs", "desktopfs"];

const BUILD_TOOLS: &[&str] = &[
    "xorriso",
    "unsquashfs",
    "mksquashfs",
    "unshare",
    "newuidmap",
    "newgidmap",
    "mdir",
    "mcopy",
];

const CHROOT_ENV: &[(&str, &str)] = &[
    (
        "PATH",
        "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
    ),
    ("DEBIAN_FRONTEND", "noninteractive"),
    ("LANG", "C"),
    ("LC_ALL", "C"),
    ("HOME", "/root"),
];

const FIRST_BOOT_UNIT: &str = "\
[Unit]
Description=TuxUtil first boot
ConditionPathExists=!/var/lib/tuxutil-firstboot.stamp
After=local-fs.target
Before=display-manager.service

[Service]
Type=oneshot
ExecStart=/usr/local/sbin/tuxutil-firstboot
ExecStartPost=/bin/sh -c 'mkdir -p /var/lib && touch /var/lib/tuxutil-firstboot.stamp'
RemainAfterExit=yes

[Install]
WantedBy=multi-user.target
";

/// Every `linuxiso build` flag, in the shape `cmd_build` reads.
#[derive(Clone)]
pub struct BuildCli {
    pub iso: String,
    pub output: String,
    pub add_pkg: Vec<String>,
    pub remove_pkg: Vec<String>,
    pub overlay: String,
    pub first_boot: String,
    pub hostname: String,
    pub label: String,
    pub kernel_arg: Vec<String>,
    pub default_timeout: Option<i64>,
    pub compression: String,
}

struct Layout {
    family: String,
    squashfs: String,
    layers: Vec<String>,
    arch: String,
    supported: bool,
    notes: String,
}

struct Info {
    family: String,
    squashfs: String,
    label: String,
    arch: String,
    supported: bool,
    notes: String,
    layers: Vec<String>,
}

struct Repack {
    dir: PathBuf,
    kind: String,
    iso_path: String,
    pseudo: Option<String>,
    compression: String,
    block: Option<String>,
    #[allow(dead_code)]
    image: PathBuf,
}

struct Mounts {
    points: Vec<PathBuf>,
}

/// ISO path -> host file, in the order xorriso should map them.
type HostMap = Vec<(String, PathBuf)>;

impl Mounts {
    fn add(&mut self, point: PathBuf) {
        self.points.push(point);
    }
}

impl Drop for Mounts {
    fn drop(&mut self) {
        for point in self.points.drain(..).rev() {
            umount_lazy(&point);
        }
    }
}

fn die(message: impl Into<String>) -> CliErr {
    CliErr::Msg(message.into())
}

fn io_err(err: std::io::Error) -> CliErr {
    die(err.to_string())
}

fn argv(parts: &[&str]) -> Vec<String> {
    parts.iter().map(|s| (*s).to_string()).collect()
}

fn warn(message: &str) {
    eprintln!("linuxiso: {message}");
}

fn path_str(path: &Path) -> Result<String, CliErr> {
    path.to_str()
        .map(str::to_string)
        .ok_or_else(|| die(format!("path is not valid UTF-8: {path:?}")))
}

fn reexec_status(code: i32, cmd: Vec<String>) -> Result<i32, CliErr> {
    if code == 0 {
        Ok(0)
    } else {
        Err(CliErr::Run(system::RunError::Failed { code, cmd }))
    }
}

/// The namespace job's pid, so a Ctrl+C handler can stop that process group.
static NAMESPACE_PID: AtomicI32 = AtomicI32::new(0);
static NAMESPACE_INTERRUPTED: AtomicBool = AtomicBool::new(false);
static NAMESPACE_SIGNAL: AtomicI32 = AtomicI32::new(0);

extern "C" fn on_namespace_interrupt(sig: i32) {
    NAMESPACE_SIGNAL.store(sig, Ordering::Relaxed);
    NAMESPACE_INTERRUPTED.store(true, Ordering::Relaxed);
    // Negative pid: the job was started in its own process group.
    if let Some(group) = interrupt_target(NAMESPACE_PID.load(Ordering::Relaxed)) {
        unsafe {
            libc::kill(group, libc::SIGKILL);
        }
    }
}

/// Process-group id to signal. `None` when no job is running.
fn interrupt_target(pid: i32) -> Option<i32> {
    if pid > 1 {
        Some(-pid)
    } else {
        None
    }
}

struct JobStatus {
    code: i32,
    interrupted: bool,
}

/// An interrupt exits 128 plus the signal after the job has been reaped.
fn job_status(interrupted: bool, child_code: i32) -> JobStatus {
    if interrupted {
        let sig = NAMESPACE_SIGNAL.load(Ordering::Relaxed);
        JobStatus {
            code: if sig > 0 { 128 + sig } else { 130 },
            interrupted: true,
        }
    } else {
        JobStatus {
            code: child_code,
            interrupted: false,
        }
    }
}

fn arm_namespace_interrupt(pid: i32) -> Option<[libc::sigaction; 3]> {
    NAMESPACE_INTERRUPTED.store(false, Ordering::Relaxed);
    NAMESPACE_SIGNAL.store(0, Ordering::Relaxed);
    NAMESPACE_PID.store(pid, Ordering::Relaxed);
    unsafe {
        let mut action: libc::sigaction = std::mem::zeroed();
        action.sa_sigaction = on_namespace_interrupt as *const () as libc::sighandler_t;
        action.sa_flags = 0;
        libc::sigemptyset(&mut action.sa_mask);
        let mut previous: [libc::sigaction; 3] = std::mem::zeroed();
        // SIGHUP: the terminal was closed. SIGTERM: the GUI used to send this.
        for (slot, sig) in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP]
            .into_iter()
            .enumerate()
        {
            // Stay immune when started that way (nohup, a script's background job).
            if libc::sigaction(sig, std::ptr::null(), &mut previous[slot]) != 0 {
                NAMESPACE_PID.store(0, Ordering::Relaxed);
                return None;
            }
            if previous[slot].sa_sigaction == libc::SIG_IGN {
                continue;
            }
            if libc::sigaction(sig, &action, std::ptr::null_mut()) != 0 {
                NAMESPACE_PID.store(0, Ordering::Relaxed);
                return None;
            }
        }
        Some(previous)
    }
}

fn block_namespace_signals() -> libc::sigset_t {
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, libc::SIGINT);
        libc::sigaddset(&mut set, libc::SIGTERM);
        libc::sigaddset(&mut set, libc::SIGHUP);
        let mut previous: libc::sigset_t = std::mem::zeroed();
        libc::pthread_sigmask(libc::SIG_BLOCK, &set, &mut previous);
        previous
    }
}

fn restore_namespace_signals(previous: libc::sigset_t) {
    unsafe {
        libc::pthread_sigmask(libc::SIG_SETMASK, &previous, std::ptr::null_mut());
    }
}

fn disarm_namespace_interrupt(previous: Option<[libc::sigaction; 3]>) {
    NAMESPACE_PID.store(0, Ordering::Relaxed);
    if let Some(previous) = previous {
        unsafe {
            for (slot, sig) in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP]
                .into_iter()
                .enumerate()
            {
                libc::sigaction(sig, &previous[slot], std::ptr::null_mut());
            }
        }
    }
}

/// Run the unshare job in its own process group and wait for it.
/// Ctrl+C stops that group, then the caller removes the scratch directory.
fn run_namespace(cmd: &[String], extra_env: &[(&str, &str)]) -> Result<JobStatus, CliErr> {
    let line = format!("$ {}", system::shell_join(cmd));
    crate::outln!("{line}");
    let _ = std::io::stdout().flush();
    if system::dry_run() {
        return Ok(job_status(false, 0));
    }
    let mut command = Command::new(&cmd[0]);
    // Not the terminal's stdin: this is a background group, so apt in the image would be
    // stopped as soon as it touches the terminal, and the build would hang. Nothing in a
    // build asks a question, and from the GUI there is no stdin either.
    command
        .args(&cmd[1..])
        .process_group(0)
        .stdin(std::process::Stdio::null());
    for (key, value) in extra_env {
        command.env(key, value);
    }
    // Hold cancel signals until the child pid is armed, then let the child
    // start with the previous mask so Cancel can still stop it.
    let previous_mask = block_namespace_signals();
    system::reset_sigmask(&mut command);
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            restore_namespace_signals(previous_mask);
            return Err(CliErr::Run(system::RunError::NotFound(cmd[0].clone())));
        }
        Err(_) => {
            restore_namespace_signals(previous_mask);
            return Err(CliErr::Run(system::RunError::Failed {
                code: 1,
                cmd: cmd.to_vec(),
            }));
        }
    };
    let armed = arm_namespace_interrupt(child.id() as i32);
    restore_namespace_signals(previous_mask);
    let status = child.wait();
    disarm_namespace_interrupt(armed);
    let interrupted = NAMESPACE_INTERRUPTED.swap(false, Ordering::Relaxed);
    let code = match status {
        Ok(status) => status.code().unwrap_or(1),
        Err(_) => 1,
    };
    Ok(job_status(interrupted, code))
}

fn absolute_dir(path: &Path) -> PathBuf {
    if let Ok(canon) = std::fs::canonicalize(path) {
        return canon;
    }
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("/"))
            .join(path)
    }
}

fn parent_dir(path: &Path) -> &Path {
    match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    }
}

/// `--flag=value` form: a value starting with "-" still parses in the inner run.
/// The ISO path comes after `--`, so `linuxiso build -o out -- -in.iso` stays positional.
pub fn build_inner_argv(args: &BuildCli) -> Vec<String> {
    let mut cmd = vec![
        "linuxiso".into(),
        "build".into(),
        format!("--output={}", args.output),
    ];
    for pkg in &args.add_pkg {
        cmd.push(format!("--add-pkg={pkg}"));
    }
    for pkg in &args.remove_pkg {
        cmd.push(format!("--remove-pkg={pkg}"));
    }
    for (flag, value) in [
        ("--overlay", &args.overlay),
        ("--first-boot", &args.first_boot),
        ("--hostname", &args.hostname),
        ("--label", &args.label),
    ] {
        if !value.is_empty() {
            cmd.push(format!("{flag}={value}"));
        }
    }
    for arg in &args.kernel_arg {
        cmd.push(format!("--kernel-arg={arg}"));
    }
    if let Some(timeout) = args.default_timeout {
        cmd.push(format!("--default-timeout={timeout}"));
    }
    if !args.compression.is_empty() {
        cmd.push(format!("--compression={}", args.compression));
    }
    cmd.push("--".into());
    cmd.push(args.iso.clone());
    cmd
}

pub fn option_table() -> Vec<Value> {
    vec![
        spec(
            "--add-pkg",
            "list",
            "Add packages",
            "Packages to install with the live system's own package manager. Repeat the flag.",
            json!([]),
            json!([]),
        ),
        spec(
            "--remove-pkg",
            "list",
            "Remove packages",
            "Packages to remove with the live system's own package manager. Repeat the flag.",
            json!([]),
            json!([]),
        ),
        spec(
            "--overlay",
            "path",
            "Root overlay",
            "Directory copied onto the live root filesystem.",
            json!(""),
            json!([]),
        ),
        spec(
            "--first-boot",
            "path",
            "First-boot script",
            "Script run once on the live system's first boot, via a systemd oneshot and a stamp file.",
            json!(""),
            json!([]),
        ),
        spec(
            "--hostname",
            "str",
            "Hostname",
            "Hostname written to /etc/hostname.",
            json!(""),
            json!([]),
        ),
        spec(
            "--label",
            "str",
            "Volume label",
            "ISO volume label. Also rewritten in boot entries that name the old label (32 bytes max; letters, digits, _ . - only).",
            json!(""),
            json!([]),
        ),
        spec(
            "--kernel-arg",
            "list",
            "Kernel argument",
            "Added to every boot entry. Repeat the flag.",
            json!([]),
            json!([]),
        ),
        spec(
            "--default-timeout",
            "str",
            "Boot menu timeout",
            "Boot menu timeout in seconds (syslinux stores tenths). Empty keeps the source value.",
            json!(""),
            json!([]),
        ),
        spec(
            "--compression",
            "choice",
            "Compression",
            "Compression for the repacked root image. Empty keeps the source algorithm.",
            json!(""),
            json!(COMPRESSIONS),
        ),
    ]
}

fn spec(flag: &str, kind: &str, label: &str, help: &str, default: Value, choices: Value) -> Value {
    json!({
        "flag": flag,
        "type": kind,
        "label": label,
        "help": help,
        "default": default,
        "choices": choices,
    })
}

/// Python `json.dumps` spacing (`", "` / `": "`), key order preserved.
fn dumps(value: &Value) -> String {
    match value {
        Value::Null => "null".into(),
        Value::Bool(true) => "true".into(),
        Value::Bool(false) => "false".into(),
        Value::Number(n) => n.to_string(),
        Value::String(s) => serde_json::to_string(s).unwrap_or_else(|_| "\"\"".into()),
        Value::Array(items) => {
            let inner = items.iter().map(dumps).collect::<Vec<_>>().join(", ");
            format!("[{inner}]")
        }
        Value::Object(map) => {
            let inner = map
                .iter()
                .map(|(k, v)| {
                    format!(
                        "{}: {}",
                        serde_json::to_string(k).unwrap_or_default(),
                        dumps(v)
                    )
                })
                .collect::<Vec<_>>()
                .join(", ");
            format!("{{{inner}}}")
        }
    }
}

pub fn cmd_options(as_json: bool) -> Result<i32, CliErr> {
    let specs = option_table();
    if as_json {
        crate::outln!("{}", dumps(&Value::Array(specs)));
        return Ok(0);
    }
    for spec in &specs {
        let choices = spec["choices"].as_array();
        let extra = match choices {
            Some(items) if !items.is_empty() => {
                let parts: Vec<&str> = items.iter().filter_map(|c| c.as_str()).collect();
                format!(" ({})", parts.join(", "))
            }
            _ => String::new(),
        };
        crate::outln!(
            "{}: {}{}",
            spec["flag"].as_str().unwrap_or(""),
            spec["help"].as_str().unwrap_or(""),
            extra
        );
    }
    Ok(0)
}

pub fn cmd_info(iso: &str, as_json: bool) -> Result<i32, CliErr> {
    let path = Path::new(iso);
    if !path.is_file() {
        return Err(die(format!("ISO not found: {iso}")));
    }
    system::require_tools(&["xorriso"]).map_err(die)?;
    let paths = list_iso_files(path)?;
    let label = volume_label(path)?;
    let info = describe(
        &paths,
        &label,
        &maybe_text(path, &paths, "/.disk/info")?,
        &maybe_text(path, &paths, "/.treeinfo")?,
        &boot_blob(path, &paths)?,
        &primary_kind(path, &paths)?,
    );
    if as_json {
        crate::outln!("{}", dumps(&info_json(&info)));
        return Ok(0);
    }
    crate::outln!("family: {}", info.family);
    crate::outln!("squashfs: {}", info.squashfs);
    crate::outln!("label: {}", info.label);
    crate::outln!("arch: {}", info.arch);
    crate::outln!(
        "supported: {}",
        if info.supported { "true" } else { "false" }
    );
    crate::outln!("notes: {}", info.notes);
    Ok(0)
}

fn info_json(info: &Info) -> Value {
    json!({
        "family": info.family,
        "squashfs": info.squashfs,
        "label": info.label,
        "arch": info.arch,
        "supported": info.supported,
        "notes": info.notes,
        "layers": info.layers,
    })
}

pub fn cmd_build(args: &BuildCli) -> Result<i32, CliErr> {
    validate_build(args)?;
    system::require_tools(BUILD_TOOLS).map_err(die)?;
    let out = Path::new(&args.output);
    // Host tools such as `du` treat an operand that starts with "-" as an option.
    // An absolute scratch parent cannot, even when the output directory is `-work`.
    // A link as output is followed: the build writes next to the file it points at.
    let parent = absolute_dir(parent_dir(&resolve_out(out)));
    let iso_size = std::fs::metadata(&args.iso).map_err(io_err)?.len();
    let free = free_bytes(&parent)?;
    let need = bytes_needed(iso_size);
    if let Some(err) = space_error(free, need) {
        return Err(die(format!("{err} ({})", parent.display())));
    }

    if std::env::var("TUXUTIL_LINUXISO_INNER").ok().as_deref() != Some("1") {
        // Next to the output, the one place the user has said has room. A new folder
        // each time, so nothing already there can be deleted by the cleanup below.
        let scratch = make_scratch(
            &parent,
            &format!(
                "{}.work-",
                out.file_name().and_then(|s| s.to_str()).unwrap_or("out")
            ),
        )?;
        let outcome = (|| {
            require_linux_drive(&scratch)?;
            let scratch_s = path_str(&scratch)?;
            let mut cmd = unshare_prefix();
            cmd.extend(system::self_cmd().map_err(die)?);
            if system::dry_run() {
                cmd.push("--dry-run".into());
            }
            cmd.extend(build_inner_argv(args));
            // The child is this binary under unshare, in its own process group.
            // Its exit status is the build's status (127 for a missing tool).
            // Ctrl+C stops that group before the scratch directory is removed.
            let status = run_namespace(
                &cmd,
                &[
                    ("TUXUTIL_LINUXISO_INNER", "1"),
                    ("TUXUTIL_LINUXISO_SCRATCH", &scratch_s),
                ],
            )?;
            Ok((status, cmd))
        })();
        if std::env::var("TUXUTIL_LINUXISO_KEEP").ok().as_deref() != Some("1") {
            // The worker is gone. A second Ctrl+C or closing the window after
            // Cancel must not interrupt cleanup. This CLI exits right after it.
            for sig in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
                unsafe { libc::signal(sig, libc::SIG_IGN) };
            }
            scrub(&scratch);
        }
        return match outcome {
            Ok((status, _)) if status.interrupted => {
                eprintln!("Interrupted.");
                Ok(status.code)
            }
            Ok((status, cmd)) => reexec_status(status.code, cmd),
            Err(err) => Err(err),
        };
    }
    if system::dry_run() {
        return Ok(0);
    }
    let scratch = std::env::var("TUXUTIL_LINUXISO_SCRATCH")
        .map_err(|_| die("TUXUTIL_LINUXISO_SCRATCH is not set"))?;
    inner_build(args, Path::new(&scratch))?;
    Ok(0)
}

fn validate_build(args: &BuildCli) -> Result<(), CliErr> {
    let iso = Path::new(&args.iso);
    if !iso.is_file() {
        return Err(die(format!("ISO not found: {}", args.iso)));
    }
    let parent = parent_dir(Path::new(&args.output));
    if !parent.is_dir() {
        return Err(die(format!(
            "Output directory does not exist: {}",
            parent.display()
        )));
    }
    if same_path(iso, Path::new(&args.output)) {
        return Err(die(format!(
            "Refusing to overwrite the input ISO ({}).",
            args.iso
        )));
    }
    if !args.label.is_empty() && args.label.len() > 32 {
        return Err(die(
            "Volume label must be at most 32 bytes (ISO 9660).".to_string()
        ));
    }
    if !args.hostname.is_empty() && !hostname_ok(&args.hostname) {
        return Err(die(
            "Hostname must be a single DNS label (letters, digits, hyphen).".to_string(),
        ));
    }
    let mut checked = vec![args.label.as_str()];
    checked.extend(args.kernel_arg.iter().map(String::as_str));
    for value in checked {
        if has_control(value) {
            return Err(die(format!(
                "--label and --kernel-arg must not contain control characters: {}",
                py_repr(value)
            )));
        }
    }
    // The label lands on kernel lines (archisolabel=, CDLABEL=) and in grub.cfg,
    // where a space splits it and ; or & breaks the script: the stick would not boot.
    if !args
        .label
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "_.-".contains(c))
    {
        return Err(die(
            "Volume label may only use letters, digits, _ . and - (no spaces).".to_string(),
        ));
    }
    if let Some(timeout) = args.default_timeout {
        if timeout < 0 {
            return Err(die(
                "--default-timeout must be zero or a positive number of seconds.".to_string(),
            ));
        }
    }
    if !args.compression.is_empty() && !COMPRESSIONS.contains(&args.compression.as_str()) {
        return Err(die(format!(
            "--compression must be one of: {}.",
            COMPRESSIONS.join(", ")
        )));
    }
    if !args.overlay.is_empty() && !Path::new(&args.overlay).is_dir() {
        return Err(die(format!(
            "Overlay directory not found: {}",
            args.overlay
        )));
    }
    if !args.first_boot.is_empty() && !Path::new(&args.first_boot).is_file() {
        return Err(die(format!(
            "First-boot script not found: {}",
            args.first_boot
        )));
    }
    Ok(())
}

fn hostname_ok(name: &str) -> bool {
    let b = name.as_bytes();
    if b.is_empty() || b.len() > 63 || !b[0].is_ascii_alphanumeric() {
        return false;
    }
    if b.len() == 1 {
        return true;
    }
    b.last().is_some_and(|c| c.is_ascii_alphanumeric())
        && b[1..b.len() - 1]
            .iter()
            .all(|c| c.is_ascii_alphanumeric() || *c == b'-')
}

fn has_control(value: &str) -> bool {
    value.chars().any(|c| (c as u32) < 32 || c == '\u{7f}')
}

fn py_repr(value: &str) -> String {
    let mut out = String::from("'");
    for c in value.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\'' => out.push_str("\\'"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 32 || c == '\u{7f}' => out.push_str(&format!("\\x{:02x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('\'');
    out
}

fn free_bytes(path: &Path) -> Result<u64, CliErr> {
    // Tests set this so a dry-run plan does not depend on how full the temp filesystem is.
    if let Ok(raw) = std::env::var("TUXUTIL_LINUXISO_FREE_BYTES") {
        return raw.trim().parse::<u64>().map_err(|_| {
            die(format!(
                "TUXUTIL_LINUXISO_FREE_BYTES must be a non-negative integer, not {raw:?}"
            ))
        });
    }
    let text = path_str(path)?;
    let c = std::ffi::CString::new(text).map_err(|_| die("path contains a NUL"))?;
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::statvfs(c.as_ptr(), &mut st) };
    if rc != 0 {
        return Err(die(format!(
            "cannot check free space on {}: {}",
            path.display(),
            std::io::Error::last_os_error()
        )));
    }
    Ok((st.f_bavail as u64).saturating_mul(st.f_frsize as u64))
}

fn bytes_needed(iso_size: u64) -> u64 {
    iso_size
        .saturating_mul(6)
        .saturating_add(2 * 1024 * 1024 * 1024)
}

fn space_error(free: u64, need: u64) -> Option<String> {
    if free < need {
        Some(format!(
            "Not enough disk space: need {need} bytes, have {free}."
        ))
    } else {
        None
    }
}

fn same_path(a: &Path, b: &Path) -> bool {
    fn norm(path: &Path) -> PathBuf {
        if let Ok(canon) = std::fs::canonicalize(path) {
            return canon;
        }
        if path.is_absolute() {
            path.to_path_buf()
        } else {
            std::env::current_dir()
                .unwrap_or_else(|_| PathBuf::from("."))
                .join(path)
        }
    }
    norm(a) == norm(b)
}

fn make_scratch(parent: &Path, prefix: &str) -> Result<PathBuf, CliErr> {
    use std::os::unix::fs::DirBuilderExt;
    for n in 0..100 {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = parent.join(format!(
            "{prefix}{}-{n}",
            std::process::id() as u128 + nanos
        ));
        match std::fs::DirBuilder::new().mode(0o700).create(&dir) {
            Ok(()) => return Ok(dir),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(io_err(err)),
        }
    }
    Err(die("could not create a work directory".to_string()))
}

/// unsquashfs goes on when the drive drops links (exFAT, FAT) or permissions (NTFS with
/// ntfs-3g), and the finished ISO would not boot or have a broken sudo.
fn require_linux_drive(dir: &Path) -> Result<(), CliErr> {
    use std::os::unix::fs::PermissionsExt;
    let file = dir.join("mode-test");
    let kept = std::os::unix::fs::symlink("x", dir.join("link-test"))
        .and_then(|()| std::fs::write(&file, ""))
        .is_ok()
        // Two modes: a mount option can give every file one of them.
        && [0o600, 0o755].into_iter().all(|mode| {
            std::fs::set_permissions(&file, PermissionsExt::from_mode(mode))
                .and_then(|()| std::fs::metadata(&file))
                .is_ok_and(|md| md.permissions().mode() & 0o777 == mode)
        });
    if kept {
        return Ok(());
    }
    Err(die(
        "Cannot build on this drive: it does not keep Linux links and permissions, so the ISO would not work. Save it on a Linux drive, not on exFAT, FAT or NTFS.",
    ))
}

/// Remove a work directory. A dry-run scratch is owned by the calling user, so
/// a plain delete is enough and does not start a user namespace.
/// ponytail: `unshare` runs only when that delete leaves the directory behind
/// (subuid owners). Python always calls unshare first; the directory still ends
/// up gone, and a dry-run test never enters a namespace.
fn scrub(path: &Path) {
    if !path.exists() {
        return;
    }
    let _ = std::fs::remove_dir_all(path);
    if !path.exists() {
        return;
    }
    let Ok(text) = path_str(path) else {
        return;
    };
    best_effort(&[
        "unshare",
        "--map-auto",
        "--map-root-user",
        "chmod",
        "-R",
        "u+w",
        &text,
    ]);
    best_effort(&[
        "unshare",
        "--map-auto",
        "--map-root-user",
        "rm",
        "-rf",
        "--",
        &text,
    ]);
    let _ = std::fs::remove_dir_all(path);
    if path.exists() {
        warn(&format!(
            "Could not remove {}. Delete it yourself; it can hold several GB.",
            path.display()
        ));
    }
}

fn best_effort(cmd: &[&str]) {
    let _ = Command::new(cmd[0]).args(&cmd[1..]).status();
}

fn linux_run(
    cmd: &[String],
    ok: &[i32],
    capture: bool,
    extra_env: &[(&str, &str)],
) -> Result<Output, CliErr> {
    match system::run_opts(cmd, false, capture, None, extra_env) {
        Ok(out) if ok.contains(&out.code) => Ok(out),
        Ok(out) => Err(die(format!(
            "Command failed ({}): {}",
            out.code,
            system::shell_join(cmd)
        ))),
        Err(system::RunError::NotFound(name)) => Err(CliErr::Run(system::RunError::NotFound(name))),
        Err(system::RunError::Failed { code, cmd }) => Err(die(format!(
            "Command failed ({code}): {}",
            system::shell_join(&cmd)
        ))),
    }
}

/// Always executes. No `$` echo: these are the probes Python runs with
/// `subprocess.run`, including under `--dry-run`.
fn probe(cmd: &[String], extra_env: &[(&str, &str)]) -> Result<Output, CliErr> {
    let mut command = Command::new(&cmd[0]);
    command
        .args(&cmd[1..])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    for (key, value) in extra_env {
        command.env(key, value);
    }
    match command.output() {
        Ok(out) => Ok(Output {
            code: out.status.code().unwrap_or(1),
            stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        }),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            Err(CliErr::Run(system::RunError::NotFound(cmd[0].clone())))
        }
        Err(_) => Err(CliErr::Run(system::RunError::Failed {
            code: 1,
            cmd: cmd.to_vec(),
        })),
    }
}

fn unshare_prefix() -> Vec<String> {
    // --map-auto uses /etc/subuid so non-root owners survive. No --net: package
    // managers need the host network stack.
    argv(&[
        "unshare",
        "--map-auto",
        "--map-root-user",
        "--mount",
        "--propagation",
        "private",
        "--fork",
        "--pid",
        "--mount-proc",
    ])
}

fn xorriso_rebuild_cmd(
    src: &str,
    dst: &str,
    label: &str,
    deletes: &[&str],
    maps: &[(&str, &str)],
    partitions: &[(u64, &str, &str)],
) -> Vec<String> {
    let mut cmd = argv(&["xorriso", "-indev", src, "-outdev", dst, "-overwrite", "on"]);
    if !label.is_empty() {
        cmd.extend(argv(&["-volid", label]));
    }
    for path in deletes {
        cmd.extend(argv(&["-rm", path, "--"]));
    }
    for (host, iso_path) in maps {
        cmd.extend(argv(&["-map", host, iso_path]));
    }
    cmd.extend(argv(&["-boot_image", "any", "replay"]));
    for (number, kind, host) in partitions {
        cmd.extend(argv(&[
            "-append_partition",
            &number.to_string(),
            kind,
            host,
        ]));
    }
    cmd
}

fn mksquashfs_cmd(
    src: &str,
    dst: &str,
    compression: &str,
    pseudo_file: Option<&str>,
    block: Option<&str>,
) -> Vec<String> {
    let mut cmd = argv(&[
        "mksquashfs",
        src,
        dst,
        "-comp",
        compression,
        "-noappend",
        "-no-progress",
        "-processors",
        "4",
    ]);
    if let Some(block) = block {
        cmd.extend(argv(&["-b", block]));
    }
    if let Some(pseudo_file) = pseudo_file {
        cmd.extend(argv(&["-pf", pseudo_file]));
    }
    cmd
}

fn mkfs_erofs_cmd(src: &str, dst: &str, algorithm: &str) -> Vec<String> {
    // -C 1 MiB matches how distros build these. The default 4 KiB grows the ISO by a quarter.
    argv(&[
        "mkfs.erofs",
        "-z",
        algorithm,
        "-C1048576",
        "--workers=4",
        "--preserve-mtime",
        dst,
        src,
    ])
}

fn copy_tree_argv(src: &str, dst: &str) -> Vec<String> {
    argv(&[
        "cp",
        "-a",
        "--remove-destination",
        "--",
        &format!("{src}/."),
        &format!("{dst}/"),
    ])
}

// --- detection --------------------------------------------------------------

fn norm_path(path: &str) -> String {
    let path = path.trim().trim_matches('\'').trim_matches('"');
    if path.starts_with('/') {
        path.to_string()
    } else {
        format!("/{path}")
    }
}

fn detect_layout(paths: &[String]) -> Layout {
    let files: Vec<String> = paths.iter().map(|p| norm_path(p)).collect();
    let have: HashSet<&str> = files.iter().map(String::as_str).collect();
    let arch = guess_arch(&files);
    if files.iter().any(|p| {
        let low = p.to_lowercase();
        low.ends_with("/sources/install.wim") || low.ends_with("/sources/install.esd")
    }) {
        return layout(
            "unknown",
            "",
            vec![],
            &arch,
            false,
            "Windows image, not a Linux live ISO.",
        );
    }
    if let Some(nix) = files.iter().find(|p| p.ends_with("nix-store.squashfs")) {
        return layout(
            "nixos",
            nix,
            vec![],
            &arch,
            false,
            "NixOS stores the system in a Nix store squashfs, which is not a mutable live root.",
        );
    }
    let mut arch_roots = Vec::new();
    for p in &files {
        if let Some(rest) = p.strip_prefix("/arch/") {
            if let Some((name, file)) = rest.split_once('/') {
                if !name.is_empty()
                    && !file.contains('/')
                    && (file == "airootfs.sfs" || file == "airootfs.erofs")
                {
                    let pri = if name == "x86_64" || name == "amd64" {
                        0
                    } else {
                        1
                    };
                    arch_roots.push((pri, p.clone()));
                }
            }
        }
    }
    if !arch_roots.is_empty() {
        arch_roots.sort();
        let primary = arch_roots[0].1.clone();
        return layout("arch", &primary, vec![primary.clone()], &arch, true, "");
    }
    if have.contains("/casper/filesystem.squashfs") {
        return layout(
            "ubuntu",
            "/casper/filesystem.squashfs",
            vec!["/casper/filesystem.squashfs".into()],
            &arch,
            true,
            "",
        );
    }
    let layers = casper_layers(&files);
    if !layers.is_empty() {
        let names: Vec<&str> = layers
            .iter()
            .map(|p| p.rsplit('/').next().unwrap_or(p))
            .collect();
        let note = format!(
            "Layered casper image. The live session stacks {}. Changes are written into the top layer.",
            names.join(", ")
        );
        let top = layers[layers.len() - 1].clone();
        return layout("ubuntu", &top, layers, &arch, true, &note);
    }
    let mut casper_single: Vec<&str> = files
        .iter()
        .map(String::as_str)
        .filter(|p| p.ends_with("/filesystem.squashfs") && p.to_lowercase().contains("casper"))
        .collect();
    casper_single.sort_unstable();
    if let Some(path) = casper_single.first() {
        return layout("ubuntu", path, vec![(*path).to_string()], &arch, true, "");
    }
    if have.contains("/live/filesystem.squashfs") {
        return layout(
            "debian",
            "/live/filesystem.squashfs",
            vec!["/live/filesystem.squashfs".into()],
            &arch,
            true,
            "",
        );
    }
    if have.contains("/live/filesystem.erofs") {
        return layout(
            "unknown",
            "/live/filesystem.erofs",
            vec![],
            &arch,
            false,
            "erofs image at live/filesystem.erofs is not a supported layout (supported: casper, debian-live squashfs, archiso, Fedora LiveOS).",
        );
    }
    if have.contains("/LiveOS/squashfs.img") {
        return layout(
            "fedora",
            "/LiveOS/squashfs.img",
            vec!["/LiveOS/squashfs.img".into()],
            &arch,
            true,
            "",
        );
    }
    if have.contains("/LiveOS/rootfs.squashfs") {
        return layout(
            "fedora",
            "/LiveOS/rootfs.squashfs",
            vec!["/LiveOS/rootfs.squashfs".into()],
            &arch,
            true,
            "Dracut live squashfs at LiveOS/rootfs.squashfs.",
        );
    }
    let mut stacked: Vec<&str> = files
        .iter()
        .map(String::as_str)
        .filter(|p| p.ends_with("/rootfs.sfs"))
        .collect();
    stacked.sort_unstable();
    if let Some(path) = stacked.first() {
        return layout(
            "arch",
            path,
            vec![(*path).to_string()],
            &arch,
            true,
            "Stacked arch-style live image. Changes apply to rootfs.sfs; upper layers such as desktopfs.sfs can hide paths they also ship.",
        );
    }
    layout(
        "unknown",
        "",
        vec![],
        &arch,
        false,
        "No supported live root filesystem found.",
    )
}

fn layout(
    family: &str,
    squashfs: &str,
    layers: Vec<String>,
    arch: &str,
    supported: bool,
    notes: &str,
) -> Layout {
    Layout {
        family: family.into(),
        squashfs: squashfs.into(),
        layers,
        arch: arch.into(),
        supported,
        notes: notes.into(),
    }
}

fn describe(
    paths: &[String],
    label: &str,
    disk_info: &str,
    treeinfo: &str,
    boot_text: &str,
    image_kind: &str,
) -> Info {
    let found = detect_layout(paths);
    let mut notes: Vec<String> = if found.notes.is_empty() {
        Vec::new()
    } else {
        vec![found.notes.clone()]
    };
    let mut supported = found.supported;
    let mut family = found.family.clone();
    if !found.squashfs.is_empty() {
        if image_kind == "erofs" {
            notes.push("Live root image is erofs.".into());
        } else if image_kind == "ext4" {
            supported = false;
            notes.push("Live root is an ext4 image. This host has no rootless ext4 writer.".into());
        } else if image_kind == "nested" {
            supported = false;
            notes.push(
                "Live root is an ext4 LiveOS/rootfs.img nested in the squashfs (older Fedora), which isn't supported."
                    .into(),
            );
        } else if image_kind == "unknown" {
            supported = false;
            notes.push("Live root image format is not recognized.".into());
        } else if image_kind == "unchecked" {
            supported = false;
            notes.push(
                "Couldn't list the squashfs with unsquashfs to check for a nested LiveOS/rootfs.img. Check that squashfs-tools is installed and the ISO is readable."
                    .into(),
            );
        }
        if family == "fedora" && immutable_text(boot_text) {
            supported = false;
            notes.push(
                "Immutable ostree image (Bazzite, Silverblue, and similar). Not a writable live root."
                    .into(),
            );
        }
        if family == "debian" && !boot_text.is_empty() && !boot_text.contains("boot=live") {
            supported = false;
            notes.push(
                "Boots the Debian installer, not a live system, so changes to the live root would not take effect."
                    .into(),
            );
        }
        if label.to_uppercase().starts_with("TAILS") || boot_text.to_lowercase().contains("tails") {
            notes.push(
                "Tails verifies the live filesystem and may refuse to boot a modified image."
                    .into(),
            );
        }
    } else {
        let disk: Vec<&str> = disk_info.trim().lines().filter(|l| !l.is_empty()).collect();
        let (tree_family, tree_name) = treeinfo_names(treeinfo);
        if !disk.is_empty() && tree_name.is_empty() {
            family = "debian".into();
            supported = false;
            notes.push(format!(
                "{} Installer image; no live root filesystem.",
                disk[0]
            ));
        } else if !tree_name.is_empty() {
            family = if tree_family.is_empty() {
                "unknown".into()
            } else {
                tree_family
            };
            supported = false;
            notes.push(format!(
                "{tree_name} installer image; no live root filesystem."
            ));
        } else if !notes.join(" ").contains("No supported") {
            notes.push("Not a Linux live ISO.".into());
        }
    }
    Info {
        family,
        squashfs: found.squashfs,
        label: label.into(),
        arch: found.arch,
        supported,
        notes: notes
            .iter()
            .map(|n| n.trim())
            .filter(|n| !n.is_empty())
            .collect::<Vec<_>>()
            .join(" "),
        layers: found.layers,
    }
}

fn casper_layers(paths: &[String]) -> Vec<String> {
    let mut names: HashMap<String, String> = HashMap::new();
    for p in paths {
        if p.starts_with("/casper/") && p.ends_with(".squashfs") {
            let name = p.rsplit('/').next().unwrap_or(p).to_string();
            names.insert(name, p.clone());
        }
    }
    for top in [
        "minimal.standard.live.squashfs",
        "minimal.standard.squashfs",
        "minimal.live.squashfs",
        "minimal.squashfs",
    ] {
        if !names.contains_key(top) {
            continue;
        }
        let stem = top.strip_suffix(".squashfs").unwrap_or(top);
        let parts: Vec<&str> = stem.split('.').collect();
        let mut layers = Vec::new();
        let mut ok = true;
        for i in 1..=parts.len() {
            let name = format!("{}.squashfs", parts[..i].join("."));
            match names.get(&name) {
                Some(path) => layers.push(path.clone()),
                None => {
                    ok = false;
                    break;
                }
            }
        }
        if ok && !layers.is_empty() {
            return layers;
        }
    }
    Vec::new()
}

fn guess_arch(paths: &[String]) -> String {
    let blob = paths.join(" ").to_lowercase();
    for (token, name) in [
        ("x86_64", "x86_64"),
        ("amd64", "x86_64"),
        ("aarch64", "aarch64"),
        ("arm64", "aarch64"),
        ("i686", "i386"),
        ("i386", "i386"),
    ] {
        if blob.contains(token) {
            return name.into();
        }
    }
    if blob.contains("bootx64.efi") {
        return "x86_64".into();
    }
    if blob.contains("bootaa64.efi") {
        return "aarch64".into();
    }
    "unknown".into()
}

fn sniff_image(head: &[u8]) -> &'static str {
    if head.is_empty() {
        return "unknown";
    }
    if head.len() >= 4 && &head[..4] == SQUASH_MAGIC {
        return "squashfs";
    }
    if head.len() >= 1028 && head[1024..1028] == EROFS_MAGIC {
        return "erofs";
    }
    if head.len() >= EXT4_MAGIC_OFF + 2 && head[EXT4_MAGIC_OFF..EXT4_MAGIC_OFF + 2] == [0x53, 0xef]
    {
        return "ext4";
    }
    "unknown"
}

fn immutable_text(text: &str) -> bool {
    let low = text.to_lowercase();
    ["ostree=", "bazzite", "silverblue", "kinoite"]
        .iter()
        .any(|token| low.contains(token))
}

fn treeinfo_names(text: &str) -> (String, String) {
    let mut family = String::new();
    let mut name = String::new();
    for line in text.lines() {
        let Some((key, val)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim();
        let val = val.trim();
        if key == "family" && family.is_empty() {
            family = family_token(val);
            if name.is_empty() {
                name = val.to_string();
            }
        }
        if key == "name" && name.is_empty() {
            name = val.to_string();
        }
    }
    (family, name)
}

fn family_token(val: &str) -> String {
    let low = val.to_lowercase();
    for (token, family) in [
        ("opensuse", "suse"),
        ("suse", "suse"),
        ("fedora", "fedora"),
        ("debian", "debian"),
        ("ubuntu", "ubuntu"),
        ("arch", "arch"),
    ] {
        if low.contains(token) {
            return family.into();
        }
    }
    String::new()
}

// --- boot text and metadata -------------------------------------------------

fn boot_kind(path: &str) -> &'static str {
    let low = path.to_lowercase();
    if low.ends_with("/loader.conf") {
        return "loader";
    }
    if low.contains("/loader/entries/") {
        return "systemd-boot";
    }
    if low.contains("/syslinux/") || low.contains("/isolinux/") {
        return "syslinux";
    }
    "grub"
}

fn is_boot_config(path: &str) -> bool {
    let low = path.to_lowercase();
    let name = low.rsplit('/').next().unwrap_or(&low);
    if ["/i386-pc/", "/x86_64-efi/", "/i386-efi/", "/arm64-efi/"]
        .iter()
        .any(|part| low.contains(part))
    {
        return name == "grub.cfg";
    }
    if low.contains("/loader/entries/") && name.ends_with(".conf") {
        return true;
    }
    const NAMES: &[&str] = &[
        "grub.cfg",
        "loopback.cfg",
        "isolinux.cfg",
        "syslinux.cfg",
        "txt.cfg",
        "menu.cfg",
        "loader.conf",
        "grub.conf",
        "kernels.cfg",
        "variable.cfg",
    ];
    if NAMES.contains(&name) {
        return true;
    }
    if (low.contains("/syslinux/") || low.contains("/isolinux/")) && name.ends_with(".cfg") {
        return true;
    }
    name.ends_with("grub.cfg")
}

fn is_label_carrier(path: &str) -> bool {
    let low = path.to_lowercase();
    let base = low.rsplit('/').next().unwrap_or(&low);
    if base.starts_with("vmlinuz")
        || base.starts_with("initr")
        || base.ends_with(".sfs")
        || base.ends_with(".squashfs")
        || base.ends_with(".erofs")
        || base.ends_with(".ko")
        || base.ends_with(".mod")
    {
        return false;
    }
    if base.contains("squashfs") {
        return false;
    }
    if is_boot_config(path) {
        return true;
    }
    (low.ends_with(".efi") || low.ends_with(".img"))
        && (low.contains("/efi/")
            || low.contains("/boot/")
            || base == "efi.img"
            || base == "eltorito.img")
}

struct BootEdit<'a> {
    old_label: &'a str,
    new_label: &'a str,
    kernel_args: &'a [String],
    timeout: Option<i64>,
    kind: &'a str,
    hostname: &'a str,
}

fn patch_boot_text(text: &str, edit: &BootEdit<'_>) -> String {
    let mut text = text.to_string();
    if !edit.old_label.is_empty()
        && !edit.new_label.is_empty()
        && edit.old_label != edit.new_label
        && text.contains(edit.old_label)
    {
        text = replace_volume_label(&text, edit.old_label, edit.new_label, edit.kind);
    }
    // Our changes invalidate the media checksum, and on Fedora the default entry
    // halts the boot when that check fails.
    text = strip_live_check(&text);
    if !edit.hostname.is_empty() {
        // casper's hostname= beats /etc/hostname.
        text = replace_hostname_param(&text, edit.hostname);
    }
    if !edit.kernel_args.is_empty() {
        text = add_kernel_args(&text, edit.kernel_args, edit.kind);
    }
    if let Some(seconds) = edit.timeout {
        if matches!(edit.kind, "grub" | "syslinux" | "loader") {
            text = set_timeout(&text, seconds, edit.kind);
        }
    }
    text
}

/// Serialize a value in its boot-config quoting context. GRUB expands `$`
/// inside and outside double quotes, so for grub a label's dollar signs are
/// backslash-escaped; the other boot kinds treat `$` literally.
fn boot_quote(value: &str, kind: &str) -> String {
    let grub = kind == "grub";
    let quote = value
        .chars()
        .any(|c| c.is_whitespace() || matches!(c, '"' | '\'' | '\\'));
    if !quote && !grub {
        return value.to_string();
    }
    let mut out = String::new();
    if quote {
        out.push('"');
    }
    for ch in value.chars() {
        if ch == '\\' || ch == '"' || (grub && ch == '$') {
            out.push('\\');
        }
        out.push(ch);
    }
    if quote {
        out.push('"');
    }
    out
}

fn label_boundary(text: &str, start: usize, len: usize) -> bool {
    let bytes = text.as_bytes();
    let prev_ok = start == 0 || !is_word_byte(bytes[start - 1]);
    let end = start + len;
    let next_ok = end >= bytes.len() || !is_word_byte(bytes[end]);
    prev_ok && next_ok
}

/// Replace a volume label without splitting a new label that contains spaces.
/// A quoted source label is replaced as one argument. An unquoted source label
/// is quoted when the new text needs it.
fn replace_volume_label(text: &str, old: &str, new: &str, kind: &str) -> String {
    if old.is_empty() || new.is_empty() || old == new || !text.contains(old) {
        return text.to_string();
    }
    let replacement = boot_quote(new, kind);
    let mut out = String::new();
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if (bytes[i] == b'"' || bytes[i] == b'\'') && text[i + 1..].starts_with(old) {
            let end = i + 1 + old.len();
            if end < bytes.len() && bytes[end] == bytes[i] && label_boundary(text, i + 1, old.len())
            {
                out.push_str(&replacement);
                i = end + 1;
                continue;
            }
        }
        if text[i..].starts_with(old) && label_boundary(text, i, old.len()) {
            out.push_str(&replacement);
            i += old.len();
            continue;
        }
        let ch = text[i..].chars().next().unwrap_or('\0');
        out.push(ch);
        i += ch.len_utf8().max(1);
    }
    out
}

fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn strip_live_check(text: &str) -> String {
    let needle = b"rd.live.check";
    let bytes = text.as_bytes();
    let mut out = String::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i..].starts_with(needle) {
            let after = i + needle.len();
            let boundary = after == bytes.len() || !is_word_byte(bytes[after]);
            if boundary {
                let trimmed = out.trim_end_matches([' ', '\t']);
                if trimmed.len() < out.len() {
                    out.truncate(trimmed.len());
                    i = after;
                    continue;
                }
            }
        }
        let ch = text[i..].chars().next().unwrap_or('\0');
        out.push(ch);
        i += ch.len_utf8().max(1);
    }
    out
}

fn replace_hostname_param(text: &str, hostname: &str) -> String {
    let key = b"hostname=";
    let bytes = text.as_bytes();
    let mut out = String::new();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i..].starts_with(key) {
            let prev_ok = i == 0 || !is_word_byte(bytes[i - 1]);
            if prev_ok {
                let mut j = i + key.len();
                while j < bytes.len() && !bytes[j].is_ascii_whitespace() {
                    j += 1;
                }
                if j > i + key.len() {
                    out.push_str("hostname=");
                    out.push_str(hostname);
                    i = j;
                    continue;
                }
            }
        }
        let ch = text[i..].chars().next().unwrap_or('\0');
        out.push(ch);
        i += ch.len_utf8().max(1);
    }
    out
}

fn map_lines(text: &str, mut f: impl FnMut(&str) -> String) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(i) = rest.find('\n') {
        out.push_str(&f(&rest[..i]));
        out.push('\n');
        rest = &rest[i + 1..];
    }
    if !rest.is_empty() {
        out.push_str(&f(rest));
    }
    out
}

fn add_kernel_args(text: &str, args: &[String], kind: &str) -> String {
    map_lines(text, |line| {
        let split = if kind == "syslinux" {
            split_keyword_ci(line, "append")
        } else if kind == "systemd-boot" {
            split_keyword(line, "options")
        } else {
            split_grub_linux(line)
        };
        let Some((prefix, body)) = split else {
            return line.to_string();
        };
        if format!("{prefix}{body}").to_lowercase().contains("memtest") {
            return line.to_string();
        }
        let updated = append_cmdline(body, args);
        if kind == "syslinux" || kind == "systemd-boot" {
            format!("{prefix}{updated}")
        } else if updated.is_empty() {
            prefix.to_string()
        } else {
            format!("{prefix} {updated}")
        }
    })
}

fn split_keyword_ci<'a>(line: &'a str, keyword: &str) -> Option<(&'a str, &'a str)> {
    let lower = line.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let mut i = 0;
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    if !lower[i..].starts_with(keyword) {
        return None;
    }
    i += keyword.len();
    if i >= bytes.len() || !bytes[i].is_ascii_whitespace() {
        return None;
    }
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    Some((&line[..i], &line[i..]))
}

fn split_keyword<'a>(line: &'a str, keyword: &str) -> Option<(&'a str, &'a str)> {
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    if !line[i..].starts_with(keyword) {
        return None;
    }
    i += keyword.len();
    if i >= bytes.len() || !bytes[i].is_ascii_whitespace() {
        return None;
    }
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    Some((&line[..i], &line[i..]))
}

fn split_grub_linux(line: &str) -> Option<(&str, &str)> {
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    let rest = &line[i..];
    let kw = if rest.starts_with("linuxefi") {
        "linuxefi"
    } else if rest.starts_with("linux16") {
        "linux16"
    } else if rest.starts_with("linux") {
        "linux"
    } else {
        return None;
    };
    i += kw.len();
    if i >= bytes.len() || !bytes[i].is_ascii_whitespace() {
        return None;
    }
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    if i >= bytes.len() {
        return None;
    }
    while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    let prefix = &line[..i];
    let body = line[i..].trim_start_matches([' ', '\t']);
    Some((prefix, body))
}

fn append_cmdline(body: &str, args: &[String]) -> String {
    // Tokens after `--` or `---` are not kernel arguments, so they do not count
    // as already present.
    let prefix = match separator_at(body) {
        Some(at) => &body[..at],
        None => body,
    };
    let present: HashSet<&str> = prefix.split_whitespace().collect();
    let extra: Vec<&str> = args
        .iter()
        .map(String::as_str)
        .filter(|arg| !present.contains(arg))
        .collect();
    if extra.is_empty() {
        return body.to_string();
    }
    let addition = extra.join(" ");
    if let Some(at) = separator_at(body) {
        format!("{} {addition} {}", body[..at].trim_end(), &body[at..])
            .trim_start()
            .to_string()
    } else if body.trim().is_empty() {
        addition
    } else {
        format!("{} {addition}", body.trim_end())
    }
}

/// A standalone, unquoted `--` (or `---`) separates kernel arguments from the
/// rest. Quoted and escaped text is part of a value, so `test="a -- b"` does
/// not contain a separator.
fn separator_at(body: &str) -> Option<usize> {
    let bytes = body.as_bytes();
    let mut i = 0;
    let mut single = false;
    let mut double = false;
    // Escaped whitespace is part of the token, so `--` after `\ ` is not a separator.
    let mut boundary = true;
    while i < bytes.len() {
        let b = bytes[i];
        // Inside single quotes GRUB keeps a backslash literal, so the next quote still closes.
        if !single && b == b'\\' && i + 1 < bytes.len() {
            boundary = false;
            i += 2;
            continue;
        }
        if !double && b == b'\'' {
            single = !single;
            boundary = false;
            i += 1;
            continue;
        }
        if !single && b == b'"' {
            double = !double;
            boundary = false;
            i += 1;
            continue;
        }
        if !single && !double && b.is_ascii_whitespace() {
            boundary = true;
            i += 1;
            continue;
        }
        if !single
            && !double
            && boundary
            && i + 1 < bytes.len()
            && bytes[i] == b'-'
            && bytes[i + 1] == b'-'
        {
            let mut end = i + 2;
            if end < bytes.len() && bytes[end] == b'-' {
                end += 1;
            }
            let fourth = end < bytes.len() && bytes[end] == b'-';
            if !fourth && (end == bytes.len() || bytes[end].is_ascii_whitespace()) {
                return Some(i);
            }
        }
        boundary = false;
        i += 1;
    }
    None
}

/// Syslinux stores the menu timeout in tenths of a second. The product is a
/// decimal in the config file, so it is widened past `i64` instead of panicking.
/// `TIMEOUT 0` means "wait forever" there, so zero seconds becomes one tenth.
fn syslinux_tenths(seconds: i64) -> String {
    ((seconds as i128) * 10).max(1).to_string()
}

fn set_timeout(text: &str, seconds: i64, kind: &str) -> String {
    if kind == "syslinux" {
        let tenths = syslinux_tenths(seconds);
        return replace_timeout(text, &tenths, true, &format!("TIMEOUT {tenths}\n"));
    }
    if kind == "loader" {
        return replace_timeout(
            text,
            &seconds.to_string(),
            false,
            &format!("timeout {seconds}\n"),
        );
    }
    let mut found = false;
    let mapped = map_lines(text, |line| {
        if let Some(at) = grub_timeout_at(line) {
            found = true;
            let token = token_len(&line[at..]);
            format!("{}{seconds}{}", &line[..at], &line[at + token..])
        } else {
            line.to_string()
        }
    });
    if found {
        mapped
    } else {
        format!("set timeout={seconds}\n{text}")
    }
}

fn replace_timeout(text: &str, value: &str, case_fold: bool, missing: &str) -> String {
    let mut found = false;
    let mapped = map_lines(text, |line| {
        let at = if case_fold {
            keyword_timeout_at(&line.to_ascii_lowercase(), line)
        } else {
            keyword_timeout_at(line, line)
        };
        if let Some(at) = at {
            found = true;
            let token = token_len(&line[at..]);
            format!("{}{value}{}", &line[..at], &line[at + token..])
        } else {
            line.to_string()
        }
    });
    if found {
        mapped
    } else {
        format!("{missing}{text}")
    }
}

fn keyword_timeout_at(folded: &str, original: &str) -> Option<usize> {
    let bytes = folded.as_bytes();
    let mut i = 0;
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    if !folded[i..].starts_with("timeout") {
        return None;
    }
    i += "timeout".len();
    if i >= bytes.len() || !bytes[i].is_ascii_whitespace() {
        return None;
    }
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    if i >= original.len() || original.as_bytes()[i].is_ascii_whitespace() {
        return None;
    }
    Some(i)
}

fn grub_timeout_at(line: &str) -> Option<usize> {
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    if line[i..].starts_with("set") {
        let after = i + 3;
        if after < bytes.len() && bytes[after].is_ascii_whitespace() {
            i = after;
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
        }
    }
    if !line[i..].starts_with("timeout=") {
        return None;
    }
    i += "timeout=".len();
    if i >= bytes.len() || bytes[i].is_ascii_whitespace() {
        return None;
    }
    Some(i)
}

fn token_len(text: &str) -> usize {
    text.bytes()
        .take_while(|b| !b.is_ascii_whitespace())
        .count()
}

fn device_pseudo(listing: &str) -> String {
    let mut kept = Vec::new();
    for line in listing.lines() {
        if let Some(row) = parse_device_line(line) {
            kept.push(row);
        }
    }
    if kept.is_empty() {
        String::new()
    } else {
        format!("{}\n", kept.join("\n"))
    }
}

fn parse_device_line(line: &str) -> Option<String> {
    let bytes = line.as_bytes();
    if bytes.len() < 11 || (bytes[0] != b'c' && bytes[0] != b'b') {
        return None;
    }
    let perms = &line[1..10];
    if perms.chars().any(|c| c.is_whitespace()) || bytes[10] != b' ' {
        return None;
    }
    let rest = &line[11..];
    let (uid, rest) = take_digits(rest)?;
    if !rest.starts_with('/') {
        return None;
    }
    let (gid, _rest) = take_digits(&rest[1..])?;
    let after_gid = &line[11 + uid.len() + 1 + gid.len()..];
    if after_gid.is_empty() || !after_gid.starts_with([' ', '\t']) {
        return None;
    }
    let rest = after_gid.trim_start_matches([' ', '\t']);
    let (major, rest) = take_digits(rest)?;
    if !rest.starts_with(',') {
        return None;
    }
    let rest = rest[1..].trim_start_matches([' ', '\t']);
    let (minor, rest) = take_digits(rest)?;
    if !rest.starts_with(' ') {
        return None;
    }
    let rest = &rest[1..];
    let (_date, rest) = take_nonspace(rest)?;
    if !rest.starts_with(' ') {
        return None;
    }
    let (_time, rest) = take_nonspace(&rest[1..])?;
    let prefix = " squashfs-root/";
    if !rest.starts_with(prefix) {
        return None;
    }
    let path = &rest[prefix.len()..];
    if path.is_empty() || path.chars().any(char::is_whitespace) {
        return None;
    }
    let bits: String = perms
        .chars()
        .map(|c| {
            if c == '-' || c == 'S' || c == 'T' {
                '0'
            } else {
                '1'
            }
        })
        .collect();
    let mode = u32::from_str_radix(&bits, 2).ok()?;
    Some(format!(
        "{path} {} {mode:o} {uid} {gid} {major} {minor}",
        bytes[0] as char
    ))
}

fn take_digits(text: &str) -> Option<(String, &str)> {
    let n = text.bytes().take_while(|b| b.is_ascii_digit()).count();
    if n == 0 {
        return None;
    }
    Some((text[..n].to_string(), &text[n..]))
}

fn take_nonspace(text: &str) -> Option<(&str, &str)> {
    let n = text
        .bytes()
        .take_while(|b| !b.is_ascii_whitespace())
        .count();
    if n == 0 {
        return None;
    }
    Some((&text[..n], &text[n..]))
}

fn md5_key(rel: &str) -> String {
    let rel = rel.trim();
    let rel = rel.strip_prefix('*').unwrap_or(rel);
    // Only the "./" path prefix goes. Dots that belong to the filename stay, so
    // ./.grub.cfg and ./grub.cfg are distinct manifest rows.
    let rel = rel.strip_prefix("./").unwrap_or(rel);
    let rel = rel.strip_prefix('/').unwrap_or(rel);
    format!("/{rel}")
}

fn split_md5(line: &str) -> Option<(&str, &str)> {
    let line = line.trim();
    if line.is_empty() {
        return None;
    }
    let mut parts = line.splitn(2, char::is_whitespace);
    let digest = parts.next()?;
    let rel = parts.next()?.trim();
    if rel.is_empty() {
        None
    } else {
        Some((digest, rel))
    }
}

fn update_md5sum(text: &str, updates: &[(String, String)]) -> String {
    let map: HashMap<&str, &str> = updates
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    let mut lines = Vec::new();
    let mut seen = HashSet::new();
    for line in text.lines() {
        if line.trim().is_empty() {
            continue;
        }
        let Some((_digest, rel)) = split_md5(line) else {
            continue;
        };
        let key = md5_key(rel);
        if let Some(new_digest) = map.get(key.as_str()) {
            lines.push(format_md5_row(new_digest, rel));
            seen.insert(key);
        } else {
            lines.push(line.to_string());
        }
    }
    for (key, digest) in updates {
        if !seen.contains(key) {
            lines.push(format!("{digest}  ./{}", key.trim_start_matches('/')));
        }
    }
    if lines.is_empty() {
        String::new()
    } else {
        format!("{}\n", lines.join("\n"))
    }
}

/// Text mode is two spaces. Binary mode is one space and a `*` that is not part of the name.
fn format_md5_row(digest: &str, rel: &str) -> String {
    let rel = rel.trim();
    if let Some(name) = rel.strip_prefix('*') {
        format!("{digest} *{name}")
    } else {
        format!("{digest}  {rel}")
    }
}

fn render_md5sum(text: &str, updates: &[(String, String)]) -> String {
    let filtered: Vec<(String, String)> = updates
        .iter()
        .filter(|(key, _)| key != "/md5sum.txt")
        .cloned()
        .collect();
    let rendered = update_md5sum(text, &filtered);
    let mut lines = Vec::new();
    for line in rendered.lines() {
        if let Some((_, rel)) = split_md5(line) {
            if md5_key(rel) == "/md5sum.txt" {
                continue;
            }
        }
        lines.push(line.to_string());
    }
    if lines.is_empty() {
        String::new()
    } else {
        format!("{}\n", lines.join("\n"))
    }
}

fn format_checksum(digest: &str, basename: &str) -> String {
    format!("{digest}  {basename}\n")
}

fn stale_signature_paths(paths: &[String], changed: &HashSet<String>) -> Vec<String> {
    let mut stale = Vec::new();
    for path in paths {
        for source in changed {
            for suffix in [".gpg", ".sig", ".cms.sig", ".ipxe.sig"] {
                if path == &format!("{source}{suffix}") {
                    stale.push(path.clone());
                }
            }
        }
        if path.ends_with("/md5sum.txt.gpg") {
            stale.push(path.clone());
        }
    }
    stale.sort();
    stale.dedup();
    stale
}

fn sibling(paths: &[String], primary: &str, suffix: &str) -> String {
    if !primary.ends_with(".squashfs") && !primary.ends_with(".sfs") && !primary.ends_with(".erofs")
    {
        return String::new();
    }
    let Some(dot) = primary.rfind('.') else {
        return String::new();
    };
    let candidate = format!("{}{suffix}", &primary[..dot]);
    if paths.iter().any(|p| p == &candidate) {
        candidate
    } else {
        String::new()
    }
}

fn appended_partitions(report: &str) -> Vec<(u64, String, u64, u64)> {
    let mut found = Vec::new();
    for line in report.lines() {
        let Some(rest) = line.strip_prefix("-append_partition ") else {
            continue;
        };
        let mut parts = rest.split_whitespace();
        let Some(number) = parts.next().and_then(|s| s.parse::<u64>().ok()) else {
            continue;
        };
        let Some(kind) = parts.next() else { continue };
        let Some(interval) = parts.next() else {
            continue;
        };
        let Some(spec) = interval.strip_prefix("--interval:local_fs:") else {
            continue;
        };
        let Some((first, after)) = spec.split_once("d-") else {
            continue;
        };
        let Some((last, _)) = after.split_once("d::") else {
            continue;
        };
        let (Ok(first), Ok(last)) = (first.parse::<u64>(), last.parse::<u64>()) else {
            continue;
        };
        if last < first {
            continue;
        }
        found.push((
            number,
            kind.to_string(),
            first * 512,
            (last - first + 1) * 512,
        ));
    }
    found
}

fn is_fat(data: &[u8]) -> bool {
    if data.len() < 0x60 {
        return false;
    }
    let at_36 = &data[0x36..0x3b];
    data[0x36..0x3b] == *b"FAT12"
        || at_36 == b"FAT16"
        || data[0x52..0x58] == *b"FAT32 "
        || data[0x36..0x3a] == *b"FAT "
}

fn file_offset_from_report(text: &str) -> Option<u64> {
    let key = "File data lba:";
    let pos = text.find(key)?;
    let rest = text[pos + key.len()..].trim_start();
    let (_first, rest) = take_digits(rest)?;
    let rest = rest.trim_start();
    if !rest.starts_with(',') {
        return None;
    }
    let rest = rest[1..].trim_start();
    let (second, rest) = take_digits(rest)?;
    let rest = rest.trim_start();
    if !rest.starts_with(',') {
        return None;
    }
    Some(second.parse::<u64>().ok()? * 2048)
}

fn fedora_nested_kind(code: i32, stdout: &str) -> &'static str {
    if code != 0 {
        return "unchecked";
    }
    if stdout
        .lines()
        .any(|line| line == "LiveOS/rootfs.img" || line == "/LiveOS/rootfs.img")
    {
        "nested"
    } else {
        "squashfs"
    }
}

fn nested_list_argv(offset: u64, iso: &str) -> Vec<String> {
    argv(&[
        "unsquashfs",
        "-o",
        &offset.to_string(),
        "-l",
        "-d",
        "",
        iso,
        "LiveOS/rootfs.img",
    ])
}

fn listing_has_hostname(listing: &str) -> bool {
    listing.lines().any(|line| {
        // A symlink row names its target after " -> "; the entry path before it
        // is what decides whether this layer ships /etc/hostname.
        let entry = match line.find(" -> ") {
            Some(at) => &line[..at],
            None => line,
        };
        entry.trim_end().ends_with("etc/hostname")
    })
}

fn miso_scan(upper: &[String], mut accept: impl FnMut(&str) -> bool) -> Option<&str> {
    let mut by_name: HashMap<&str, &str> = HashMap::new();
    for path in upper {
        if let Some(name) = Path::new(path).file_name().and_then(|s| s.to_str()) {
            by_name.insert(name, path.as_str());
        }
    }
    for name in MISO_UPPER_LAYERS {
        let key = format!("{name}.sfs");
        if let Some(path) = by_name.get(key.as_str()) {
            if accept(path) {
                return Some(*path);
            }
        }
    }
    None
}

fn package_commands(
    root: &str,
    family: &str,
    add: &[String],
    remove: &[String],
    temp_keyring: bool,
) -> Result<Vec<Vec<String>>, CliErr> {
    let mut cmds = Vec::new();
    match family {
        "debian" => {
            let mut base = argv(&[
                "chroot",
                root,
                "apt-get",
                "-y",
                "-o",
                "APT::Sandbox::User=root",
                "-o",
                "Dpkg::Options::=--force-confdef",
                "-o",
                "Dpkg::Options::=--force-confold",
            ]);
            let mut update = base.clone();
            update.push("update".into());
            cmds.push(update);
            if !remove.is_empty() {
                base.push("remove".into());
                base.extend(remove.iter().cloned());
                cmds.push(base.clone());
                // rebuild base without remove for install
                base = argv(&[
                    "chroot",
                    root,
                    "apt-get",
                    "-y",
                    "-o",
                    "APT::Sandbox::User=root",
                    "-o",
                    "Dpkg::Options::=--force-confdef",
                    "-o",
                    "Dpkg::Options::=--force-confold",
                ]);
            }
            if !add.is_empty() {
                base.push("install".into());
                base.extend(add.iter().cloned());
                cmds.push(base);
            }
        }
        "arch" => {
            if temp_keyring {
                cmds.push(argv(&["chroot", root, "pacman-key", "--init"]));
                cmds.push(argv(&["chroot", root, "pacman-key", "--populate"]));
            }
            if !remove.is_empty() {
                let mut cmd = argv(&["chroot", root, "pacman", "-Rns", "--noconfirm"]);
                cmd.extend(remove.iter().cloned());
                cmds.push(cmd);
            }
            if !add.is_empty() {
                let mut cmd = argv(&["chroot", root, "pacman", "-Sy", "--needed", "--noconfirm"]);
                cmd.extend(add.iter().cloned());
                cmds.push(cmd);
            }
        }
        "fedora" => {
            // dnf wants the verb before -y, unlike zypper.
            if !remove.is_empty() {
                let mut cmd = argv(&["chroot", root, "dnf", "remove", "-y"]);
                cmd.extend(remove.iter().cloned());
                cmds.push(cmd);
            }
            if !add.is_empty() {
                let mut cmd = argv(&["chroot", root, "dnf", "install", "-y"]);
                cmd.extend(add.iter().cloned());
                cmds.push(cmd);
            }
        }
        "suse" => {
            if !remove.is_empty() {
                let mut cmd = argv(&["chroot", root, "zypper", "-n", "remove"]);
                cmd.extend(remove.iter().cloned());
                cmds.push(cmd);
            }
            if !add.is_empty() {
                let mut cmd = argv(&["chroot", root, "zypper", "-n", "install"]);
                cmd.extend(add.iter().cloned());
                cmds.push(cmd);
            }
        }
        "alpine" => {
            if !remove.is_empty() {
                let mut cmd = argv(&["chroot", root, "apk", "del"]);
                cmd.extend(remove.iter().cloned());
                cmds.push(cmd);
            }
            if !add.is_empty() {
                let mut cmd = argv(&["chroot", root, "apk", "add"]);
                cmd.extend(add.iter().cloned());
                cmds.push(cmd);
            }
        }
        other => {
            return Err(die(format!(
                "Don't know how to install packages for distro family '{other}'."
            )));
        }
    }
    Ok(cmds)
}

fn arch_keyring_cleanup(root: &str) -> Vec<String> {
    argv(&[
        "chroot",
        root,
        "gpgconf",
        "--homedir",
        "/etc/pacman.d/gnupg",
        "--kill",
        "all",
    ])
}

// --- ISO reading ------------------------------------------------------------

fn list_iso_files(iso: &Path) -> Result<Vec<String>, CliErr> {
    let iso_s = path_str(iso)?;
    let out = probe(
        &argv(&["xorriso", "-indev", &iso_s, "-find", "/", "-type", "f"]),
        &[],
    )?;
    if out.code != 0 {
        let blob = if !out.stderr.trim().is_empty() {
            out.stderr
        } else if !out.stdout.trim().is_empty() {
            out.stdout
        } else {
            "xorriso failed".into()
        };
        let line = blob
            .trim()
            .lines()
            .last()
            .unwrap_or("xorriso failed to read the ISO");
        return Err(die(line.to_string()));
    }
    Ok(out
        .stdout
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(norm_path)
        .collect())
}

/// A failed probe must not parse as an empty label: both boot editors would
/// then skip the old-label rewrite while the rebuild still sets the new label.
fn pvd_label(code: i32, stdout: &str, stderr: &str) -> Result<String, CliErr> {
    if code != 0 {
        let blob = if !stderr.trim().is_empty() {
            stderr
        } else if !stdout.trim().is_empty() {
            stdout
        } else {
            "xorriso failed"
        };
        let line = blob
            .trim()
            .lines()
            .last()
            .unwrap_or("xorriso failed to read the volume label");
        return Err(die(line.to_string()));
    }
    let mut found = String::new();
    for line in format!("{stdout}\n{stderr}").lines() {
        if !line.to_lowercase().contains("volume id") || !line.contains(':') {
            continue;
        }
        let val = line
            .split_once(':')
            .map(|(_, v)| v.trim().trim_matches('\''))
            .unwrap_or("");
        if !val.is_empty() {
            found = val.to_string();
        }
    }
    Ok(found)
}

fn volume_label(iso: &Path) -> Result<String, CliErr> {
    let iso_s = path_str(iso)?;
    let out = probe(&argv(&["xorriso", "-indev", &iso_s, "-pvd_info"]), &[])?;
    pvd_label(out.code, &out.stdout, &out.stderr)
}

fn extract_file(iso: &Path, inner: &str, dest: &Path) -> Result<(), CliErr> {
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent).map_err(io_err)?;
    }
    linux_run(
        &argv(&[
            "xorriso",
            "-osirrox",
            "on",
            "-indev",
            &path_str(iso)?,
            "-extract",
            inner,
            &path_str(dest)?,
        ]),
        &[0],
        false,
        &[],
    )?;
    if dest.is_symlink() {
        return Err(die(format!("{inner} is a link in this ISO, not a file.")));
    }
    Ok(())
}

fn file_offset(iso: &Path, inner: &str) -> Result<Option<u64>, CliErr> {
    let iso_s = path_str(iso)?;
    let out = probe(
        &argv(&[
            "xorriso",
            "-indev",
            &iso_s,
            "-find",
            inner,
            "-exec",
            "report_lba",
        ]),
        &[],
    )?;
    Ok(file_offset_from_report(&out.stdout))
}

fn image_head(iso: &Path, inner: &str, size: usize) -> Result<Vec<u8>, CliErr> {
    let Some(offset) = file_offset(iso, inner)? else {
        return Ok(Vec::new());
    };
    let mut file = std::fs::File::open(iso).map_err(io_err)?;
    file.seek(SeekFrom::Start(offset)).map_err(io_err)?;
    let mut buf = vec![0u8; size];
    let n = file.read(&mut buf).map_err(io_err)?;
    buf.truncate(n);
    Ok(buf)
}

fn maybe_text(iso: &Path, paths: &[String], inner: &str) -> Result<String, CliErr> {
    let wanted = norm_path(inner);
    if !paths.iter().any(|p| p == inner || norm_path(p) == wanted) {
        return Ok(String::new());
    }
    read_small(iso, inner)
}

fn boot_blob(iso: &Path, paths: &[String]) -> Result<String, CliErr> {
    let mut chunks = Vec::new();
    let mut total = 0usize;
    for path in paths {
        if !is_boot_config(path) {
            continue;
        }
        let low = path.to_lowercase();
        if !low.ends_with("grub.cfg")
            && !low.ends_with("isolinux.cfg")
            && !low.ends_with("syslinux.cfg")
            && !low.ends_with("loader.conf")
        {
            continue;
        }
        let text = read_small(iso, path)?;
        if text.is_empty() {
            continue;
        }
        total += text.len();
        chunks.push(text);
        if total > 200_000 {
            break;
        }
    }
    Ok(chunks.join("\n"))
}

fn primary_kind(iso: &Path, paths: &[String]) -> Result<String, CliErr> {
    let found = detect_layout(paths);
    if found.squashfs.is_empty() {
        return Ok(String::new());
    }
    let kind = sniff_image(&image_head(iso, &found.squashfs, 4096)?);
    if kind == "squashfs" && found.family == "fedora" {
        if system::which("unsquashfs").is_none() {
            return Ok("unchecked".into());
        }
        let Some(offset) = file_offset(iso, &found.squashfs)? else {
            warn("unsquashfs failed: ");
            return Ok("unchecked".into());
        };
        let iso_s = path_str(iso)?;
        let listing = probe(&nested_list_argv(offset, &iso_s), &[])?;
        if listing.code != 0 {
            warn(&format!("unsquashfs failed: {}", listing.stderr.trim()));
        }
        return Ok(fedora_nested_kind(listing.code, &listing.stdout).into());
    }
    Ok(kind.into())
}

const SMALL_READ_LIMIT: usize = 2_000_000;
/// Boot configs are edited as whole text (and `patch_boot_text` copies again),
/// so a file above this documented limit is rejected before its buffer is
/// allocated instead of being read and then truncated.
const BOOT_CONFIG_EDIT_LIMIT: usize = 1_000_000;

/// Read at most `limit` bytes. A file named like a boot config can be huge.
fn read_prefix(path: &Path, limit: usize) -> std::io::Result<Vec<u8>> {
    let mut file = std::fs::File::open(path)?;
    let mut data = Vec::new();
    let mut buf = [0u8; 8192];
    while data.len() < limit {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        let room = limit - data.len();
        data.extend_from_slice(&buf[..n.min(room)]);
    }
    Ok(data)
}

fn read_all_text(path: &Path) -> Result<String, CliErr> {
    let data = std::fs::read(path).map_err(io_err)?;
    Ok(String::from_utf8_lossy(&data).into_owned())
}

/// The full text of an editable boot config, refusing oversized files first.
fn read_boot_config(path: &Path) -> Result<String, CliErr> {
    let size = std::fs::metadata(path).map_err(io_err)?.len();
    if size > BOOT_CONFIG_EDIT_LIMIT as u64 {
        return Err(die(format!(
            "{} is {size} bytes, above the {BOOT_CONFIG_EDIT_LIMIT}-byte limit for editing boot configs.",
            path.display()
        )));
    }
    read_all_text(path)
}

/// Search a file for `needle` without reading it all into memory.
fn file_contains(path: &Path, needle: &[u8]) -> Result<bool, CliErr> {
    if needle.is_empty() {
        return Ok(false);
    }
    let mut file = std::fs::File::open(path).map_err(io_err)?;
    let mut buf = vec![0u8; 64 * 1024];
    let mut hold = Vec::new();
    loop {
        let n = file.read(&mut buf).map_err(io_err)?;
        if n == 0 {
            return Ok(false);
        }
        hold.extend_from_slice(&buf[..n]);
        if hold.windows(needle.len()).any(|window| window == needle) {
            return Ok(true);
        }
        let keep = needle.len() - 1;
        if hold.len() > keep {
            hold.drain(..hold.len() - keep);
        }
    }
}

// xorriso can extract a link pointing outside the scratch directory.
fn extracted_regular_file(path: &Path) -> bool {
    path.symlink_metadata().is_ok_and(|meta| meta.is_file())
}

/// The checksum manifest is rewritten in full. A truncated read would drop
/// entries for files that did not change.
fn read_manifest(iso: &Path, inner: &str) -> Result<String, CliErr> {
    let tmp = make_scratch(&std::env::temp_dir(), "tuxutil-linuxiso-md5-")?;
    let dest = tmp.join("f");
    let iso_s = path_str(iso)?;
    let dest_s = path_str(&dest)?;
    let extracted = probe(
        &argv(&[
            "xorriso", "-osirrox", "on", "-indev", &iso_s, "-extract", inner, &dest_s,
        ]),
        &[],
    );
    let text = match extracted {
        Ok(out) if out.code == 0 && extracted_regular_file(&dest) => read_all_text(&dest),
        Ok(out) => Err(die(format!(
            "could not read {inner}: {}",
            if out.stderr.trim().is_empty() {
                "xorriso failed"
            } else {
                out.stderr.trim()
            }
        ))),
        Err(err) => Err(err),
    };
    let _ = std::fs::remove_dir_all(&tmp);
    text
}

fn read_small(iso: &Path, inner: &str) -> Result<String, CliErr> {
    let tmp = make_scratch(&std::env::temp_dir(), "tuxutil-linuxiso-read-")?;
    let dest = tmp.join("f");
    let iso_s = path_str(iso)?;
    let dest_s = path_str(&dest)?;
    let result = probe(
        &argv(&[
            "xorriso", "-osirrox", "on", "-indev", &iso_s, "-extract", inner, &dest_s,
        ]),
        &[],
    );
    let text = match result {
        Ok(out) if out.code == 0 && extracted_regular_file(&dest) => {
            let data = read_prefix(&dest, SMALL_READ_LIMIT).unwrap_or_default();
            if data.iter().take(512).any(|b| *b == 0) {
                String::new()
            } else {
                String::from_utf8_lossy(&data).into_owned()
            }
        }
        _ => String::new(),
    };
    let _ = std::fs::remove_dir_all(&tmp);
    Ok(text)
}

// --- build ------------------------------------------------------------------

fn inner_build(args: &BuildCli, scratch: &Path) -> Result<(), CliErr> {
    let mut mounts = Mounts { points: Vec::new() };
    inner_build_mounted(args, scratch, &mut mounts)
}

fn inner_build_mounted(args: &BuildCli, scratch: &Path, mounts: &mut Mounts) -> Result<(), CliErr> {
    let iso = std::fs::canonicalize(&args.iso).map_err(io_err)?;
    let out = resolve_out(Path::new(&args.output));
    system::progress(2, "reading ISO layout");
    let paths = list_iso_files(&iso)?;
    let label = volume_label(&iso)?;
    let info = describe(
        &paths,
        &label,
        &maybe_text(&iso, &paths, "/.disk/info")?,
        &maybe_text(&iso, &paths, "/.treeinfo")?,
        &boot_blob(&iso, &paths)?,
        &primary_kind(&iso, &paths)?,
    );
    if !info.supported {
        return Err(die(format!(
            "Unsupported ISO: {}",
            if info.notes.is_empty() {
                info.family.as_str()
            } else {
                info.notes.as_str()
            }
        )));
    }
    if info.squashfs.is_empty() {
        return Err(die("No live root filesystem to modify.".to_string()));
    }
    warn(&format!(
        "{} {} label={}",
        info.family,
        info.squashfs,
        if label.is_empty() {
            "(none)"
        } else {
            label.as_str()
        }
    ));
    if !info.notes.is_empty() {
        warn(&info.notes);
    }
    if !args.first_boot.is_empty() {
        warn("First boot is a systemd oneshot. Images without systemd fail when the root is unpacked.");
    }
    system::progress(8, "extracting root filesystem");
    if (!args.add_pkg.is_empty() || !args.remove_pkg.is_empty()) && info.layers.len() > 1 {
        return Err(die(
            "Adding or removing packages is not supported on layered casper images (current Ubuntu). Overlay, hostname, first boot and kernel arguments work."
                .to_string(),
        ));
    }
    let (root, repack) = materialize(&iso, &info, scratch)?;
    if is_immutable_root(&root) {
        return Err(die(
            "This live image is an immutable ostree system. Refusing to modify it.".to_string(),
        ));
    }
    if !args.first_boot.is_empty() && info.layers.len() <= 1 && !has_systemd(&root) {
        return Err(die(
            "This live image has no systemd, so --first-boot cannot be installed. info notes should mention that for non-systemd images; this one has no /usr/lib/systemd/systemd."
                .to_string(),
        ));
    }
    let upper: Vec<&str> = paths
        .iter()
        .map(String::as_str)
        .filter(|p| {
            p.ends_with(".sfs")
                && *p != info.squashfs
                && Path::new(p).parent() == Path::new(&info.squashfs).parent()
        })
        .collect();
    if !upper.is_empty() {
        let names: Vec<&str> = upper
            .iter()
            .map(|p| {
                Path::new(p)
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or(p)
            })
            .collect();
        // ponytail: miso stacks these above the root we edit. The overlay can
        // still be hidden by them; --hostname is written into the top layer.
        warn(&format!(
            "Files also in {} sit above the root being edited and can hide paths they also ship.",
            names.join(", ")
        ));
    }
    system::progress(40, "applying overlay, hostname, first boot");
    apply_identity(&root, &args.overlay, &args.hostname, &args.first_boot)?;
    let pkg_family = package_family(&root, scratch);
    if !args.add_pkg.is_empty() || !args.remove_pkg.is_empty() {
        if !matches!(
            pkg_family.as_str(),
            "arch" | "debian" | "fedora" | "suse" | "alpine"
        ) {
            return Err(die(format!(
                "Don't know how to install packages for distro family '{pkg_family}'."
            )));
        }
        system::progress(48, "installing packages inside the live root");
        run_packages(&root, &pkg_family, &args.add_pkg, &args.remove_pkg, mounts)?;
    }
    umount_children(&root, mounts)?;
    let mut kernel_args = args.kernel_arg.clone();
    if !args.hostname.is_empty() && info.squashfs.starts_with("/casper") {
        kernel_args.push(format!("hostname={}", args.hostname));
    }
    if selinux_enforcing(&root) {
        // ponytail: labels can't be written without root and PID 1 dies without them.
        // Restore them with mkfs.erofs --file-contexts where it is built with SELinux.
        warn("SELinux labels can't be kept without root, so this ISO boots with selinux=0.");
        kernel_args.push("selinux=0".into());
    }
    system::progress(70, "repacking root filesystem");
    let built = repack_root(&repack, scratch, &args.compression)?;
    let mut changed: Vec<(String, PathBuf)> = vec![(repack.iso_path.clone(), built)];
    if !args.hostname.is_empty() && !upper.is_empty() {
        let upper_owned: Vec<String> = upper.iter().map(|s| (*s).to_string()).collect();
        changed.extend(patch_upper_hostname(
            &iso,
            &upper_owned,
            scratch,
            &args.hostname,
            &args.compression,
        )?);
    }
    system::progress(82, "updating boot entries and metadata");
    let (deletes, maps) = metadata_and_boot(
        &iso,
        &paths,
        scratch,
        &info,
        &label,
        args,
        &kernel_args,
        &root,
        &changed,
    )?;
    let partitions = patch_appended_partitions(
        &iso,
        &scratch.join("meta"),
        &label,
        &args.label,
        &kernel_args,
        args.default_timeout,
        &args.hostname,
    )?;
    system::progress(90, "writing ISO");
    // The child is pid 1 inside `unshare --pid`, so a partial named with the pid
    // would be shared by every build of this output. The scratch directory is
    // unique and sits next to the output, so the final rename stays atomic.
    let partial_path = scratch.join("new.iso");
    let partial_s = path_str(&partial_path)?;
    let iso_s = path_str(&iso)?;
    let delete_refs: Vec<&str> = deletes.iter().map(String::as_str).collect();
    let map_owned: Vec<(String, String)> = maps
        .iter()
        .map(|(iso_path, host)| Ok((path_str(host)?, iso_path.clone())))
        .collect::<Result<Vec<_>, CliErr>>()?;
    let map_refs: Vec<(&str, &str)> = map_owned
        .iter()
        .map(|(host, iso_path)| (host.as_str(), iso_path.as_str()))
        .collect();
    let part_owned: Vec<(u64, String, String)> = partitions
        .iter()
        .map(|(n, kind, host)| Ok((*n, kind.clone(), path_str(host)?)))
        .collect::<Result<Vec<_>, CliErr>>()?;
    let part_refs: Vec<(u64, &str, &str)> = part_owned
        .iter()
        .map(|(n, kind, host)| (*n, kind.as_str(), host.as_str()))
        .collect();
    linux_run(
        &xorriso_rebuild_cmd(
            &iso_s,
            &partial_s,
            &args.label,
            &delete_refs,
            &map_refs,
            &part_refs,
        ),
        &[0],
        false,
        &[],
    )?;
    if same_path(&iso, &out) {
        return Err(die(format!(
            "Refusing to overwrite the input ISO ({}).",
            args.iso
        )));
    }
    std::fs::rename(&partial_path, &out).map_err(io_err)?;
    system::progress(100, "done");
    crate::outln!("Wrote {}", out.display());
    Ok(())
}

fn resolve_out(path: &Path) -> PathBuf {
    if let Ok(canon) = std::fs::canonicalize(path) {
        return canon;
    }
    let name = path.file_name().unwrap_or_default();
    let parent = parent_dir(path);
    parent
        .canonicalize()
        .unwrap_or_else(|_| parent.to_path_buf())
        .join(name)
}

fn materialize(iso: &Path, info: &Info, scratch: &Path) -> Result<(PathBuf, Repack), CliErr> {
    let layers = if info.layers.is_empty() {
        vec![info.squashfs.clone()]
    } else {
        info.layers.clone()
    };
    if info.family == "ubuntu" && layers.len() > 1 {
        return materialize_layered(iso, &layers, scratch);
    }
    let image = scratch.join("image");
    extract_file(iso, &info.squashfs, &image)?;
    let mut head = [0u8; 4096];
    let n = std::fs::File::open(&image)
        .and_then(|mut f| f.read(&mut head))
        .unwrap_or(0);
    let kind = sniff_image(&head[..n]);
    let root = scratch.join("root");
    if kind == "squashfs" {
        let (pseudo, comp, block) = unpack_squash(&image, &root)?;
        let inner = root.join("LiveOS/rootfs.img");
        if inner.is_file()
            && !root.join("etc/os-release").exists()
            && !root.join("usr/lib/os-release").exists()
        {
            // ponytail: no ISO we could test nests its root like this, so refuse rather than guess.
            return Err(die(
                "The root is nested in LiveOS/rootfs.img, which isn't supported. Refusing to build."
                    .to_string(),
            ));
        }
        return Ok((
            root.clone(),
            Repack {
                dir: root,
                kind: "squashfs".into(),
                iso_path: info.squashfs.clone(),
                pseudo,
                compression: comp,
                block,
                image,
            },
        ));
    }
    if kind == "erofs" {
        unpack_erofs(&image, &root)?;
        return Ok((
            root.clone(),
            Repack {
                dir: root,
                kind: "erofs".into(),
                iso_path: info.squashfs.clone(),
                pseudo: None,
                compression: erofs_alg(&image)?,
                block: None,
                image,
            },
        ));
    }
    Err(die(format!(
        "Unrecognized root image format in {} ({kind}).",
        info.squashfs
    )))
}

fn materialize_layered(
    iso: &Path,
    layers: &[String],
    scratch: &Path,
) -> Result<(PathBuf, Repack), CliErr> {
    // ponytail: packages are refused here, since a package manager needs the merged
    // layers. Add squashfuse plus an overlay when someone needs them on Ubuntu.
    let image = scratch.join("top.squashfs");
    let top_path = &layers[layers.len() - 1];
    extract_file(iso, top_path, &image)?;
    let top = scratch.join("top");
    let (pseudo, comp, block) = unpack_squash(&image, &top)?;
    Ok((
        top.clone(),
        Repack {
            dir: top,
            kind: "squashfs".into(),
            iso_path: top_path.clone(),
            pseudo,
            compression: comp,
            block,
            image,
        },
    ))
}

fn unpack_squash(
    image: &Path,
    dest: &Path,
) -> Result<(Option<String>, String, Option<String>), CliErr> {
    if dest.exists() {
        scrub(dest);
    }
    std::fs::create_dir_all(dest).map_err(io_err)?;
    // Exit 2 is "non-fatal": device nodes and some xattrs cannot be created here.
    // trusted.* needs real root. ponytail: this also drops overlay opaque marks, which
    // Ubuntu 26.10's top layer does not use. Its whiteouts are device nodes and do survive.
    linux_run(
        &argv(&[
            "unsquashfs",
            "-q",
            "-no-progress",
            "-f",
            "-xattrs-exclude",
            "^trusted\\.",
            "-d",
            &path_str(dest)?,
            &path_str(image)?,
        ]),
        &[0, 2],
        false,
        &[],
    )?;
    let listing = probe(&argv(&["unsquashfs", "-lln", &path_str(image)?]), &[])?;
    // Exit 2 from extraction is allowed. A failed device listing is not: an empty
    // failed listing would repack without the device nodes.
    accept_device_listing(listing.code)?;
    let (comp, block) = squash_info(image)?;
    let pseudo = device_pseudo(&listing.stdout);
    Ok((
        if pseudo.is_empty() {
            None
        } else {
            Some(pseudo)
        },
        comp,
        block,
    ))
}

fn accept_device_listing(code: i32) -> Result<(), CliErr> {
    if code == 0 {
        Ok(())
    } else {
        Err(die(format!(
            "unsquashfs failed to list device nodes ({code})."
        )))
    }
}

fn unpack_erofs(image: &Path, dest: &Path) -> Result<(), CliErr> {
    system::require_tools(&["fsck.erofs"]).map_err(die)?;
    if dest.exists() {
        scrub(dest);
    }
    std::fs::create_dir_all(dest).map_err(io_err)?;
    // A skipped device node is not a failure: fsck.erofs treats that as
    // -ECANCELED and still exits 0. Exit 1 is a fatal extract, even when
    // `etc` was created before the failure. Live boot mounts devtmpfs on
    // /dev, which hides any device nodes this namespace could not create.
    linux_run(
        &argv(&[
            "fsck.erofs",
            &format!("--extract={}", path_str(dest)?),
            "--preserve",
            "--overwrite",
            &path_str(image)?,
        ]),
        &[0],
        false,
        &[],
    )?;
    if !dest.join("etc").exists() && !dest.join("usr").exists() {
        return Err(die(
            "fsck.erofs did not extract a root filesystem.".to_string()
        ));
    }
    Ok(())
}

/// Only the `Compression <name>` line. An image packed with a non-default level
/// also gets an indented `compression-level 19` line, which is not a compressor.
fn source_compression(report: &str) -> Option<String> {
    report.lines().find_map(|line| {
        let mut words = line.split_whitespace();
        words
            .next()
            .filter(|w| w.eq_ignore_ascii_case("compression"))?;
        words.next().map(str::to_lowercase)
    })
}

/// The source compressor comes from a successful `unsquashfs -s` only. A failed
/// probe must not be guessed as `xz`: without `--compression` the build would
/// repack with the wrong algorithm. A reported compressor such as lz4 is kept
/// even though `--compression` does not offer it; mksquashfs reports it if this
/// host cannot pack with it.
fn squash_info_report(code: i32, stdout: &str) -> Result<(String, Option<String>), CliErr> {
    if code != 0 {
        return Err(die(format!(
            "unsquashfs -s failed (exit {code}); the source compressor is unknown."
        )));
    }
    let Some(comp) = source_compression(stdout) else {
        return Err(die(
            "unsquashfs -s reported no compressor; refusing to guess one.".to_string(),
        ));
    };
    let mut block = None;
    for line in stdout.lines() {
        let low = line.to_lowercase();
        if low.contains("block size") {
            if let Some(tok) = line.split_whitespace().last() {
                if !tok.is_empty() && tok.chars().all(|c| c.is_ascii_digit()) {
                    block = Some(tok.to_string());
                }
            }
        }
    }
    Ok((comp, block))
}

fn squash_info(image: &Path) -> Result<(String, Option<String>), CliErr> {
    let out = probe(&argv(&["unsquashfs", "-s", &path_str(image)?]), &[])?;
    squash_info_report(out.code, &out.stdout)
}

fn erofs_alg(image: &Path) -> Result<String, CliErr> {
    if system::which("dump.erofs").is_none() {
        return Ok("lzma".into());
    }
    let out = probe(&argv(&["dump.erofs", "-s", &path_str(image)?]), &[])?;
    for line in out.stdout.lines() {
        if line.contains("compr_algs") && line.contains(':') {
            if let Some(alg) = line
                .split_once(':')
                .and_then(|(_, v)| v.split_whitespace().next())
            {
                if !alg.is_empty() {
                    return Ok(alg.to_string());
                }
            }
        }
    }
    Ok("lzma".into())
}

fn repack_root(repack: &Repack, scratch: &Path, compression: &str) -> Result<PathBuf, CliErr> {
    if repack.kind == "erofs" {
        system::require_tools(&["mkfs.erofs"]).map_err(die)?;
        if compression == "lzo" {
            return Err(die(
                "lzo compression is not available for erofs images. Choose gzip, xz, or zstd."
                    .to_string(),
            ));
        }
        let alg = if compression.is_empty() {
            if repack.compression.is_empty() {
                "lzma".to_string()
            } else {
                repack.compression.clone()
            }
        } else {
            EROFS_COMP
                .iter()
                .find(|(name, _)| *name == compression)
                .map(|(_, alg)| (*alg).to_string())
                .unwrap_or_else(|| "lzma".into())
        };
        let dest = scratch.join("new-root.img");
        linux_run(
            &mkfs_erofs_cmd(&path_str(&repack.dir)?, &path_str(&dest)?, &alg),
            &[0],
            false,
            &[],
        )?;
        return Ok(dest);
    }
    let dest = scratch.join("new.squashfs");
    let comp = if !compression.is_empty() {
        compression.to_string()
    } else if !repack.compression.is_empty() {
        repack.compression.clone()
    } else {
        "xz".into()
    };
    let pseudo_path = if let Some(text) = &repack.pseudo {
        let path = scratch.join("devices.pf");
        std::fs::write(&path, text).map_err(io_err)?;
        Some(path)
    } else {
        None
    };
    let pseudo_s = match &pseudo_path {
        Some(path) => Some(path_str(path)?),
        None => None,
    };
    linux_run(
        &mksquashfs_cmd(
            &path_str(&repack.dir)?,
            &path_str(&dest)?,
            &comp,
            pseudo_s.as_deref(),
            repack.block.as_deref(),
        ),
        &[0],
        false,
        &[],
    )?;
    Ok(dest)
}

fn patch_upper_hostname(
    iso: &Path,
    upper: &[String],
    scratch: &Path,
    hostname: &str,
    compression: &str,
) -> Result<Vec<(String, PathBuf)>, CliErr> {
    let mut built = None;
    let mut failure: Option<CliErr> = None;
    let _ = miso_scan(upper, |path| {
        if built.is_some() || failure.is_some() {
            return false;
        }
        let name = Path::new(path)
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("layer");
        let image = scratch.join(name).join("image.sfs");
        if let Some(parent) = image.parent() {
            if let Err(err) = std::fs::create_dir_all(parent) {
                failure = Some(io_err(err));
                return true;
            }
        }
        if let Err(err) = extract_file(iso, path, &image) {
            failure = Some(err);
            return true;
        }
        let listing = match probe(
            &argv(&["unsquashfs", "-lln", &image.to_string_lossy()]),
            &[],
        ) {
            Ok(listing) => listing,
            Err(err) => {
                failure = Some(err);
                return true;
            }
        };
        // No /etc/hostname in this layer: keep looking. A later failure is not absence.
        if !listing_has_hostname(&listing.stdout) {
            return false;
        }
        let top = scratch.join(name).join("root");
        let (pseudo, comp, block) = match unpack_squash(&image, &top) {
            Ok(unpacked) => unpacked,
            Err(err) => {
                failure = Some(err);
                return true;
            }
        };
        if let Err(err) = apply_identity(&top, "", hostname, "") {
            failure = Some(err);
            return true;
        }
        let repack = Repack {
            dir: top,
            kind: "squashfs".into(),
            iso_path: path.to_string(),
            pseudo,
            compression: comp,
            block,
            image,
        };
        // A private scratch dir, so this repack cannot overwrite the root one.
        match repack_root(&repack, &scratch.join(name), compression) {
            Ok(dest) => {
                built = Some((path.to_string(), dest));
                true
            }
            Err(err) => {
                failure = Some(err);
                true
            }
        }
    });
    if let Some(err) = failure {
        return Err(err);
    }
    Ok(built.into_iter().collect())
}

fn selinux_enforcing(root: &Path) -> bool {
    let config = root.join("etc/selinux/config");
    if !config.is_file() {
        return false;
    }
    let Ok(text) = std::fs::read_to_string(&config) else {
        return false;
    };
    text.lines().any(|line| {
        let Some(rest) = line.strip_prefix("SELINUX=enforcing") else {
            return false;
        };
        rest.is_empty()
            || rest
                .chars()
                .next()
                .is_some_and(|c| !c.is_ascii_alphanumeric() && c != '_')
    })
}

fn apply_identity(
    root: &Path,
    overlay: &str,
    hostname: &str,
    first_boot: &str,
) -> Result<(), CliErr> {
    if !overlay.is_empty() {
        copy_tree(Path::new(overlay), root)?;
    }
    if !hostname.is_empty() {
        let hostfile = inside(root, "etc/hostname")?;
        std::fs::write(&hostfile, format!("{hostname}\n")).map_err(io_err)?;
        let hosts = root.join("etc/hosts");
        let is_link = hosts
            .symlink_metadata()
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false);
        if hosts.is_file() && !is_link {
            let bytes = std::fs::read(&hosts).map_err(io_err)?;
            let text = String::from_utf8_lossy(&bytes);
            let mut rows = Vec::new();
            let mut replaced = false;
            for line in text.lines() {
                let fields: Vec<&str> = line.split_whitespace().collect();
                if fields.first() == Some(&"127.0.1.1") {
                    rows.push(format!("127.0.1.1\t{hostname}"));
                    replaced = true;
                } else if fields.first() == Some(&"127.0.0.1")
                    && hostname != "localhost"
                    && fields[1..].contains(&hostname)
                {
                    let names: Vec<&str> = fields[1..]
                        .iter()
                        .copied()
                        .filter(|field| *field != hostname)
                        .collect();
                    if names.is_empty() {
                        rows.push(format!("{}\tlocalhost", fields[0]));
                    } else {
                        rows.push(format!("{}\t{}", fields[0], names.join(" ")));
                    }
                } else {
                    rows.push(line.to_string());
                }
            }
            if !replaced {
                rows.push(format!("127.0.1.1\t{hostname}"));
            }
            std::fs::write(&hosts, format!("{}\n", rows.join("\n"))).map_err(io_err)?;
        }
    }
    if !first_boot.is_empty() {
        install_first_boot(root, Path::new(first_boot))?;
    }
    Ok(())
}

fn inside(root: &Path, rel: &str) -> Result<PathBuf, CliErr> {
    let path = root.join(rel);
    let parent = path.parent().unwrap_or(root);
    // resolve_loose, not canonicalize: the root directory may not exist yet
    // (first-boot creates it), and both sides have to follow the same symlinks.
    let root_r = resolve_loose(root).map_err(io_err)?;
    let parent_r = resolve_loose(parent).map_err(io_err)?;
    if !parent_r.starts_with(&root_r) {
        return Err(die(format!(
            "Refusing to write {rel}: a symlink in the image points outside it."
        )));
    }
    std::fs::create_dir_all(parent).map_err(io_err)?;
    if path
        .symlink_metadata()
        .map(|m| m.file_type().is_symlink())
        .unwrap_or(false)
    {
        std::fs::remove_file(&path).map_err(io_err)?;
    }
    Ok(path)
}

fn resolve_loose(path: &Path) -> std::io::Result<PathBuf> {
    let mut comps: Vec<std::ffi::OsString> = Vec::new();
    for component in path.components() {
        match component {
            Component::Normal(part) => comps.push(part.to_os_string()),
            Component::ParentDir => comps.push("..".into()),
            Component::CurDir | Component::RootDir | Component::Prefix(_) => {}
        }
    }
    let mut cur = if path.is_absolute() {
        PathBuf::from("/")
    } else {
        std::env::current_dir()?
    };
    let mut idx = 0;
    let mut hops = 0;
    while idx < comps.len() {
        if comps[idx] == ".." {
            cur.pop();
            idx += 1;
            continue;
        }
        cur.push(&comps[idx]);
        match std::fs::symlink_metadata(&cur) {
            Ok(meta) if meta.file_type().is_symlink() => {
                hops += 1;
                if hops > 64 {
                    return Err(std::io::Error::other("symlink loop"));
                }
                let target = std::fs::read_link(&cur)?;
                cur.pop();
                let mut extra = Vec::new();
                if target.is_absolute() {
                    cur = PathBuf::from("/");
                }
                for component in target.components() {
                    match component {
                        Component::RootDir => cur = PathBuf::from("/"),
                        Component::ParentDir => extra.push(std::ffi::OsString::from("..")),
                        Component::Normal(part) => extra.push(part.to_os_string()),
                        Component::CurDir | Component::Prefix(_) => {}
                    }
                }
                extra.extend(comps[idx + 1..].iter().cloned());
                comps = extra;
                idx = 0;
            }
            _ => idx += 1,
        }
    }
    Ok(cur)
}

fn install_first_boot(root: &Path, script: &Path) -> Result<(), CliErr> {
    let target = inside(root, "usr/local/lib/tuxutil/first-boot")?;
    std::fs::copy(script, &target).map_err(io_err)?;
    set_mode(&target, 0o755)?;
    let wrapper = inside(root, "usr/local/sbin/tuxutil-firstboot")?;
    // Run it directly so its own #! line (bash, python...) is used; sh still runs one without it.
    std::fs::write(
        &wrapper,
        "#!/bin/sh\nexec /usr/local/lib/tuxutil/first-boot\n",
    )
    .map_err(io_err)?;
    set_mode(&wrapper, 0o755)?;
    let unit = inside(root, "etc/systemd/system/tuxutil-firstboot.service")?;
    std::fs::write(&unit, FIRST_BOOT_UNIT).map_err(io_err)?;
    let link = inside(
        root,
        "etc/systemd/system/multi-user.target.wants/tuxutil-firstboot.service",
    )?;
    if link.symlink_metadata().is_ok() {
        std::fs::remove_file(&link).map_err(io_err)?;
    }
    std::os::unix::fs::symlink("/etc/systemd/system/tuxutil-firstboot.service", &link)
        .map_err(io_err)?;
    // Fedora applies presets on first boot, and its default is `disable *`.
    let preset = inside(root, "etc/systemd/system-preset/00-tuxutil.preset")?;
    std::fs::write(&preset, "enable tuxutil-firstboot.service\n").map_err(io_err)?;
    Ok(())
}

fn set_mode(path: &Path, mode: u32) -> Result<(), CliErr> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).map_err(io_err)
}

fn has_systemd(root: &Path) -> bool {
    [
        "usr/lib/systemd/systemd",
        "lib/systemd/systemd",
        "usr/bin/systemctl",
        "bin/systemctl",
    ]
    .iter()
    .any(|rel| root.join(rel).exists())
}

fn is_immutable_root(root: &Path) -> bool {
    if root.join("ostree/repo").is_dir() || root.join("sysroot/ostree").is_dir() {
        return true;
    }
    let low = read_os_release(root).to_lowercase();
    low.contains("id=bazzite")
        || low.contains("id=\"bazzite\"")
        || low.contains("variant_id=ostree")
        || low.contains("id=silverblue")
        || low.contains("id=\"silverblue\"")
        || low.contains("id=kinoite")
}

fn read_os_release(root: &Path) -> String {
    for rel in ["usr/lib/os-release", "etc/os-release"] {
        let path = root.join(rel);
        let is_link = path
            .symlink_metadata()
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false);
        if path.is_file() && !is_link {
            return std::fs::read_to_string(&path).unwrap_or_default();
        }
    }
    String::new()
}

fn package_family(root: &Path, _scratch: &Path) -> String {
    let text = read_os_release(root);
    if !text.is_empty() {
        let info = system::parse_os_release(&text);
        let mut tokens = Vec::new();
        if let Some(id) = info.get("ID") {
            tokens.push(id.to_lowercase());
        }
        if let Some(like) = info.get("ID_LIKE") {
            tokens.extend(
                like.to_lowercase()
                    .split_whitespace()
                    .map(|s| s.to_string()),
            );
        }
        for token in &tokens {
            if let Some(family) = system::family_of_token(token) {
                return family.to_string();
            }
        }
    }
    // os-release did not name a family. Look inside the guest, not on the host PATH.
    for (binary, family) in system::PKG_BINARIES {
        for rel in [
            format!("usr/bin/{binary}"),
            format!("bin/{binary}"),
            format!("usr/sbin/{binary}"),
            format!("sbin/{binary}"),
        ] {
            if root.join(rel).is_file() {
                return (*family).to_string();
            }
        }
    }
    "unknown".into()
}

fn run_packages(
    root: &Path,
    family: &str,
    add: &[String],
    remove: &[String],
    mounts: &mut Mounts,
) -> Result<(), CliErr> {
    let root_s = path_str(root)?;
    linux_run(
        &argv(&["mount", "--bind", &root_s, &root_s]),
        &[0],
        false,
        &[],
    )?;
    mounts.add(root.to_path_buf());
    mount_api(root, mounts)?;
    let saved = inject_resolv(root)?;
    let mut policy: Option<PolicyBackup> = None;
    let temp_keyring = family == "arch" && !root.join("etc/pacman.d/gnupg/pubring.gpg").exists();
    let result = (|| {
        if family == "debian" {
            policy = Some(install_policy_blocker(root)?);
        }
        if family == "arch" {
            let lock = root.join("var/lib/pacman/db.lck");
            if lock.exists() {
                std::fs::remove_file(lock).map_err(io_err)?;
            }
        }
        for cmd in package_commands(&root_s, family, add, remove, temp_keyring)? {
            linux_run(&cmd, &[0], false, CHROOT_ENV)?;
        }
        Ok(())
    })();
    let restored = restore_resolv(root, saved);
    let policy_restored = match policy {
        Some(backup) => restore_policy(root, backup),
        None => Ok(()),
    };
    let keyring_removed = if family == "arch" && temp_keyring {
        let killed = linux_run(
            &arch_keyring_cleanup(&root_s),
            &[0, 1, 2],
            false,
            CHROOT_ENV,
        );
        match killed {
            Err(err) => Err(err),
            Ok(_) => remove_tree(&root.join("etc/pacman.d/gnupg")),
        }
    } else {
        Ok(())
    };
    match (result, restored, policy_restored, keyring_removed) {
        (Err(err), _, _, _) => Err(err),
        (Ok(()), Err(err), _, _) => Err(err),
        (Ok(()), Ok(()), Err(err), _) => Err(err),
        (Ok(()), Ok(()), Ok(()), keyring) => keyring,
    }
}

fn remove_tree(path: &Path) -> Result<(), CliErr> {
    match std::fs::remove_dir_all(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(io_err(err)),
    }
}

enum PolicyBackup {
    Missing,
    Symlink(std::ffi::OsString),
    File(Vec<u8>),
}

fn install_policy_blocker(root: &Path) -> Result<PolicyBackup, CliErr> {
    let path = root.join("usr/sbin/policy-rc.d");
    let backup = match path.symlink_metadata() {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => PolicyBackup::Missing,
        Err(err) => return Err(io_err(err)),
        Ok(meta) if meta.file_type().is_symlink() => {
            PolicyBackup::Symlink(std::fs::read_link(&path).map_err(io_err)?.into_os_string())
        }
        Ok(_) => PolicyBackup::File(std::fs::read(&path).map_err(io_err)?),
    };
    let path = inside(root, "usr/sbin/policy-rc.d")?;
    std::fs::write(&path, "#!/bin/sh\nexit 101\n").map_err(io_err)?;
    set_mode(&path, 0o755)?;
    Ok(backup)
}

fn restore_policy(root: &Path, backup: PolicyBackup) -> Result<(), CliErr> {
    let path = root.join("usr/sbin/policy-rc.d");
    if path.symlink_metadata().is_ok() {
        std::fs::remove_file(&path).map_err(io_err)?;
    }
    match backup {
        PolicyBackup::Missing => Ok(()),
        PolicyBackup::Symlink(target) => {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).map_err(io_err)?;
            }
            std::os::unix::fs::symlink(target, &path).map_err(io_err)
        }
        PolicyBackup::File(bytes) => {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent).map_err(io_err)?;
            }
            std::fs::write(&path, bytes).map_err(io_err)?;
            set_mode(&path, 0o755)?;
            Ok(())
        }
    }
}

enum ResolvBackup {
    Missing,
    Symlink(std::ffi::OsString),
    File { bytes: Vec<u8>, mode: u32 },
}

fn require_inside(root: &Path, path: &Path) -> Result<(), CliErr> {
    let root_r = resolve_loose(root).map_err(io_err)?;
    let path_r = resolve_loose(path).map_err(io_err)?;
    if path_r.starts_with(&root_r) {
        Ok(())
    } else {
        Err(die(format!(
            "Refusing to use {}: a symlink in the image points outside it.",
            path.display()
        )))
    }
}

fn mount_api(root: &Path, mounts: &mut Mounts) -> Result<(), CliErr> {
    let proc = root.join("proc");
    require_inside(root, &proc)?;
    std::fs::create_dir_all(&proc).map_err(io_err)?;
    linux_run(
        &argv(&["mount", "-t", "proc", "proc", &path_str(&proc)?]),
        &[0],
        false,
        &[],
    )?;
    mounts.add(proc);
    let dev = root.join("dev");
    require_inside(root, &dev)?;
    std::fs::create_dir_all(&dev).map_err(io_err)?;
    for name in [
        "null", "zero", "full", "random", "urandom", "tty", "console", "ptmx", "fuse",
    ] {
        let src = Path::new("/dev").join(name);
        if !src.exists() {
            continue;
        }
        let dest = dev.join(name);
        if let Some(parent) = dest.parent() {
            require_inside(root, parent)?;
        }
        if dest
            .symlink_metadata()
            .map(|m| m.file_type().is_symlink())
            .unwrap_or(false)
        {
            std::fs::remove_file(&dest).map_err(io_err)?;
        }
        if !dest.exists() {
            std::fs::File::create(&dest).map_err(io_err)?;
        }
        linux_run(
            &argv(&["mount", "--bind", &path_str(&src)?, &path_str(&dest)?]),
            &[0],
            false,
            &[],
        )?;
        mounts.add(dest);
    }
    let pts = dev.join("pts");
    require_inside(root, &pts)?;
    std::fs::create_dir_all(&pts).map_err(io_err)?;
    let result = linux_run(
        &argv(&["mount", "-t", "devpts", "devpts", &path_str(&pts)?]),
        &[0, 32],
        false,
        &[],
    )?;
    if result.code == 0 {
        mounts.add(pts);
    }
    Ok(())
}

fn resolv_dest(root: &Path) -> Result<PathBuf, CliErr> {
    let dest = root.join("etc/resolv.conf");
    // `etc` as a symlink to a host directory must be refused before any read or write.
    // A symlink that stays inside the extracted root is still valid.
    if let Some(parent) = dest.parent() {
        require_inside(root, parent)?;
    }
    Ok(dest)
}

fn inject_resolv(root: &Path) -> Result<ResolvBackup, CliErr> {
    inject_resolv_from(root, Path::new("/etc/resolv.conf"))
}

fn inject_resolv_from(root: &Path, source: &Path) -> Result<ResolvBackup, CliErr> {
    let dest = resolv_dest(root)?;
    let backup = match dest.symlink_metadata() {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => ResolvBackup::Missing,
        Err(err) => return Err(io_err(err)),
        Ok(meta) if meta.file_type().is_symlink() => {
            ResolvBackup::Symlink(std::fs::read_link(&dest).map_err(io_err)?.into_os_string())
        }
        Ok(meta) => {
            use std::os::unix::fs::PermissionsExt;
            ResolvBackup::File {
                bytes: std::fs::read(&dest).map_err(io_err)?,
                mode: meta.permissions().mode() & 0o777,
            }
        }
    };
    if dest.symlink_metadata().is_ok() {
        std::fs::remove_file(&dest).map_err(io_err)?;
    }
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent).map_err(io_err)?;
    }
    std::fs::copy(source, &dest).map_err(io_err)?;
    Ok(backup)
}

fn restore_resolv(root: &Path, saved: ResolvBackup) -> Result<(), CliErr> {
    let dest = resolv_dest(root)?;
    if dest.symlink_metadata().is_ok() {
        std::fs::remove_file(&dest).map_err(io_err)?;
    }
    match saved {
        ResolvBackup::Missing => Ok(()),
        ResolvBackup::Symlink(target) => std::os::unix::fs::symlink(target, &dest).map_err(io_err),
        ResolvBackup::File { bytes, mode } => {
            std::fs::write(&dest, bytes).map_err(io_err)?;
            set_mode(&dest, mode)?;
            Ok(())
        }
    }
}

fn umount_lazy(path: &Path) -> bool {
    let Ok(text) = path_str(path) else {
        return false;
    };
    Command::new("umount")
        .args(["-l", &text])
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

fn umount_children(root: &Path, mounts: &mut Mounts) -> Result<(), CliErr> {
    let root_r = std::fs::canonicalize(root).ok();
    let mut kept = Vec::new();
    let mut failed = Vec::new();
    for point in mounts.points.drain(..) {
        let inside = match (&root_r, std::fs::canonicalize(&point)) {
            (Some(root_r), Ok(resolved)) => resolved.starts_with(root_r),
            _ => {
                let root_s = root.to_string_lossy();
                let point_s = point.to_string_lossy();
                point_s.starts_with(&format!("{root_s}/")) || point == *root
            }
        };
        if inside && point != *root {
            if umount_lazy(&point) {
                continue;
            }
            failed.push(point.clone());
            kept.push(point);
        } else {
            kept.push(point);
        }
    }
    mounts.points = kept;
    if failed.is_empty() {
        Ok(())
    } else {
        let names = failed
            .iter()
            .map(|path| path.display().to_string())
            .collect::<Vec<_>>()
            .join(", ");
        Err(die(format!(
            "Could not unmount {names} before repacking the live root."
        )))
    }
}

#[allow(clippy::too_many_arguments)]
fn metadata_and_boot(
    iso: &Path,
    paths: &[String],
    scratch: &Path,
    info: &Info,
    label: &str,
    args: &BuildCli,
    kernel_args: &[String],
    root: &Path,
    changed: &[(String, PathBuf)],
) -> Result<(Vec<String>, HostMap), CliErr> {
    metadata_and_boot_with(
        iso,
        paths,
        scratch,
        info,
        label,
        args,
        kernel_args,
        root,
        changed,
        extract_file,
    )
}

#[allow(clippy::too_many_arguments)]
fn metadata_and_boot_with(
    iso: &Path,
    paths: &[String],
    scratch: &Path,
    info: &Info,
    label: &str,
    args: &BuildCli,
    kernel_args: &[String],
    root: &Path,
    changed: &[(String, PathBuf)],
    mut extract: impl FnMut(&Path, &str, &Path) -> Result<(), CliErr>,
) -> Result<(Vec<String>, HostMap), CliErr> {
    let mut iso_to_host: Vec<(String, PathBuf)> = changed.to_vec();
    let work = scratch.join("meta");
    std::fs::create_dir_all(&work).map_err(io_err)?;
    let new_label = args.label.as_str();
    for path in paths {
        if !is_label_carrier(path) {
            continue;
        }
        let dest = work.join("boot").join(path.trim_start_matches('/'));
        if let Err(err) = extract(iso, path, &dest) {
            // A later entry may use this scratch path as a parent.
            if dest.is_symlink() {
                std::fs::remove_file(&dest).map_err(io_err)?;
            } else if is_boot_config(path) {
                return Err(err);
            }
            continue;
        }
        let meta = match std::fs::symlink_metadata(&dest) {
            Ok(meta) => meta,
            Err(_) => continue,
        };
        if meta.file_type().is_symlink() || !meta.is_file() {
            continue;
        }
        // FAT is identified from its header. A multi-gigabyte efi.img is not
        // loaded just to decide that, and other binaries are scanned only when
        // the volume label is changing.
        let header = read_prefix(&dest, 0x60).map_err(io_err)?;
        if is_fat(&header) {
            if patch_fat(
                &dest,
                label,
                new_label,
                kernel_args,
                args.default_timeout,
                &args.hostname,
            )? {
                upsert(&mut iso_to_host, path, dest);
            }
            continue;
        }
        if is_boot_config(path) {
            let sample = read_prefix(&dest, 200).map_err(io_err)?;
            if !sample.contains(&0) {
                let text = read_boot_config(&dest)?;
                let updated = patch_boot_text(
                    &text,
                    &BootEdit {
                        old_label: label,
                        new_label,
                        kernel_args,
                        timeout: args.default_timeout,
                        kind: boot_kind(path),
                        hostname: &args.hostname,
                    },
                );
                if updated != text {
                    std::fs::write(&dest, updated).map_err(io_err)?;
                    upsert(&mut iso_to_host, path, dest);
                }
            }
            continue;
        }
        if !new_label.is_empty()
            && !label.is_empty()
            && new_label != label
            && file_contains(&dest, label.as_bytes())?
        {
            // ponytail: a binary can't be resized safely, so this entry may not boot.
            warn(&format!(
                "{path} embeds the old label {} and was left unchanged.",
                py_repr(label)
            ));
        }
    }
    for (changed_path, changed_file) in changed {
        for (suffix, kind) in [(".sha512", "sha512"), (".md5", "md5")] {
            let sum_path = sibling(paths, changed_path, suffix);
            if sum_path.is_empty() {
                continue;
            }
            let host = work.join(Path::new(&sum_path).file_name().unwrap_or_default());
            let digest = hash_file(changed_file, kind)?;
            let base = Path::new(changed_path)
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or(changed_path);
            std::fs::write(&host, format_checksum(&digest, base)).map_err(io_err)?;
            upsert(&mut iso_to_host, &sum_path, host);
        }
    }
    let size_path = sibling(paths, &info.squashfs, ".size");
    if !size_path.is_empty() {
        let host = work.join(Path::new(&size_path).file_name().unwrap_or_default());
        let du = linux_run(
            &argv(&["du", "-sx", "-B1", "--", &path_str(root)?]),
            &[0],
            true,
            &[],
        )?;
        let size = du
            .stdout
            .split_whitespace()
            .next()
            .ok_or_else(|| die("du produced no size".to_string()))?;
        std::fs::write(&host, format!("{size}\n")).map_err(io_err)?;
        upsert(&mut iso_to_host, &size_path, host);
    }
    // Signatures of files we are about to replace are deleted. Their checksum
    // rows have to come out of md5sum.txt first, or `md5sum -c` looks for a file
    // the ISO no longer has.
    let mut deletes = signature_deletes(paths, &iso_to_host, &info.squashfs);
    if paths.iter().any(|p| p == "/md5sum.txt") {
        let old = read_manifest(iso, "/md5sum.txt")?;
        let mut updates = Vec::new();
        for (iso_path, host) in &iso_to_host {
            if host.is_file() {
                updates.push((iso_path.clone(), hash_file(host, "md5")?));
            }
        }
        let md5_host = work.join("md5sum.txt");
        let rendered = drop_md5_rows(&render_md5sum(&old, &updates), &deletes);
        std::fs::write(&md5_host, rendered).map_err(io_err)?;
        upsert(&mut iso_to_host, "/md5sum.txt", md5_host);
    }
    deletes.retain(|path| !iso_to_host.iter().any(|(key, _)| key == path));
    Ok((deletes, iso_to_host))
}

fn signature_deletes(paths: &[String], mapped: &[(String, PathBuf)], primary: &str) -> Vec<String> {
    let mut changed_keys: HashSet<String> = mapped.iter().map(|(key, _)| key.clone()).collect();
    changed_keys.insert(primary.to_string());
    // The rewritten manifest is mapped only after this, so its signatures would otherwise stay.
    changed_keys.insert("/md5sum.txt".into());
    stale_signature_paths(paths, &changed_keys)
        .into_iter()
        .filter(|path| !mapped.iter().any(|(key, _)| key == path))
        .collect()
}

fn drop_md5_rows(text: &str, deleted: &[String]) -> String {
    let drop: HashSet<&str> = deleted.iter().map(String::as_str).collect();
    let mut lines = Vec::new();
    for line in text.lines() {
        if line.trim().is_empty() {
            continue;
        }
        if let Some((_, rel)) = split_md5(line) {
            if drop.contains(md5_key(rel).as_str()) {
                continue;
            }
        }
        lines.push(line.to_string());
    }
    if lines.is_empty() {
        String::new()
    } else {
        format!("{}\n", lines.join("\n"))
    }
}

fn upsert(map: &mut Vec<(String, PathBuf)>, key: &str, value: PathBuf) {
    if let Some(slot) = map.iter_mut().find(|(k, _)| k == key) {
        slot.1 = value;
    } else {
        map.push((key.to_string(), value));
    }
}

fn patch_appended_partitions(
    iso: &Path,
    work: &Path,
    old_label: &str,
    new_label: &str,
    kernel_args: &[String],
    timeout: Option<i64>,
    hostname: &str,
) -> Result<Vec<(u64, String, PathBuf)>, CliErr> {
    std::fs::create_dir_all(work).map_err(io_err)?;
    let iso_s = path_str(iso)?;
    let report = probe(
        &argv(&[
            "xorriso",
            "-indev",
            &iso_s,
            "-report_el_torito",
            "as_mkisofs",
        ]),
        &[],
    )?;
    if report.code != 0 {
        let detail = if report.stderr.trim().is_empty() {
            "xorriso failed"
        } else {
            report.stderr.trim()
        };
        return Err(die(format!(
            "xorriso failed to report boot partitions: {detail}"
        )));
    }
    let iso_len = std::fs::metadata(iso).map_err(io_err)?.len();
    let mut changed = Vec::new();
    for (number, kind, first, length) in appended_partitions(&report.stdout) {
        if !appended_range_fits(iso_len, first, length) {
            return Err(die(format!(
                "appended partition {number} extends past the end of the ISO"
            )));
        }
        let host = work.join(format!("partition{number}.img"));
        if !copy_fat_partition(iso, &host, first, length)? {
            continue;
        }
        if patch_fat(&host, old_label, new_label, kernel_args, timeout, hostname)? {
            changed.push((number, kind, host));
        }
    }
    Ok(changed)
}

fn appended_range_fits(iso_len: u64, first: u64, length: u64) -> bool {
    length > 0 && first <= iso_len && length <= iso_len - first
}

/// Copy a FAT appended partition exactly. A non-FAT range is left uncopied.
fn copy_fat_partition(iso: &Path, dest: &Path, first: u64, length: u64) -> Result<bool, CliErr> {
    let mut src = std::fs::File::open(iso).map_err(io_err)?;
    src.seek(SeekFrom::Start(first)).map_err(io_err)?;
    let head_len = std::cmp::min(length, 512) as usize;
    let mut head = vec![0u8; head_len];
    src.read_exact(&mut head).map_err(short_partition)?;
    if !is_fat(&head) {
        return Ok(false);
    }
    let mut out = std::fs::File::create(dest).map_err(io_err)?;
    out.write_all(&head).map_err(io_err)?;
    let mut left = length - head_len as u64;
    let mut buf = vec![0u8; 1024 * 1024];
    while left > 0 {
        let n = std::cmp::min(buf.len() as u64, left) as usize;
        src.read_exact(&mut buf[..n]).map_err(short_partition)?;
        out.write_all(&buf[..n]).map_err(io_err)?;
        left -= n as u64;
    }
    Ok(true)
}

fn short_partition(err: std::io::Error) -> CliErr {
    if err.kind() == std::io::ErrorKind::UnexpectedEof {
        die("appended partition ended before its declared length".to_string())
    } else {
        io_err(err)
    }
}

fn fat_timeout(inner: &str, timeout: Option<i64>) -> Option<i64> {
    if is_boot_config(inner) {
        timeout
    } else {
        None
    }
}

fn fat_extract_path(tmp: &Path, inner: &str) -> PathBuf {
    let local_name = Path::new(inner.trim_start_matches("::").trim_start_matches('/'))
        .file_name()
        .unwrap_or_default();
    let local = tmp.join(local_name);
    let _ = std::fs::remove_file(&local);
    local
}

fn patch_fat(
    image: &Path,
    old_label: &str,
    new_label: &str,
    kernel_args: &[String],
    timeout: Option<i64>,
    hostname: &str,
) -> Result<bool, CliErr> {
    let image_s = path_str(image)?;
    let listed = probe(
        &argv(&["mdir", "-i", &image_s, "-s", "-b", "::"]),
        &[("MTOOLS_SKIP_CHECK", "1")],
    )?;
    if listed.code != 0 {
        let detail = if listed.stderr.trim().is_empty() {
            "mdir failed"
        } else {
            listed.stderr.trim()
        };
        return Err(die(format!(
            "mdir failed to list {}: {detail}",
            image.display()
        )));
    }
    let mut changed = false;
    let tmp = make_scratch(&std::env::temp_dir(), "tuxutil-linuxiso-fat-")?;
    let result = (|| {
        for line in listed.stdout.lines() {
            let inner = line.trim();
            if inner.is_empty() || inner.ends_with('/') {
                continue;
            }
            let low = inner.to_lowercase();
            if !low.ends_with(".cfg") && !low.ends_with(".conf") && !low.ends_with(".txt") {
                continue;
            }
            let local = fat_extract_path(&tmp, inner);
            let got = probe(
                &argv(&["mcopy", "-i", &image_s, "-n", inner, &path_str(&local)?]),
                &[("MTOOLS_SKIP_CHECK", "1")],
            )?;
            if got.code != 0 || !local.is_file() {
                if is_boot_config(inner) {
                    return Err(die(format!(
                        "mcopy failed to extract {inner} from {image_s}: {}",
                        got.stderr.trim()
                    )));
                }
                continue;
            }
            let raw = std::fs::read(&local).map_err(io_err)?;
            if raw.iter().take(80).any(|b| *b == 0) {
                continue;
            }
            let text = String::from_utf8_lossy(&raw);
            let updated = patch_boot_text(
                &text,
                &BootEdit {
                    old_label,
                    new_label,
                    kernel_args,
                    timeout: fat_timeout(inner, timeout),
                    kind: boot_kind(inner),
                    hostname,
                },
            );
            if updated == text {
                continue;
            }
            std::fs::write(&local, updated).map_err(io_err)?;
            let put = probe(
                &argv(&["mcopy", "-i", &image_s, "-o", &path_str(&local)?, inner]),
                &[("MTOOLS_SKIP_CHECK", "1")],
            )?;
            if put.code != 0 {
                return Err(die(format!(
                    "mcopy failed to update {inner} inside {}: {}",
                    image.display(),
                    put.stderr.trim()
                )));
            }
            changed = true;
        }
        Ok(changed)
    })();
    let _ = std::fs::remove_dir_all(&tmp);
    result
}

fn copy_tree(src: &Path, dst: &Path) -> Result<(), CliErr> {
    std::fs::create_dir_all(dst).map_err(io_err)?;
    // --remove-destination replaces a file symlink instead of writing through it.
    // ponytail: cp refuses to copy a folder over a folder symlink, so overlay bin/ fails on usr-merged images.
    linux_run(
        &copy_tree_argv(&path_str(src)?, &path_str(dst)?),
        &[0],
        false,
        &[],
    )?;
    Ok(())
}

fn hash_file(path: &Path, kind: &str) -> Result<String, CliErr> {
    let (tool, width) = if kind == "sha512" {
        ("sha512sum", 128)
    } else {
        ("md5sum", 32)
    };
    let out = linux_run(&argv(&[tool, &path_str(path)?]), &[0], true, &[])?;
    parse_checksum_output(&out.stdout, width)
}

/// GNU coreutils prefixes the line with `\` when the filename contains a
/// backslash or newline. That marker is not part of the digest.
fn parse_checksum_output(stdout: &str, width: usize) -> Result<String, CliErr> {
    let line = stdout
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("");
    let line = line.strip_prefix('\\').unwrap_or(line);
    let digest = line.split_whitespace().next().unwrap_or("");
    if digest.len() == width && digest.chars().all(|c| c.is_ascii_hexdigit()) {
        Ok(digest.to_string())
    } else {
        Err(die(
            "checksum tool returned an unexpected digest".to_string()
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::os::unix::fs::{symlink, PermissionsExt};
    use std::path::{Path, PathBuf};

    struct TempDir(PathBuf);
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    impl AsRef<Path> for TempDir {
        fn as_ref(&self) -> &Path {
            &self.0
        }
    }
    impl std::ops::Deref for TempDir {
        type Target = Path;
        fn deref(&self) -> &Path {
            &self.0
        }
    }
    fn tempdir(tag: &str) -> TempDir {
        TempDir(make_scratch(&std::env::temp_dir(), &format!("tuxutil-linuxiso-{tag}-")).unwrap())
    }

    fn args_of(kernel: &[&str]) -> Vec<String> {
        kernel.iter().map(|s| (*s).to_string()).collect()
    }

    fn boot(text: &str, kernel: &[&str], kind: &str) -> String {
        let args = args_of(kernel);
        patch_boot_text(
            text,
            &BootEdit {
                old_label: "",
                new_label: "",
                kernel_args: &args,
                timeout: None,
                kind,
                hostname: "",
            },
        )
    }

    #[test]
    fn source_compression_guest_family_and_child_status() {
        assert_eq!(source_compression("Compression lz4\n"), Some("lz4".into()));
        assert_eq!(source_compression("Block size 131072\n"), None);
        // `unsquashfs -s` on an image made with `-Xcompression-level 19`.
        assert_eq!(
            source_compression("Compression zstd\n\tcompression-level 19\nBlock size 131072\n"),
            Some("zstd".into())
        );
        // A failed probe or one without a compressor line is an error, not xz.
        assert!(squash_info_report(1, "").is_err());
        assert!(squash_info_report(0, "Block size 131072\n").is_err());
        assert_eq!(
            squash_info_report(0, "Compression gzip\nBlock size 131072\n").unwrap(),
            ("gzip".to_string(), Some("131072".to_string()))
        );
        assert_eq!(pvd_label(0, "Volume id: 'ARCH'\n", "").unwrap(), "ARCH");
        assert!(pvd_label(1, "", "xorriso: boom").is_err());
        assert_eq!(pvd_label(0, "", "").unwrap(), "");
        let err = reexec_status(127, vec!["unshare".into()]).unwrap_err();
        match err {
            CliErr::Run(system::RunError::Failed { code, .. }) => assert_eq!(code, 127),
            other => panic!("expected the child status, got {other:?}"),
        }
        assert!(reexec_status(0, vec![]).is_ok());
        let abs = absolute_dir(Path::new("-work"));
        assert!(abs.is_absolute());
        assert!(!abs.to_string_lossy().starts_with('-'));
        // Zero seconds boots at once; syslinux reads `TIMEOUT 0` as "wait forever".
        assert_eq!(set_timeout("TIMEOUT 50\n", 0, "syslinux"), "TIMEOUT 1\n");
        assert_eq!(set_timeout("set timeout=5\n", 0, "grub"), "set timeout=0\n");
        assert_eq!(fat_timeout("::/EFI/BOOT/grub.cfg", Some(5)), Some(5));
        assert_eq!(fat_timeout("::/README.txt", Some(5)), None);
        NAMESPACE_SIGNAL.store(libc::SIGINT, Ordering::Relaxed);
        let stopped = job_status(true, 0);
        assert!(stopped.interrupted && stopped.code == 130);
        NAMESPACE_SIGNAL.store(libc::SIGTERM, Ordering::Relaxed);
        let terminated = job_status(true, 0);
        assert!(terminated.interrupted && terminated.code == 143);
        let finished = job_status(false, 7);
        assert!(!finished.interrupted && finished.code == 7);
        assert_eq!(interrupt_target(0), None);
        assert_eq!(interrupt_target(4321), Some(-4321));
        let image = tempdir("bootimg");
        let img = image.0.join("efi.img");
        let mut bytes = vec![0u8; 200_000];
        bytes[0x52..0x58].copy_from_slice(b"XXXXXX");
        let label_at = bytes.len() - 8;
        bytes[label_at..].copy_from_slice(b"OLDLABEL");
        std::fs::write(&img, &bytes).unwrap();
        assert!(!is_fat(&read_prefix(&img, 0x60).unwrap()));
        assert!(file_contains(&img, b"OLDLABEL").unwrap());
        assert!(!file_contains(&img, b"NOLABEL").unwrap());
        let mut span = vec![0u8; 64 * 1024 + 4];
        span[64 * 1024 - 2..64 * 1024 + 2].copy_from_slice(b"ABCD");
        let span_path = image.0.join("span.bin");
        std::fs::write(&span_path, &span).unwrap();
        assert!(file_contains(&span_path, b"ABCD").unwrap());
        let fat = image.0.join("fat.img");
        let mut header = vec![0u8; 0x60];
        header[0x52..0x58].copy_from_slice(b"FAT32 ");
        header.extend(std::iter::repeat_n(0xff, 100_000));
        std::fs::write(&fat, &header).unwrap();
        assert!(is_fat(&read_prefix(&fat, 0x60).unwrap()));

        let root = tempdir("guest");
        std::fs::create_dir_all(root.join("usr/lib")).unwrap();
        std::fs::write(root.join("usr/lib/os-release"), "ID=custom\n").unwrap();
        std::fs::create_dir_all(root.join("usr/bin")).unwrap();
        std::fs::write(root.join("usr/bin/apt-get"), "").unwrap();
        assert_eq!(package_family(&root, &root), "debian");
        std::fs::write(root.join("usr/lib/os-release"), "ID=ubuntu\n").unwrap();
        assert_eq!(package_family(&root, &root), "debian");
    }

    #[test]
    fn checksum_output_handles_the_escape_marker_and_bad_lines() {
        let md5 = "900150983cd24fb0d6963f7d28e17f72";
        assert_eq!(
            parse_checksum_output(&format!("{md5}  abc\n"), 32).unwrap(),
            md5
        );
        let escaped = format!("\\{md5}  path\\\\with\\\\slash\n");
        assert_eq!(parse_checksum_output(&escaped, 32).unwrap(), md5);
        assert!(parse_checksum_output("abcd  file\n", 32).is_err());
        assert!(parse_checksum_output("\n", 32).is_err());
        assert!(parse_checksum_output("not-hex  file\n", 32).is_err());
    }

    #[test]
    fn copy_tree_ends_options_before_paths() {
        let inner = build_inner_argv(&BuildCli {
            iso: "-in.iso".into(),
            output: "out.iso".into(),
            add_pkg: vec![],
            remove_pkg: vec![],
            overlay: String::new(),
            first_boot: String::new(),
            hostname: String::new(),
            label: String::new(),
            kernel_arg: vec![],
            default_timeout: None,
            compression: String::new(),
        });
        assert_eq!(inner[inner.len() - 2], "--");
        assert_eq!(inner.last().unwrap(), "-in.iso");
        let argv = copy_tree_argv("-ov", "/dst");
        let dash = argv.iter().position(|a| a == "--").unwrap();
        let path = argv.iter().position(|a| a == "-ov/.").unwrap();
        assert!(dash < path);
    }

    #[test]
    fn detect_families_and_refuses_the_unsupported() {
        for (path, family) in [
            ("/arch/x86_64/airootfs.sfs", "arch"),
            ("/casper/filesystem.squashfs", "ubuntu"),
            ("/live/filesystem.squashfs", "debian"),
            ("/LiveOS/squashfs.img", "fedora"),
        ] {
            let got = detect_layout(&[path.into(), "/EFI/BOOT/BOOTX64.EFI".into()]);
            assert_eq!(
                (got.family.as_str(), got.squashfs.as_str(), got.supported),
                (family, path, true)
            );
        }
        let layered = detect_layout(&[
            "/casper/minimal.squashfs".into(),
            "/casper/minimal.standard.squashfs".into(),
            "/casper/minimal.standard.live.squashfs".into(),
        ]);
        assert_eq!(layered.squashfs, "/casper/minimal.standard.live.squashfs");
        assert_eq!(layered.layers.len(), 3);
        assert!(!detect_layout(&["/nix-store.squashfs".into()]).supported);
        assert!(!detect_layout(&["/sources/install.wim".into()]).supported);
        assert!(!detect_layout(&["/install.amd/vmlinuz".into()]).supported);
    }

    #[test]
    fn describe_refuses_installers_immutable_and_nested_roots() {
        let netinst = describe(
            &["/install.amd/vmlinuz".into()],
            "",
            "Debian 13 netinst\n",
            "",
            "",
            "",
        );
        assert_eq!(netinst.family, "debian");
        assert!(!netinst.supported);
        let paths = vec!["/live/filesystem.squashfs".into()];
        assert!(!describe(&paths, "", "", "", "linux /install.amd/vmlinuz", "").supported);
        assert!(describe(&paths, "", "", "", "linux /live/vmlinuz boot=live", "").supported);
        assert!(
            !describe(
                &["/LiveOS/squashfs.img".into()],
                "",
                "",
                "",
                "linux /vmlinuz ostree=/x",
                ""
            )
            .supported
        );
        assert!(!describe(&["/LiveOS/squashfs.img".into()], "", "", "", "", "nested").supported);
        assert!(
            !describe(
                &["/LiveOS/squashfs.img".into()],
                "",
                "",
                "",
                "",
                "unchecked"
            )
            .supported
        );
        assert!(describe(&["/LiveOS/squashfs.img".into()], "", "", "", "", "squashfs").supported);
    }

    #[test]
    fn boot_text_patches_match_the_python_cases() {
        assert_eq!(
            boot(
                "linux /casper/vmlinuz boot=casper quiet --- splash\n",
                &["console=ttyS0"],
                "grub"
            ),
            "linux /casper/vmlinuz boot=casper quiet console=ttyS0 --- splash\n"
        );
        assert_eq!(
            boot(
                "linux /casper/vmlinuz quiet splash --\n",
                &["console=ttyS0"],
                "grub"
            ),
            "linux /casper/vmlinuz quiet splash console=ttyS0 --\n"
        );
        let args = Vec::<String>::new();
        let out = patch_boot_text(
            "linux /v root=live:CDLABEL=F rd.live.check quiet hostname=mint\n",
            &BootEdit {
                old_label: "",
                new_label: "",
                kernel_args: &args,
                timeout: None,
                kind: "grub",
                hostname: "tux",
            },
        );
        assert_eq!(out, "linux /v root=live:CDLABEL=F quiet hostname=tux\n");
        assert!(boot("  APPEND a\n", &["b"], "syslinux").contains("APPEND a b"));
        assert!(boot("options a\n", &["b"], "systemd-boot").contains("options a b"));
        let mem = "linux /boot/memtest86+x64.efi\n";
        assert_eq!(boot(mem, &["b"], "grub"), mem);
        assert_eq!(
            boot("linux /vmlinuz quiet\n", &["quiet"], "grub"),
            "linux /vmlinuz quiet\n"
        );
        let five = args_of(&[]);
        assert!(patch_boot_text(
            "TIMEOUT 1\n",
            &BootEdit {
                old_label: "",
                new_label: "",
                kernel_args: &five,
                timeout: Some(5),
                kind: "syslinux",
                hostname: ""
            }
        )
        .contains("TIMEOUT 50"));
        assert_eq!(syslinux_tenths(0), "1"); // 0 would wait forever
        assert_eq!(
            syslinux_tenths(i64::MAX),
            ((i64::MAX as i128) * 10).to_string()
        );
        assert!(patch_boot_text(
            "set timeout=30\n",
            &BootEdit {
                old_label: "",
                new_label: "",
                kernel_args: &five,
                timeout: Some(5),
                kind: "grub",
                hostname: ""
            }
        )
        .contains("set timeout=5"));
        assert!(patch_boot_text(
            "timeout 15\n",
            &BootEdit {
                old_label: "",
                new_label: "",
                kernel_args: &five,
                timeout: Some(5),
                kind: "loader",
                hostname: ""
            }
        )
        .contains("timeout 5"));
        assert_eq!(
            patch_boot_text(
                "root=live:CDLABEL=OLD\n",
                &BootEdit {
                    old_label: "OLD",
                    new_label: "NEW",
                    kernel_args: &five,
                    timeout: None,
                    kind: "grub",
                    hostname: ""
                }
            ),
            "root=live:CDLABEL=NEW\n"
        );
        assert!(is_boot_config("/boot/grub/kernels.cfg"));
        assert!(boot(
            "linux /boot/vmlinuz-$2 driver=free\n",
            &["console=ttyS0"],
            "grub"
        )
        .contains("driver=free console=ttyS0"));
        assert_eq!(
            patch_boot_text(
                "timeout=10\n",
                &BootEdit {
                    old_label: "",
                    new_label: "",
                    kernel_args: &five,
                    timeout: Some(2),
                    kind: "grub",
                    hostname: ""
                }
            ),
            "timeout=2\n"
        );
        assert_eq!(
            append_cmdline("--- quiet", &args_of(&["a=1"])),
            "a=1 --- quiet"
        );
        assert_eq!(
            append_cmdline("quiet --", &args_of(&["a=1"])),
            "quiet a=1 --"
        );
        assert_eq!(
            append_cmdline("foo='x\\' --", &args_of(&["debug"])),
            "foo='x\\' debug --"
        );
        assert_eq!(
            append_cmdline("foo='x\\'\\ -- quiet", &args_of(&["debug"])),
            "foo='x\\'\\ -- quiet debug"
        );
        assert_eq!(
            append_cmdline("foo\\ -- quiet", &args_of(&["debug"])),
            "foo\\ -- quiet debug"
        );
        assert_eq!(append_cmdline("quiet", &args_of(&["a=1"])), "quiet a=1");
        assert_eq!(
            append_cmdline("quiet -- console=ttyS0", &args_of(&["console=ttyS0"])),
            "quiet console=ttyS0 -- console=ttyS0"
        );
        assert_eq!(
            append_cmdline("quiet console=ttyS0 --", &args_of(&["console=ttyS0"])),
            "quiet console=ttyS0 --"
        );
        let five = args_of(&[]);
        assert_eq!(
            patch_boot_text(
                "search --label OLD --set=root\n",
                &BootEdit {
                    old_label: "OLD",
                    new_label: "my iso",
                    kernel_args: &five,
                    timeout: None,
                    kind: "grub",
                    hostname: "",
                },
            ),
            "search --label \"my iso\" --set=root\n"
        );
        assert_eq!(
            patch_boot_text(
                "search --label \"OLD\" --set=root\n",
                &BootEdit {
                    old_label: "OLD",
                    new_label: "my iso",
                    kernel_args: &five,
                    timeout: None,
                    kind: "grub",
                    hostname: "",
                },
            ),
            "search --label \"my iso\" --set=root\n"
        );
        assert_eq!(
            patch_boot_text(
                "search --label 'OLD'\n",
                &BootEdit {
                    old_label: "OLD",
                    new_label: "my iso",
                    kernel_args: &five,
                    timeout: None,
                    kind: "grub",
                    hostname: "",
                },
            ),
            "search --label \"my iso\"\n"
        );
        // GRUB expands $ inside and outside double quotes, so a grub label's
        // dollar signs are backslash-escaped; syslinux treats $ literally.
        assert_eq!(
            patch_boot_text(
                "search --label OLD --set=root\n",
                &BootEdit {
                    old_label: "OLD",
                    new_label: "Live $edition",
                    kernel_args: &five,
                    timeout: None,
                    kind: "grub",
                    hostname: "",
                },
            ),
            "search --label \"Live \\$edition\" --set=root\n"
        );
        assert_eq!(
            patch_boot_text(
                "APPEND root=LABEL=OLD\n",
                &BootEdit {
                    old_label: "OLD",
                    new_label: "Live $edition",
                    kernel_args: &five,
                    timeout: None,
                    kind: "syslinux",
                    hostname: "",
                },
            ),
            "APPEND root=LABEL=\"Live $edition\"\n"
        );
        assert_eq!(
            patch_boot_text(
                "search --label OLD\n",
                &BootEdit {
                    old_label: "OLD",
                    new_label: "AB$CD",
                    kernel_args: &five,
                    timeout: None,
                    kind: "grub",
                    hostname: "",
                },
            ),
            "search --label AB\\$CD\n"
        );
        // A separator inside a quoted or escaped value is part of that value.
        assert_eq!(
            append_cmdline("test=\"a -- b\" quiet", &args_of(&["console=ttyS0"])),
            "test=\"a -- b\" quiet console=ttyS0"
        );
        assert_eq!(
            append_cmdline("test='a -- b' -- quiet", &args_of(&["console=ttyS0"])),
            "test='a -- b' console=ttyS0 -- quiet"
        );
        assert_eq!(
            append_cmdline("esc=\\\"--\\\" quiet --", &args_of(&["a=1"])),
            "esc=\\\"--\\\" quiet a=1 --"
        );
    }

    #[test]
    fn extracted_metadata_must_not_be_a_link() {
        let folder = tempdir("metadata");
        let target = folder.0.join("outside");
        let link = folder.0.join("f");
        std::fs::write(&target, "outside data").unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(extracted_regular_file(&target));
        assert!(!extracted_regular_file(&link));
    }

    #[test]
    fn manifest_dots_hostname_symlink_and_boot_config_limit() {
        // Leading dots belong to the filename: ./.grub.cfg and ./grub.cfg are
        // different rows, and only the changed file's digest is rewritten.
        assert_eq!(md5_key("./.grub.cfg"), "/.grub.cfg");
        assert_eq!(md5_key("./grub.cfg"), "/grub.cfg");
        assert_eq!(md5_key("/grub.cfg"), "/grub.cfg");
        assert_eq!(md5_key("*./x.sfs"), "/x.sfs");
        let old = "aaa  ./.grub.cfg\nbbb  ./grub.cfg\n";
        assert_eq!(
            update_md5sum(old, &[("/grub.cfg".into(), "ccc".into())]),
            "aaa  ./.grub.cfg\nccc  ./grub.cfg\n"
        );
        // A symlink row still means the layer ships /etc/hostname.
        assert!(listing_has_hostname(
            "lrwxrwxrwx 0/0 11 2026-01-01 00:00 squashfs-root/etc/hostname -> ../run/hostname\n"
        ));
        assert!(!listing_has_hostname(
            "-rw-r--r-- 0/0 6 2026-01-01 00:00 squashfs-root/etc/hosts\n"
        ));
        // Oversized boot configs are refused before the full read.
        let folder = tempdir("bootcfg");
        let small = folder.0.join("grub.cfg");
        std::fs::write(&small, "set timeout=5\n").unwrap();
        assert_eq!(read_boot_config(&small).unwrap(), "set timeout=5\n");
        let big = folder.0.join("huge.cfg");
        std::fs::write(&big, vec![b'a'; BOOT_CONFIG_EDIT_LIMIT + 1]).unwrap();
        let err = read_boot_config(&big).unwrap_err();
        let CliErr::Msg(text) = err else {
            panic!("expected message")
        };
        assert!(text.contains("byte limit"), "{text}");
        let _ = std::fs::remove_dir_all(&folder.0);
    }

    #[test]
    fn casper_layers_and_arch_and_carriers() {
        assert_eq!(
            casper_layers(&[
                "/casper/minimal.standard.live.squashfs".into(),
                "/casper/minimal.squashfs".into(),
                "/casper/minimal.standard.squashfs".into(),
                "/casper/other.squashfs".into(),
            ]),
            vec![
                "/casper/minimal.squashfs".to_string(),
                "/casper/minimal.standard.squashfs".to_string(),
                "/casper/minimal.standard.live.squashfs".to_string(),
            ]
        );
        assert_eq!(
            casper_layers(&[
                "/casper/minimal.standard.live.squashfs".into(),
                "/casper/minimal.squashfs".into()
            ]),
            vec!["/casper/minimal.squashfs".to_string()]
        );
        assert!(casper_layers(&["/casper/minimal.standard.live.squashfs".into()]).is_empty());
        assert!(casper_layers(&["/live/filesystem.squashfs".into()]).is_empty());
        assert_eq!(
            guess_arch(&["/EFI/boot/bootaa64.efi".into(), "/casper/vmlinuz".into()]),
            "aarch64"
        );
        for path in [
            "/boot/grub/grub.cfg",
            "/boot/isolinux/isolinux.cfg",
            "/boot/syslinux/syslinux.cfg",
            "/boot/loader/loader.conf",
            "/boot/loader/entries/boot.conf",
            "/boot/x86_64-efi/grub.cfg",
            "/EFI/BOOT/efi.img",
            "/boot/eltorito.img",
            "/EFI/BOOT/bootx64.efi",
        ] {
            assert!(is_label_carrier(path), "{path}");
        }
        for path in [
            "/boot/vmlinuz-6.1",
            "/boot/initrd.img",
            "/casper/filesystem.squashfs",
            "/boot/module.ko",
            "/docs/readme.txt",
        ] {
            assert!(!is_label_carrier(path), "{path}");
        }
    }

    #[test]
    fn sniff_image_reads_magic() {
        assert_eq!(sniff_image(b""), "unknown");
        assert_eq!(sniff_image(b"random garbage"), "unknown");
        let mut squash = SQUASH_MAGIC.to_vec();
        squash.extend_from_slice(&[0u8; 100]);
        assert_eq!(sniff_image(&squash), "squashfs");
        let mut head = vec![0u8; 1028];
        head[1024..1028].copy_from_slice(&EROFS_MAGIC);
        assert_eq!(sniff_image(&head), "erofs");
        assert_eq!(sniff_image(&EROFS_MAGIC), "unknown");
        let mut ext4 = vec![0u8; EXT4_MAGIC_OFF + 2];
        ext4[EXT4_MAGIC_OFF] = 0x53;
        ext4[EXT4_MAGIC_OFF + 1] = 0xef;
        assert_eq!(sniff_image(&ext4), "ext4");
    }

    #[test]
    fn md5_xorriso_devices_and_signatures() {
        let listing = "crw-rw-rw- 0/5   1,  3 2024-01-01 00:00 squashfs-root/dev/null\n\
brw-r----- 0/6 8,0 2024-01-01 00:00 squashfs-root/dev/sda\n\
drwxr-xr-x 0/0 3 2024-01-01 00:00 squashfs-root/dev\n\
-rw-r--r-- 0/0 3 2024-01-01 00:00 squashfs-root/etc/hostname\n";
        assert_eq!(
            device_pseudo(listing),
            "dev/null c 666 0 5 1 3\ndev/sda b 640 0 6 8 0\n"
        );
        let cmd = xorriso_rebuild_cmd(
            "in.iso",
            "out.iso",
            "",
            &["/a.sig"],
            &[("/host/x", "/iso/x")],
            &[(2, "0xef", "/host/efi.img")],
        );
        let map_at = cmd.iter().position(|a| a == "-map").unwrap();
        let replay = cmd.iter().position(|a| a == "replay").unwrap();
        let part = cmd.iter().position(|a| a == "-append_partition").unwrap();
        assert!(map_at < replay && replay < part);
        assert_eq!(&cmd[map_at..map_at + 3], ["-map", "/host/x", "/iso/x"]);
        let report = "-isohybrid-mbr --interval:local_fs:0s-15s:zero_mbrpt:'a.iso'\n\
-append_partition 2 0xef --interval:local_fs:2048d-4095d::'a.iso'\n";
        assert_eq!(
            appended_partitions(report),
            vec![(2, "0xef".into(), 2048 * 512, 2048 * 512)]
        );
        let old = "aaa  ./md5sum.txt\nbbb  ./casper/filesystem.squashfs\n";
        let updates = vec![
            ("/casper/filesystem.squashfs".into(), "ccc".into()),
            ("/md5sum.txt".into(), "ddd".into()),
        ];
        assert_eq!(
            render_md5sum(old, &updates),
            "ccc  ./casper/filesystem.squashfs\n"
        );
        let old = "aaa  ./casper/filesystem.squashfs\nbbb  ./boot/grub/grub.cfg\n";
        assert_eq!(
            update_md5sum(old, &[("/casper/filesystem.squashfs".into(), "ccc".into())]),
            "ccc  ./casper/filesystem.squashfs\nbbb  ./boot/grub/grub.cfg\n"
        );
        let old = "aaa  ./casper/filesystem.squashfs\nbbb\n";
        assert_eq!(
            update_md5sum(old, &[("/casper/filesystem.squashfs".into(), "ccc".into())]),
            "ccc  ./casper/filesystem.squashfs\n"
        );
        let stale = stale_signature_paths(
            &[
                "/arch/x86_64/airootfs.sfs.cms.sig".into(),
                "/arch/x86_64/airootfs.sfs".into(),
                "/other.sig".into(),
            ],
            &HashSet::from(["/arch/x86_64/airootfs.sfs".into()]),
        );
        assert_eq!(stale, vec!["/arch/x86_64/airootfs.sfs.cms.sig".to_string()]);
        let stale = stale_signature_paths(
            &[
                "/boot/vmlinuz.sig".into(),
                "/boot/vmlinuz-lts.sig".into(),
                "/boot/vmlinuz-lts".into(),
            ],
            &HashSet::from(["/boot/vmlinuz".into()]),
        );
        assert_eq!(stale, vec!["/boot/vmlinuz.sig".to_string()]);
        let stale = stale_signature_paths(
            &["/casper/initrd".into(), "/casper/initrd.lz.sig".into()],
            &HashSet::from(["/casper/initrd".into()]),
        );
        assert!(stale.is_empty());
        let stale = stale_signature_paths(
            &[
                "/arch/x86_64/airootfs.sfs".into(),
                "/arch/x86_64/airootfs.sfs.ipxe.sig".into(),
            ],
            &HashSet::from(["/arch/x86_64/airootfs.sfs".into()]),
        );
        assert_eq!(
            stale,
            vec!["/arch/x86_64/airootfs.sfs.ipxe.sig".to_string()]
        );
        assert_eq!(
            update_md5sum(
                "aaa *./boot/grub/grub.cfg\n",
                &[("/boot/grub/grub.cfg".into(), "fff".into())],
            ),
            "fff *./boot/grub/grub.cfg\n"
        );
        assert_eq!(
            drop_md5_rows(
                "ccc  ./casper/filesystem.squashfs\nbbb  ./casper/filesystem.squashfs.gpg\n",
                &["/casper/filesystem.squashfs.gpg".into()],
            ),
            "ccc  ./casper/filesystem.squashfs\n"
        );
        assert_eq!(
            sibling(
                &[
                    "/arch/x86_64/airootfs.erofs".into(),
                    "/arch/x86_64/airootfs.sha512".into()
                ],
                "/arch/x86_64/airootfs.erofs",
                ".sha512"
            ),
            "/arch/x86_64/airootfs.sha512"
        );
        assert_eq!(fedora_nested_kind(0, "LiveOS/rootfs.img\n"), "nested");
        assert_eq!(fedora_nested_kind(0, ""), "squashfs");
        assert_eq!(fedora_nested_kind(1, ""), "unchecked");
        assert!(nested_list_argv(4096, "x.iso").iter().any(|a| a == "4096"));
    }

    #[test]
    fn squash_and_package_argv() {
        let cmd = mksquashfs_cmd("/src", "/dst", "zstd", Some("/dev.pf"), Some("131072"));
        assert!(cmd.windows(2).any(|w| w == ["-comp", "zstd"]));
        let b = cmd.iter().position(|a| a == "-b").unwrap();
        let pf = cmd.iter().position(|a| a == "-pf").unwrap();
        assert!(b < pf);
        let erofs = mkfs_erofs_cmd("/src", "/dst.erofs", "lzma");
        assert_eq!(erofs[erofs.len() - 2], "/dst.erofs");
        assert_eq!(erofs.last().unwrap(), "/src");
        let prefix = unshare_prefix();
        assert_eq!(&prefix[..3], ["unshare", "--map-auto", "--map-root-user"]);
        assert!(prefix.windows(2).any(|w| w == ["--propagation", "private"]));
        let add = vec!["vim".to_string()];
        let remove = vec!["nano".to_string()];
        let deb = package_commands("/root", "debian", &add, &remove, false).unwrap();
        assert_eq!(deb[0].last().unwrap(), "update");
        assert!(deb[1].windows(2).any(|w| w == ["apt-get", "-y"]));
        assert!(deb
            .iter()
            .any(|c| c.iter().any(|a| a == "remove") && c.iter().any(|a| a == "nano")));
        assert!(deb
            .iter()
            .any(|c| c.iter().any(|a| a == "install") && c.iter().any(|a| a == "vim")));
        let fed = package_commands("/root", "fedora", &add, &[], false).unwrap();
        assert_eq!(&fed[0][2..6], ["dnf", "install", "-y", "vim"]);
        let arch = package_commands("/root", "arch", &add, &[], true).unwrap();
        assert_eq!(arch[0][2], "pacman-key");
        assert!(arch.iter().any(|c| c.iter().any(|a| a == "--needed")));
        assert_eq!(arch_keyring_cleanup("/root")[2], "gpgconf");
    }

    #[test]
    fn miso_hostname_picks_the_top_layer_that_ships_it() {
        let upper = vec![
            "/manjaro/x86_64/desktopfs.sfs".into(),
            "/manjaro/x86_64/mhwdfs.sfs".into(),
            "/manjaro/x86_64/livefs.sfs".into(),
        ];
        let listings = [
            (
                "livefs.sfs",
                "-rw-r--r-- 0/0 6 2026-01-01 00:00 squashfs-root/etc/hosts\n",
            ),
            (
                "mhwdfs.sfs",
                "-rw-r--r-- 0/0 8 2026-01-01 00:00 squashfs-root/etc/hostname\n",
            ),
        ];
        let got = miso_scan(&upper, |path| {
            let name = Path::new(path).file_name().unwrap().to_str().unwrap();
            listings
                .iter()
                .any(|(n, text)| *n == name && listing_has_hostname(text))
        });
        assert_eq!(got, Some("/manjaro/x86_64/mhwdfs.sfs"));
        let upper = vec!["/manjaro/x86_64/desktopfs.sfs".into()];
        assert!(miso_scan(&upper, |_| false).is_none());
    }

    #[test]
    fn a_drive_that_cannot_hold_links_is_refused() {
        let root = tempdir("links");
        require_linux_drive(&root).unwrap();
        let _ = std::fs::remove_dir_all(&root);
        // Like exFAT and FAT, /proc cannot hold a new link.
        let err = format!("{:?}", require_linux_drive(Path::new("/proc")).unwrap_err());
        assert!(err.contains("exFAT"), "{err}");
    }

    #[test]
    fn selinux_only_enforcing_counts_and_scratch_is_private() {
        let root = tempdir("selinux");
        assert!(!selinux_enforcing(&root));
        let config = root.join("etc/selinux/config");
        std::fs::create_dir_all(config.parent().unwrap()).unwrap();
        std::fs::write(&config, "# SELINUX=enforcing\nSELINUX=disabled\n").unwrap();
        assert!(!selinux_enforcing(&root));
        std::fs::write(&config, "SELINUX=enforcing\nSELINUXTYPE=targeted\n").unwrap();
        assert!(selinux_enforcing(&root));
        let scratch = make_scratch(&root, "out.iso.work-").unwrap();
        let mode = std::fs::metadata(&scratch).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
        scrub(&scratch);
        assert!(!scratch.exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn first_boot_hosts_and_symlink_escape() {
        let folder = tempdir("ident");
        let root = folder.join("root");
        let script = folder.join("s.sh");
        std::fs::write(&script, "#!/bin/sh\n").unwrap();
        install_first_boot(&root, &script).unwrap();
        let link =
            root.join("etc/systemd/system/multi-user.target.wants/tuxutil-firstboot.service");
        assert!(link.symlink_metadata().unwrap().file_type().is_symlink());
        let preset =
            std::fs::read_to_string(root.join("etc/systemd/system-preset/00-tuxutil.preset"))
                .unwrap();
        assert!(preset.contains("enable tuxutil-firstboot.service"));
        let wrapper =
            std::fs::read_to_string(root.join("usr/local/sbin/tuxutil-firstboot")).unwrap();
        assert!(wrapper.contains("exec /usr/local/lib/tuxutil/first-boot\n"));
        assert!(!wrapper.contains("/bin/sh /usr"));

        let hosts_root = folder.join("hosts");
        std::fs::create_dir_all(hosts_root.join("etc")).unwrap();
        let hosts = hosts_root.join("etc/hosts");
        std::fs::write(
            &hosts,
            "127.0.0.1\tmint localhost\n127.0.1.10 printer.lan\n127.0.1.1\told\n",
        )
        .unwrap();
        apply_identity(&hosts_root, "", "mint", "").unwrap();
        assert_eq!(
            std::fs::read_to_string(&hosts).unwrap(),
            "127.0.0.1\tlocalhost\n127.0.1.10 printer.lan\n127.0.1.1\tmint\n"
        );

        let only = folder.join("only");
        std::fs::create_dir_all(only.join("etc")).unwrap();
        let hosts = only.join("etc/hosts");
        std::fs::write(&hosts, "127.0.0.1\tmint\n::1\tlocalhost\n").unwrap();
        apply_identity(&only, "", "mint", "").unwrap();
        assert_eq!(
            std::fs::read_to_string(&hosts).unwrap(),
            "127.0.0.1\tlocalhost\n::1\tlocalhost\n127.0.1.1\tmint\n"
        );

        let local = folder.join("local");
        std::fs::create_dir_all(local.join("etc")).unwrap();
        let hosts = local.join("etc/hosts");
        std::fs::write(&hosts, "127.0.0.1\tlocalhost box\n").unwrap();
        apply_identity(&local, "", "localhost", "").unwrap();
        assert_eq!(
            std::fs::read_to_string(&hosts).unwrap(),
            "127.0.0.1\tlocalhost box\n127.0.1.1\tlocalhost\n"
        );

        let outside = folder.join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        let victim = outside.join("victim");
        std::fs::write(&victim, "precious").unwrap();
        let linked = folder.join("linked");
        std::fs::create_dir_all(linked.join("etc")).unwrap();
        symlink(&victim, linked.join("etc/hostname")).unwrap();
        apply_identity(&linked, "", "box", "").unwrap();
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "precious");
        assert!(!linked
            .join("etc/hostname")
            .symlink_metadata()
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(
            std::fs::read_to_string(linked.join("etc/hostname")).unwrap(),
            "box\n"
        );

        let escaped = folder.join("escaped");
        std::fs::create_dir_all(&escaped).unwrap();
        symlink(&outside, escaped.join("etc")).unwrap();
        assert!(apply_identity(&escaped, "", "box", "").is_err());
        symlink(&outside, escaped.join("usr")).unwrap();
        assert!(install_first_boot(&escaped, &script).is_err());
        let names: Vec<_> = std::fs::read_dir(&outside)
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, vec![std::ffi::OsString::from("victim")]);

        let inside_link = folder.join("inside-link");
        std::fs::create_dir_all(inside_link.join("real")).unwrap();
        symlink("real", inside_link.join("etc")).unwrap();
        apply_identity(&inside_link, "", "box", "").unwrap();
        assert_eq!(
            std::fs::read_to_string(inside_link.join("real/hostname")).unwrap(),
            "box\n"
        );

        let overlay = outside.join("overlay");
        std::fs::create_dir_all(&overlay).unwrap();
        std::fs::write(overlay.join("f"), "new").unwrap();
        let copy_root = folder.join("copy");
        std::fs::create_dir_all(&copy_root).unwrap();
        symlink(&victim, copy_root.join("f")).unwrap();
        let argv = copy_tree_argv(&overlay.to_string_lossy(), &copy_root.to_string_lossy());
        assert!(argv.iter().any(|arg| arg == "--remove-destination"));
        let dash = argv.iter().position(|arg| arg == "--").unwrap();
        assert!(argv[dash + 1].ends_with("/."));
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "precious");

        let resolv_root = folder.join("resolv");
        std::fs::create_dir_all(resolv_root.join("etc")).unwrap();
        symlink(&victim, resolv_root.join("etc/resolv.conf.tuxutil-saved")).unwrap();
        symlink("../run/resolv.conf", resolv_root.join("etc/resolv.conf")).unwrap();
        let fixture = folder.join("host-resolv");
        std::fs::write(&fixture, b"nameserver 9.9.9.9\n").unwrap();
        let saved = inject_resolv_from(&resolv_root, &fixture).unwrap();
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "precious");
        restore_resolv(&resolv_root, saved).unwrap();
        assert_eq!(
            std::fs::read_link(resolv_root.join("etc/resolv.conf")).unwrap(),
            Path::new("../run/resolv.conf")
        );

        let work = folder.join("work");
        std::fs::create_dir_all(&work).unwrap();
        let built = outside.join("built");
        std::fs::write(&built, "x").unwrap();
        let info = Info {
            family: "debian".into(),
            squashfs: "/live/fs.squashfs".into(),
            label: "L".into(),
            arch: "x86_64".into(),
            supported: true,
            notes: String::new(),
            layers: vec!["/live/fs.squashfs".into()],
        };
        let args = BuildCli {
            iso: "x.iso".into(),
            output: "out.iso".into(),
            add_pkg: vec![],
            remove_pkg: vec![],
            overlay: String::new(),
            first_boot: String::new(),
            hostname: String::new(),
            label: String::new(),
            kernel_arg: vec!["console=ttyS0".into()],
            default_timeout: Some(2),
            compression: String::new(),
        };
        std::fs::write(&victim, "linux /vmlinuz quiet\n").unwrap();
        let first = "/boot/linked-grub.cfg";
        let result = metadata_and_boot_with(
            Path::new("x.iso"),
            &[first.into(), format!("{first}/made/grub.cfg")],
            &work,
            &info,
            "L",
            &args,
            &args.kernel_arg,
            &root,
            &[],
            |_iso, path, dest| {
                std::fs::create_dir_all(dest.parent().unwrap()).unwrap();
                if path == first {
                    symlink(&outside, dest).unwrap();
                    return Err(die("linked boot config"));
                }
                Err(die("missing boot config"))
            },
        );
        assert!(result.is_err());
        assert!(!outside.join("made").exists());
        assert!(work.join("meta/boot/boot/linked-grub.cfg/made").is_dir());

        metadata_and_boot_with(
            Path::new("x.iso"),
            &["/boot/grub/grub.cfg".into()],
            &work,
            &info,
            "L",
            &args,
            &args.kernel_arg,
            &root,
            &[("/live/fs.squashfs".into(), built)],
            |_iso, _path, dest| {
                if let Some(parent) = dest.parent() {
                    std::fs::create_dir_all(parent).unwrap();
                }
                symlink(&victim, dest).unwrap();
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(&victim).unwrap(),
            "linux /vmlinuz quiet\n"
        );
        let _ = std::fs::remove_dir_all(&folder);
    }

    #[test]
    fn unknown_root_hosts_bytes_listing_and_manifest() {
        let paths = vec!["/casper/filesystem.squashfs".into()];
        let unknown = describe(&paths, "", "", "", "", "unknown");
        assert!(!unknown.supported);
        assert!(unknown.notes.contains("not recognized"));
        assert!(describe(&paths, "", "", "", "", "squashfs").supported);

        assert!(accept_device_listing(0).is_ok());
        assert!(accept_device_listing(1).is_err());

        let folder = tempdir("hosts");
        let root = folder.join("root");
        std::fs::create_dir_all(root.join("etc")).unwrap();
        let hosts = root.join("etc/hosts");
        let mut raw = b"127.0.0.1\tlocalhost\n# ".to_vec();
        raw.push(0xff);
        raw.extend(b"\n");
        std::fs::write(&hosts, &raw).unwrap();
        apply_identity(&root, "", "box", "").unwrap();
        let text = std::fs::read_to_string(&hosts).unwrap();
        assert!(text.contains("localhost"), "{text}");
        assert!(text.contains("127.0.1.1\tbox"), "{text}");

        let big = folder.join("md5");
        let mut body = vec![b'a'; 2_000_010];
        body.extend(b"\nTAIL\n");
        std::fs::write(&big, &body).unwrap();
        let read = read_all_text(&big).unwrap();
        assert!(read.ends_with("TAIL\n"));
        assert!(read.len() > 2_000_000);

        let tmp = folder.join("fat");
        std::fs::create_dir_all(&tmp).unwrap();
        let first = fat_extract_path(&tmp, "/EFI/BOOT/grub.cfg");
        std::fs::write(&first, "first").unwrap();
        let second = fat_extract_path(&tmp, "/boot/grub/grub.cfg");
        assert_eq!(first, second);
        assert!(!second.exists());

        let policy_root = folder.join("policy");
        std::fs::create_dir_all(policy_root.join("usr/sbin")).unwrap();
        let policy = policy_root.join("usr/sbin/policy-rc.d");
        std::fs::write(&policy, "guest policy\n").unwrap();
        let backup = install_policy_blocker(&policy_root).unwrap();
        assert_eq!(
            std::fs::read_to_string(&policy).unwrap(),
            "#!/bin/sh\nexit 101\n"
        );
        restore_policy(&policy_root, backup).unwrap();
        assert_eq!(std::fs::read_to_string(&policy).unwrap(), "guest policy\n");

        let resolv_root = folder.join("resolv-bytes");
        std::fs::create_dir_all(resolv_root.join("etc")).unwrap();
        let resolv = resolv_root.join("etc/resolv.conf");
        let fixture = folder.join("host-resolv");
        std::fs::write(&fixture, b"nameserver 9.9.9.9\n").unwrap();
        std::fs::write(&resolv, b"missing\n").unwrap();
        let saved = inject_resolv_from(&resolv_root, &fixture).unwrap();
        restore_resolv(&resolv_root, saved).unwrap();
        assert_eq!(std::fs::read(&resolv).unwrap(), b"missing\n");
        std::fs::remove_file(&resolv).unwrap();
        symlink("run/resolv.conf", &resolv).unwrap();
        let saved = inject_resolv_from(&resolv_root, &fixture).unwrap();
        restore_resolv(&resolv_root, saved).unwrap();
        assert_eq!(
            std::fs::read_link(&resolv).unwrap(),
            Path::new("run/resolv.conf")
        );
        std::fs::remove_file(&resolv).unwrap();
        std::fs::write(&resolv, b"nameserver 1.1.1.1\n").unwrap();
        std::fs::set_permissions(&resolv, std::fs::Permissions::from_mode(0o640)).unwrap();
        let saved = inject_resolv_from(&resolv_root, &fixture).unwrap();
        restore_resolv(&resolv_root, saved).unwrap();
        assert_eq!(std::fs::read(&resolv).unwrap(), b"nameserver 1.1.1.1\n");
        assert_eq!(
            std::fs::metadata(&resolv).unwrap().permissions().mode() & 0o777,
            0o640
        );

        let escaped = folder.join("resolv-out");
        let outside = folder.join("resolv-outside");
        std::fs::create_dir_all(&escaped).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let marker = outside.join("resolv.conf");
        std::fs::write(&marker, b"host-secret\n").unwrap();
        symlink(&outside, escaped.join("etc")).unwrap();
        assert!(inject_resolv(&escaped).is_err());
        assert_eq!(std::fs::read(&marker).unwrap(), b"host-secret\n");

        let iso = folder.join("in.iso");
        std::fs::write(&iso, b"iso").unwrap();
        let link = folder.join("out.iso");
        symlink(&iso, &link).unwrap();
        assert!(same_path(&iso, &link));
        let _ = std::fs::remove_dir_all(&folder);
    }

    #[test]
    fn outside_mount_targets_and_short_partitions_are_refused() {
        let folder = tempdir("guard");
        let root = folder.join("root");
        let outside = folder.join("outside");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        symlink(&outside, root.join("dev")).unwrap();
        assert!(require_inside(&root, &root.join("dev")).is_err());
        assert!(require_inside(&root, &root.join("proc")).is_ok());
        let deletes = signature_deletes(
            &["/md5sum.txt.sig".into(), "/md5sum.txt".into()],
            &[],
            "/casper/filesystem.squashfs",
        );
        assert_eq!(deletes, vec!["/md5sum.txt.sig".to_string()]);

        assert!(!appended_range_fits(100, 0, 0));
        assert!(!appended_range_fits(100, 90, 20));
        assert!(appended_range_fits(100, 0, 100));

        let iso = folder.join("fat.iso");
        let mut bytes = vec![0u8; 0x60];
        bytes[0x52..0x58].copy_from_slice(b"FAT32 ");
        std::fs::write(&iso, &bytes).unwrap();
        let dest = folder.join("part.img");
        assert!(copy_fat_partition(&iso, &dest, 0, 200).is_err());
        assert!(!dest.exists());
        assert!(copy_fat_partition(&iso, &dest, 0, 0x60).unwrap());
        assert_eq!(std::fs::read(&dest).unwrap(), bytes);
        let plain = folder.join("plain.iso");
        std::fs::write(&plain, vec![0u8; 0x60]).unwrap();
        let skipped = folder.join("skipped.img");
        assert!(!copy_fat_partition(&plain, &skipped, 0, 0x60).unwrap());
        assert!(!skipped.exists());
        let _ = std::fs::remove_dir_all(&folder);
    }

    #[test]
    fn validation_rejects_control_characters_and_label_spaces() {
        let folder = tempdir("valid");
        let iso = folder.join("in.iso");
        std::fs::write(&iso, b"x").unwrap();
        let out = folder.join("out.iso");
        let mut args = BuildCli {
            iso: iso.display().to_string(),
            output: out.display().to_string(),
            add_pkg: vec![],
            remove_pkg: vec![],
            overlay: String::new(),
            first_boot: String::new(),
            hostname: String::new(),
            label: "bad\u{7}label".into(),
            kernel_arg: vec![],
            default_timeout: None,
            compression: String::new(),
        };
        let err = validate_build(&args).unwrap_err();
        let CliErr::Msg(text) = err else {
            panic!("expected message")
        };
        assert!(text.contains("control character"), "{text}");
        args.label.clear();
        args.kernel_arg = vec!["quiet splash\u{7f}".into()];
        let CliErr::Msg(text) = validate_build(&args).unwrap_err() else {
            panic!("expected message")
        };
        assert!(text.contains("control character"), "{text}");
        args.kernel_arg = vec!["console=ttyS0 quiet splash".into()];
        // archisolabel=my iso splits at the space and the stick won't boot.
        for bad in ["my iso", "a;b", "a&b"] {
            args.label = bad.into();
            let CliErr::Msg(text) = validate_build(&args).unwrap_err() else {
                panic!("expected message")
            };
            assert!(text.contains("no spaces"), "{text}");
        }
        args.label = "My_Linux-1.0".into();
        assert!(validate_build(&args).is_ok());
        let _ = std::fs::remove_dir_all(&folder);
    }

    #[test]
    fn validation_accepts_zero_timeout_and_rejects_negative() {
        let folder = tempdir("timeout");
        let iso = folder.0.join("in.iso");
        std::fs::write(&iso, b"x").unwrap();
        let base = || BuildCli {
            iso: iso.display().to_string(),
            output: folder.0.join("out.iso").display().to_string(),
            add_pkg: vec![],
            remove_pkg: vec![],
            overlay: String::new(),
            first_boot: String::new(),
            hostname: String::new(),
            label: String::new(),
            kernel_arg: vec![],
            default_timeout: None,
            compression: String::new(),
        };
        let mut args = base();
        args.default_timeout = Some(0);
        assert!(validate_build(&args).is_ok(), "-0 parses as zero");
        args.default_timeout = Some(-1);
        let err = validate_build(&args).unwrap_err();
        let CliErr::Msg(text) = err else {
            panic!("expected message")
        };
        assert!(text.contains("--default-timeout"), "{text}");
        let _ = std::fs::remove_dir_all(&folder.0);
    }
}
