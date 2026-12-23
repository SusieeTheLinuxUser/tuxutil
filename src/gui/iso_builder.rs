use super::form::Form;
use super::job::{format_size, positional};
use super::{egui, json, ok_color, Answer, Cx, JobKind, JobSpec, Success};
use serde_json::Value;
use std::path::Path;

#[derive(Default, serde::Deserialize)]
#[serde(default)]
struct Entry {
    id: String,
    name: String,
    kind: String,
    direct: bool,
    page: String,
    notes: String,
}

struct Edition {
    index: String,
    name: String,
    arch: String,
    build: String,
    size: String,
}

enum Info {
    Editions(Vec<Edition>),
    Linux {
        family: String,
        arch: String,
        supported: bool,
        notes: String,
    },
}

fn text(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::String(s) => s.clone(),
        _ => v.to_string(),
    }
}
fn text_or(v: &Value, fallback: &str) -> String {
    let s = text(v);
    if s.is_empty() {
        fallback.into()
    } else {
        s
    }
}
fn edition_row(v: &Value) -> Option<Edition> {
    if !v.is_object() {
        return None;
    }
    Some(Edition {
        index: text(&v["index"]),
        name: text_or(&v["name"], "Unknown"),
        arch: text(&v["arch"]),
        build: text(&v["build"]),
        size: format_size(&v["size_bytes"]),
    })
}

/// The "Download link" enable rule: an http(s) URL plus exactly 64 hex chars.
fn download_link_ok(url: &str, sha256: &str) -> bool {
    let url = url.trim();
    let sha = sha256.trim();
    (url.starts_with("http://") || url.starts_with("https://"))
        && sha.len() == 64
        && sha.bytes().all(|b| b.is_ascii_hexdigit())
}

/// The pasted-link job: the URL goes in env, never argv (signed links are secret
/// from other local users); the checksum is passed so the download is verified.
fn link_job(url: &str, sha256: &str) -> JobSpec {
    JobSpec {
        args: vec![
            "iso".into(),
            "download".into(),
            "--sha256".into(),
            sha256.trim().to_lowercase(),
        ],
        title: "Downloading ISO".into(),
        kind: JobKind::Normal,
        env: vec![("TUXUTIL_DOWNLOAD_URL".into(), url.trim().into())],
        on_success: Success::Saved,
    }
}

fn build_args(flavour: &str, iso: &str, out: &str, form_args: &[String]) -> Vec<String> {
    let mut args = vec![flavour.to_string(), "build".into(), positional(iso)];
    if out.starts_with('-') {
        // '-o -out.iso' would read as a flag; the =-form binds it.
        args.push(format!("-o={out}"));
    } else {
        args.push("-o".into());
        args.push(out.to_string());
    }
    args.extend(form_args.iter().cloned());
    args
}

#[derive(Default)]
pub(super) struct IsoBuilderTab {
    flavour: &'static str,
    requested: bool,
    form: Option<Form>,
    options_error: Option<String>,
    iso_path: String,
    last_path: String,
    info_for: String,
    info: Option<Info>,
    info_error: Option<String>,
    selected_edition: Option<usize>,
    out_path: String,
    catalog: Vec<Entry>,
    catalog_sel: Option<usize>,
    url: String,
    sha256: String,
}

impl IsoBuilderTab {
    pub fn new(flavour: &'static str) -> Self {
        let default_fn = if flavour == "winiso" {
            "custom-win11.iso"
        } else {
            "custom-linux.iso"
        };
        let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
        Self {
            flavour,
            out_path: format!("{home}/{default_fn}"),
            ..Default::default()
        }
    }

    fn load_options(&mut self, cx: &mut Cx) {
        cx.query(
            "options",
            vec![self.flavour.into(), "options".into(), "--json".into()],
        );
    }
    fn load_catalog(&mut self, cx: &mut Cx) {
        cx.query("list", vec!["iso".into(), "list".into(), "--json".into()]);
    }
    fn refresh_info(&mut self, cx: &mut Cx) {
        let path = self.iso_path.trim().to_string();
        if path.is_empty() {
            return;
        }
        self.info_for = path.clone();
        cx.query(
            "info",
            vec![
                self.flavour.into(),
                "info".into(),
                positional(&path),
                "--json".into(),
            ],
        );
    }
    fn sync_path(&mut self, cx: &mut Cx) {
        let path = self.iso_path.trim().to_string();
        if path == self.last_path {
            return;
        }
        self.last_path = path.clone();
        // A new ISO must not build with the previous ISO's info or picked edition.
        self.info = None;
        self.info_error = None;
        self.selected_edition = None;
        if self.flavour == "winiso" {
            if let Some(form) = &mut self.form {
                form.set_edition("", "");
            }
        }
        if !path.is_empty() && Path::new(&path).is_file() {
            self.info_for = path;
            self.refresh_info(cx);
        } else {
            self.info_for.clear();
        }
    }

    pub fn answer(&mut self, key: &str, answer: Answer) {
        match key {
            "options" => match json::<Vec<Value>>(answer) {
                Ok(rows) if rows.iter().all(Value::is_object) => {
                    self.form = Some(Form::new(&rows));
                    self.options_error = None;
                    // An edition picked before the form existed must still reach the build.
                    if let Some(i) = self.selected_edition {
                        self.click_edition(i);
                    }
                }
                Ok(_) => {
                    self.options_error =
                        Some("options --json should return a JSON list of option objects.".into())
                }
                Err(e) => self.options_error = Some(e),
            },
            "list" => {
                // ponytail: a failed catalog load degrades to an empty combo, like gui.py.
                let kind = if self.flavour == "winiso" {
                    "windows"
                } else {
                    "linux"
                };
                self.catalog = match json::<Vec<Entry>>(answer) {
                    Ok(rows) => rows.into_iter().filter(|e| e.kind == kind).collect(),
                    Err(_) => Vec::new(),
                };
                if self.catalog_sel.is_some_and(|i| i >= self.catalog.len()) {
                    self.catalog_sel = None;
                }
            }
            "info" => {
                if self.info_for != self.iso_path.trim() {
                    return; // stale: the field has moved on to another ISO
                }
                let value = match json::<Value>(answer) {
                    Ok(v) if v.is_object() => v,
                    Ok(_) => {
                        self.info = None;
                        self.info_error = Some("info --json should return a JSON object.".into());
                        return;
                    }
                    Err(e) => {
                        self.info = None;
                        self.info_error = Some(e);
                        return;
                    }
                };
                if self.flavour == "winiso" {
                    let editions = value
                        .get("editions")
                        .cloned()
                        .unwrap_or_else(|| Value::Array(vec![]));
                    match editions.as_array() {
                        Some(list) => {
                            self.info = Some(Info::Editions(
                                list.iter().filter_map(edition_row).collect(),
                            ));
                            self.info_error = None;
                        }
                        None => {
                            self.info = None;
                            self.info_error = Some("'editions' should be a JSON list.".into());
                        }
                    }
                } else {
                    let notes = text(&value["notes"]);
                    let supported = value["supported"].as_bool().unwrap_or(false);
                    self.info = Some(Info::Linux {
                        family: text_or(&value["family"], "Unknown"),
                        arch: text_or(&value["arch"], "Unknown"),
                        supported,
                        notes: if notes.is_empty() {
                            "No notes provided.".into()
                        } else {
                            notes.clone()
                        },
                    });
                    // Hard rule: an unsupported ISO shows its notes in the banner and blocks Build.
                    self.info_error = if supported {
                        None
                    } else {
                        Some(format!(
                            "This Linux ISO cannot be customized.\nNotes: {notes}"
                        ))
                    };
                }
            }
            _ => (),
        }
    }

    pub fn set_source(&mut self, path: String, cx: &mut Cx) {
        self.iso_path = path;
        self.sync_path(cx);
    }

    fn retry(&mut self, cx: &mut Cx) {
        let reload_options = self.options_error.is_some() || self.form.is_none();
        self.options_error = None;
        self.info_error = None;
        if reload_options {
            self.load_options(cx);
        }
        self.refresh_info(cx);
    }

    fn can_build(&self, cx: &Cx) -> bool {
        if cx.job_running() || self.iso_path.trim().is_empty() || self.out_path.trim().is_empty() {
            return false;
        }
        if self.flavour == "linuxiso" {
            // Hard rule: Build stays disabled until info for the current path says supported.
            return matches!(
                &self.info,
                Some(Info::Linux {
                    supported: true,
                    ..
                })
            );
        }
        true
    }

    fn build(&mut self, cx: &mut Cx) {
        let iso = self.iso_path.trim().to_string();
        let out = self.out_path.trim().to_string();
        let form_args = self
            .form
            .as_ref()
            .map(|f| f.collect_args())
            .unwrap_or_default();
        let title = if self.flavour == "winiso" {
            "Building Windows ISO"
        } else {
            "Building Linux ISO"
        }
        .to_string();
        cx.start_job(JobSpec {
            args: build_args(self.flavour, &iso, &out, &form_args),
            title,
            kind: JobKind::Normal,
            env: vec![],
            on_success: Success::FlashImage(out),
        });
    }

    fn click_edition(&mut self, i: usize) {
        self.selected_edition = Some(i);
        if let Some(Info::Editions(editions)) = &self.info {
            if let Some(ed) = editions.get(i) {
                let (index, name) = (ed.index.clone(), ed.name.clone());
                if let Some(form) = &mut self.form {
                    form.set_edition(&index, &name);
                }
            }
        }
    }

    pub fn ui(&mut self, ui: &mut egui::Ui, cx: &mut Cx) {
        if !self.requested {
            self.requested = true;
            self.load_options(cx);
            self.load_catalog(cx);
        }
        self.sync_path(cx);
        let winiso = self.flavour == "winiso";
        // The footer stays on screen however far the options scroll.
        egui::Panel::bottom("iso_footer").show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label("Save to");
                ui.add(
                    egui::TextEdit::singleline(&mut self.out_path)
                        .hint_text("Output ISO path")
                        .desired_width(320.),
                );
                if ui.button("Browse...").clicked() {
                    let dialog = rfd::FileDialog::new()
                        .set_title("Select Destination ISO")
                        .add_filter("ISO Images", &["iso"]);
                    if let Some(p) = dialog.save_file() {
                        self.out_path = p.to_string_lossy().into_owned();
                    }
                }
                let can_build = self.can_build(cx);
                if ui
                    .add_enabled(can_build, egui::Button::new("Build ISO"))
                    .clicked()
                {
                    self.build(cx);
                }
            });
        });
        egui::ScrollArea::vertical().show(ui, |ui| {
            ui.heading(if winiso { "Windows 11 ISO" } else { "Linux ISO" });
            if winiso {
                ui.label(
                    "Make a debloated Windows 11 installer from an official ISO. Your original ISO is never changed.",
                );
            } else {
                ui.label(
                    "Remaster a live Linux ISO: add or remove packages, copy in files, set boot options. Your original ISO is never changed.",
                );
            }
            for err in [&self.options_error, &self.info_error].into_iter().flatten() {
                ui.colored_label(ui.visuals().error_fg_color, err);
            }
            if (self.options_error.is_some() || self.info_error.is_some())
                && ui.button("Retry").clicked()
            {
                self.retry(cx);
            }
            ui.group(|ui| {
                ui.strong("Source ISO");
                ui.horizontal(|ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut self.iso_path)
                            .hint_text("Choose an ISO file...")
                            .desired_width(320.),
                    );
                    if ui.button("Browse...").clicked() {
                        let dialog = rfd::FileDialog::new()
                            .set_title("Select ISO Image")
                            .add_filter("ISO Images", &["iso"]);
                        if let Some(p) = dialog.pick_file() {
                            self.iso_path = p.to_string_lossy().into_owned();
                        }
                    }
                });
                ui.horizontal(|ui| {
                    let selected = self
                        .catalog_sel
                        .and_then(|i| self.catalog.get(i))
                        .map(|e| (e.direct, e.id.clone(), e.name.clone(), e.page.clone()));
                    let label = ui.label("Download").id;
                    egui::ComboBox::from_id_salt("download")
                        .selected_text(match &selected {
                            Some((_, _, name, _)) => name.clone(),
                            None => "Or pick an ISO to download...".into(),
                        })
                        .show_ui(ui, |ui| {
                            for (i, e) in self.catalog.iter().enumerate() {
                                ui.selectable_value(&mut self.catalog_sel, Some(i), &e.name);
                            }
                        })
                        .response
                        .labelled_by(label);
                    match selected {
                        Some((true, id, name, _)) => {
                            if ui
                                .add_enabled(!cx.job_running(), egui::Button::new("Download"))
                                .clicked()
                            {
                                cx.start_job(JobSpec {
                                    args: vec!["iso".into(), "download".into(), id],
                                    title: format!("Downloading {name}"),
                                    kind: JobKind::Normal,
                                    env: vec![],
                                    on_success: Success::Saved,
                                });
                            }
                        }
                        Some((false, _, _, page)) => {
                            // egui has no web view: hand the vendor page to the browser.
                            if ui
                                .add_enabled(
                                    !cx.job_running(),
                                    egui::Button::new("Open Download Page"),
                                )
                                .clicked()
                            {
                                cx.open_url(&page);
                            }
                        }
                        None => {
                            ui.add_enabled(false, egui::Button::new("Download"));
                        }
                    }
                });
                if let Some(e) = self.catalog_sel.and_then(|i| self.catalog.get(i)) {
                    if !e.notes.is_empty() {
                        ui.small(&e.notes);
                    }
                }
                ui.horizontal_wrapped(|ui| {
                    let link_label = ui.label("Paste a link");
                    ui.text_edit_singleline(&mut self.url)
                        .labelled_by(link_label.id);
                    let sum_label = ui.label("SHA-256");
                    ui.text_edit_singleline(&mut self.sha256)
                        .labelled_by(sum_label.id);
                    let enabled = download_link_ok(&self.url, &self.sha256) && !cx.job_running();
                    if ui
                        .add_enabled(enabled, egui::Button::new("Download link"))
                        .clicked()
                    {
                        let spec = link_job(&self.url, &self.sha256);
                        cx.start_job(spec);
                    }
                });
                ui.small("A pasted link needs its SHA-256 (from the vendor's page) so the download can be verified.");
            });
            let mut clicked_edition = None;
            if let Some(Info::Editions(editions)) = &self.info {
                let selected = self.selected_edition;
                ui.group(|ui| {
                    ui.strong("Editions in this ISO (click one to build it)");
                    egui::Grid::new("editions").striped(true).show(ui, |ui| {
                        ui.strong("Index");
                        ui.strong("Edition Name");
                        ui.strong("Architecture");
                        ui.strong("Build");
                        ui.strong("Size");
                        ui.end_row();
                        for (i, ed) in editions.iter().enumerate() {
                            let color = if selected == Some(i) {
                                ui.visuals().strong_text_color()
                            } else {
                                ui.visuals().text_color()
                            };
                            let mut clicked = false;
                            for cell in [&ed.index, &ed.name, &ed.arch, &ed.build, &ed.size] {
                                let r = ui.add(
                                    egui::Label::new(
                                        egui::RichText::new(cell).color(color),
                                    )
                                    .sense(egui::Sense::click()),
                                );
                                clicked |= r.clicked();
                            }
                            ui.end_row();
                            if clicked {
                                clicked_edition = Some(i);
                            }
                        }
                    });
                });
            }
            if let Some(i) = clicked_edition {
                self.click_edition(i);
            }
            if let Some(Info::Linux {
                family,
                arch,
                supported,
                notes,
            }) = &self.info
            {
                ui.group(|ui| {
                    ui.strong("Compatibility");
                    egui::Grid::new("compat").show(ui, |ui| {
                        ui.strong("Distro Family:");
                        ui.label(family);
                        ui.end_row();
                        ui.strong("Architecture:");
                        ui.label(arch);
                        ui.end_row();
                        ui.strong("Supported:");
                        if *supported {
                            ui.colored_label(ok_color(ui), "Supported");
                        } else {
                            ui.colored_label(ui.visuals().error_fg_color, "Unsupported");
                        }
                        ui.end_row();
                        ui.strong("Notes:");
                        ui.label(notes);
                        ui.end_row();
                    });
                });
            }
            if let Some(form) = &mut self.form {
                ui.group(|ui| {
                    ui.strong("Options");
                    form.ui(ui);
                });
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::gui::tests::{settle, step_until, window, Stub};
    use egui::accesskit::Role;
    use egui_kittest::kittest::{NodeT, Queryable};

    fn test_cx() -> Cx {
        Cx {
            cli: vec!["true".into()],
            opener: vec!["true".into()],
            tab: crate::gui::Tab::Windows,
            pending: Default::default(),
            active: None,
            panel: Default::default(),
        }
    }

    #[test]
    fn download_link_enable_rule() {
        let sha = "a".repeat(64);
        assert!(!download_link_ok("ftp://x/y.iso", &sha));
        assert!(!download_link_ok("www.example.org/x.iso", &sha));
        assert!(!download_link_ok("https://x", &"a".repeat(63)));
        assert!(!download_link_ok("https://x", &"a".repeat(65)));
        assert!(!download_link_ok(
            "https://x",
            &format!("{}g", "a".repeat(63))
        ));
        assert!(download_link_ok("http://x", &sha));
        assert!(download_link_ok(" https://x/y.iso ", &sha.to_uppercase()));
    }

    #[test]
    fn download_link_argv_and_env() {
        let sha = "0123456789ABCDEF".repeat(4);
        let spec = link_job(" https://ex.org/w.iso?sig=1 ", &sha);
        assert_eq!(
            spec.args,
            vec!["iso", "download", "--sha256", &sha.to_lowercase()]
        );
        assert!(!spec.args.iter().any(|a| a.contains("ex.org")));
        assert_eq!(
            spec.env,
            vec![(
                "TUXUTIL_DOWNLOAD_URL".to_string(),
                "https://ex.org/w.iso?sig=1".to_string()
            )]
        );
        assert!(matches!(spec.on_success, Success::Saved));
    }

    #[test]
    fn build_argv_forms() {
        let form_args = vec![
            "--edition".to_string(),
            "6".to_string(),
            "--flag".to_string(),
        ];
        assert_eq!(
            build_args("winiso", "/tmp/a.iso", "/tmp/out.iso", &form_args),
            vec![
                "winiso",
                "build",
                "/tmp/a.iso",
                "-o",
                "/tmp/out.iso",
                "--edition",
                "6",
                "--flag"
            ]
        );
        assert_eq!(
            build_args("linuxiso", "-weird.iso", "-out.iso", &[]),
            vec!["linuxiso", "build", "./-weird.iso", "-o=-out.iso"]
        );
    }

    #[test]
    fn stale_info_answer_is_dropped() {
        let mut t = IsoBuilderTab::new("winiso");
        t.iso_path = "/a.iso".into();
        t.info_for = "/a.iso".into();
        t.answer(
            "info",
            (
                0,
                r#"{"editions":[{"index":1,"name":"Pro","arch":"x64","build":"22631","size_bytes":123}]}"#
                    .into(),
                String::new(),
            ),
        );
        assert!(matches!(&t.info, Some(Info::Editions(e)) if e.len() == 1));
        t.iso_path = "/b.iso".into(); // the field has moved on
        t.answer("info", (0, r#"{"editions":[]}"#.into(), String::new()));
        assert!(matches!(&t.info, Some(Info::Editions(e)) if e.len() == 1));
    }

    #[test]
    fn linuxiso_build_waits_for_supported_info() {
        let mut t = IsoBuilderTab::new("linuxiso");
        let cx = test_cx();
        t.iso_path = "/x.iso".into();
        t.out_path = "/o.iso".into();
        t.info_for = "/x.iso".into();
        assert!(!t.can_build(&cx));
        t.answer(
            "info",
            (
                0,
                r#"{"family":"arch","arch":"x64","supported":false,"notes":"no squashfs found"}"#
                    .into(),
                String::new(),
            ),
        );
        assert!(!t.can_build(&cx));
        assert!(t
            .info_error
            .as_deref()
            .unwrap()
            .contains("no squashfs found"));
        t.answer(
            "info",
            (
                0,
                r#"{"family":"debian","arch":"x64","supported":true,"notes":""}"#.into(),
                String::new(),
            ),
        );
        assert!(t.can_build(&cx));
        assert!(t.info_error.is_none());
    }

    #[test]
    fn winiso_edition_click_sets_the_form() {
        let mut t = IsoBuilderTab::new("winiso");
        t.answer(
            "options",
            (
                0,
                r#"[{"flag":"--edition","type":"str","label":"Edition","help":"","default":""}]"#
                    .into(),
                String::new(),
            ),
        );
        t.iso_path = "/x.iso".into();
        t.info_for = "/x.iso".into();
        t.answer(
            "info",
            (
                0,
                r#"{"editions":[{"index":1,"name":"Home","arch":"x64","build":"b","size_bytes":10},{"index":2,"name":"Pro","arch":"x64","build":"b","size_bytes":20}]}"#
                    .into(),
                String::new(),
            ),
        );
        t.click_edition(1);
        assert_eq!(
            t.form.as_ref().unwrap().collect_args(),
            vec!["--edition", "2"]
        );
        // Options arriving after the pick (e.g. a Retry) keep the picked edition.
        t.answer(
            "options",
            (
                0,
                r#"[{"flag":"--edition","type":"str","label":"Edition","help":"","default":""}]"#
                    .into(),
                String::new(),
            ),
        );
        assert_eq!(
            t.form.as_ref().unwrap().collect_args(),
            vec!["--edition", "2"]
        );
        // The number belongs to this ISO. In another one it can be another edition.
        t.set_source("/y.iso".into(), &mut test_cx());
        assert!(t.form.as_ref().unwrap().collect_args().is_empty());
        assert!(t.info.is_none() && t.selected_edition.is_none());
    }

    #[test]
    fn bad_info_shows_an_error_and_no_old_editions() {
        let mut t = IsoBuilderTab::new("winiso");
        t.iso_path = "/x.iso".into();
        t.info_for = "/x.iso".into();
        for (code, bad, error) in [
            (0, "[]", "info --json should return a JSON object."),
            (0, r#"{"editions":5}"#, "'editions' should be a JSON list."),
            (1, "no ISO", "Command exited with code 1. no ISO"),
        ] {
            let good = r#"{"editions":[{"index":1}]}"#;
            t.answer("info", (0, good.into(), String::new()));
            assert!(t.info.is_some() && t.info_error.is_none());
            t.answer("info", (code, bad.into(), String::new()));
            assert!(t.info.is_none());
            assert_eq!(t.info_error.as_deref(), Some(error));
        }
    }

    #[test]
    fn retry_loads_what_is_missing() {
        let mut t = IsoBuilderTab::new("winiso");
        let mut cx = test_cx();
        t.iso_path = "/x.iso".into();
        for (options, form, queries) in [
            (None, false, vec!["info", "options"]),
            (Some("[]"), true, vec!["info"]),
            // A failed reload keeps the form it had.
            (Some("{}"), true, vec!["info", "options"]),
        ] {
            if let Some(options) = options {
                t.answer("options", (0, options.into(), String::new()));
            }
            assert_eq!(t.form.is_some(), form);
            t.retry(&mut cx);
            let mut asked: Vec<_> = cx.pending.drain().map(|((_, key), _)| key).collect();
            asked.sort();
            assert_eq!(asked, queries, "{options:?}");
        }
    }

    #[test]
    fn each_tab_offers_only_its_own_isos() {
        for (flavour, own) in [("winiso", "w"), ("linuxiso", "l")] {
            let mut t = IsoBuilderTab::new(flavour);
            let list = r#"[{"id":"w","kind":"windows"},{"id":"l","kind":"linux"}]"#;
            t.answer("list", (0, list.into(), String::new()));
            assert_eq!(t.catalog.len(), 1);
            assert_eq!(t.catalog[0].id, own);
            t.catalog_sel = Some(0);
            t.answer("list", (0, "{}".into(), String::new()));
            assert!(t.catalog.is_empty() && t.catalog_sel.is_none());
        }
    }

    #[test]
    fn bad_options_json_sets_the_banner() {
        let mut t = IsoBuilderTab::new("winiso");
        for answer in [
            (1, String::new(), "boom".into()),
            (0, "not json".into(), String::new()),
            (0, r#"[1,2]"#.into(), String::new()),
            (0, r#"{"a":1}"#.into(), String::new()),
        ] {
            t.answer("options", answer);
            assert!(t.options_error.is_some());
            assert!(t.form.is_none());
        }
        t.answer(
            "options",
            (
                0,
                r#"[{"flag":"--x","type":"bool","default":false}]"#.into(),
                String::new(),
            ),
        );
        assert!(t.options_error.is_none());
        assert!(t.form.is_some());
    }

    #[test]
    fn windows_tab_download_link_flow() {
        let stub = Stub::new_recording_url_env(
            "iso",
            r#"case "$1 $2" in
            "doctor --json") echo '{"name":"Mint","id":"mint","family":"debian","missing":[]}' ;;
            "winiso options") echo '[{"flag":"--edition","type":"str","label":"Windows Edition","help":"","default":""}]' ;;
            "iso list") echo '[{"id":"windows-11","name":"Windows 11","kind":"windows","direct":false,"page":"https://www.microsoft.com/software-download/windows11","notes":"paste the link below"},{"id":"arch","name":"Arch Linux","kind":"linux","direct":true,"page":"","notes":""}]' ;;
            "iso download") echo '@saved /tmp/dl.iso' ;;
        esac"#,
        );
        let mut h = window(&stub);
        settle(&mut h);
        h.get_by_label("Windows ISO").click();
        settle(&mut h);
        // Microsoft has no fixed link, so this entry opens the page in the browser.
        h.get_by_role_and_label(Role::ComboBox, "Download").click();
        h.run_steps(3);
        h.get_by_label("Windows 11").click();
        h.run_steps(3);
        h.get_by_label("paste the link below");
        h.get_by_label("Open Download Page").click();
        let page = "https://www.microsoft.com/software-download/windows11\n";
        step_until(&mut h, |_| stub.log().contains(page));
        assert!(!stub.log().contains("iso download"));
        let sha = "0123456789ABCDEF".repeat(4);
        assert!(h
            .get_by_label("Download link")
            .accesskit_node()
            .is_disabled());
        h.get_by_label("Paste a link").click();
        h.run();
        h.get_by_label("Paste a link")
            .type_text("https://example.org/win11.iso?sig=abc");
        h.run();
        h.get_by_label("SHA-256").click();
        h.run();
        h.get_by_label("SHA-256").type_text(&sha);
        h.run();
        let button = h.get_by_label("Download link");
        assert!(!button.accesskit_node().is_disabled());
        button.click();
        settle(&mut h);
        let log = stub.log();
        let lines: Vec<&str> = log.lines().collect();
        assert!(lines.contains(&format!("iso download --sha256 {}", sha.to_lowercase()).as_str()));
        assert!(lines.contains(&"TUXUTIL_DOWNLOAD_URL=https://example.org/win11.iso?sig=abc"));
        assert!(!lines
            .iter()
            .any(|l| l.starts_with("iso download ") && l.contains("example.org")));
    }

    #[test]
    fn a_picked_iso_is_downloaded_built_and_ready_to_flash() {
        let stub = Stub::new(
            "picked",
            r#"case "$1 $2" in
            "doctor --json") echo '{}' ;;
            "linuxiso options") echo '[{"flag":"--hostname","type":"str","default":"tux"}]' ;;
            "linuxiso info") echo '{"family":"arch","supported":true}' ;;
            "iso list") echo '[{"id":"arch","name":"Arch Linux","kind":"linux","direct":true}]' ;;
            "iso download") : > "$0.iso"; echo "@saved $0.iso" ;;
        esac"#,
        );
        let mut h = window(&stub);
        settle(&mut h);
        h.get_by_label("Linux ISO").click();
        settle(&mut h);
        assert!(h.get_by_label("Build ISO").accesskit_node().is_disabled());
        h.get_by_role_and_label(Role::ComboBox, "Download").click();
        h.run_steps(3);
        h.get_by_label("Arch Linux").click();
        h.run_steps(3);
        h.get_by_role_and_label(Role::Button, "Download").click();
        settle(&mut h);
        h.state_mut().linux.out_path = "/out.iso".into();
        h.step();
        h.get_by_label("Build ISO").click();
        settle(&mut h);
        let iso = format!("{}.iso", stub.cli()[0]);
        assert!(stub.log().ends_with(&format!(
            "iso download arch\nlinuxiso info {iso} --json\nlinuxiso build {iso} -o /out.iso --hostname tux\n"
        )));
        h.get_by_label("Flash USB").click();
        settle(&mut h);
        let image = h.get_by_role_and_label(Role::TextInput, "Image to Flash");
        assert_eq!(image.accesskit_node().value().as_deref(), Some("/out.iso"));
    }
}
