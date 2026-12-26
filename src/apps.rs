//! Install and remove apps from the catalog (tuxutil/apps.json — the same file
//! the Python app reads, so the two can never drift). Port of `tuxutil/apps.py`.

use std::collections::HashSet;

use serde_json::{json, Value};

use crate::cli::CliErr;
use crate::runner::Runner;
use crate::system;

/// Shared catalog: embedded from the Python package's data file.
pub const CATALOG_JSON: &str = include_str!("../tuxutil/apps.json");

/// One process lists every installed name. ponytail: flatpak --columns needs flatpak >= 1.8.
fn native_query(family: &str) -> Option<Vec<String>> {
    Some(match family {
        "arch" => vec!["pacman".into(), "-Qq".into()],
        "debian" => vec![
            "dpkg-query".into(),
            "-W".into(),
            "-f".into(),
            "${db:Status-Status} ${Package}\\n".into(),
        ],
        "fedora" | "suse" => vec![
            "rpm".into(),
            "-qa".into(),
            "--qf".into(),
            "%{NAME}\\n".into(),
        ],
        _ => return None,
    })
}

pub fn load() -> Result<Vec<Value>, String> {
    let data: Value = serde_json::from_str(CATALOG_JSON)
        .map_err(|e| format!("The app catalog apps.json is not valid JSON: {e}"))?;
    let list = data
        .as_array()
        .ok_or("The app catalog apps.json should be a JSON list of objects.")?;
    if !list.iter().all(|it| it.is_object()) {
        return Err("The app catalog apps.json should be a JSON list of objects.".into());
    }
    Ok(list.clone())
}

fn names(
    runner: &dyn Runner,
    cmd: Option<&[String]>,
    strict: bool,
) -> Result<HashSet<String>, String> {
    let Some(cmd) = cmd else {
        return Ok(HashSet::new());
    };
    let result = runner.query(cmd, std::time::Duration::from_secs(15));
    if result.code != 0 {
        if strict {
            return Err(format!(
                "Could not read the installed apps with {}, so nothing was removed.",
                cmd[0]
            ));
        }
        return Ok(HashSet::new());
    }
    Ok(result
        .stdout
        .lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .collect())
}

/// strict stops on a failed query. Removal must not mistake it for "not installed".
pub fn installed_names(
    runner: &dyn Runner,
    family: &str,
    strict: bool,
) -> Result<(HashSet<String>, HashSet<String>), String> {
    let mut native = names(runner, native_query(family).as_deref(), strict)?;
    if family == "debian" {
        // dpkg also lists removed packages that left their config files behind.
        native = native
            .into_iter()
            .filter(|l| l.starts_with("installed "))
            .map(|l| l.split_whitespace().nth(1).unwrap_or_default().to_string())
            .collect();
    }
    let mut flatpaks = HashSet::new();
    // No flatpak at all is a normal answer, not a failed query.
    let flatpak_cmd = vec![
        "flatpak".to_string(),
        "list".to_string(),
        "--app".to_string(),
        "--columns=application".to_string(),
    ];
    let strict_flatpak = strict && runner.has("flatpak");
    for line in names(runner, Some(&flatpak_cmd), strict_flatpak)? {
        // A header, if a future flatpak prints one, has no dot. App ids do.
        if line.contains('.') {
            flatpaks.insert(
                line.split_whitespace()
                    .next()
                    .unwrap_or_default()
                    .to_string(),
            );
        }
    }
    Ok((native, flatpaks))
}

/// IDs that ship Ubuntu's archives (or say ID_LIKE=ubuntu). Debian itself is not in this set.
pub const UBUNTU_IDS: &[&str] = &[
    "ubuntu",
    "linuxmint",
    "pop",
    "zorin",
    "elementary",
    "neon",
    "kubuntu",
    "xubuntu",
    "lubuntu",
    "ubuntu-mate",
    "tuxedo",
    "ubuntustudio",
    "ubuntu-core",
];
pub const FLATHUB_URL: &str = "https://dl.flathub.org/repo/flathub.flatpakrepo";

/// True for Ubuntu and derivatives. Debian proper stays on the debian package names.
fn wants_ubuntu(distro: &system::Distro) -> bool {
    if UBUNTU_IDS.contains(&distro.id.as_str()) {
        return true;
    }
    if distro.family != "debian" || distro.id == "debian" {
        return false;
    }
    let path = std::env::var("TUXUTIL_OS_RELEASE").unwrap_or_else(|_| "/etc/os-release".into());
    let Ok(text) = std::fs::read_to_string(path) else {
        return false;
    };
    let info = system::parse_os_release(&text);
    if info.get("ID").map(|s| s.to_lowercase()).as_deref() != Some(distro.id.as_str()) {
        return false;
    }
    info.get("ID_LIKE")
        .map(|s| s.to_lowercase())
        .unwrap_or_default()
        .split_whitespace()
        .any(|t| t == "ubuntu")
}

/// Package names for this distro. An ubuntu override wins over the debian family list.
pub fn packages_for(app: &Value, distro: &system::Distro) -> Vec<String> {
    let packages = app.get("packages").and_then(|p| p.as_object());
    if wants_ubuntu(distro) {
        if let Some(list) = packages
            .and_then(|p| p.get("ubuntu"))
            .and_then(|u| u.as_array())
        {
            return list
                .iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect();
        }
    }
    packages
        .and_then(|p| p.get(&distro.family))
        .and_then(|f| f.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default()
}

/// Names that count as installed and can be removed, but are never installed: from an
/// optional repo, or what older versions of tuxutil installed.
fn also_installed(app: &Value, distro: &system::Distro) -> Vec<String> {
    app["also_installed"][distro.family.as_str()]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str().map(String::from))
        .collect()
}

pub fn view(
    app: &Value,
    distro: &system::Distro,
    native: &HashSet<String>,
    flatpaks: &HashSet<String>,
) -> Value {
    let pkgs = packages_for(app, distro);
    let flatpak = app.get("flatpak").and_then(|f| f.as_str()).unwrap_or("");
    let native_ok = (!pkgs.is_empty() && pkgs.iter().all(|p| native.contains(p)))
        || also_installed(app, distro)
            .iter()
            .any(|p| native.contains(p));
    let flatpak_ok = !flatpak.is_empty() && flatpaks.contains(flatpak);
    json!({
        "id": app["id"],
        "name": app["name"],
        "category": app["category"],
        "description": app["description"],
        "installed": native_ok || flatpak_ok,
        "available": !pkgs.is_empty() || !flatpak.is_empty(),
    })
}

pub fn select<'a>(catalog: &'a [Value], ids: &[String]) -> Result<Vec<&'a Value>, String> {
    let mut missing = Vec::new();
    let mut out = Vec::new();
    for id in ids {
        match catalog.iter().find(|a| a["id"].as_str() == Some(id)) {
            Some(app) => out.push(app),
            None => missing.push(id.clone()),
        }
    }
    if !missing.is_empty() {
        return Err(format!("Unknown app(s): {}", missing.join(", ")));
    }
    Ok(out)
}

pub fn dedupe(items: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    items
        .into_iter()
        .filter(|i| seen.insert(i.clone()))
        .collect()
}

/// Native packages in one group, flatpak ids in another. Native wins when both exist.
/// With installed=(native names, flatpak ids), an app that has any variant installed
/// plans exactly those, so removing it removes what is really there. An app with
/// nothing installed is skipped, so one stale request cannot fail the whole batch.
pub fn plan(
    apps: &[&Value],
    distro: &system::Distro,
    installed: Option<(&HashSet<String>, &HashSet<String>)>,
) -> (Vec<String>, Vec<String>, Vec<String>) {
    let mut native = Vec::new();
    let mut flatpaks = Vec::new();
    let mut unavailable = Vec::new();
    for app in apps {
        let pkgs = packages_for(app, distro);
        if let Some((native_set, flatpak_set)) = installed {
            let have_native: Vec<String> = pkgs
                .into_iter()
                .chain(also_installed(app, distro))
                .filter(|p| native_set.contains(p))
                .collect();
            let have_flatpak: Vec<String> = match app.get("flatpak").and_then(|f| f.as_str()) {
                Some(f) if flatpak_set.contains(f) => vec![f.to_string()],
                _ => Vec::new(),
            };
            if !have_native.is_empty() || !have_flatpak.is_empty() {
                native.extend(have_native);
                flatpaks.extend(have_flatpak);
            }
            // Nothing of this app is installed, so there is nothing to remove.
            continue;
        }
        if !pkgs.is_empty() {
            native.extend(pkgs);
        } else if let Some(f) = app
            .get("flatpak")
            .and_then(|f| f.as_str())
            .filter(|f| !f.is_empty())
        {
            flatpaks.push(f.to_string());
        } else {
            unavailable.push(app["id"].as_str().unwrap_or_default().to_string());
        }
    }
    (dedupe(native), dedupe(flatpaks), unavailable)
}

/// (needs_root, argv) steps. Flatpak uses the per-user remote and needs no root.
pub fn commands_for(
    native: &[String],
    flatpaks: &[String],
    family: &str,
    verb: &str,
) -> Result<Vec<(bool, Vec<String>)>, String> {
    let table = if verb == "install" {
        system::install_cmd(family)
    } else {
        system::remove_cmd(family)
    };
    let mut steps = Vec::new();
    if !native.is_empty() {
        let table = table.ok_or_else(|| {
            format!("Don't know how to {verb} native packages on family '{family}'.")
        })?;
        if family == "debian" && verb == "install" {
            // A fresh system has no package lists and old ones point at removed files.
            // One broken third-party repo must not block the install, as the old lists may still do.
            steps.push((
                true,
                vec!["sh".into(), "-c".into(), "apt-get update || true".into()],
            ));
        }
        let mut cmd: Vec<String> = table.iter().map(|s| s.to_string()).collect();
        cmd.extend(native.iter().cloned());
        steps.push((true, cmd));
    }
    if !flatpaks.is_empty() {
        if verb == "install" {
            steps.push((
                false,
                vec![
                    "flatpak".into(),
                    "remote-add".into(),
                    "--user".into(),
                    "--if-not-exists".into(),
                    "flathub".into(),
                    FLATHUB_URL.into(),
                ],
            ));
            let mut cmd = vec![
                "flatpak".into(),
                "install".into(),
                "--user".into(),
                "-y".into(),
                "flathub".into(),
            ];
            cmd.extend(flatpaks.iter().cloned());
            steps.push((false, cmd));
        } else {
            // No --user: `apps list` counts per-user and system-wide installs alike.
            // ponytail: flatpak errors out if the app is in both; pick by installation if that comes up.
            let mut cmd = vec!["flatpak".into(), "uninstall".into(), "-y".into()];
            cmd.extend(flatpaks.iter().cloned());
            steps.push((false, cmd));
        }
    }
    Ok(steps)
}

/// Run install steps. Root steps in a row share a single escalation, so the
/// password is asked once; a lone one is not wrapped in a shell.
fn run_steps(runner: &dyn Runner, steps: Vec<(bool, Vec<String>)>) -> Result<(), CliErr> {
    let mut groups: Vec<(bool, Vec<Vec<String>>)> = Vec::new();
    for (root, cmd) in steps {
        match groups.last_mut() {
            Some((true, cmds)) if root => cmds.push(cmd),
            _ => groups.push((root, vec![cmd])),
        }
    }
    let total = groups.len() as i64;
    for (index, (root, mut cmds)) in groups.into_iter().enumerate() {
        let label = cmds[0][..cmds[0].len().min(3)].join(" ");
        system::progress((index as i64 + 1) * 100 / (total + 1), &label);
        if !root {
            runner.run(&cmds[0])?;
        } else if cmds.len() == 1 {
            runner.run_as_root(cmds.remove(0))?;
        } else {
            runner.run_as_root(system::sh_all(&cmds))?;
        }
    }
    Ok(())
}

pub fn cmd_list(
    runner: &dyn Runner,
    distro: &system::Distro,
    as_json: bool,
) -> Result<i32, CliErr> {
    let (native, flatpaks) = installed_names(runner, &distro.family, false).map_err(CliErr::Msg)?;
    let rows: Vec<Value> = load()
        .map_err(CliErr::Msg)?
        .iter()
        .map(|app| view(app, distro, &native, &flatpaks))
        .collect();
    if as_json {
        crate::outln!("{}", serde_json::to_string_pretty(&rows).unwrap());
        return Ok(0);
    }
    for row in &rows {
        let state = if row["installed"].as_bool().unwrap() {
            "installed"
        } else if row["available"].as_bool().unwrap() {
            "available"
        } else {
            "unavailable"
        };
        let s = |k: &str| row[k].as_str().unwrap_or_default();
        crate::outln!("{}\t{}\t{}\t{}", s("id"), s("name"), s("category"), state);
    }
    Ok(0)
}

pub fn change(
    runner: &dyn Runner,
    distro: &system::Distro,
    ids: &[String],
    verb: &str,
) -> Result<i32, CliErr> {
    let catalog = load().map_err(CliErr::Msg)?;
    let apps = select(&catalog, ids).map_err(CliErr::Msg)?;
    // The package manager would take along what needs these: the desktop, or zypper itself.
    let needed = |app: &&&Value| verb == "remove" && app["removable"] == false;
    if let Some(app) = apps.iter().find(needed) {
        return Err(CliErr::Msg(format!(
            "{} can't be removed here: important parts of the system would go with it. Nothing was removed.",
            app["name"].as_str().unwrap_or_default()
        )));
    }
    let installed = if verb == "remove" {
        Some(installed_names(runner, &distro.family, true).map_err(CliErr::Msg)?)
    } else {
        None
    };
    let (native, flatpaks, unavailable) = match &installed {
        Some((n, f)) => plan(&apps, distro, Some((n, f))),
        None => plan(&apps, distro, None),
    };
    if !unavailable.is_empty() {
        return Err(CliErr::Msg(format!(
            "Not available on {}: {}",
            distro.family,
            unavailable.join(", ")
        )));
    }
    let steps = commands_for(&native, &flatpaks, &distro.family, verb).map_err(CliErr::Msg)?;
    if steps.is_empty() {
        return Err(CliErr::Msg("Nothing to do.".into()));
    }
    system::progress(0, &format!("{verb} {} app(s)", apps.len()));
    run_steps(runner, steps)?;
    system::progress(100, "done");
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::{argv, FakeRunner};

    fn distro(id: &str, family: &str) -> system::Distro {
        system::Distro {
            id: id.into(),
            name: id.into(),
            family: family.into(),
        }
    }

    fn app(json_text: &str) -> Value {
        serde_json::from_str(json_text).unwrap()
    }

    #[test]
    fn catalog_loads_and_is_the_shared_file() {
        let catalog = load().unwrap();
        assert_eq!(catalog.len(), 99);
        assert!(catalog
            .iter()
            .all(|a| a["id"].is_string() && a["name"].is_string()));
    }

    #[test]
    fn packages_for_ubuntu_override_wins_over_debian() {
        let catalog = load().unwrap();
        let packages = |id: &str, distro_id: &str, family: &str| {
            let app = catalog.iter().find(|a| a["id"] == id).unwrap();
            packages_for(app, &distro(distro_id, family))
        };
        // Ubuntu and Mint have no such package, or one that only installs a snap: Flathub instead.
        for id in [
            "firefox",
            "chromium",
            "thunderbird",
            "prism-launcher",
            "telegram",
            "fastfetch",
            "gamescope",
        ] {
            for distro_id in ["ubuntu", "linuxmint"] {
                assert!(packages(id, distro_id, "debian").is_empty(), "{id}");
            }
        }
        for (id, package) in [
            ("firefox", "firefox-esr"),
            ("chromium", "chromium"),
            ("thunderbird", "thunderbird"),
        ] {
            assert_eq!(packages(id, "debian", "debian"), [package]);
        }
        assert_eq!(packages("git", "ubuntu", "debian"), ["git"]);
        assert_eq!(packages("firefox", "arch", "arch"), ["firefox"]);
    }

    #[test]
    fn view_marks_installed_via_native_or_flatpak() {
        let firefox = load()
            .unwrap()
            .into_iter()
            .find(|a| a["id"] == "firefox")
            .unwrap();
        let d = distro("arch", "arch");
        let mut native = HashSet::new();
        native.insert("firefox".to_string());
        let v = view(&firefox, &d, &native, &HashSet::new());
        assert_eq!(v["installed"], true);
        assert_eq!(v["available"], true);
        let mut flatpaks = HashSet::new();
        flatpaks.insert("org.mozilla.firefox".to_string());
        let v = view(&firefox, &d, &HashSet::new(), &flatpaks);
        assert_eq!(v["installed"], true);
        let v = view(&firefox, &d, &HashSet::new(), &HashSet::new());
        assert_eq!(v["installed"], false);
    }

    #[test]
    fn plan_native_wins_and_removal_plans_only_what_is_installed() {
        let firefox = app(
            r#"{"id":"firefox","packages":{"arch":["firefox"]},"flatpak":"org.mozilla.firefox"}"#,
        );
        let d = distro("arch", "arch");
        let (native, flatpaks, unavail) = plan(&[&firefox], &d, None);
        assert_eq!(native, vec!["firefox"]);
        assert!(flatpaks.is_empty() && unavail.is_empty());
        // Remove with the flatpak installed but the native package not: only the flatpak goes.
        let n = HashSet::new();
        let mut f = HashSet::new();
        f.insert("org.mozilla.firefox".to_string());
        let (native, flatpaks, _) = plan(&[&firefox], &d, Some((&n, &f)));
        assert!(native.is_empty());
        assert_eq!(flatpaks, vec!["org.mozilla.firefox"]);
        // Nothing installed: skipped entirely.
        let (native, flatpaks, _) = plan(&[&firefox], &d, Some((&HashSet::new(), &HashSet::new())));
        assert!(native.is_empty() && flatpaks.is_empty());
    }

    #[test]
    fn plan_collects_unavailable() {
        let git = app(r#"{"id":"git","packages":{"arch":["git"]}}"#);
        let d = distro("nixos", "nixos"); // no nixos key, no flatpak
        let (native, flatpaks, unavail) = plan(&[&git], &d, None);
        assert!(native.is_empty() && flatpaks.is_empty());
        assert_eq!(unavail, vec!["git"]);
        let v = view(&git, &d, &HashSet::new(), &HashSet::new());
        assert_eq!(v["available"], false);
    }

    #[test]
    fn commands_for_flatpak_install_uses_the_user_remote() {
        let steps =
            commands_for(&[], &["com.brave.Browser".to_string()], "arch", "install").unwrap();
        assert_eq!(steps.len(), 2);
        assert!(!steps[0].0 && steps[0].1.contains(&"remote-add".to_string()));
        assert!(
            !steps[1].0
                && steps[1].1.contains(&"install".to_string())
                && steps[1].1.contains(&"--user".to_string())
        );
        // remove needs no root either
        let steps =
            commands_for(&[], &["com.brave.Browser".to_string()], "arch", "remove").unwrap();
        assert_eq!(steps.len(), 1);
        assert!(!steps[0].0 && steps[0].1[1] == "uninstall");
    }

    #[test]
    fn commands_for_debian_install_prepends_apt_update() {
        let steps = commands_for(&["vlc".to_string()], &[], "debian", "install").unwrap();
        assert_eq!(steps.len(), 2);
        assert_eq!(steps[0].1, vec!["sh", "-c", "apt-get update || true"]);
        assert!(steps[1]
            .1
            .windows(3)
            .any(|w| w == ["apt-get", "install", "-y"]));
    }

    #[test]
    fn select_reports_unknown_ids() {
        let catalog = load().unwrap();
        let err = select(&catalog, &["bogus".to_string()]).unwrap_err();
        assert_eq!(err, "Unknown app(s): bogus");
    }

    const PACMAN_HAS_FIREFOX: (&str, i32, &str) = ("pacman -Qq", 0, "firefox\n");
    const NO_FLATPAKS: (&str, i32, &str) = ("flatpak list", 0, "");

    fn executed(runner: &FakeRunner, family: &str, verb: &str, ids: &[&str]) -> Vec<Vec<String>> {
        let distro = distro(family, family);
        assert_eq!(change(runner, &distro, &argv(ids), verb).unwrap(), 0);
        runner.executed()
    }

    fn flatpak_install(ids: &[&str]) -> Vec<Vec<String>> {
        let mut install = argv(&["flatpak", "install", "--user", "-y", "flathub"]);
        install.extend(argv(ids));
        vec![
            argv(&[
                "flatpak",
                "remote-add",
                "--user",
                "--if-not-exists",
                "flathub",
                FLATHUB_URL,
            ]),
            install,
        ]
    }

    #[test]
    fn install_runs_each_familys_package_manager_as_root() {
        for family in system::FAMILIES {
            let want = match *family {
                "arch" => vec![argv(&[
                    "pkexec",
                    "pacman",
                    "-S",
                    "--needed",
                    "--noconfirm",
                    "firefox",
                ])],
                "debian" => vec![argv(&[
                    "pkexec",
                    "sh",
                    "-c",
                    "sh -c 'apt-get update || true' && env DEBIAN_FRONTEND=noninteractive apt-get install -y -o Dpkg::Options::=--force-confdef,confold firefox-esr",
                ])],
                "fedora" => vec![argv(&["pkexec", "dnf", "install", "-y", "firefox"])],
                "suse" => vec![argv(&[
                    "pkexec",
                    "zypper",
                    "-n",
                    "install",
                    "MozillaFirefox",
                ])],
                // No package names for the other families: Flathub, without root.
                _ => flatpak_install(&["org.mozilla.firefox"]),
            };
            let got = executed(&FakeRunner::desktop_user(), family, "install", &["firefox"]);
            assert_eq!(got, want, "{family}");
        }
    }

    #[test]
    fn install_batches_native_apps_and_keeps_flatpak_unprivileged() {
        let got = executed(
            &FakeRunner::desktop_user(),
            "arch",
            "install",
            &["firefox", "spotify", "git", "git"],
        );
        let mut want = vec![argv(&[
            "pkexec",
            "pacman",
            "-S",
            "--needed",
            "--noconfirm",
            "firefox",
            "git",
        ])];
        want.extend(flatpak_install(&["com.spotify.Client"]));
        assert_eq!(got, want);
    }

    #[test]
    fn remove_takes_only_the_variant_that_is_installed() {
        let mut runner = FakeRunner::desktop_user();
        runner.answers = vec![
            PACMAN_HAS_FIREFOX,
            ("flatpak list", 0, "com.spotify.Client\n"),
        ];
        assert_eq!(
            executed(&runner, "arch", "remove", &["firefox", "spotify", "git"]),
            [
                argv(&["pkexec", "pacman", "-Rns", "--noconfirm", "firefox"]),
                argv(&["flatpak", "uninstall", "-y", "com.spotify.Client"]),
            ]
        );
    }

    #[test]
    fn debian_remove_ignores_packages_that_only_left_config_files() {
        let mut runner = FakeRunner::desktop_user();
        runner.answers = vec![
            ("dpkg-query", 0, "installed vlc\nconfig-files git\n"),
            NO_FLATPAKS,
        ];
        assert_eq!(
            executed(&runner, "debian", "remove", &["vlc", "git"]),
            [argv(&[
                "pkexec",
                "env",
                "DEBIAN_FRONTEND=noninteractive",
                "apt-get",
                "remove",
                "-y",
                "-o",
                "Dpkg::Options::=--force-confdef,confold",
                "vlc"
            ])]
        );
    }

    #[test]
    fn what_the_system_needs_is_not_removed() {
        // On Ubuntu the first two take gnome-shell and the login screen along. On openSUSE
        // GnuPG takes zypper itself.
        for id in ["python", "pipewire", "gnupg"] {
            let mut runner = FakeRunner::desktop_user();
            runner.answers = vec![
                ("dpkg-query", 0, "installed python3\ninstalled pipewire\n"),
                NO_FLATPAKS,
            ];
            let ids = argv(&["vlc", id]);
            let err = change(&runner, &distro("ubuntu", "debian"), &ids, "remove").unwrap_err();
            assert!(
                matches!(&err, CliErr::Msg(m) if m.contains("Nothing was removed")),
                "{err:?}"
            );
            assert!(runner.executed().is_empty());
        }
    }

    #[test]
    fn debian_steam_from_contrib_is_listed_and_removed_but_never_installed() {
        let steam = load().unwrap().into_iter().find(|a| a["id"] == "steam");
        let native = HashSet::from(["steam-installer".to_string()]);
        let none = HashSet::new();
        let d = distro("debian", "debian");
        let steam = steam.unwrap();
        assert_eq!(view(&steam, &d, &native, &none)["installed"], true);
        assert_eq!(
            plan(&[&steam], &d, Some((&native, &none))).0,
            ["steam-installer"]
        );
        let (native, flatpaks, _) = plan(&[&steam], &d, None);
        assert!(native.is_empty());
        assert_eq!(flatpaks, ["com.valvesoftware.Steam"]);
    }

    #[test]
    fn suse_nodejs_removal_takes_the_real_package_too() {
        // nodejs-default is empty and only pulls in the numbered package.
        let node = load().unwrap().into_iter().find(|a| a["id"] == "nodejs");
        let node = node.unwrap();
        let native = HashSet::from(["nodejs-default", "nodejs26"].map(String::from));
        let none = HashSet::new();
        let d = distro("suse", "suse");
        let removed = plan(&[&node], &d, Some((&native, &none))).0;
        assert_eq!(removed, ["nodejs-default", "nodejs26"]);
        assert_eq!(plan(&[&node], &d, None).0, ["nodejs-default"]);
    }

    #[test]
    fn remove_runs_nothing_when_the_installed_list_cannot_be_read() {
        // Either query failing must stop it: "unknown" is not "not installed".
        for answers in [
            vec![("pacman -Qq", 1, ""), NO_FLATPAKS],
            vec![PACMAN_HAS_FIREFOX, ("flatpak list", 1, "")],
        ] {
            let mut runner = FakeRunner::desktop_user();
            runner.answers = answers;
            let ids = argv(&["firefox"]);
            let err = change(&runner, &distro("arch", "arch"), &ids, "remove").unwrap_err();
            assert!(
                matches!(&err, CliErr::Msg(m) if m.contains("so nothing was removed")),
                "{err:?}"
            );
            assert!(runner.executed().is_empty());
        }
    }

    #[test]
    fn remove_works_without_flatpak() {
        let mut runner = FakeRunner::desktop_user();
        runner.missing = vec!["flatpak"];
        runner.answers = vec![PACMAN_HAS_FIREFOX, ("flatpak list", 127, "")];
        assert_eq!(
            executed(&runner, "arch", "remove", &["firefox"]),
            [argv(&[
                "pkexec",
                "pacman",
                "-Rns",
                "--noconfirm",
                "firefox"
            ])]
        );
    }

    #[test]
    fn a_dry_run_install_and_remove_execute_nothing() {
        for verb in ["install", "remove"] {
            let mut runner = FakeRunner::desktop_user();
            runner.dry_run = true;
            runner.answers = vec![PACMAN_HAS_FIREFOX, NO_FLATPAKS];
            assert!(executed(&runner, "arch", verb, &["firefox"]).is_empty());
        }
    }

    #[test]
    fn a_failed_install_stops_before_the_flatpak_half() {
        let mut runner = FakeRunner::desktop_user();
        runner.fails = Some(("pacman", 5));
        let ids = argv(&["firefox", "spotify"]);
        let err = change(&runner, &distro("arch", "arch"), &ids, "install").unwrap_err();
        assert!(
            matches!(err, CliErr::Run(system::RunError::Failed { code: 5, .. })),
            "{err:?}"
        );
        assert_eq!(runner.executed().len(), 1);
    }

    #[test]
    fn one_bad_id_refuses_the_whole_batch_before_anything_runs() {
        for (family, ids, want) in [
            ("arch", ["firefox", "bogus"], "Unknown app(s): bogus"),
            ("nixos", ["firefox", "git"], "Not available on nixos: git"),
        ] {
            let runner = FakeRunner::desktop_user();
            let err = change(&runner, &distro(family, family), &argv(&ids), "install").unwrap_err();
            assert!(matches!(&err, CliErr::Msg(m) if m == want), "{err:?}");
            assert!(runner.executed().is_empty());
        }
    }
}
