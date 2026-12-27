use std::{
    io::{self, BufRead, BufReader, Read},
    os::unix::process::CommandExt,
    process::{Child, Command, Stdio},
    sync::mpsc::{self, Receiver, Sender},
    thread,
    time::{Duration, Instant},
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum JobKind {
    Normal,
    Root,
    Flash,
}

pub enum Success {
    None,
    Reload,
    Saved,
    FlashImage(String),
}

pub struct JobSpec {
    pub args: Vec<String>,
    pub title: String,
    pub kind: JobKind,
    pub env: Vec<(String, String)>,
    pub on_success: Success,
}

pub fn split_password(args: Vec<String>) -> (Vec<String>, String) {
    let mut args = args.into_iter();
    let mut kept = Vec::new();
    let mut password = String::new();
    while let Some(arg) = args.next() {
        if arg == "--password" {
            password = args.next().unwrap_or_default();
        } else if let Some(value) = arg.strip_prefix("--password=") {
            password = value.into();
        } else {
            kept.push(arg);
        }
    }
    (kept, password)
}

fn mask_command_for_log(args: &[String]) -> String {
    let mut masked = Vec::new();
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        let lower = arg.to_ascii_lowercase();
        if lower.starts_with("https://") || lower.starts_with("http://") {
            let Ok(mut url) = reqwest::Url::parse(arg) else {
                masked.push("******".into());
                continue;
            };
            let _ = url.set_password(None);
            let _ = url.set_username("");
            url.set_fragment(None);
            url.set_query(url.query().filter(|s| !s.is_empty()).map(|_| "******"));
            masked.push(url.into());
        } else if arg.starts_with('-')
            && ["password", "secret", "token"]
                .iter()
                .any(|key| lower.contains(key))
        {
            if let Some((flag, _)) = arg.split_once('=') {
                masked.push(format!("{flag}=******"));
            } else {
                masked.push(arg.clone());
                if iter.next().is_some() {
                    masked.push("******".into());
                }
            }
        } else {
            masked.push(arg.clone());
        }
    }
    crate::system::shell_join(&masked)
}

pub(crate) fn positional(path: &str) -> String {
    if path.starts_with('-') {
        format!("./{path}")
    } else {
        path.into()
    }
}

pub(crate) fn format_size(value: impl ToString) -> String {
    let text = value.to_string();
    let raw = text.trim_matches('"');
    if matches!(raw, "" | "null") {
        return "0 B".into();
    }
    let Ok(mut n) = raw.parse::<f64>() else {
        return format!("{raw} B");
    };
    if n <= 0.0 {
        return "0 B".into();
    }
    for unit in ["B", "KB", "MB", "GB", "TB"] {
        if n < 1024.0 {
            return if matches!(unit, "B" | "KB") {
                format!("{} {unit}", n as u64)
            } else {
                format!("{n:.1} {unit}")
            };
        }
        n /= 1024.0;
    }
    format!("{n:.1} PB")
}

#[derive(Debug, PartialEq)]
enum Line {
    Progress(u8, String),
    Saved(String),
    Log(String),
    Ignore,
}

fn parse_line(raw: &str) -> Line {
    let line = raw.trim_end_matches(['\r', '\n']);
    if let Some(rest) = line.strip_prefix("@progress ") {
        if !raw.ends_with('\n') {
            return Line::Ignore;
        }
        let (n, msg) = rest.trim().split_once(' ').unwrap_or((rest.trim(), ""));
        return match n.parse::<i64>() {
            Ok(n) => Line::Progress(n.clamp(0, 100) as u8, msg.into()),
            Err(_) => Line::Ignore,
        };
    }
    if let Some(path) = line.strip_prefix("@saved ") {
        Line::Saved(path.into())
    } else {
        Line::Log(line.into())
    }
}

fn reader(pipe: impl Read + Send + 'static, tx: Sender<Line>) {
    thread::spawn(move || {
        let mut reader = BufReader::new(pipe);
        let mut buf = Vec::new();
        loop {
            buf.clear();
            match reader.read_until(b'\n', &mut buf) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    if tx.send(parse_line(&String::from_utf8_lossy(&buf))).is_err() {
                        break;
                    }
                }
            }
        }
    });
}

fn spawn(
    base: &[String],
    args: &[String],
    env: &[(String, String)],
    kind: JobKind,
) -> io::Result<Child> {
    let mut cmd = Command::new(&base[0]);
    cmd.args(&base[1..])
        .args(args)
        .env_remove("TUXUTIL_PASSWORD")
        .env_remove("TUXUTIL_DOWNLOAD_URL")
        .envs(env.iter().map(|(k, v)| (k, v)))
        .stdin(if kind == JobKind::Flash {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // Own process group, so a cancel also stops the job's helpers (7z, xorriso, curl).
    // Not for jobs that become root: sudo and doas may ask for the password in the terminal
    // TuxUtil was started from, and a background group is stopped the moment it tries.
    if kind == JobKind::Normal {
        cmd.process_group(0);
    }
    #[cfg(test)]
    {
        crate::system::refuse_system_changers(&cmd);
        let path = std::path::Path::new(cmd.get_program());
        assert_ne!(path.canonicalize().ok(), std::env::current_exe().ok());
        assert!(!matches!(
            path.file_name().and_then(|s| s.to_str()),
            Some("xdg-open" | "tuxutil")
        ));
        crate::test_common::allow_cancel(&mut cmd);
    }
    cmd.spawn()
}

pub type Answer = (i32, String, String);
pub fn query(base: &[String], args: &[String]) -> Answer {
    match spawn(base, args, &[], JobKind::Normal).and_then(Child::wait_with_output) {
        Ok(out) => (
            out.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&out.stdout).into_owned(),
            String::from_utf8_lossy(&out.stderr).into_owned(),
        ),
        Err(e) => (-1, String::new(), e.to_string()),
    }
}

#[derive(Default)]
pub struct Panel {
    pub log: std::collections::VecDeque<String>,
    pub visible: bool,
    pub progress: (u8, String),
    pub status: String,
    pub outcome: Option<Outcome>,
}
pub enum Outcome {
    Ok,
    Warn,
    Error,
}
impl Panel {
    pub fn append(&mut self, line: String) {
        if self.log.len() >= 3000 {
            self.log.pop_front();
        }
        self.log.push_back(line);
    }
    pub fn failed(&mut self, title: &str, code: i32) {
        self.status = format!("{title} failed with exit code {code}");
        self.outcome = Some(Outcome::Error);
        self.visible = true;
    }
}

/// How long a cancelled job gets to clean up (linuxiso stops its namespace job and
/// removes scratch) before its process group is killed.
const KILL_AFTER: Duration = Duration::from_secs(10);

pub struct Job {
    child: Child,
    lines: Receiver<Line>,
    pub kind: JobKind,
    title: String,
    success: Success,
    saved: Option<String>,
    cancelled: Option<Instant>,
    exited: Option<(Instant, i32)>,
    drained: bool,
}

impl Job {
    pub fn start(base: &[String], spec: JobSpec, panel: &mut Panel) -> Option<Self> {
        let JobSpec {
            args,
            title,
            kind,
            mut env,
            on_success,
        } = spec;
        let (args, password) = split_password(args);
        if !password.is_empty() {
            env.push(("TUXUTIL_PASSWORD".into(), password));
        }
        let shown = [&base[1..], &args].concat();
        panel.append(format!("$ tuxutil {}", mask_command_for_log(&shown)));
        panel.visible = true;
        panel.progress = (0, format!("Starting {title}…"));
        panel.status = format!("Running: {title}…");
        panel.outcome = None;
        let mut child = match spawn(base, &args, &env, kind) {
            Ok(child) => child,
            Err(e) => {
                panel.append(e.to_string());
                panel.failed(&title, -1);
                return None;
            }
        };
        let (tx, lines) = mpsc::channel();
        reader(child.stdout.take().unwrap(), tx.clone());
        reader(child.stderr.take().unwrap(), tx);
        Some(Self {
            child,
            lines,
            kind,
            title,
            success: on_success,
            saved: None,
            cancelled: None,
            exited: None,
            drained: false,
        })
    }

    pub fn can_cancel(&self) -> bool {
        self.kind != JobKind::Root && self.cancelled.is_none()
    }
    pub fn cancel(&mut self) {
        if !self.can_cancel() {
            return;
        }
        self.cancelled = Some(Instant::now());
        if self.kind == JobKind::Flash {
            self.child.stdin.take();
        } else {
            // SIGINT to the whole group, like Ctrl+C in a terminal: linuxiso forwards it to
            // its namespace job (its own group) and removes its scratch before exiting.
            self.signal_group(libc::SIGINT);
        }
    }

    /// Normal jobs only: their child leads its own process group (see spawn). Until it is
    /// reaped it is at least a zombie, so its pgid cannot be reused; after that nothing is
    /// signalled.
    fn signal_group(&self, sig: i32) {
        if self.exited.is_some() {
            return;
        }
        unsafe {
            libc::kill(-(self.child.id() as i32), sig);
        }
    }

    pub fn poll(&mut self, panel: &mut Panel) -> Option<Success> {
        if self.kind == JobKind::Normal && self.cancelled.is_some_and(|t| t.elapsed() >= KILL_AFTER)
        {
            self.signal_group(libc::SIGKILL);
        }
        // Drain both streams before finishing so a final @saved cannot race exit.
        self.drained = self.drained
            || loop {
                match self.lines.try_recv() {
                    Ok(Line::Progress(n, msg)) => panel.progress = (n, msg),
                    Ok(Line::Saved(path)) => {
                        panel.append(format!("@saved {path}"));
                        self.saved = Some(path);
                    }
                    Ok(Line::Log(line)) => panel.append(line),
                    Ok(Line::Ignore) => (),
                    Err(mpsc::TryRecvError::Empty) => break false,
                    Err(mpsc::TryRecvError::Disconnected) => break true,
                }
            };
        if self.exited.is_none() {
            self.exited = match self.child.try_wait() {
                Ok(None) => return None,
                Ok(Some(s)) => Some((Instant::now(), s.code().unwrap_or(-1))),
                Err(e) => {
                    panel.append(e.to_string());
                    Some((Instant::now(), -1))
                }
            };
        }
        let (at, code) = self.exited.unwrap();
        // A helper that outlived the job can hold the pipes open forever; once the
        // job itself has exited, give the readers a moment, then finish anyway.
        if !self.drained && at.elapsed() < Duration::from_millis(500) {
            return None;
        }
        if self.cancelled.is_some() && (code != 0 || self.kind != JobKind::Flash) {
            panel.status = format!("{} cancelled", self.title);
            panel.outcome = Some(Outcome::Warn);
        } else if code == 0 {
            panel.status = format!("{} completed successfully", self.title);
            panel.outcome = Some(Outcome::Ok);
            return Some(std::mem::replace(&mut self.success, Success::None));
        } else {
            panel.failed(&self.title, code);
        }
        // A half-done install or tweak still changed things: reload the list anyway.
        match self.success {
            Success::Reload => Some(Success::Reload),
            _ => Some(Success::None),
        }
    }
    pub fn saved(&mut self) -> Option<String> {
        self.saved.take()
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        if self.kind == JobKind::Normal && self.exited.is_none() {
            // Closing the window: let the job clean up like a cancel, then make sure.
            self.signal_group(libc::SIGINT);
            let start = Instant::now();
            while matches!(self.child.try_wait(), Ok(None)) && start.elapsed() < KILL_AFTER {
                thread::sleep(Duration::from_millis(50));
            }
            if matches!(self.child.try_wait(), Ok(None)) {
                self.signal_group(libc::SIGKILL);
            }
            let _ = self.child.wait();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gui::tests::Stub;
    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn line_protocol() {
        assert_eq!(
            parse_line("@progress 110 done\r\n"),
            Line::Progress(100, "done".into())
        );
        assert_eq!(
            parse_line("@progress -4\n"),
            Line::Progress(0, String::new())
        );
        assert_eq!(parse_line("@progress bad x\n"), Line::Ignore);
        assert_eq!(parse_line("@progress 30 partial"), Line::Ignore);
        assert_eq!(
            parse_line("@saved file path\r\n"),
            Line::Saved("file path".into())
        );
        assert_eq!(parse_line("last\r"), Line::Log("last".into()));
    }
    #[test]
    fn secrets() {
        assert_eq!(
            split_password(args(&["--password", "a", "b", "--password=-x"])),
            (args(&["b"]), "-x".into())
        );
        assert_eq!(
            split_password(args(&["--password=a", "--password"])),
            (vec![], String::new())
        );
        let log = mask_command_for_log(&args(&[
            "--Password",
            "x",
            "--secret=y",
            "secret.iso",
            "https://me:pw@example.org/path?q=z#frag",
            "--token",
        ]));
        assert_eq!(log,"--Password '******' '--secret=******' secret.iso 'https://example.org/path?******' --token");
    }
    #[test]
    fn sizes_and_paths() {
        for (n, s) in [
            ("0", "0 B"),
            ("-1", "0 B"),
            ("bad", "bad B"),
            ("123", "123 B"),
            ("1536", "1 KB"),
            ("1572864", "1.5 MB"),
            ("1073741824", "1.0 GB"),
        ] {
            assert_eq!(format_size(n), s);
        }
        assert_eq!(positional("-a"), "./-a");
        assert_eq!(positional("a"), "a");
    }
    #[test]
    fn root_jobs_stay_in_the_terminals_process_group() {
        // Otherwise sudo cannot ask for the password there and hangs, uncancellable.
        let stub = Stub::new(
            "group",
            "read -r a b c d group e < /proc/$$/stat; echo $group",
        );
        let ours = unsafe { libc::getpgrp() }.to_string();
        for (kind, stays) in [
            (JobKind::Normal, false),
            (JobKind::Root, true),
            (JobKind::Flash, true),
        ] {
            let child = spawn(&stub.cli(), &[], &[], kind).unwrap();
            let out = child.wait_with_output().unwrap();
            let group = String::from_utf8(out.stdout).unwrap();
            assert_eq!(group.trim() == ours, stays, "{group} {ours}");
        }
    }
    #[test]
    fn stream_and_cancel() {
        let stub = Stub::new(
            "stream",
            r#"
            test "$TUXUTIL_PASSWORD" = " a " || exit 5
            test "$TUXUTIL_DOWNLOAD_URL" = "link" || exit 6
            echo '@progress 42 working'
            echo '@saved file.iso'
            case "$1" in
                wait) exec /bin/sleep 10 ;;
                orphan) /bin/sleep 30 & exit 0 ;;
                flash) read -r line; exit 1 ;;
                fail) exit 3 ;;
                killed) kill -9 $$ ;;
            esac
            printf last >&2"#,
        );
        for (arg, kind) in [
            ("done", JobKind::Normal),
            ("orphan", JobKind::Normal),
            ("wait", JobKind::Normal),
            ("flash", JobKind::Flash),
            ("fail", JobKind::Normal),
            ("killed", JobKind::Normal),
        ] {
            let mut panel = Panel::default();
            let mut job = Job::start(
                &stub.cli(),
                JobSpec {
                    args: args(&[arg, "--password", " a "]),
                    title: "Test".into(),
                    kind,
                    env: vec![("TUXUTIL_DOWNLOAD_URL".into(), "link".into())],
                    on_success: Success::Saved,
                },
                &mut panel,
            )
            .unwrap();
            let start = Instant::now();
            let result = loop {
                if let Some(result) = job.poll(&mut panel) {
                    break result;
                }
                if matches!(arg, "wait" | "flash") && job.saved.is_some() {
                    job.cancel();
                    assert!(!job.can_cancel());
                }
                assert!(start.elapsed() < Duration::from_secs(5));
                thread::sleep(Duration::from_millis(5));
            };
            assert_eq!(panel.progress, (42, "working".into()));
            assert_eq!(job.saved().as_deref(), Some("file.iso"));
            assert!(panel.log.contains(&"@saved file.iso".into()));
            if arg == "done" {
                assert!(matches!(result, Success::Saved));
                assert!(panel.log.contains(&"last".into()));
                assert_eq!(panel.status, "Test completed successfully");
            } else if arg == "orphan" {
                // The background sleep still holds stdout; the job must finish anyway.
                assert!(matches!(result, Success::Saved));
            } else if matches!(arg, "fail" | "killed") {
                let code = if arg == "fail" { 3 } else { -1 };
                assert_eq!(panel.status, format!("Test failed with exit code {code}"));
                assert!(matches!(result, Success::None)); // the saved file isn't used
            } else {
                assert_eq!(panel.status, "Test cancelled");
            }
        }
        assert_eq!(stub.log(), "done\norphan\nwait\nflash\nfail\nkilled\n");
    }
    #[test]
    fn an_exported_password_does_not_reach_the_job() {
        let stub = Stub::new("nopw", r#"test -z "${TUXUTIL_PASSWORD+x}" || exit 7"#);
        // Other tests in this process may run at the same time; restore whatever was there.
        let previous = std::env::var_os("TUXUTIL_PASSWORD");
        std::env::set_var("TUXUTIL_PASSWORD", "leaked");
        let child = spawn(&stub.cli(), &[], &[], JobKind::Normal);
        match previous {
            Some(value) => std::env::set_var("TUXUTIL_PASSWORD", value),
            None => std::env::remove_var("TUXUTIL_PASSWORD"),
        }
        let out = child.unwrap().wait_with_output().unwrap();
        assert_eq!(
            out.status.code(),
            Some(0),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    #[test]
    fn a_program_that_cannot_start_is_a_failure() {
        let gone = args(&["/nonexistent/stub"]);
        let (code, _, err) = query(&gone, &[]);
        assert_eq!(code, -1);
        assert!(!err.is_empty());
        let mut panel = Panel::default();
        let spec = JobSpec {
            args: args(&["update"]),
            title: "Test".into(),
            kind: JobKind::Normal,
            env: vec![],
            on_success: Success::None,
        };
        // No job, so the buttons that start the next one stay on.
        assert!(Job::start(&gone, spec, &mut panel).is_none());
        assert_eq!(panel.status, "Test failed with exit code -1");
        assert!(panel.visible);
    }
}
