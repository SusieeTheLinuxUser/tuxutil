use super::{egui, json, Answer, Cx, JobKind, JobSpec, Success};
use std::collections::BTreeSet;

#[derive(Default, serde::Deserialize)]
#[serde(default)]
struct Row {
    id: String,
    name: String,
    category: String,
    description: String,
    installed: bool,
    available: bool,
    risk: String,
    applied: Option<bool>,
    reason: String,
    #[serde(skip)]
    checked: bool,
}
impl Row {
    fn matches(&self, category: &str, search: &str) -> bool {
        (category.is_empty() || self.category == category)
            && (search.is_empty()
                || [&self.name, &self.id, &self.description]
                    .iter()
                    .any(|s| s.to_lowercase().contains(search)))
    }
}
#[derive(Default)]
pub(super) struct Catalog {
    kind: &'static str,
    requested: bool,
    rows: Vec<Row>,
    search: String,
    category: String,
    error: Option<String>,
    message: String,
    remove: Option<(String, Vec<String>)>,
}

fn remove_confirm_text(names: &[String]) -> String {
    format!("Remove these apps?\n\n• {}\n\nOn Debian, Ubuntu and Fedora your package manager may also remove other packages that need them.",names.join("\n• "))
}

impl Catalog {
    pub fn new(kind: &'static str) -> Self {
        Self {
            kind,
            ..Default::default()
        }
    }
    pub fn refresh(&mut self, cx: &mut Cx) {
        self.requested = true;
        self.error = None;
        cx.query(
            "list",
            vec![self.kind.into(), "list".into(), "--json".into()],
        );
    }
    /// Reload after a job, as even a failed one may have changed something. The ticks
    /// only go when it worked, so a refused password doesn't cost the whole selection.
    pub fn job_done(&mut self, cx: &mut Cx, worked: bool) {
        if worked {
            self.rows.iter_mut().for_each(|r| r.checked = false);
        }
        self.refresh(cx);
    }
    pub fn answer(&mut self, answer: Answer) {
        let mut rows = match json::<Vec<Row>>(answer) {
            Ok(rows) => rows,
            Err(e) => {
                self.error = Some(e);
                return;
            }
        };
        let ticked = self.selected();
        for row in &mut rows {
            row.checked = ticked.contains(&row.id);
            if row.category.is_empty() {
                row.category = "General".into();
            }
            let mut chars = row.category.chars();
            row.category =
                chars.next().unwrap().to_uppercase().to_string() + &chars.as_str().to_lowercase();
            row.available &= !row.id.is_empty();
        }
        rows.sort_by(|a, b| a.category.cmp(&b.category));
        if !rows.iter().any(|r| r.category == self.category) {
            self.category.clear();
        }
        self.rows = rows;
        self.error = None;
        self.message.clear();
    }
    fn select(&mut self, checked: bool) {
        let search = self.search.trim().to_lowercase();
        for row in &mut self.rows {
            if row.available && row.matches(&self.category, &search) {
                row.checked = checked;
            }
        }
    }
    fn selected(&self) -> Vec<String> {
        let mut ids = Vec::new();
        for row in &self.rows {
            if row.available && row.checked && !ids.contains(&row.id) {
                ids.push(row.id.clone());
            }
        }
        ids
    }
    fn launch(&self, cx: &mut Cx, action: &str, ids: Vec<String>) {
        let mut args = vec![self.kind.into(), action.into()];
        args.extend(ids);
        cx.start_job(JobSpec {
            args,
            title: format!("{action} {}", self.kind),
            kind: JobKind::Root,
            env: vec![],
            on_success: Success::Reload,
        });
    }
    fn action(&mut self, cx: &mut Cx, action: &str) {
        let ids = self.selected();
        self.message.clear();
        if ids.is_empty() {
            self.message = "Nothing selected".into();
        } else if action == "remove" {
            let names = ids
                .iter()
                .map(|id| {
                    self.rows
                        .iter()
                        .find(|r| r.id == *id && !r.name.is_empty())
                        .map_or(id.clone(), |r| r.name.clone())
                })
                .collect::<Vec<_>>();
            self.remove = Some((remove_confirm_text(&names), ids));
        } else {
            self.launch(cx, action, ids);
        }
    }

    pub fn ui(&mut self, ui: &mut egui::Ui, cx: &mut Cx) {
        if !self.requested {
            self.refresh(cx);
        }
        let apps = self.kind == "apps";
        ui.heading(if apps { "Apps" } else { "Tweaks" });
        if let Some(e) = &self.error {
            ui.colored_label(ui.visuals().error_fg_color, e);
            if ui.button("Retry").clicked() {
                self.refresh(cx);
            }
        }
        ui.horizontal_wrapped(|ui| {
            ui.add(egui::TextEdit::singleline(&mut self.search).hint_text("Search"));
            let all = "All Categories";
            egui::ComboBox::from_id_salt("category")
                .selected_text(if self.category.is_empty() {
                    all
                } else {
                    &self.category
                })
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut self.category, String::new(), all);
                    for cat in self
                        .rows
                        .iter()
                        .map(|r| &r.category)
                        .collect::<BTreeSet<_>>()
                    {
                        ui.selectable_value(&mut self.category, cat.clone(), cat);
                    }
                });
            if ui.button("Refresh").clicked() {
                self.refresh(cx);
            }
        });
        ui.horizontal_wrapped(|ui| {
            if ui.button("Select All").clicked() {
                self.select(true);
            }
            if ui.button("Deselect All").clicked() {
                self.select(false);
            }
            let actions = if apps {
                [
                    ("Install Selected", "install"),
                    ("Remove Selected", "remove"),
                ]
            } else {
                [("Apply Selected", "apply"), ("Undo Selected", "undo")]
            };
            for (label, action) in actions {
                if ui
                    .add_enabled(!cx.job_running(), egui::Button::new(label))
                    .clicked()
                {
                    self.action(cx, action);
                }
            }
            ui.label(&self.message);
        });
        let search = self.search.trim().to_lowercase();
        egui::ScrollArea::both().show(ui, |ui| {
            egui::Grid::new("rows").striped(true).show(ui, |ui| {
                ui.strong(if apps { "Application" } else { "Tweak" });
                if !apps {
                    ui.strong("Risk");
                }
                ui.strong(if apps { "Installed" } else { "Applied" });
                ui.strong("Available");
                ui.strong("Description");
                ui.end_row();
                let mut last = String::new();
                for row in &mut self.rows {
                    if !row.matches(&self.category, &search) {
                        continue;
                    }
                    if last != row.category {
                        last.clone_from(&row.category);
                        ui.strong(&last);
                        ui.end_row();
                    }
                    ui.add_enabled(
                        row.available,
                        egui::Checkbox::new(&mut row.checked, format!("{} ({})", row.name, row.id)),
                    );
                    if !apps {
                        let color = match row.risk.as_str() {
                            "high" => ui.visuals().error_fg_color,
                            "medium" => ui.visuals().warn_fg_color,
                            _ => super::ok_color(ui),
                        };
                        ui.add_enabled(
                            row.available,
                            egui::Label::new(
                                egui::RichText::new(row.risk.to_uppercase()).color(color),
                            ),
                        );
                    }
                    ui.add_enabled(
                        row.available,
                        egui::Label::new(
                            match if apps {
                                Some(row.installed)
                            } else {
                                row.applied
                            } {
                                Some(true) => "Yes",
                                Some(false) => "No",
                                None => "Unknown",
                            },
                        ),
                    );
                    let reason = if apps {
                        "Distro"
                    } else if row.reason.is_empty() {
                        "Unsupported"
                    } else {
                        &row.reason
                    };
                    ui.add_enabled(
                        row.available,
                        egui::Label::new(if row.available {
                            "Yes".into()
                        } else {
                            format!("No ({reason})")
                        }),
                    );
                    ui.add_enabled(row.available, egui::Label::new(&row.description));
                    ui.end_row();
                }
            });
        });
        if let Some((text, ids)) = self.remove.take() {
            let modal = egui::Modal::new(egui::Id::unique("remove")).show(ui.ctx(), |ui| {
                egui::ScrollArea::vertical()
                    .max_height(280.)
                    .show(ui, |ui| {
                        ui.label(&text);
                    });
                if ui.button("No").clicked() {
                    return Some(false);
                }
                ui.add_enabled(!cx.job_running(), egui::Button::new("Yes"))
                    .clicked()
                    .then_some(true)
            });
            match modal.inner {
                Some(true) => self.launch(cx, "remove", ids),
                None if !modal.should_close() => self.remove = Some((text, ids)),
                _ => (),
            }
        }
    }
}

#[test]
fn selection_filters_and_deduplicates() {
    let mut c = Catalog::new("apps");
    c.answer((0,r#"[{"id":"a","available":true,"description":"Player"},{"id":"a","available":true,"name":"Player"},{"id":"b","name":"player"},{"id":"c","available":true,"category":"OTHER"}]"#.into(),String::new()));
    c.search = " PLAY ".into();
    c.select(true);
    assert_eq!(c.selected(), ["a"]);
    assert!(!c.rows[2].checked);
    c.search.clear();
    c.category = "Other".into();
    c.select(true);
    assert_eq!(c.selected(), ["a", "c"]);
    c.select(false);
    assert_eq!(c.selected(), ["a"]);
}

#[test]
fn a_bad_list_shows_an_error_and_keeps_the_rows() {
    let mut c = Catalog::new("apps");
    c.answer((0, r#"[{"id":"a"}]"#.into(), String::new()));
    for (code, bad) in [(0, "{}"), (0, "null"), (0, "[1]"), (1, "[]")] {
        c.answer((code, bad.into(), String::new()));
        assert!(c.error.take().is_some(), "{bad}");
        assert_eq!(c.rows.len(), 1);
    }
}
