//! Distro detection, command running, privilege escalation, external tool checks.
//! Port of `tuxutil/system.py` — keep behavior identical (docs/rust-port-plan.md §5).

use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::Mutex;
use std::time::Duration;

// Global --dry-run: run() prints commands instead of executing them.
static DRY_RUN: AtomicBool = AtomicBool::new(false);

pub fn set_dry_run(value: bool) {
    DRY_RUN.store(value, Ordering::SeqCst);
}

pub fn dry_run() -> bool {
    DRY_RUN.load(Ordering::SeqCst)
}

/// Makes dpkg keep a config file the user changed instead of asking. The window has nobody
/// to answer that, and the update would fail every time.
const KEEP_CONFIG: &str = "Dpkg::Options::=--force-confdef,confold";
/// The same for questions packages ask through debconf. pkexec drops the environment, so
/// it has to be part of the command. Left out in a terminal, see [`let_apt_ask`].
const NO_QUESTIONS: &str = "DEBIAN_FRONTEND=noninteractive";

/// family -> command prefix that installs packages non-interactively.
pub fn install_cmd(family: &str) -> Option<&'static [&'static str]> {
    Some(match family {
        "arch" => &["pacman", "-S", "--needed", "--noconfirm"],
        "debian" => &[
            "env",
            NO_QUESTIONS,
            "apt-get",
            "install",
            "-y",
            "-o",
            KEEP_CONFIG,
        ],
        "fedora" => &["dnf", "install", "-y"],
        "suse" => &["zypper", "-n", "install"],
        "void" => &["xbps-install", "-y"],
        "alpine" => &["apk", "add"],
        "solus" => &["eopkg", "install", "-y"],
        "gentoo" => &["emerge", "--noreplace"],
        _ => return None,
    })
}

pub fn remove_cmd(family: &str) -> Option<&'static [&'static str]> {
    Some(match family {
        "arch" => &["pacman", "-Rns", "--noconfirm"],
        "debian" => &[
            "env",
            NO_QUESTIONS,
            "apt-get",
            "remove",
            "-y",
            "-o",
            KEEP_CONFIG,
        ],
        "fedora" => &["dnf", "remove", "-y"],
        "suse" => &["zypper", "-n", "remove"],
        "void" => &["xbps-remove", "-y"],
        "alpine" => &["apk", "del"],
        "solus" => &["eopkg", "remove", "-y"],
        "gentoo" => &["emerge", "--depclean"],
        _ => return None,
    })
}

/// family -> update commands, one argv each.
pub fn update_cmds(family: &str) -> Option<&'static [&'static [&'static str]]> {
    Some(match family {
        "arch" => &[&["pacman", "-Syu", "--noconfirm"]],
        "debian" => &[
            &["apt-get", "update"],
            &[
                "env",
                NO_QUESTIONS,
                "apt-get",
                "dist-upgrade",
                "-y",
                "-o",
                KEEP_CONFIG,
            ],
        ],
        "fedora" => &[&["dnf", "upgrade", "-y"]],
        "suse" => &[&["zypper", "-n", "dup"]],
        "void" => &[&["xbps-install", "-Syu"]],
        "alpine" => &[&["apk", "upgrade", "-U"]],
        "solus" => &[&["eopkg", "upgrade", "-y"]],
        "gentoo" => &[&["emerge", "--sync"], &["emerge", "-uDN", "@world"]],
        _ => return None,
    })
}

/// Every family that has an install command also has remove and update ones.
pub const FAMILIES: &[&str] = &[
    "arch", "debian", "fedora", "suse", "void", "alpine", "solus", "gentoo",
];

/// ID / ID_LIKE tokens -> family. Anything derived names its parent in ID_LIKE.
pub fn family_of_token(token: &str) -> Option<&'static str> {
    Some(match token {
        "arch" | "archlinux" | "cachyos" | "manjaro" | "endeavouros" | "garuda" => "arch",
        "debian" | "ubuntu" | "linuxmint" | "pop" | "zorin" | "kali" => "debian",
        "fedora" | "rhel" | "centos" | "rocky" | "almalinux" | "nobara" => "fedora",
        "suse" | "opensuse" | "opensuse-tumbleweed" | "opensuse-leap" | "sles" => "suse",
        "void" => "void",
        "alpine" => "alpine",
        "solus" => "solus",
        "gentoo" => "gentoo",
        "nixos" => "nixos",
        _ => return None,
    })
}

/// Probed when os-release is missing or names nothing we know.
pub const PKG_BINARIES: &[(&str, &str)] = &[
    ("pacman", "arch"),
    ("apt-get", "debian"),
    ("dnf", "fedora"),
    ("zypper", "suse"),
    ("xbps-install", "void"),
    ("apk", "alpine"),
    ("eopkg", "solus"),
    ("emerge", "gentoo"),
];

/// External tool -> package per family (no override/default = the tool's own name).
/// (family-specific overrides, default package) for each tool in TOOL_PACKAGES.
fn tool_spec(
    tool: &str,
) -> (
    &'static [(&'static str, &'static str)],
    Option<&'static str>,
) {
    match tool {
        // 7z reads UDF. xorriso only sees the ISO9660 bridge on Microsoft ISOs.
        "7z" => (
            &[
                ("arch", "7zip"),
                ("debian", "p7zip-full"),
                ("fedora", "p7zip-plugins"),
                ("suse", "7zip"),
                ("alpine", "7zip"),
                ("void", "7zip"),
            ],
            None,
        ),
        "wimlib-imagex" => (
            &[
                ("arch", "wimlib"),
                ("debian", "wimtools"),
                ("fedora", "wimlib-utils"),
                ("suse", "wimtools"),
                ("alpine", "wimlib"),
                ("void", "wimlib"),
            ],
            None,
        ),
        "mksquashfs" | "unsquashfs" => (&[], Some("squashfs-tools")),
        "sfdisk" => (&[("debian", "fdisk")], Some("util-linux")),
        "mkfs.vfat" => (&[], Some("dosfstools")),
        "mcopy" | "mdir" => (&[], Some("mtools")),
        "lsblk" | "unshare" => (&[], Some("util-linux")),
        "newuidmap" | "newgidmap" => (
            &[
                ("debian", "uidmap"),
                ("fedora", "shadow-utils"),
                ("alpine", "shadow-subids"),
            ],
            Some("shadow"),
        ),
        "qemu-system-x86_64" => (
            &[
                ("arch", "qemu-full"),
                ("debian", "qemu-system-x86"),
                ("fedora", "qemu-system-x86"),
                ("suse", "qemu-x86"),
            ],
            None,
        ),
        _ => (&[], None), // xorriso, flatpak: {}
    }
}

/// The package that provides `tool` on `family` (missing family = tool name).
pub fn tool_package(tool: &str, family: &str) -> String {
    let (overrides, default) = tool_spec(tool);
    overrides
        .iter()
        .find(|(f, _)| *f == family)
        .map(|(_, p)| *p)
        .or(default)
        .unwrap_or(tool)
        .to_string()
}

/// Every external tool `doctor` checks (the keys of TOOL_PACKAGES).
pub fn known_tools() -> &'static [&'static str] {
    &[
        "xorriso",
        "wimlib-imagex",
        "mksquashfs",
        "unsquashfs",
        "sfdisk",
        "mkfs.vfat",
        "mcopy",
        "mdir",
        "lsblk",
        "unshare",
        "newuidmap",
        "newgidmap",
        "flatpak",
        "qemu-system-x86_64",
        "7z",
    ]
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Distro {
    pub id: String,
    pub name: String,
    pub family: String, // key of install_cmd(), "nixos", or "unknown"
}

/// POSIX-shell word splitting like Python's shlex.split: quotes group, a
/// backslash escapes outside single quotes. None on an unbalanced quote.
fn shlex_split(text: &str) -> Option<Vec<String>> {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut chars = text.chars();
    let mut in_single = false;
    let mut in_double = false;
    let mut has_word = false;
    while let Some(c) = chars.next() {
        if in_single {
            if c == '\'' {
                in_single = false;
            } else {
                word.push(c);
            }
            continue;
        }
        if in_double {
            match c {
                '"' => in_double = false,
                '\\' => match chars.next() {
                    // Inside double quotes a backslash only escapes " and \ (POSIX shell).
                    Some(e @ ('"' | '\\')) => word.push(e),
                    Some(other) => {
                        word.push('\\');
                        word.push(other);
                    }
                    None => return None,
                },
                _ => word.push(c),
            }
            continue;
        }
        match c {
            '\'' => {
                in_single = true;
                has_word = true;
            }
            '"' => {
                in_double = true;
                has_word = true;
            }
            // A trailing backslash is a broken line (shlex raises; caller skips it).
            '\\' => {
                let escaped = chars.next()?;
                word.push(escaped);
                has_word = true;
            }
            c if c.is_whitespace() => {
                if has_word {
                    words.push(std::mem::take(&mut word));
                    has_word = false;
                }
            }
            _ => {
                word.push(c);
                has_word = true;
            }
        }
    }
    if in_single || in_double {
        return None;
    }
    if has_word {
        words.push(word);
    }
    Some(words)
}

pub fn parse_os_release(text: &str) -> HashMap<String, String> {
    let mut out = HashMap::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || !line.contains('=') {
            continue;
        }
        let (key, val) = line.split_once('=').unwrap();
        // An unbalanced quote skips the broken line instead of failing detection.
        if let Some(parts) = shlex_split(val) {
            out.insert(
                key.to_string(),
                parts.into_iter().next().unwrap_or_default(),
            );
        }
    }
    out
}

/// Look up a binary on PATH, like shutil.which.
pub fn which(binary: &str) -> Option<PathBuf> {
    which_in(binary, std::env::var_os("PATH")?)
}

pub fn which_in(binary: &str, path: std::ffi::OsString) -> Option<PathBuf> {
    if binary.contains('/') {
        let p = PathBuf::from(binary);
        return is_executable(&p).then_some(p);
    }
    for dir in std::env::split_paths(&path) {
        let candidate = dir.join(binary);
        if is_executable(&candidate) {
            return Some(candidate);
        }
    }
    None
}

fn is_executable(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        // access(X_OK) checks the *current user's* execute permission, like
        // shutil.which; the raw mode bits would pass for any x bit at all.
        let Ok(c) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
            return false;
        };
        std::fs::metadata(path)
            .map(|m| m.is_file())
            .unwrap_or(false)
            && unsafe { libc::access(c.as_ptr(), libc::X_OK) } == 0
    }
    #[cfg(not(unix))]
    {
        path.is_file()
    }
}

/// Read os-release, map ID then ID_LIKE to a family, then probe package managers.
pub fn detect_from(os_release: &str) -> Distro {
    let info = std::fs::read_to_string(os_release)
        .map(|text| parse_os_release(&text))
        .unwrap_or_default();
    detect_with(&info, |binary| which(binary).is_some())
}

pub fn detect() -> Distro {
    // TUXUTIL_OS_RELEASE is a test hook (the Python tests mock detect() instead).
    let path = std::env::var("TUXUTIL_OS_RELEASE").unwrap_or_else(|_| "/etc/os-release".into());
    detect_from(&path)
}

fn detect_with(info: &HashMap<String, String>, has_binary: impl Fn(&str) -> bool) -> Distro {
    let ident = info
        .get("ID")
        .map(|s| s.to_lowercase())
        .unwrap_or_else(|| "unknown".into());
    let name = info
        .get("PRETTY_NAME")
        .cloned()
        .unwrap_or_else(|| ident.clone());
    let mut tokens = vec![ident.clone()];
    tokens.extend(
        info.get("ID_LIKE")
            .map(|s| s.to_lowercase())
            .unwrap_or_default()
            .split_whitespace()
            .map(|s| s.to_string()),
    );
    for token in &tokens {
        if let Some(family) = family_of_token(token) {
            return Distro {
                id: ident,
                name,
                family: family.to_string(),
            };
        }
    }
    for (binary, family) in PKG_BINARIES {
        if has_binary(binary) {
            return Distro {
                id: ident,
                name,
                family: family.to_string(),
            };
        }
    }
    Distro {
        id: ident,
        name,
        family: "unknown".into(),
    }
}

pub fn missing_tools(tools: &[&str]) -> Vec<String> {
    tools
        .iter()
        .filter(|t| which(t).is_none())
        .map(|t| t.to_string())
        .collect()
}

/// Err(message) when external tools are absent, like Python's SystemExit.
pub fn require_tools(tools: &[&str]) -> Result<(), String> {
    let missing = missing_tools(tools);
    if missing.is_empty() {
        return Ok(());
    }
    let family = detect().family;
    let mut pkgs: Vec<String> = missing.iter().map(|t| tool_package(t, &family)).collect();
    pkgs.sort();
    pkgs.dedup();
    Err(format!(
        "Missing tools: {}. Install packages: {} (or run: tuxutil doctor --install)",
        missing.join(", "),
        pkgs.join(" ")
    ))
}

pub(crate) fn euid() -> u32 {
    #[cfg(unix)]
    unsafe {
        libc::geteuid()
    }
    #[cfg(not(unix))]
    {
        1000
    }
}

/// True when a display server is configured. An empty DISPLAY="" is not a
/// desktop session (Python's `os.environ.get("DISPLAY") or ...` treats it as unset).
pub(crate) fn desktop_session() -> bool {
    std::env::var("DISPLAY")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| {
            std::env::var("WAYLAND_DISPLAY")
                .ok()
                .filter(|s| !s.is_empty())
        })
        .is_some()
}

/// Prefix cmd so it runs as root: nothing if root, pkexec on a desktop, else sudo/doas.
pub fn as_root(cmd: Vec<String>) -> Result<Vec<String>, String> {
    as_root_impl(cmd, euid(), desktop_session(), dry_run(), |b| {
        which(b).is_some()
    })
}

/// In a terminal somebody can answer, and must: GRUB asks for its disk after that was
/// replaced, and the update fails without an answer.
pub fn let_apt_ask(cmd: Vec<String>) -> Vec<String> {
    if cmd.get(1).is_some_and(|c| c == NO_QUESTIONS) {
        return cmd[2..].to_vec();
    }
    if cmd.first().is_none_or(|c| c != "sh") {
        return cmd; // not apt: a file name could hold the same text
    }
    let joined = format!("env {NO_QUESTIONS} "); // inside sh_all()'s script
    cmd.iter().map(|c| c.replace(&joined, "")).collect()
}

pub(crate) fn as_root_impl(
    cmd: Vec<String>,
    euid: u32,
    desktop: bool,
    dry_run: bool,
    has: impl Fn(&str) -> bool,
) -> Result<Vec<String>, String> {
    if euid == 0 {
        return Ok(cmd);
    }
    let mut out = Vec::new();
    if desktop && has("pkexec") {
        out.push("pkexec".to_string());
    } else if has("sudo") {
        out.push("sudo".to_string());
    } else if has("doas") {
        out.push("doas".to_string());
    } else if dry_run {
        // Dry-run prints the command as it would run; no escalation needed to print it.
        return Ok(cmd);
    } else {
        return Err("Need root but found no pkexec, sudo or doas.".to_string());
    }
    out.extend(cmd);
    Ok(out)
}

/// POSIX single-quote one word, like shlex.quote.
pub fn shell_quote(arg: &str) -> String {
    if !arg.is_empty()
        && arg
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_@%+=:,./-".contains(c))
    {
        arg.to_string()
    } else {
        format!("'{}'", arg.replace('\'', "'\\''"))
    }
}

/// Join an argv into one shell-quoted string, like shlex.join.
pub fn shell_join(cmd: &[String]) -> String {
    cmd.iter()
        .map(|a| shell_quote(a))
        .collect::<Vec<_>>()
        .join(" ")
}

/// One `sh -c` argv for every command in cmds, joined with && (the one shell
/// exception), so a single escalation and password prompt covers them all.
pub fn sh_all(cmds: &[Vec<String>]) -> Vec<String> {
    let script = cmds
        .iter()
        .map(|c| shell_join(c))
        .collect::<Vec<_>>()
        .join(" && ");
    vec!["sh".to_string(), "-c".to_string(), script]
}

/// What a finished command looks like.
#[derive(Debug, Clone)]
pub struct Output {
    pub code: i32,
    pub stdout: String,
    pub stderr: String,
}

impl Output {
    pub(crate) fn empty() -> Self {
        Output {
            code: 0,
            stdout: String::new(),
            stderr: String::new(),
        }
    }
    fn not_found() -> Self {
        Output {
            code: 127,
            stdout: String::new(),
            stderr: String::new(),
        }
    }
}

#[derive(Debug)]
pub enum RunError {
    /// The binary is not on PATH (Python's FileNotFoundError).
    NotFound(String),
    /// check=true and the command exited non-zero (Python's CalledProcessError).
    Failed { code: i32, cmd: Vec<String> },
}

/// Run an external command, echoing it. Honors DRY_RUN. Never uses a shell.
pub fn run(cmd: &[String], check: bool, capture: bool) -> Result<Output, RunError> {
    run_opts(cmd, check, capture, None, &[])
}

/// How a spawned command's stdin is wired up.
pub enum Stdin {
    /// Inherit the parent's (Python's default).
    Inherit,
    /// /dev/null, so a child tool can never block on an interactive question.
    Null,
    /// Piped text (Python's `input=`).
    Text(String),
}

/// Like [`run`], plus stdin wiring and extra environment variables layered on the
/// inherited environment. `winiso` feeds `wimlib-imagex update` this way and sets
/// `WIMLIB_IMAGEX_IGNORE_CASE`; flash copies ISO trees with `mcopy` on a null stdin
/// and `MTOOLS_SKIP_CHECK=1`.
pub fn run_with(
    cmd: &[String],
    check: bool,
    capture: bool,
    stdin: Stdin,
    extra_env: &[(&str, &str)],
) -> Result<Output, RunError> {
    run_inner(cmd, check, capture, stdin, extra_env)
}

/// Like [`run`], plus optional stdin text (Python's `input=`) and extra environment
/// variables layered on the inherited environment. `winiso` feeds `wimlib-imagex update`
/// this way and sets `WIMLIB_IMAGEX_IGNORE_CASE`.
pub fn run_opts(
    cmd: &[String],
    check: bool,
    capture: bool,
    stdin_text: Option<&str>,
    extra_env: &[(&str, &str)],
) -> Result<Output, RunError> {
    let stdin = match stdin_text {
        Some(text) => Stdin::Text(text.to_string()),
        None => Stdin::Inherit,
    };
    run_inner(cmd, check, capture, stdin, extra_env)
}

/// A child this process spawned that has not been reaped yet. The pidfd binds
/// the entry to the exact process, so the flash cancel reaper can never signal
/// an unrelated process that reused the PID (the kill(pid) reuse race).
#[derive(Clone)]
struct TrackedChild {
    pid: libc::pid_t,
    pidfd: libc::c_int,
}

/// Children this process spawned that have not been reaped yet. The flash
/// cancel reaper polls this so it can wait for child tools WITHOUT waitpid:
/// each child's exit status belongs to the code that spawned it.
static CHILDREN: Mutex<Vec<TrackedChild>> = Mutex::new(Vec::new());
/// Serializes "check shutdown -> spawn -> register" so a cancellation that
/// lands in the middle cannot slip past the reaper (the spawn/register gap).
static SPAWN_LOCK: Mutex<()> = Mutex::new(());
static SHUTDOWN: AtomicBool = AtomicBool::new(false);

fn pidfd_open(pid: libc::pid_t) -> libc::c_int {
    unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) as libc::c_int }
}

/// Deliver `sig` to the process behind `pidfd`; signal 0 only probes liveness.
fn pidfd_send_signal(pidfd: libc::c_int, sig: libc::c_int) -> bool {
    unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            pidfd,
            sig,
            std::ptr::null::<libc::c_void>(),
            0,
        ) == 0
    }
}

pub(crate) fn register_child(pid: u32) {
    let pid = pid as libc::pid_t;
    let pidfd = pidfd_open(pid);
    if let Ok(mut guard) = CHILDREN.lock() {
        guard.push(TrackedChild { pid, pidfd });
    }
}

pub(crate) fn unregister_child(pid: u32) {
    let pid = pid as libc::pid_t;
    if let Ok(mut guard) = CHILDREN.lock() {
        if let Some(pos) = guard.iter().position(|c| c.pid == pid) {
            let entry = guard.remove(pos);
            if entry.pidfd >= 0 {
                unsafe { libc::close(entry.pidfd) };
            }
        }
    }
}

/// True while any spawned child is still running. With a pidfd this is a
/// kernel probe of that exact process (signal 0); without one, fall back to /proc.
pub fn children_alive() -> bool {
    let Ok(guard) = CHILDREN.lock() else {
        return false;
    };
    guard.iter().any(|c| {
        if c.pidfd >= 0 {
            pidfd_send_signal(c.pidfd, 0)
        } else {
            Path::new(&format!("/proc/{}", c.pid)).exists()
        }
    })
}

/// The tracked child PIDs (a snapshot; the reaper signals exactly these).
pub fn tracked_children() -> Vec<libc::pid_t> {
    CHILDREN
        .lock()
        .map(|g| g.iter().map(|c| c.pid).collect())
        .unwrap_or_default()
}

/// Signal exactly one tracked child by pid. The pidfd binds the signal to the
/// exact process even after it has been reaped, so a PID that was reused in
/// the meantime can never be signalled; the bare-kill fallback (kernels
/// without pidfd_open) only fires while the child is still registered, and
/// /proc/<pid> existing means it has not been reaped yet, so the pid is still
/// ours. Used by query()'s timeout, which kills after its wait thread may
/// already have reaped the child.
pub(crate) fn signal_child(pid: u32, sig: libc::c_int) {
    let pid = pid as libc::pid_t;
    let Ok(guard) = CHILDREN.lock() else {
        return;
    };
    let Some(child) = guard.iter().find(|c| c.pid == pid) else {
        return;
    };
    if child.pidfd >= 0 {
        pidfd_send_signal(child.pidfd, sig);
    } else if Path::new(&format!("/proc/{pid}")).exists() {
        unsafe { libc::kill(pid, sig) };
    }
}

/// Signal exactly the tracked children — never a whole process group, which
/// could reach unrelated processes sharing it. Each signal goes through the
/// child's pidfd, so it reaches the exact process even if the PID was reused.
/// The registry lock is HELD while signaling, so a concurrent unregister
/// cannot close a pidfd (and let its number be reused) mid-signal.
pub fn signal_tracked_children(sig: libc::c_int) {
    let Ok(guard) = CHILDREN.lock() else {
        return;
    };
    for c in guard.iter() {
        if c.pidfd >= 0 {
            pidfd_send_signal(c.pidfd, sig);
        } else {
            unsafe { libc::kill(c.pid, sig) };
        }
    }
}

/// True once cancellation has begun; from then on new tool spawns are refused.
pub fn shutdown_started() -> bool {
    SHUTDOWN.load(Ordering::SeqCst)
}

/// Begin shutdown: refuse all further tool spawns. The flash cancel reaper
/// calls this before signaling so no tool can start after the signal round.
pub fn begin_shutdown() {
    let _guard = SPAWN_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    SHUTDOWN.store(true, Ordering::SeqCst);
}

/// A "dry-run" test once started a real `pkexec pacman -Syu` on the owner's PC.
/// In unit tests these names panic instead of starting; use `runner::FakeRunner`.
/// ponytail: it sees the program name only, not what a `sh -c` script calls, and
/// not the few spawns in linuxiso.rs that skip spawn_tracked.
#[cfg(test)]
pub(crate) fn refuse_system_changers(command: &Command) {
    let program = Path::new(command.get_program())
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned();
    let escalates = ["pkexec", "sudo", "doas", "su"].contains(&program.as_str());
    let manages = PKG_BINARIES.iter().any(|(b, _)| *b == program)
        || ["xbps-remove", "flatpak", "systemctl", "ufw"].contains(&program.as_str());
    assert!(
        !escalates && !manages,
        "a unit test tried to really run {program}"
    );
}

/// Spawn a command and register it as a tracked child atomically with respect
/// to cancellation: either shutdown has not begun and the child is registered
/// before this returns, or it has and no child is started at all.
pub(crate) fn spawn_tracked(command: &mut Command) -> std::io::Result<Child> {
    #[cfg(test)]
    refuse_system_changers(command);
    let _guard = SPAWN_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if SHUTDOWN.load(Ordering::SeqCst) {
        return Err(std::io::Error::new(
            std::io::ErrorKind::Interrupted,
            "cancel: shutdown in progress, refusing to start a new tool",
        ));
    }
    let child = command.spawn()?;
    register_child(child.id());
    Ok(child)
}

/// Children must not inherit this process's blocked signal mask: flash's cancel
/// path blocks SIGTERM so it can sigwait for it, and a child that inherited the
/// block would ignore the SIGTERM that is supposed to stop it.
pub(crate) fn reset_sigmask(command: &mut Command) {
    // LOCK_BLOCK_DEVICE=1 would make sfdisk try to take the block-device lock
    // this process already holds on the target and hang; never let it reach a child.
    command.env_remove("LOCK_BLOCK_DEVICE");
    #[cfg(unix)]
    unsafe {
        use std::os::unix::process::CommandExt;
        command.pre_exec(|| {
            let mut empty: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut empty);
            libc::pthread_sigmask(libc::SIG_SETMASK, &empty, std::ptr::null_mut());
            Ok(())
        });
    }
}

fn run_inner(
    cmd: &[String],
    check: bool,
    capture: bool,
    stdin: Stdin,
    extra_env: &[(&str, &str)],
) -> Result<Output, RunError> {
    echo(cmd, capture);
    if dry_run() {
        return Ok(Output::empty());
    }
    exec(cmd, check, capture, stdin, extra_env, false)
}

/// Print the `$ cmd` line. Captured commands feed --json listings, so their
/// echo must stay off stdout.
pub(crate) fn echo(cmd: &[String], capture: bool) {
    let line = format!("$ {}", shell_join(cmd));
    if capture {
        let _ = writeln!(std::io::stderr(), "{line}");
    } else {
        let _ = writeln!(std::io::stdout(), "{line}");
        let _ = std::io::stdout().flush();
    }
}

/// A child's stdout that writes to this process's stderr, without capturing.
fn child_stdout_to_stderr(cmd: &[String]) -> Result<Stdio, RunError> {
    use std::os::fd::{FromRawFd, OwnedFd};
    let fd = unsafe { libc::dup(libc::STDERR_FILENO) };
    if fd < 0 {
        return Err(RunError::Failed {
            code: 1,
            cmd: cmd.to_vec(),
        });
    }
    Ok(unsafe { Stdio::from(OwnedFd::from_raw_fd(fd)) })
}

/// Really start the command: no echo, no dry-run check. Callers go through
/// [`run`] or a `runner::Runner`, which do both first.
pub(crate) fn exec(
    cmd: &[String],
    check: bool,
    capture: bool,
    stdin: Stdin,
    extra_env: &[(&str, &str)],
    stdout_stderr: bool,
) -> Result<Output, RunError> {
    let stdin_text: Option<&str> = match &stdin {
        Stdin::Text(text) => Some(text.as_str()),
        _ => None,
    };
    let mut command = Command::new(&cmd[0]);
    command.args(&cmd[1..]);
    for (key, value) in extra_env {
        command.env(key, value);
    }
    match &stdin {
        Stdin::Null => {
            command.stdin(Stdio::null());
        }
        Stdin::Text(_) => {
            command.stdin(Stdio::piped());
        }
        Stdin::Inherit => {}
    }
    reset_sigmask(&mut command);
    if capture {
        // Like Python's stdout=PIPE: only stdout is captured; stderr inherits.
        command.stdout(Stdio::piped());
    } else if stdout_stderr {
        command.stdout(child_stdout_to_stderr(cmd)?);
    }
    let mut child = match spawn_tracked(&mut command) {
        Ok(child) => child,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(RunError::NotFound(cmd[0].clone()));
        }
        // Cancellation began before this tool could start: report 143 like a
        // killed command; the caller's cancel path exits 143 as well.
        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {
            return Err(RunError::Failed {
                code: 143,
                cmd: cmd.to_vec(),
            });
        }
        // e.g. no execute permission: Python raises and exits 1; do the same, one line.
        Err(_) => {
            return Err(RunError::Failed {
                code: 1,
                cmd: cmd.to_vec(),
            });
        }
    };
    let child_id = child.id();
    // Write stdin on another thread so a full stdout pipe cannot deadlock the child.
    let writer = match stdin_text {
        Some(text) => {
            let sin = child.stdin.take();
            let text = text.to_owned();
            match std::thread::Builder::new().spawn(move || {
                if let Some(mut sin) = sin {
                    let _ = sin.write_all(text.as_bytes());
                }
            }) {
                Ok(handle) => Some(handle),
                Err(_) => {
                    // No thread for the writer: terminate and reap the child,
                    // then report through the normal command-error path.
                    let _ = child.kill();
                    let _ = child.wait();
                    unregister_child(child_id);
                    return Err(RunError::Failed {
                        code: 1,
                        cmd: cmd.to_vec(),
                    });
                }
            }
        }
        None => None,
    };
    let stdout = if capture {
        use std::io::Read;
        let mut buf = Vec::new();
        if let Some(mut out) = child.stdout.take() {
            let _ = out.read_to_end(&mut buf);
        }
        Some(buf)
    } else {
        None
    };
    let status = match child.wait() {
        Ok(status) => status,
        Err(_) => {
            if let Some(writer) = writer {
                let _ = writer.join();
            }
            unregister_child(child_id);
            return Err(RunError::Failed {
                code: 1,
                cmd: cmd.to_vec(),
            });
        }
    };
    if let Some(writer) = writer {
        let _ = writer.join();
    }
    unregister_child(child_id);
    let out = Output {
        code: status.code().unwrap_or(1),
        stdout: stdout
            .map(|b| String::from_utf8_lossy(&b).into_owned())
            .unwrap_or_default(),
        stderr: String::new(),
    };
    if check && out.code != 0 {
        return Err(RunError::Failed {
            code: out.code,
            cmd: cmd.to_vec(),
        });
    }
    Ok(out)
}

/// Run a read-only command and return its result. Never dry-runs and never raises.
pub fn query(cmd: &[String], timeout: Duration) -> Output {
    let mut command = Command::new(&cmd[0]);
    command
        .args(&cmd[1..])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    reset_sigmask(&mut command);
    let child = match spawn_tracked(&mut command) {
        Ok(c) => c,
        Err(_) => return Output::not_found(),
    };
    let pid = child.id();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let out = child.wait_with_output();
        unregister_child(pid);
        let _ = tx.send(out);
    });
    match rx.recv_timeout(timeout) {
        Ok(Ok(output)) => Output {
            // Like subprocess.returncode, keep a signal distinct from exit 1
            // (a warning for 7z, whose partial listing must never authorize a flash).
            code: output.status.code().unwrap_or_else(|| {
                use std::os::unix::process::ExitStatusExt;
                -output.status.signal().unwrap_or(1)
            }),
            stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        },
        // Timed out or the wait failed: same answer Python gives (127).
        _ => {
            // Kill through the child's pidfd, not the bare PID: the wait thread
            // may have reaped it in the meantime, and a reused PID must never
            // be signalled.
            #[cfg(unix)]
            signal_child(pid, libc::SIGKILL);
            Output::not_found()
        }
    }
}

/// Write a temporary path beside `path`; commit() replaces path only on success.
/// Like Python's atomic_output(): the old file survives a failed block.
pub struct AtomicOutput {
    path: PathBuf,
    partial: PathBuf,
    committed: bool,
}

impl AtomicOutput {
    pub fn new(path: &Path) -> std::io::Result<Self> {
        // Append the suffix to the OsString, not path.display(): non-UTF-8 path bytes survive.
        let mut partial = path.as_os_str().to_os_string();
        partial.push(format!(".{}.partial", std::process::id()));
        let partial = PathBuf::from(partial);
        let _ = std::fs::remove_file(&partial);
        Ok(AtomicOutput {
            path: path.to_path_buf(),
            partial,
            committed: false,
        })
    }

    pub fn partial(&self) -> &Path {
        &self.partial
    }

    pub fn commit(mut self) -> std::io::Result<()> {
        std::fs::rename(&self.partial, &self.path)?;
        self.committed = true;
        Ok(())
    }
}

impl Drop for AtomicOutput {
    fn drop(&mut self) {
        if !self.committed {
            let _ = std::fs::remove_file(&self.partial);
        }
    }
}

/// println! without the panic: when stdout cannot be written (full disk,
/// closed pipe) Rust's println! panics with exit 101, while Python's print
/// raises OSError and exits 1. One stderr line and exit 1 instead.
#[macro_export]
macro_rules! outln {
    ($($arg:tt)*) => {{
        use std::io::Write as _;
        if let Err(e) = writeln!(std::io::stdout(), $($arg)*) {
            let _ = writeln!(std::io::stderr(), "tuxutil: cannot write to stdout: {e}");
            std::process::exit(1);
        }
    }};
}

/// The machine-readable progress line, clamped to the 0-100 the GUI expects.
pub fn progress_line(percent: i64, message: &str) -> String {
    let clamped = percent.clamp(0, 100);
    format!("@progress {clamped} {message}")
}

pub fn progress(percent: i64, message: &str) {
    crate::outln!("{}", progress_line(percent, message));
    let _ = std::io::stdout().flush();
}

/// Argv prefix that re-invokes this binary, e.g. under pkexec. The Rust binary
/// is self-contained, so unlike Python's `python -I -c ...` no path is needed.
/// Argv prefix that re-invokes this binary, e.g. under pkexec/sudo. The Rust
/// binary is self-contained, so unlike Python's `python -I -c ...` no path is needed.
///
/// The path must be resolved HERE, in this process: a literal "/proc/self/exe"
/// would resolve to the escalation binary (sudo) in the root child, not to us.
/// A binary path that is not valid UTF-8 cannot be represented in a String argv,
/// so instead of silently corrupting it we refuse with a clear error.
pub fn self_cmd() -> Result<Vec<String>, String> {
    let exe =
        std::env::current_exe().map_err(|e| format!("cannot locate the running binary: {e}"))?;
    // Resolve any remaining symlinks now, so the root child gets the real path.
    let resolved = std::fs::canonicalize(&exe).unwrap_or(exe);
    match resolved.to_str() {
        Some(s) => Ok(vec![s.to_string()]),
        None => Err(format!(
            "cannot re-exec tuxutil: its binary path is not valid UTF-8 ({resolved:?})"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_common::write_stub;
    use std::sync::{Mutex, OnceLock};

    /// Env-mutating tests (PATH, DISPLAY, DRY_RUN) must not run concurrently.
    /// A poisoned lock is fine: the panicking test already reported its failure.
    fn env_lock() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| Mutex::new(()))
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

    struct TempDir(PathBuf);
    impl TempDir {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "tuxutil-sys-test-{}-{}-{}",
                tag,
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            TempDir(dir)
        }
        fn path(&self) -> &Path {
            &self.0
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// Run f with PATH replaced by just the stub dir, so probes see only stubs.
    fn with_path<T>(dir: &Path, f: impl FnOnce() -> T) -> T {
        let old = std::env::var_os("PATH").unwrap_or_default();
        std::env::set_var("PATH", dir.as_os_str());
        let out = f();
        std::env::set_var("PATH", old);
        out
    }

    #[test]
    fn parse_os_release_quoted_values_and_comments() {
        let got = parse_os_release("# c\nNAME=\"Foo Bar\"\nID=foo\nEMPTY=\n");
        assert_eq!(got.get("NAME").unwrap(), "Foo Bar");
        assert_eq!(got.get("ID").unwrap(), "foo");
        assert_eq!(got.get("EMPTY").unwrap(), "");
    }

    #[test]
    fn parse_os_release_skips_unbalanced_quote() {
        let got = parse_os_release("ID=arch\nPRETTY_NAME=\"Foo\n");
        assert_eq!(got.len(), 1);
        assert_eq!(got.get("ID").unwrap(), "arch");
    }

    #[test]
    fn detect_maps_families() {
        let cases = [
            ("ID=cachyos\nID_LIKE=arch\n", "arch"),
            ("ID=ubuntu\nID_LIKE=debian\n", "debian"),
            ("ID=somederivative\nID_LIKE=\"ubuntu debian\"\n", "debian"),
            ("ID=nobara\nID_LIKE=\"rhel fedora\"\n", "fedora"),
            (
                "ID=\"opensuse-tumbleweed\"\nID_LIKE=\"opensuse suse\"\n",
                "suse",
            ),
            ("ID=nixos\n", "nixos"),
        ];
        let tmp = TempDir::new("detect");
        for (i, (text, family)) in cases.iter().enumerate() {
            let f = tmp.path().join(format!("os-release-{i}"));
            std::fs::write(&f, text).unwrap();
            assert_eq!(detect_from(f.to_str().unwrap()).family, *family, "{text}");
        }
    }

    #[test]
    fn detect_falls_back_to_probed_package_manager() {
        let _g = env_lock();
        let tmp = TempDir::new("probe");
        write_stub(tmp.path(), "apt-get", "exit 0");
        let f = tmp.path().join("os-release");
        std::fs::write(&f, "ID=weirddistro\nPRETTY_NAME=\"Weird Linux\"\n").unwrap();
        let got = with_path(tmp.path(), || detect_from(f.to_str().unwrap()));
        assert_eq!(
            (got.id.as_str(), got.name.as_str(), got.family.as_str()),
            ("weirddistro", "Weird Linux", "debian")
        );
    }

    #[test]
    fn detect_missing_file_and_no_manager_is_unknown() {
        let _g = env_lock();
        let tmp = TempDir::new("empty");
        let got = with_path(tmp.path(), || detect_from("/nonexistent-os-release"));
        assert_eq!(
            (got.id.as_str(), got.family.as_str()),
            ("unknown", "unknown")
        );
    }

    #[test]
    fn tool_package_lookup() {
        assert_eq!(tool_package("wimlib-imagex", "debian"), "wimtools");
        assert_eq!(tool_package("mksquashfs", "arch"), "squashfs-tools");
        assert_eq!(tool_package("xorriso", "fedora"), "xorriso");
        assert_eq!(tool_package("sfdisk", "debian"), "fdisk");
        assert_eq!(tool_package("sfdisk", "arch"), "util-linux");
    }

    #[test]
    fn every_family_can_update_install_remove() {
        for family in FAMILIES {
            assert!(install_cmd(family).is_some(), "{family} install");
            assert!(remove_cmd(family).is_some(), "{family} remove");
            assert!(update_cmds(family).is_some(), "{family} update");
        }
        assert!(install_cmd("nixos").is_none());
        assert!(update_cmds("unknown").is_none());
    }

    #[test]
    fn shell_join_quotes_like_shlex() {
        let cmd: Vec<String> = ["sh", "-c", "apt-get update && apt-get dist-upgrade -y"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(
            shell_join(&cmd),
            "sh -c 'apt-get update && apt-get dist-upgrade -y'"
        );
        let cmd: Vec<String> = ["ufw", "allow", "22/tcp"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(shell_join(&cmd), "ufw allow 22/tcp");
        let cmd: Vec<String> = vec!["echo".into(), "it's".into()];
        assert_eq!(shell_join(&cmd), "echo 'it'\\''s'");
    }

    #[test]
    fn sh_all_joins_commands_under_one_escalation() {
        let cmds = vec![
            vec!["ufw".to_string(), "allow".to_string(), "22/tcp".to_string()],
            vec![
                "ufw".to_string(),
                "--force".to_string(),
                "enable".to_string(),
            ],
        ];
        let got = as_root_impl(sh_all(&cmds), 1000, false, true, |b| b == "sudo").unwrap();
        assert_eq!(
            got,
            vec!["sudo", "sh", "-c", "ufw allow 22/tcp && ufw --force enable"]
        );
    }

    #[test]
    fn as_root_picks_escalation() {
        let cmd = vec!["cmd".to_string(), "--flag".to_string()];
        // root needs no prefix
        assert_eq!(
            as_root_impl(cmd.clone(), 0, false, false, |_| false).unwrap(),
            cmd
        );
        // desktop with pkexec prefers pkexec over sudo
        let got = as_root_impl(cmd.clone(), 1000, true, false, |b| {
            b == "pkexec" || b == "sudo"
        })
        .unwrap();
        assert_eq!(got, vec!["pkexec", "cmd", "--flag"]);
        // headless falls back to sudo then doas
        assert_eq!(
            as_root_impl(cmd.clone(), 1000, false, false, |b| b == "sudo").unwrap(),
            vec!["sudo", "cmd", "--flag"]
        );
        assert_eq!(
            as_root_impl(cmd.clone(), 1000, false, false, |b| b == "doas").unwrap(),
            vec!["doas", "cmd", "--flag"]
        );
        // none available: error unless dry-run
        assert!(as_root_impl(cmd.clone(), 1000, false, false, |_| false).is_err());
        assert_eq!(
            as_root_impl(cmd.clone(), 1000, false, true, |_| false).unwrap(),
            vec!["cmd", "--flag"]
        );
    }

    #[test]
    fn desktop_session_ignores_empty_display_variables() {
        // UID-independent: as_root with euid 0 would return early and never pick an escalation.
        let _g = env_lock();
        let old_display = std::env::var_os("DISPLAY");
        let old_wayland = std::env::var_os("WAYLAND_DISPLAY");
        let set = |d: Option<&str>, w: Option<&str>| {
            match d {
                Some(v) => std::env::set_var("DISPLAY", v),
                None => std::env::remove_var("DISPLAY"),
            }
            match w {
                Some(v) => std::env::set_var("WAYLAND_DISPLAY", v),
                None => std::env::remove_var("WAYLAND_DISPLAY"),
            }
        };
        set(Some(""), None);
        assert!(!desktop_session());
        set(Some(""), Some("wayland-0"));
        assert!(desktop_session());
        set(Some(":0"), None);
        assert!(desktop_session());
        set(None, None);
        assert!(!desktop_session());
        match old_display {
            Some(v) => std::env::set_var("DISPLAY", v),
            None => std::env::remove_var("DISPLAY"),
        }
        match old_wayland {
            Some(v) => std::env::set_var("WAYLAND_DISPLAY", v),
            None => std::env::remove_var("WAYLAND_DISPLAY"),
        }
    }

    #[test]
    fn dry_run_run_prints_and_does_not_execute() {
        let _g = env_lock();
        set_dry_run(true);
        // A binary that does not exist is fine under dry-run: nothing runs.
        let cmd = vec!["no-such-binary-xyz".to_string(), "arg".to_string()];
        let out = run(&cmd, true, false).unwrap();
        assert_eq!(out.code, 0);
        set_dry_run(false);
    }

    #[test]
    fn run_executes_and_reports_failures() {
        let _g = env_lock();
        let tmp = TempDir::new("run");
        write_stub(tmp.path(), "stub-ok", "echo hi; exit 0");
        write_stub(tmp.path(), "stub-bad", "exit 3");
        let ok = vec!["stub-ok".to_string()];
        let bad = vec!["stub-bad".to_string()];
        with_path(tmp.path(), || {
            let out = run(&ok, true, true).unwrap();
            assert_eq!(out.code, 0);
            assert_eq!(out.stdout.trim(), "hi");
            // check=false reports the code instead of failing
            let out = run(&bad, false, false).unwrap();
            assert_eq!(out.code, 3);
            // check=true maps to RunError::Failed
            match run(&bad, true, false) {
                Err(RunError::Failed { code, cmd }) => {
                    assert_eq!(code, 3);
                    assert_eq!(cmd, bad);
                }
                other => panic!("expected Failed, got {other:?}"),
            }
            // a missing binary is NotFound, not a zero exit
            match run(&["no-such-binary-xyz".to_string()], true, false) {
                Err(RunError::NotFound(name)) => assert_eq!(name, "no-such-binary-xyz"),
                other => panic!("expected NotFound, got {other:?}"),
            }
        });
    }

    #[test]
    fn tracked_children_are_signalable_by_pid_without_a_group_broadcast() {
        // The flash cancel reaper signals exactly these PIDs (never killpg):
        // register a real child, confirm it is tracked and alive, signal it,
        // and confirm the owner still reaps it.
        let _g = env_lock();
        let tmp = TempDir::new("children");
        // a CPU loop, like the query timeout stub: killed long before it ends
        write_stub(
            tmp.path(),
            "stub-forever",
            "i=0; while [ $i -lt 2000000000 ]; do i=$((i+1)); done",
        );
        with_path(tmp.path(), || {
            let mut child = Command::new("stub-forever").spawn().unwrap();
            let pid = child.id();
            register_child(pid);
            // Another test's wait thread may still hold its own registration,
            // so never assert the registry equals exactly this child.
            struct Unregister(u32);
            impl Drop for Unregister {
                fn drop(&mut self) {
                    unregister_child(self.0);
                }
            }
            let _unreg = Unregister(pid);
            assert!(children_alive(), "the child must be tracked as alive");
            assert!(
                tracked_children().contains(&(pid as libc::pid_t)),
                "the child must be tracked"
            );
            signal_tracked_children(libc::SIGTERM);
            // the OWNER reaps it: wait() must return the signal status
            let status = child.wait().unwrap();
            assert!(!status.success());
            drop(_unreg);
            assert!(
                !tracked_children().contains(&(pid as libc::pid_t)),
                "the child must be unregistered"
            );
        });
    }

    #[test]
    fn signal_child_signals_exactly_the_registered_child() {
        // query()'s timeout path kills through signal_child: the pidfd must
        // reach the exact child, and an unregistered pid must be a no-op.
        let _g = env_lock();
        let tmp = TempDir::new("sigchild");
        write_stub(
            tmp.path(),
            "stub-loop",
            "i=0; while [ $i -lt 2000000000 ]; do i=$((i+1)); done",
        );
        with_path(tmp.path(), || {
            let mut child = Command::new("stub-loop").spawn().unwrap();
            let pid = child.id();
            register_child(pid);
            struct Unregister(u32);
            impl Drop for Unregister {
                fn drop(&mut self) {
                    unregister_child(self.0);
                }
            }
            let _unreg = Unregister(pid);
            signal_child(pid, libc::SIGTERM);
            let status = child.wait().unwrap();
            assert!(!status.success(), "the pidfd signal must reach the child");
            drop(_unreg);
            // Unregistered: nothing is signalled. A live child with that pid
            // must survive signal_child, so the registry guard is what protects it.
            let mut other = Command::new("stub-loop").spawn().unwrap();
            signal_child(other.id(), libc::SIGTERM);
            assert!(
                matches!(other.try_wait(), Ok(None)),
                "an unregistered pid must not be signalled"
            );
            let _ = other.kill();
            let _ = other.wait();
            // And the call itself must not panic for a pid that is not tracked at all.
            signal_child(pid, libc::SIGTERM);
        });
    }

    #[test]
    fn query_always_runs_even_under_dry_run() {
        // The plan requires this: query must execute with dry-run enabled
        // (a stub tool on PATH proves it ran), so --dry-run listings still read disks.
        let _g = env_lock();
        let tmp = TempDir::new("query");
        write_stub(tmp.path(), "stub-query", "echo q-out");
        // PATH holds only the stubs, so `sleep` is not available: burn CPU with a
        // shell-builtin loop instead, long enough to actually hit the timeout.
        write_stub(
            tmp.path(),
            "stub-slow",
            "i=0; while [ $i -lt 3000000 ]; do i=$((i+1)); done",
        );
        set_dry_run(true);
        let out = with_path(tmp.path(), || {
            let out = query(&["stub-query".to_string()], Duration::from_secs(5));
            assert_eq!(out.code, 0);
            assert_eq!(out.stdout.trim(), "q-out");
            // missing binary: 127, never an error
            let out = query(&["no-such-binary-xyz".to_string()], Duration::from_secs(5));
            assert_eq!(out.code, 127);
            // timeout: killed, 127 — and it really took the timeout, not an instant 127
            let start = std::time::Instant::now();
            let out = query(&["stub-slow".to_string()], Duration::from_millis(300));
            assert_eq!(out.code, 127);
            assert!(
                start.elapsed() >= Duration::from_millis(250),
                "returned after {:?}",
                start.elapsed()
            );
            out
        });
        set_dry_run(false);
        assert_eq!(out.code, 127);
    }

    #[test]
    fn run_capture_pipes_only_stdout() {
        // capture=true must return the child's stdout while stdin/stderr stay
        // inherited (Python's stdout=PIPE); stderr must not land in Output.stderr.
        let _g = env_lock();
        let tmp = TempDir::new("capture");
        write_stub(tmp.path(), "stub-cap", "echo out; echo err >&2");
        let out = with_path(tmp.path(), || {
            run(&["stub-cap".to_string()], true, true).unwrap()
        });
        assert_eq!(out.code, 0);
        assert_eq!(out.stdout.trim(), "out");
        assert_eq!(out.stderr, "", "stderr must be inherited, not captured");
    }

    #[test]
    fn self_cmd_names_the_resolved_running_binary() {
        // The re-exec path must be a real file we can exec again — never a
        // /proc/self/exe-style path that an escalation binary would resolve to itself.
        let argv = self_cmd().expect("self_cmd");
        assert_eq!(argv.len(), 1);
        let path = Path::new(&argv[0]);
        assert!(path.is_absolute(), "{}", argv[0]);
        assert!(path.is_file(), "{}", argv[0]);
        assert!(!argv[0].contains("/proc/self"), "{}", argv[0]);
        // canonicalized: no symlink components left
        let canon = std::fs::canonicalize(path).unwrap();
        assert_eq!(canon.to_str().unwrap(), argv[0]);
    }

    #[test]
    fn progress_line_is_clamped_to_the_contract_range() {
        assert_eq!(progress_line(150, "high"), "@progress 100 high");
        assert_eq!(progress_line(-5, "low"), "@progress 0 low");
        assert_eq!(progress_line(42, "mid"), "@progress 42 mid");
    }

    #[test]
    fn atomic_output_keeps_old_file_until_commit() {
        let tmp = TempDir::new("atomic");
        let out = tmp.path().join("out.iso");
        std::fs::write(&out, "old").unwrap();
        {
            let ao = AtomicOutput::new(&out).unwrap();
            std::fs::write(ao.partial(), "half").unwrap();
            assert_eq!(std::fs::read_to_string(&out).unwrap(), "old");
            drop(ao); // failed block: partial removed, old file kept
        }
        assert_eq!(std::fs::read_to_string(&out).unwrap(), "old");
        assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 1);
        {
            let ao = AtomicOutput::new(&out).unwrap();
            std::fs::write(ao.partial(), "new").unwrap();
            ao.commit().unwrap();
        }
        assert_eq!(std::fs::read_to_string(&out).unwrap(), "new");
        assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 1);
    }
}
