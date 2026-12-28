//! The one seam between the app, tweak and update actions and the machine.
//!
//! Every command those actions run or ask goes through a [`Runner`]. The binary
//! uses [`RealRunner`]; unit tests use [`FakeRunner`], which records each argv
//! and starts nothing, so the real (not dry-run) path can be tested safely.

use std::io::IsTerminal;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::cli::CliErr;
use crate::system::{self, Output, RunError};

pub trait Runner {
    fn dry_run(&self) -> bool;
    /// Really start the command. Actions call [`Runner::run`] instead.
    fn exec(&self, cmd: &[String]) -> Result<(), RunError>;
    /// Like [`Runner::exec`], with the child's stdout on this process's stderr.
    fn exec_stderr(&self, cmd: &[String]) -> Result<(), RunError> {
        self.exec(cmd)
    }
    /// Run a read-only command. Never dry-runs and never fails (127 instead).
    fn query(&self, cmd: &[String], timeout: Duration) -> Output;
    /// True when binary is on PATH or in `extra_dirs` (colon-separated, may be "").
    fn has_in(&self, binary: &str, extra_dirs: &str) -> bool;
    fn euid(&self) -> u32;
    fn desktop(&self) -> bool;
    /// Can the user answer a question a command asks? Not when the window started us.
    fn terminal(&self) -> bool;

    fn has(&self, binary: &str) -> bool {
        self.has_in(binary, "")
    }

    /// Echo the command, then run it unless this is a dry run.
    fn run(&self, cmd: &[String]) -> Result<(), CliErr> {
        system::echo(cmd, false);
        if self.dry_run() {
            return Ok(());
        }
        Ok(self.exec(cmd)?)
    }

    /// Echo to stderr, then run with the child's stdout also on stderr.
    fn run_stderr(&self, cmd: &[String]) -> Result<(), CliErr> {
        system::echo(cmd, true);
        if self.dry_run() {
            return Ok(());
        }
        Ok(self.exec_stderr(cmd)?)
    }

    /// [`Runner::run`] as root, behind pkexec/sudo/doas when needed.
    fn run_as_root(&self, cmd: Vec<String>) -> Result<(), CliErr> {
        self.escalate_and_run(cmd, false)
    }

    /// [`Runner::run_as_root`], with the command echo and the child's stdout on stderr.
    fn run_as_root_stderr(&self, cmd: Vec<String>) -> Result<(), CliErr> {
        self.escalate_and_run(cmd, true)
    }

    fn escalate_and_run(&self, mut cmd: Vec<String>, to_stderr: bool) -> Result<(), CliErr> {
        if self.terminal() {
            cmd = system::let_apt_ask(cmd);
        }
        let cmd = system::as_root_impl(cmd, self.euid(), self.desktop(), self.dry_run(), |b| {
            self.has(b)
        })
        .map_err(CliErr::Msg)?;
        if to_stderr {
            self.run_stderr(&cmd)
        } else {
            self.run(&cmd)
        }
    }
}

pub struct RealRunner;

static INTERRUPTED: AtomicBool = AtomicBool::new(false);

extern "C" fn on_interrupt(_sig: i32) {
    INTERRUPTED.store(true, Ordering::Relaxed);
}

impl Runner for RealRunner {
    fn dry_run(&self) -> bool {
        system::dry_run()
    }

    fn exec(&self, cmd: &[String]) -> Result<(), RunError> {
        self.exec_with(cmd, false)
    }

    fn exec_stderr(&self, cmd: &[String]) -> Result<(), RunError> {
        self.exec_with(cmd, true)
    }

    fn query(&self, cmd: &[String], timeout: Duration) -> Output {
        system::query(cmd, timeout)
    }

    fn has_in(&self, binary: &str, extra_dirs: &str) -> bool {
        if extra_dirs.is_empty() {
            return system::which(binary).is_some();
        }
        let path = std::env::var("PATH").unwrap_or_default();
        system::which_in(binary, format!("{path}:{extra_dirs}").into()).is_some()
    }

    fn euid(&self) -> u32 {
        system::euid()
    }

    fn desktop(&self) -> bool {
        system::desktop_session()
    }

    fn terminal(&self) -> bool {
        std::io::stdin().is_terminal()
    }
}

impl RealRunner {
    fn exec_with(&self, cmd: &[String], stdout_stderr: bool) -> Result<(), RunError> {
        // Ctrl-C reaches the child too. Dying on it here would give the prompt back while
        // the package manager still works, or waits for an answer, as root. A handler and
        // not SIG_IGN, because the child would inherit that and never stop.
        let handler = on_interrupt as *const () as libc::sighandler_t;
        let old = unsafe { libc::signal(libc::SIGINT, handler) };
        if old == libc::SIG_IGN {
            unsafe { libc::signal(libc::SIGINT, old) }; // a script's background job
        }
        let result = system::exec(cmd, true, false, system::Stdin::Inherit, &[], stdout_stderr);
        unsafe { libc::signal(libc::SIGINT, old) };
        if INTERRUPTED.load(Ordering::Relaxed) {
            eprintln!("Interrupted.");
            std::process::exit(130);
        }
        result.map(|_| ())
    }
}

#[cfg(test)]
pub use fake::{argv, FakeRunner};

#[cfg(test)]
mod fake {
    use super::*;
    use std::cell::RefCell;

    pub fn argv(words: &[&str]) -> Vec<String> {
        words.iter().map(|w| w.to_string()).collect()
    }

    /// A desktop session of a normal user where every tool exists, so root
    /// commands come out as `pkexec ...`. Nothing is ever started.
    pub struct FakeRunner {
        pub dry_run: bool,
        pub euid: u32,
        pub desktop: bool,
        pub terminal: bool,
        /// Tools that count as missing.
        pub missing: Vec<&'static str>,
        /// Tools in /usr/sbin, which is not on this user's PATH.
        pub in_sbin: Vec<&'static str>,
        /// (start of the joined argv, exit code, stdout); the first match answers.
        pub answers: Vec<(&'static str, i32, &'static str)>,
        /// Exit code of a query no answer matches.
        pub other_queries: i32,
        /// A command whose joined argv contains this text fails with this code.
        pub fails: Option<(&'static str, i32)>,
        pub queried: RefCell<Vec<Vec<String>>>,
        /// What would have really run, in order.
        pub executed: RefCell<Vec<Vec<String>>>,
    }

    impl FakeRunner {
        pub fn desktop_user() -> Self {
            FakeRunner {
                dry_run: false,
                euid: 1000,
                desktop: true,
                terminal: false,
                missing: Vec::new(),
                in_sbin: Vec::new(),
                answers: Vec::new(),
                other_queries: 1,
                fails: None,
                queried: RefCell::default(),
                executed: RefCell::default(),
            }
        }

        pub fn executed(&self) -> Vec<Vec<String>> {
            self.executed.borrow().clone()
        }
    }

    impl Runner for FakeRunner {
        fn dry_run(&self) -> bool {
            self.dry_run
        }

        fn exec(&self, cmd: &[String]) -> Result<(), RunError> {
            self.executed.borrow_mut().push(cmd.to_vec());
            match self.fails {
                Some((text, code)) if cmd.join(" ").contains(text) => Err(RunError::Failed {
                    code,
                    cmd: cmd.to_vec(),
                }),
                _ => Ok(()),
            }
        }

        fn query(&self, cmd: &[String], _timeout: Duration) -> Output {
            self.queried.borrow_mut().push(cmd.to_vec());
            let line = cmd.join(" ");
            let (code, stdout) = self
                .answers
                .iter()
                .find(|(start, _, _)| line.starts_with(start))
                .map_or((self.other_queries, ""), |(_, code, out)| (*code, *out));
            Output {
                code,
                stdout: stdout.into(),
                stderr: String::new(),
            }
        }

        fn has_in(&self, binary: &str, extra_dirs: &str) -> bool {
            let seen = extra_dirs.split(':').any(|dir| dir == "/usr/sbin");
            !self.missing.contains(&binary) && (seen || !self.in_sbin.contains(&binary))
        }

        fn euid(&self) -> u32 {
            self.euid
        }

        fn desktop(&self) -> bool {
            self.desktop
        }

        fn terminal(&self) -> bool {
            self.terminal
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_executes_and_a_dry_run_executes_nothing() {
        let mut runner = FakeRunner::desktop_user();
        runner.run(&argv(&["tool", "arg"])).unwrap();
        assert_eq!(runner.executed(), [argv(&["tool", "arg"])]);
        runner = FakeRunner::desktop_user();
        runner.dry_run = true;
        runner.run(&argv(&["tool", "arg"])).unwrap();
        runner.run_as_root(argv(&["tool", "arg"])).unwrap();
        assert!(runner.executed().is_empty());
    }

    #[test]
    fn run_as_root_escalates_the_way_the_session_needs() {
        let root = |change: fn(&mut FakeRunner)| {
            let mut runner = FakeRunner::desktop_user();
            change(&mut runner);
            let result = runner.run_as_root(argv(&["tool"]));
            (result.is_ok(), runner.executed())
        };
        assert_eq!(root(|_| ()), (true, vec![argv(&["pkexec", "tool"])]));
        assert_eq!(
            root(|r| r.desktop = false),
            (true, vec![argv(&["sudo", "tool"])])
        );
        assert_eq!(root(|r| r.euid = 0), (true, vec![argv(&["tool"])]));
        // No way to become root: an error, and the bare command must not run.
        assert_eq!(
            root(|r| r.missing = vec!["pkexec", "sudo", "doas"]),
            (false, vec![])
        );
    }

    #[test]
    fn has_in_also_looks_in_the_extra_folders() {
        // This test program can be started, and its folder is not on PATH.
        let exe = std::env::current_exe().unwrap();
        let name = exe.file_name().unwrap().to_str().unwrap();
        let dir = exe.parent().unwrap().to_str().unwrap();
        assert!(!RealRunner.has(name));
        assert!(RealRunner.has_in(name, &format!("/nonexistent:{dir}")));
    }

    #[test]
    #[should_panic(expected = "a unit test tried to really run pkexec")]
    fn the_real_runner_refuses_system_changers_in_unit_tests() {
        let _ = RealRunner.exec(&argv(&["pkexec", "true"]));
    }
}
