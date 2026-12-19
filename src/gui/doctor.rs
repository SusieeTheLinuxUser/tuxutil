use super::{egui, json, Answer, Cx, JobKind, JobSpec, Success};

#[derive(serde::Deserialize)]
struct Report {
    name: String,
    family: String,
    id: String,
    missing: Vec<String>,
    #[serde(default)]
    tuxutil: serde_json::Value,
}
#[derive(Default)]
pub(super) struct Doctor {
    report: Option<Result<Report, String>>,
}
pub fn refresh(cx: &mut Cx) {
    cx.query("doctor", vec!["doctor".into(), "--json".into()]);
}

impl Doctor {
    pub fn name(&self) -> &str {
        self.report
            .as_ref()
            .and_then(|r| r.as_ref().ok())
            .map_or("", |r| &r.name)
    }
    pub fn answer(&mut self, answer: Answer) {
        self.report = Some(json(answer));
    }
    pub fn ui(&mut self, ui: &mut egui::Ui, cx: &mut Cx) {
        ui.heading("Doctor");
        egui::ScrollArea::vertical().show(ui, |ui| {
            let report = match &self.report {
                None => {
                    ui.spinner();
                    return;
                }
                Some(Err(e)) => {
                    ui.colored_label(ui.visuals().error_fg_color, e);
                    if ui.button("Retry").clicked() {
                        refresh(cx)
                    }
                    return;
                }
                Some(Ok(r)) => r,
            };
            let tux = &report.tuxutil;
            if tux["update_available"] == true {
                ui.label(format!(
                    "TuxUtil {} is out",
                    tux["latest"].as_str().unwrap_or_default()
                ));
                if let Some(url) = tux["update_url"].as_str() {
                    if ui.link("Release page").clicked() {
                        cx.open_url(url);
                    }
                }
            }
            ui.group(|ui| {
                ui.strong(&report.name);
                ui.label(format!("Family: {}    ID: {}", report.family, report.id));
            });
            ui.strong("External Tools");
            if report.missing.is_empty() {
                ui.colored_label(super::ok_color(ui), "All required tools are installed.");
            } else {
                ui.colored_label(
                    ui.visuals().warn_fg_color,
                    format!("{} tools are missing:", report.missing.len()),
                );
                for tool in &report.missing {
                    ui.label(tool);
                }
                if ui
                    .add_enabled(
                        !cx.job_running(),
                        egui::Button::new("Install Missing Tools"),
                    )
                    .clicked()
                {
                    cx.start_job(JobSpec {
                        args: vec!["doctor".into(), "--install".into()],
                        title: "Installing Tools".into(),
                        kind: JobKind::Root,
                        env: vec![],
                        on_success: Success::Reload,
                    });
                }
            }
            if ui.button("Refresh Status").clicked() {
                refresh(cx)
            }
        });
    }
}
pub fn updates(ui: &mut egui::Ui, cx: &mut Cx) {
    ui.heading("Updates");
    ui.label("Update this distro’s packages and every Flatpak in one go.");
    if ui
        .add_enabled(!cx.job_running(), egui::Button::new("Run Update"))
        .clicked()
    {
        cx.start_job(JobSpec {
            args: vec!["update".into()],
            title: "System update".into(),
            kind: JobKind::Root,
            env: vec![],
            on_success: Success::None,
        });
    }
}

#[test]
fn doctor_rejects_bad_answers_and_recovers() {
    let mut doctor = Doctor::default();
    for answer in [
        (1, String::new(), "failed".into()),
        (0, "bad json".into(), String::new()),
        (
            0,
            r#"{"id":"x","name":"X","family":"test","missing":[2]}"#.into(),
            String::new(),
        ),
    ] {
        doctor.answer(answer);
        assert!(matches!(doctor.report, Some(Err(_))));
    }
    doctor.answer((
        0,
        r#"{"id":"x","name":"X","family":"test","missing":[]}"#.into(),
        String::new(),
    ));
    assert_eq!(doctor.name(), "X");
}
