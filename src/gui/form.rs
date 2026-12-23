use super::egui;
use serde_json::Value;

#[derive(Default)]
pub(super) struct Form {
    fields: Vec<Field>,
}
struct Field {
    flag: String,
    label: String,
    help: String,
    input: Input,
}
enum Input {
    Check(bool),
    Choice(String, Vec<String>),
    Text(String, bool),
    List {
        items: Vec<String>,
        had_items: bool,
        new: String,
    },
}
fn text(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        _ => v.to_string(),
    }
}
fn strings(v: &Value) -> Vec<String> {
    v.as_array().into_iter().flatten().map(text).collect()
}

impl Form {
    pub fn new(schema: &[Value]) -> Self {
        let fields = schema
            .iter()
            .filter_map(|row| {
                let flag = row["flag"].as_str().filter(|s| !s.is_empty())?;
                let default = &row["default"];
                let input = match row["type"].as_str().unwrap_or("str") {
                    "bool" => Input::Check(default.as_bool().unwrap_or(false)),
                    "choice" => {
                        let mut choices = strings(&row["choices"]);
                        let mut selected = text(default);
                        if !choices.contains(&selected) {
                            choices.insert(0, String::new());
                            selected.clear();
                        }
                        Input::Choice(selected, choices)
                    }
                    "list" => {
                        let items = strings(default);
                        Input::List {
                            had_items: !items.is_empty(),
                            items,
                            new: String::new(),
                        }
                    }
                    kind => Input::Text(text(default), kind == "path"),
                };
                Some(Field {
                    flag: flag.into(),
                    label: row["label"].as_str().unwrap_or(flag).into(),
                    help: text(&row["help"]),
                    input,
                })
            })
            .collect();
        Self { fields }
    }

    pub fn set_edition(&mut self, index: &str, name: &str) {
        if let Some(field) = self.fields.iter_mut().find(|f| f.flag == "--edition") {
            match &mut field.input {
                Input::Text(s, _) => *s = index.into(),
                Input::Choice(s, choices) => {
                    if index.is_empty() {
                        s.clear();
                    } else if let Some(value) = [index, name]
                        .into_iter()
                        .find(|v| choices.iter().any(|c| c == v))
                    {
                        *s = value.into();
                    }
                }
                _ => (),
            }
        }
    }

    pub fn collect_args(&self) -> Vec<String> {
        let mut args = Vec::new();
        for field in &self.fields {
            let flag = &field.flag;
            let mut add = |value: &str| {
                let value = if flag.to_ascii_lowercase().contains("password") {
                    value
                } else {
                    value.trim()
                };
                if value.starts_with('-') {
                    args.push(format!("{flag}={value}"));
                } else if !value.is_empty() {
                    args.extend([flag.clone(), value.into()]);
                }
            };
            match &field.input {
                Input::Check(true) => args.push(flag.clone()),
                Input::Check(false) => (),
                Input::Text(s, _) | Input::Choice(s, _) => add(s),
                Input::List {
                    items, had_items, ..
                } => {
                    for item in items {
                        add(item);
                    }
                    if items.is_empty() && *had_items {
                        args.push(format!("{flag}="));
                    }
                }
            }
        }
        args
    }
    pub fn ui(&mut self, ui: &mut egui::Ui) {
        for field in &mut self.fields {
            if !matches!(field.input, Input::Check(_)) {
                field.ui(ui);
            }
        }
        let mut checks = self
            .fields
            .iter_mut()
            .filter(|f| matches!(f.input, Input::Check(_)));
        while let Some(left) = checks.next() {
            ui.columns(2, |cols| {
                left.ui(&mut cols[0]);
                if let Some(right) = checks.next() {
                    right.ui(&mut cols[1]);
                }
            });
        }
    }
}

impl Field {
    fn ui(&mut self, ui: &mut egui::Ui) {
        ui.push_id(&self.flag, |ui| {
            let label = (!matches!(self.input, Input::Check(_))).then(|| ui.strong(&self.label).id);
            match &mut self.input {
                Input::Check(checked) => {
                    ui.checkbox(checked, &self.label);
                }
                Input::Choice(selected, choices) => {
                    let combo = egui::ComboBox::from_id_salt("choice")
                        .selected_text(&*selected)
                        .show_ui(ui, |ui| {
                            for option in choices {
                                ui.selectable_value(selected, option.clone(), option.as_str());
                            }
                        });
                    if let Some(id) = label {
                        combo.response.labelled_by(id);
                    }
                }
                Input::Text(value, path) => {
                    ui.horizontal(|ui| {
                        let edit = ui.add(
                            egui::TextEdit::singleline(value)
                                .password(self.flag.to_ascii_lowercase().contains("password")),
                        );
                        if let Some(id) = label {
                            edit.labelled_by(id);
                        }
                        if *path && ui.button("Browse...").clicked() {
                            let dialog = rfd::FileDialog::new().set_title(&self.label);
                            let picked = if self.help.starts_with("Directory") {
                                dialog.pick_folder()
                            } else {
                                dialog.pick_file()
                            };
                            if let Some(p) = picked {
                                *value = p.to_string_lossy().into_owned();
                            }
                        }
                    });
                }
                Input::List { items, new, .. } => {
                    items.retain(|item| {
                        ui.horizontal(|ui| {
                            ui.label(item);
                            !ui.button("Remove").clicked()
                        })
                        .inner
                    });
                    ui.horizontal(|ui| {
                        // A fixed id: the automatic one changes with every entry added
                        // above, and the field would lose the focus.
                        let edit = ui.add(egui::TextEdit::singleline(new).id_salt("new"));
                        let enter =
                            edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                        if (ui.button("Add").clicked() || enter) && !new.trim().is_empty() {
                            items.push(new.trim().into());
                            new.clear();
                            edit.request_focus();
                        }
                        if let Some(id) = label {
                            edit.labelled_by(id);
                        }
                    });
                }
            }
            if self.help.starts_with("DANGER") {
                ui.colored_label(ui.visuals().error_fg_color, &self.help);
            } else if !self.help.is_empty() {
                ui.small(&self.help);
            }
            ui.add_space(6.);
        });
    }
}

#[test]
fn schema_order_and_values() {
    let schema = serde_json::json!([
        {"type":"bool","default":true},
        {"type":"bool","flag":"--a","default":true},
        {"type":"choice","flag":"--edition","choices":["Pro"],"default":"other"},
        {"type":"path","flag":"--file","default":" -x "},
        {"type":"str","flag":"--password","default":" pass "},
        {"type":"list","flag":"--list","default":["one","-two"]},
        {"type":"future","flag":"--other","default":" hi "},
        {"type":"choice","flag":"--choice","choices":["-q"],"default":"-q"},
        {"type":"list","flag":"--untouched"}
    ]);
    let mut form = Form::new(schema.as_array().unwrap());
    assert_eq!(
        form.collect_args(),
        [
            "--a",
            "--file=-x",
            "--password",
            " pass ",
            "--list",
            "one",
            "--list=-two",
            "--other",
            "hi",
            "--choice=-q"
        ]
    );
    form.set_edition("1", "Pro");
    if let Input::List { items, .. } = &mut form.fields[4].input {
        items.clear();
    }
    assert_eq!(
        form.collect_args(),
        [
            "--a",
            "--edition",
            "Pro",
            "--file=-x",
            "--password",
            " pass ",
            "--list=",
            "--other",
            "hi",
            "--choice=-q"
        ]
    );
}

#[test]
fn a_password_is_not_shown() {
    let schema = serde_json::json!([
        {"type":"str","flag":"--password","label":"Password"}
    ]);
    let h = egui_kittest::Harness::new_ui_state(
        |ui, form: &mut Form| form.ui(ui),
        Form::new(schema.as_array().unwrap()),
    );
    use egui_kittest::kittest::Queryable;
    h.get_by_role_and_label(egui::accesskit::Role::PasswordInput, "Password");
}

#[test]
fn enter_adds_a_list_entry_and_keeps_the_focus() {
    let schema = serde_json::json!([{"type":"list","flag":"--add-pkg","label":"Packages"}]);
    let mut h = egui_kittest::Harness::new_ui_state(
        |ui, form: &mut Form| form.ui(ui),
        Form::new(schema.as_array().unwrap()),
    );
    use egui_kittest::kittest::Queryable;
    h.get_by_label("Packages").click();
    h.run();
    for package in ["git", " htop ", " "] {
        h.get_by_label("Packages").type_text(package);
        h.run();
        h.key_press(egui::Key::Enter);
        h.run();
    }
    assert_eq!(
        h.state().collect_args(),
        ["--add-pkg", "git", "--add-pkg", "htop"]
    );
}
