mod catalog;
mod doctor;
mod flash;
mod form;
mod iso_builder;
mod job;

use eframe::egui;
use job::{Answer, Job, JobKind, JobSpec, Outcome, Success};
use std::{collections::HashMap, sync::mpsc, thread, time::Duration};

const ROOT_JOB_BUSY: &str = "This job runs as root through your package manager. Stopping it halfway can leave your system half-updated, so it can't be cancelled. Wait for it to finish.";
const FLASH_BUSY: &str = "Wait for the USB flash to finish, or press Cancel and wait for it to stop. Then close this window.";

pub fn run(dry_run: bool) -> i32 {
    let mut cli = match crate::system::self_cmd() {
        Ok(cli) => cli,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };
    if dry_run {
        cli.push("--dry-run".into())
    }
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_app_id("tuxutil") // install.sh's tuxutil.desktop, for the taskbar icon
            .with_inner_size([1000., 720.])
            .with_min_inner_size([900., 600.]),
        ..Default::default()
    };
    let result = eframe::run_native(
        "TuxUtil",
        options,
        Box::new(move |cc| {
            cc.egui_ctx.set_theme(
                if std::env::var("TUXUTIL_THEME").as_deref() == Ok("light") {
                    egui::Theme::Light
                } else {
                    egui::Theme::Dark
                },
            );
            Ok(Box::new(App::new(cli, vec!["xdg-open".into()])))
        }),
    );
    match result {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("Cannot start TuxUtil: {e}");
            1
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Tab {
    Doctor,
    Apps,
    Tweaks,
    Updates,
    Windows,
    Linux,
    Flash,
}

/// query(key, args) delivers answer(key, (code, stdout, stderr)) to the calling
/// tab. Replacing a key drops the previous receiver, so only the newest answer
/// wins. Check job_running() before enabling actions. start_job(spec) runs one
/// CLI job, then dispatches Success to its original tab or Flash. open_url(url)
/// uses the injected browser command. Flash always reloads after completion.
struct Cx {
    cli: Vec<String>,
    opener: Vec<String>,
    tab: Tab,
    pending: HashMap<(Tab, &'static str), mpsc::Receiver<Answer>>,
    active: Option<(Tab, Job)>,
    panel: job::Panel,
}
impl Cx {
    fn query(&mut self, key: &'static str, args: Vec<String>) {
        let (tx, rx) = mpsc::channel();
        self.pending.insert((self.tab, key), rx);
        let cli = self.cli.clone();
        thread::spawn(move || {
            let _ = tx.send(job::query(&cli, &args));
        });
    }
    fn job_running(&self) -> bool {
        self.active.is_some()
    }
    fn start_job(&mut self, spec: JobSpec) {
        if !self.job_running() {
            self.active = Job::start(&self.cli, spec, &mut self.panel).map(|job| (self.tab, job));
        }
    }
    fn open_url(&mut self, url: &str) {
        if !url.starts_with("https://") && !url.starts_with("http://") {
            return;
        }
        let base = self.opener.clone();
        let url = url.to_owned();
        thread::spawn(move || {
            job::query(&base, &[url]);
        });
    }
}

fn json<T: serde::de::DeserializeOwned>((code, out, err): Answer) -> Result<T, String> {
    if code != 0 {
        return Err(format!(
            "Command exited with code {code}. {}",
            if err.is_empty() { out } else { err }
        ));
    }
    serde_json::from_str(&out).map_err(|e| format!("Invalid JSON from backend: {e}"))
}

struct App {
    cx: Cx,
    doctor: doctor::Doctor,
    apps: catalog::Catalog,
    tweaks: catalog::Catalog,
    windows: iso_builder::IsoBuilderTab,
    linux: iso_builder::IsoBuilderTab,
    flash: flash::FlashTab,
    closing: bool,
    close_when_idle: bool,
}

impl App {
    fn new(cli: Vec<String>, opener: Vec<String>) -> Self {
        let mut cx = Cx {
            cli,
            opener,
            tab: Tab::Doctor,
            pending: HashMap::new(),
            active: None,
            panel: Default::default(),
        };
        doctor::refresh(&mut cx);
        Self {
            cx,
            doctor: Default::default(),
            apps: catalog::Catalog::new("apps"),
            tweaks: catalog::Catalog::new("tweaks"),
            windows: iso_builder::IsoBuilderTab::new("winiso"),
            linux: iso_builder::IsoBuilderTab::new("linuxiso"),
            flash: flash::FlashTab::new(),
            closing: false,
            close_when_idle: false,
        }
    }

    fn poll(&mut self) {
        let cx = &mut self.cx;
        let flashing = cx
            .active
            .as_ref()
            .is_some_and(|(_, job)| job.kind == JobKind::Flash);
        cx.pending.retain(|&(tab, key), rx| {
            let answer = match rx.try_recv() {
                Ok(a) => a,
                Err(mpsc::TryRecvError::Empty) => return true,
                Err(_) => (-1, String::new(), "Query stopped".into()),
            };
            match tab {
                Tab::Doctor => self.doctor.answer(answer),
                Tab::Apps => self.apps.answer(answer),
                Tab::Tweaks => self.tweaks.answer(answer),
                Tab::Windows => self.windows.answer(key, answer),
                Tab::Linux => self.linux.answer(key, answer),
                Tab::Flash if !flashing => self.flash.answer(key, answer),
                _ => (),
            }
            false
        });
        let Some((_, job)) = &mut cx.active else {
            return;
        };
        let Some(action) = job.poll(&mut cx.panel) else {
            return;
        };
        let (owner, mut job) = cx.active.take().unwrap();
        self.closing = false;
        let current = cx.tab;
        cx.tab = owner;
        if flashing {
            self.flash.refresh(cx);
        }
        let worked = matches!(cx.panel.outcome, Some(Outcome::Ok));
        match action {
            Success::Reload => match owner {
                Tab::Doctor => doctor::refresh(cx),
                Tab::Apps => self.apps.job_done(cx, worked),
                Tab::Tweaks => self.tweaks.job_done(cx, worked),
                _ => (),
            },
            Success::FlashImage(path) => self.flash.set_image(path),
            Success::Saved => {
                if let Some(path) = job.saved() {
                    match owner {
                        Tab::Windows => self.windows.set_source(path, cx),
                        Tab::Linux => self.linux.set_source(path, cx),
                        _ => (),
                    }
                }
            }
            Success::None => (),
        }
        cx.tab = current;
    }

    fn close_request(&mut self, ctx: &egui::Context) {
        let Some((_, job)) = &mut self.cx.active else {
            if self.close_when_idle {
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
            return;
        };
        if ctx.input(|i| i.viewport().close_requested()) {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            self.closing = true;
        }
        if !self.closing {
            return;
        }
        let kind = job.kind;
        let modal = egui::Modal::new(egui::Id::unique("close")).show(ctx, |ui| {
            match kind {
                JobKind::Flash => ui.label(FLASH_BUSY),
                JobKind::Root => ui.label(ROOT_JOB_BUSY),
                JobKind::Normal if self.close_when_idle => {
                    ui.label("Stopping the job. The window closes when it has cleaned up.")
                }
                JobKind::Normal => {
                    ui.label("A job is still running. Closing will stop it. Close anyway?")
                }
            };
            if !self.close_when_idle
                && ui
                    .button(if kind == JobKind::Normal { "No" } else { "OK" })
                    .clicked()
            {
                self.closing = false;
            }
            // Cancel, not drop: the UI keeps painting while the job cleans up (poll kills
            // it after KILL_AFTER), then the line at the top closes the window.
            if kind == JobKind::Normal && !self.close_when_idle && ui.button("Yes").clicked() {
                job.cancel();
                self.close_when_idle = true;
            }
        });
        if modal.should_close() {
            self.closing = false;
        }
    }

    fn draw(&mut self, ui: &mut egui::Ui) {
        self.poll();
        self.close_request(ui.ctx());
        let cx = &mut self.cx;
        egui::Panel::left("sidebar")
            .exact_size(165.)
            .show(ui, |ui| {
                ui.heading("TuxUtil");
                for (section, items) in [
                    (
                        "SYSTEM",
                        &[
                            (Tab::Doctor, "Doctor"),
                            (Tab::Apps, "Apps"),
                            (Tab::Tweaks, "Tweaks"),
                            (Tab::Updates, "Updates"),
                        ][..],
                    ),
                    (
                        "IMAGES",
                        &[
                            (Tab::Windows, "Windows ISO"),
                            (Tab::Linux, "Linux ISO"),
                            (Tab::Flash, "Flash USB"),
                        ][..],
                    ),
                ] {
                    ui.add_space(16.);
                    ui.weak(section);
                    for &(tab, name) in items {
                        ui.selectable_value(&mut cx.tab, tab, name);
                    }
                }
                ui.with_layout(egui::Layout::bottom_up(egui::Align::Min), |ui| {
                    ui.weak(self.doctor.name());
                });
            });
        egui::Panel::bottom("job")
            .resizable(false)
            .show(ui, |ui| job_panel(ui, cx));
        egui::CentralPanel::default().show(ui, |ui| {
            ui.push_id(cx.tab, |ui| match cx.tab {
                Tab::Doctor => self.doctor.ui(ui, cx),
                Tab::Apps => self.apps.ui(ui, cx),
                Tab::Tweaks => self.tweaks.ui(ui, cx),
                Tab::Updates => doctor::updates(ui, cx),
                Tab::Windows => self.windows.ui(ui, cx),
                Tab::Linux => self.linux.ui(ui, cx),
                Tab::Flash => self.flash.ui(ui, cx),
            });
        });
        if cx.job_running() || !cx.pending.is_empty() {
            ui.ctx().request_repaint_after(Duration::from_millis(100));
        }
    }
}
impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _: &mut eframe::Frame) {
        self.draw(ui);
    }
}

fn job_panel(ui: &mut egui::Ui, cx: &mut Cx) {
    let p = &mut cx.panel;
    ui.horizontal_wrapped(|ui| {
        if ui
            .button(if p.visible { "Hide Log" } else { "Show Log" })
            .clicked()
        {
            p.visible = !p.visible;
        }
        if p.visible && ui.button("Clear Log").clicked() {
            p.log.clear();
        }
        if let Some((_, job)) = &mut cx.active {
            let button = ui.add_enabled(job.can_cancel(), egui::Button::new("Cancel"));
            if job.kind == JobKind::Root {
                button.on_disabled_hover_text(ROOT_JOB_BUSY);
            } else if button.clicked() {
                job.cancel();
                p.status = "Terminating job…".into();
                p.outcome = Some(Outcome::Warn);
            }
        }
        let color = match p.outcome {
            Some(Outcome::Ok) => ok_color(ui),
            Some(Outcome::Warn) => ui.visuals().warn_fg_color,
            Some(Outcome::Error) => ui.visuals().error_fg_color,
            None => ui.visuals().text_color(),
        };
        ui.colored_label(color, &p.status);
    });
    if cx.active.is_some() {
        let (n, msg) = &p.progress;
        ui.add(egui::ProgressBar::new(*n as f32 / 100.).text(format!("{n}% - {msg}")));
    }
    if p.visible {
        // By default it shrinks to four lines and to the width of the text, and the
        // mouse wheel does nothing beside the text.
        egui::ScrollArea::both()
            .max_height(180.)
            .min_scrolled_height(180.)
            .auto_shrink(false)
            .stick_to_bottom(true)
            .show_rows(
                ui,
                ui.text_style_height(&egui::TextStyle::Monospace),
                p.log.len(),
                |ui, range| {
                    for i in range {
                        ui.monospace(&p.log[i]);
                    }
                },
            );
    }
}
fn ok_color(ui: &egui::Ui) -> egui::Color32 {
    if ui.visuals().dark_mode {
        egui::Color32::LIGHT_GREEN
    } else {
        egui::Color32::DARK_GREEN
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{accesskit::Role, ViewportCommand, ViewportId};
    use egui_kittest::{
        kittest::{NodeT, Queryable},
        Harness,
    };
    use std::{fs, path::PathBuf, time::Instant};

    pub(super) struct Stub(PathBuf);
    impl Stub {
        pub fn new(name: &str, body: &str) -> Self {
            Self::build(name, body, false)
        }
        /// Like [`Stub::new`], but also records $TUXUTIL_DOWNLOAD_URL (one line)
        /// for jobs that pass the URL in env instead of argv.
        pub fn new_recording_url_env(name: &str, body: &str) -> Self {
            Self::build(name, body, true)
        }
        fn build(name: &str, body: &str, record_url_env: bool) -> Self {
            let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join(format!("target/gui-{name}-{}", std::process::id()));
            fs::create_dir_all(&dir).unwrap();
            let url_line = if record_url_env {
                "test -n \"$TUXUTIL_DOWNLOAD_URL\" && printf 'TUXUTIL_DOWNLOAD_URL=%s\\n' \"$TUXUTIL_DOWNLOAD_URL\" >> \"$0.log\"\n"
            } else {
                ""
            };
            let body = format!("printf '%s\\n' \"$*\" >> \"$0.log\"\n{url_line}{body}");
            crate::test_common::write_stub(&dir, "stub", &body);
            Self(dir)
        }
        pub fn cli(&self) -> Vec<String> {
            vec![self.0.join("stub").to_str().unwrap().into()]
        }
        pub fn log(&self) -> String {
            fs::read_to_string(self.0.join("stub.log")).unwrap_or_default()
        }
    }
    impl Drop for Stub {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn window(stub: &Stub) -> Harness<'static, App> {
        Harness::builder().with_size([1000., 720.]).build_ui_state(
            |ui, app: &mut App| app.draw(ui),
            App::new(stub.cli(), stub.cli()),
        )
    }

    pub(super) fn settle(h: &mut Harness<'_, App>) {
        h.run_steps(3);
        step_until(h, |app| !app.cx.job_running() && app.cx.pending.is_empty());
        h.run_steps(3);
    }

    fn step_until(h: &mut Harness<'_, App>, done: impl Fn(&App) -> bool) {
        let start = Instant::now();
        while !done(h.state()) {
            // Only here to stop a hang. A very busy PC once needed more than 5 seconds.
            assert!(start.elapsed() < Duration::from_secs(30));
            thread::sleep(Duration::from_millis(5));
            h.step();
        }
    }

    #[test]
    fn click_update_and_install() {
        let stub = Stub::new(
            "buttons",
            r#"case "$1 $2" in
            "doctor --json") echo '{"name":"Mint","id":"mint","family":"debian","missing":[]}' ;;
            "apps list") echo '[{"name":"Player","id":"p","available":true}]' ;;
            "apps install") test -e "$0.again" || { : > "$0.again"; exit 1; } ;; # fails once
        esac"#,
        );
        let mut h = window(&stub);
        settle(&mut h);
        // The tick survives the failed install and is gone after the one that worked,
        // so the third click has nothing to do.
        for label in [
            "Updates",
            "Run Update",
            "Apps",
            "Player (p)",
            "Install Selected",
            "Install Selected",
            "Install Selected",
        ] {
            h.get_by_label(label).click();
            settle(&mut h);
        }
        assert_eq!(
            stub.log(),
            "doctor --json\nupdate\napps list --json\n".to_owned()
                + &"apps install p\napps list --json\n".repeat(2)
        );
    }

    #[test]
    fn removing_apps_asks_first() {
        let stub = Stub::new(
            "remove",
            r#"case "$1 $2" in
            "doctor --json") echo '{}' ;;
            "apps list") echo '[{"name":"Player","id":"p","available":true},{"name":"Editor","id":"e","available":true}]' ;;
        esac"#,
        );
        let mut h = window(&stub);
        settle(&mut h);
        for label in ["Apps", "Player (p)", "Remove Selected"] {
            h.get_by_label(label).click();
            settle(&mut h);
        }
        // It lists the ticked app and no other.
        let question = "Remove these apps?\n\n• Player\n\n";
        h.get_by_label_contains(question);
        h.get_by_role_and_label(Role::Button, "No").click();
        settle(&mut h);
        assert!(h.query_by_label_contains(question).is_none());
        assert!(!stub.log().contains("remove"));

        h.get_by_label("Remove Selected").click();
        settle(&mut h);
        h.get_by_role_and_label(Role::Button, "Yes").click();
        h.step();
        let (_, job) = h.state().cx.active.as_ref().unwrap();
        assert!(job.kind == JobKind::Root);
        settle(&mut h);
        assert!(stub.log().ends_with("apps remove p\napps list --json\n"));
    }

    fn told_window(h: &Harness<'_, App>, command: ViewportCommand) -> bool {
        h.output().viewport_output[&ViewportId::ROOT]
            .commands
            .contains(&command)
    }

    /// Press the window's X. True if the app keeps the window open.
    fn press_x(h: &mut Harness<'_, App>) -> bool {
        let viewports = &mut h.input_mut().viewports;
        let window = viewports.get_mut(&ViewportId::ROOT).unwrap();
        window.events.push(egui::ViewportEvent::Close);
        h.step();
        told_window(h, ViewportCommand::CancelClose)
    }

    #[test]
    fn closing_during_a_job() {
        let ask = "A job is still running. Closing will stop it. Close anyway?";
        for (kind, text, stay) in [
            (JobKind::Normal, ask, "No"),
            (JobKind::Root, ROOT_JOB_BUSY, "OK"),
            (JobKind::Flash, FLASH_BUSY, "OK"),
        ] {
            // The job runs until stub.busy is gone, so it also ends when this test fails.
            let stub = Stub::new(
                "close",
                r#"
                test "$1" = work || exit 0
                trap 'echo cleaned up >> "$0.log"; exit 1' INT
                : > "$0.busy"
                while test -e "$0.busy"; do /bin/sleep 0.05; done"#,
            );
            let busy = stub.0.join("stub.busy");
            let mut h = window(&stub);
            settle(&mut h);
            assert!(!press_x(&mut h));

            h.state_mut().cx.start_job(JobSpec {
                args: vec!["work".into()],
                title: "Work".into(),
                kind,
                env: vec![],
                on_success: Success::None,
            });
            step_until(&mut h, |_| busy.exists());
            assert!(press_x(&mut h));
            h.run_steps(3);
            h.get_by_label(text);
            let cancel = h.get_by_label("Cancel").accesskit_node();
            assert_eq!(cancel.is_disabled(), kind == JobKind::Root);
            h.get_by_role_and_label(Role::Button, stay).click();
            h.run_steps(3);
            assert!(h.query_by_label(text).is_none());
            assert!(h.state().cx.job_running());

            assert!(press_x(&mut h));
            h.run_steps(3);
            let yes = h.query_by_role_and_label(Role::Button, "Yes");
            assert_eq!(yes.is_some(), kind == JobKind::Normal);
            if let Some(yes) = yes {
                yes.click();
            } else {
                fs::remove_file(&busy).unwrap();
            }
            step_until(&mut h, |app| !app.cx.job_running());
            // Only a yes stops the job, and the window waits until it has cleaned up.
            let stopped = kind == JobKind::Normal;
            assert_eq!(stub.log().ends_with("cleaned up\n"), stopped);
            assert_eq!(told_window(&h, ViewportCommand::Close), stopped);
        }
    }
}
