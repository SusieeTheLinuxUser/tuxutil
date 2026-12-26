use super::job::{format_size, positional};
use super::{egui, json, Answer, Cx, JobKind, JobSpec, Success};
use serde_json::Value;
use std::path::Path;

struct Device {
    path: String,
    model: String,
    size: String,
    id: String,
    safe: bool,
    mounts: String,
    label: String,
}

impl Device {
    fn parse(row: Value) -> Result<Self, String> {
        let path = row["path"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .ok_or("Invalid device list: expected a device with a non-empty text path.")?;
        let model = row["model"]
            .as_str()
            .filter(|s| !s.is_empty())
            .unwrap_or("Drive");
        let size = format_size(&row["size_bytes"]);
        let safe = row["safe"] == true;
        let mounts = row["mounted"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(", ");
        let mut label = format!("{model} — {path} ({size})");
        if !safe {
            let reason = row["reason"]
                .as_str()
                .filter(|s| !s.is_empty())
                .unwrap_or("system drive");
            label = format!("Blocked: {label}: {reason}");
        } else if !mounts.is_empty() {
            label.push_str(&format!(" — mounted at {mounts}"));
        }
        Ok(Self {
            path: path.into(),
            model: model.into(),
            size,
            safe,
            mounts,
            label,
            id: row["id"].as_str().unwrap_or_default().into(),
        })
    }

    fn job(&self, image: &str) -> JobSpec {
        let mut args = vec![
            "flash".into(),
            "write".into(),
            positional(image.trim()),
            self.path.clone(),
            "--confirm".into(),
            self.path.clone(),
            "--cancel-on-eof".into(),
        ];
        if !self.id.is_empty() {
            args.extend(["--expect-id".into(), self.id.clone()]);
        }
        JobSpec {
            args,
            title: format!("Flashing {} ({})", self.model, self.path),
            kind: JobKind::Flash,
            env: vec![],
            on_success: Success::None,
        }
    }
}

#[derive(Default)]
pub(super) struct FlashTab {
    image: String,
    requested: bool,
    devices: Vec<Device>,
    selected: Option<usize>,
    confirm: String,
    error: Option<String>,
}

impl FlashTab {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn answer(&mut self, _key: &str, answer: Answer) {
        let result = json::<Vec<Value>>(answer)
            .and_then(|rows| rows.into_iter().map(Device::parse).collect());
        self.devices = match result {
            Ok(devices) => {
                self.error = None;
                devices
            }
            Err(e) => {
                self.error = Some(e);
                vec![]
            }
        };
        self.select(
            self.devices
                .iter()
                .position(|d| d.safe && d.mounts.is_empty()),
        );
    }

    pub fn set_image(&mut self, path: String) {
        self.image = path;
    }

    pub fn refresh(&mut self, cx: &mut Cx) {
        self.requested = true;
        self.error = None;
        self.devices.clear();
        self.select(None);
        cx.query("list", vec!["flash".into(), "list".into(), "--json".into()]);
    }

    fn select(&mut self, index: Option<usize>) {
        self.confirm.clear();
        self.selected = index.filter(|&i| self.devices.get(i).is_some_and(|d| d.safe));
    }

    fn target(&self) -> Option<&Device> {
        self.devices.get(self.selected?).filter(|d| d.safe)
    }

    fn confirmed(&self, is_file: bool, busy: bool) -> Option<&Device> {
        self.target()
            .filter(|d| !busy && is_file && self.confirm.trim() == d.path)
    }

    fn ready(&self, cx: &Cx) -> Option<&Device> {
        self.confirmed(Path::new(self.image.trim()).is_file(), cx.job_running())
    }

    pub fn ui(&mut self, ui: &mut egui::Ui, cx: &mut Cx) {
        if !self.requested {
            self.refresh(cx);
        }
        let idle = !cx.job_running();
        ui.heading("Flash USB");
        egui::ScrollArea::vertical().show(ui, |ui| {
            if let Some(error) = &self.error {
                ui.colored_label(ui.visuals().error_fg_color, error);
                if ui.add_enabled(idle, egui::Button::new("Retry")).clicked() {
                    self.refresh(cx);
                }
            }
            ui.group(|ui| {
                let label = ui.strong("Image to Flash");
                ui.horizontal(|ui| {
                    ui.add(egui::TextEdit::singleline(&mut self.image).desired_width(400.))
                        .labelled_by(label.id);
                    if ui.add_enabled(idle, egui::Button::new("Browse...")).clicked() {
                        if let Some(file) = rfd::FileDialog::new()
                            .set_title("Select Image to Flash")
                            .add_filter("Disk Images", &["iso", "img"])
                            .add_filter("All Files", &["*"])
                            .pick_file() {
                            self.set_image(file.display().to_string());
                        }
                    }
                });
            });
            ui.group(|ui| {
                ui.horizontal(|ui| {
                    ui.strong("Target USB Drive");
                    if ui.add_enabled(idle, egui::Button::new("Refresh Devices")).clicked() {
                        self.refresh(cx);
                    }
                });
                let mut selected = self.selected;
                for (i, d) in self.devices.iter().enumerate() {
                    ui.add_enabled_ui(d.safe && idle, |ui| {
                        ui.radio_value(&mut selected, Some(i), &d.label);
                    });
                }
                if selected != self.selected {
                    self.select(selected);
                }
            });
            ui.group(|ui| {
                ui.colored_label(
                    ui.visuals().error_fg_color,
                    "Everything on the target drive will be permanently erased.",
                );
                if let Some(d) = self.target() {
                    if !d.mounts.is_empty() {
                        ui.colored_label(
                            ui.visuals().warn_fg_color,
                            format!("WARNING: {} is mounted at {}. Everything on it will be erased.", d.path, d.mounts),
                        );
                    }
                    ui.label(format!(
                        "To proceed, type the device path exactly ({}) to confirm flashing {} ({}):",
                        d.path, d.model, d.size
                    ));
                } else {
                    ui.label("Select a safe USB drive to proceed.");
                }
                let label = ui.label("Confirm device path");
                ui.add_enabled(
                    idle && self.target().is_some(),
                    egui::TextEdit::singleline(&mut self.confirm),
                ).labelled_by(label.id);
                let flash = egui::Button::new("Flash USB Drive");
                if ui.add_enabled(self.ready(cx).is_some(), flash).clicked() {
                    if let Some(d) = self.ready(cx) {
                        cx.start_job(d.job(&self.image));
                    }
                }
            });
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gui::tests::{settle, window, Stub};
    use egui_kittest::kittest::{NodeT, Queryable};

    fn listed(rows: &str) -> FlashTab {
        let mut tab = FlashTab::new();
        tab.answer("list", (0, rows.into(), String::new()));
        tab
    }

    #[test]
    fn selection_and_confirmation() {
        let mut tab = listed(
            r#"[
            {"path":"blocked"},
            {"path":"data","safe":true,"mounted":["a",null,"","b"]},
            {"path":"stick","safe":true,"model":"USB","size_bytes":1024,"id":"disk:1"}
        ]"#,
        );
        assert_eq!(
            tab.devices[0].label,
            "Blocked: Drive — blocked (0 B): system drive"
        );
        assert_eq!(tab.devices[1].label, "Drive — data (0 B) — mounted at a, b");
        assert_eq!(tab.selected, Some(2));
        for text in ["", "stic", "Stick", "stick1"] {
            tab.confirm = text.into();
            assert!(tab.confirmed(true, false).is_none());
        }
        tab.confirm = " stick ".into();
        assert!(tab.confirmed(false, false).is_none());
        assert!(tab.confirmed(true, true).is_none());
        let job = tab.confirmed(true, false).unwrap().job(" -x.iso ");
        assert!(job.kind == JobKind::Flash);
        assert_eq!(job.title, "Flashing USB (stick)");
        assert_eq!(
            job.args,
            [
                "flash",
                "write",
                "./-x.iso",
                "stick",
                "--confirm",
                "stick",
                "--cancel-on-eof",
                "--expect-id",
                "disk:1"
            ]
        );
        tab.select(Some(1));
        assert!(tab.confirm.is_empty());
        assert_eq!(tab.target().unwrap().job("x").args.len(), 7);
        tab.select(Some(0));
        assert_eq!(tab.selected, None);
        tab.confirm = "blocked".into();
        assert!(tab.confirmed(true, false).is_none());
        tab.selected = Some(0);
        assert!(tab.confirmed(true, false).is_none());
        assert_eq!(
            listed(r#"[{"path":"data","safe":true,"mounted":["a"]}]"#).selected,
            None
        );
    }

    #[test]
    fn invalid_lists_show_error_and_drop_targets() {
        let mut tab = listed(r#"[{"path":"stick","safe":true}]"#);
        for bad in [
            "{",
            "{}",
            "[1]",
            r#"[{"path":1}]"#,
            r#"[{"path":null}]"#,
            r#"[{"path":""}]"#,
        ] {
            tab.answer("list", (0, bad.into(), String::new()));
            assert!(tab.error.is_some(), "{bad}");
            assert!(tab.target().is_none());
        }
        tab.answer("list", (1, "[]".into(), "failed".into()));
        assert!(tab.error.unwrap().contains("failed"));
    }

    #[test]
    fn click_flash() {
        let stub = Stub::new(
            "flash",
            r#"case "$*" in
            "doctor --json") echo '{"name":"Mint","id":"mint","family":"debian","missing":[]}' ;;
            "flash list --json") echo '[{"path":"fake-stick","safe":true,"id":"disk:1"},
                {"path":"data","safe":true,"model":"Disk","size_bytes":2048,"mounted":["/a","/b"]}]' ;;
        esac"#,
        );
        let image = format!("{}.iso", stub.cli()[0]);
        std::fs::write(&image, b"test").unwrap();
        let mut h = window(&stub);
        h.state_mut().flash.set_image(format!(" {image} "));
        settle(&mut h);
        h.get_by_label("Flash USB").click();
        settle(&mut h);
        let button = "Flash USB Drive";
        h.get_by_label("Disk — data (2 KB) — mounted at /a, /b")
            .click();
        h.run_steps(3);
        h.get_by_label("WARNING: data is mounted at /a, /b. Everything on it will be erased.");
        h.get_by_label(
            "To proceed, type the device path exactly (data) to confirm flashing Disk (2 KB):",
        );
        h.get_by_label("Drive — fake-stick (0 B)").click();
        h.run_steps(3);
        assert!(h.get_by_label(button).accesskit_node().is_disabled());
        for attempt in 0..2 {
            h.get_by_role_and_label(egui::accesskit::Role::TextInput, "Confirm device path")
                .click();
            settle(&mut h);
            h.get_by_role_and_label(egui::accesskit::Role::TextInput, "Confirm device path")
                .type_text("fake-stick");
            settle(&mut h);
            assert!(!h.get_by_label(button).accesskit_node().is_disabled());
            if attempt == 0 {
                h.get_by_label("Refresh Devices").click();
                settle(&mut h);
                assert!(h.state().flash.confirm.is_empty());
                assert!(h.get_by_label(button).accesskit_node().is_disabled());
            }
        }
        h.get_by_label(button).click();
        settle(&mut h);
        assert!(h.state().flash.confirm.is_empty());
        assert_eq!(stub.log(),format!("doctor --json\nflash list --json\nflash list --json\nflash write {image} fake-stick --confirm fake-stick --cancel-on-eof --expect-id disk:1\nflash list --json\n"));
    }

    #[test]
    fn a_failed_flash_keeps_the_picked_drive() {
        let stub = Stub::new(
            "failed",
            r#"case "$1 $2" in
            "flash list") echo '[{"path":"backup","safe":true},{"path":"stick","safe":true}]' ;;
            "flash write") exit 126 ;;
        esac"#,
        );
        let image = format!("{}.iso", stub.cli()[0]);
        std::fs::write(&image, b"test").unwrap();
        let mut h = window(&stub);
        h.state_mut().flash.set_image(image);
        h.get_by_label("Flash USB").click();
        settle(&mut h);
        h.state_mut().flash.select(Some(1));
        h.state_mut().flash.confirm = "stick".into();
        h.run_steps(3);
        h.get_by_label("Flash USB Drive").click();
        settle(&mut h);
        assert!(h.state().cx.panel.status.contains("failed"));
        assert_eq!(h.state().flash.target().unwrap().path, "stick");
    }
}
