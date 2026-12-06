//! Apply and undo system tweaks from the catalog (tuxutil/tweaks.json — the same
//! file the Python app reads, so the two can never drift). Port of `tuxutil/tweaks.py`.

use std::collections::HashSet;

use serde_json::{json, Value};

use crate::cli::CliErr;
use crate::system;

/// Shared catalog: embedded from the Python package's data file.
pub const CATALOG_JSON: &str = include_str!("../tuxutil/tweaks.json");

pub fn load() -> Result<Vec<Value>, String> {
    let data: Value = serde_json::from_str(CATALOG_JSON)
        .map_err(|e| format!("The tweak catalog tweaks.json is not valid JSON: {e}"))?;
    let list = data
        .as_array()
        .ok_or("The tweak catalog tweaks.json should be a JSON list of objects.")?;
    if !list.iter().all(|it| it.is_object()) {
        return Err("The tweak catalog tweaks.json should be a JSON list of objects.".into());
    }
    Ok(list.clone())
}

pub fn select<'a>(catalog: &'a [Value], ids: &[String]) -> Result<Vec<&'a Value>, String> {
    let mut missing = Vec::new();
    let mut out = Vec::new();
    for id in ids {
        match catalog.iter().find(|t| t["id"].as_str() == Some(id)) {
            Some(t) => out.push(t),
            None => missing.push(id.clone()),
        }
    }
    if !missing.is_empty() {
        return Err(format!("Unknown tweak(s): {}", missing.join(", ")));
    }
    Ok(out)
}

/// Unit file names systemd knows, or None when it could not be asked.
/// Real systemd always prints units, so empty output also means the question
/// failed and callers must treat every unit as present.
pub fn unit_files() -> Option<HashSet<String>> {
    let result = system::query(
        &[
            "systemctl".to_string(),
            "list-unit-files".to_string(),
            "--no-legend".to_string(),
            "--no-pager".to_string(),
        ],
        std::time::Duration::from_secs(15),
    );
    if result.code != 0 || result.stdout.trim().is_empty() {
        return None;
    }
    // A masked unit can't be started or enabled, so it counts as missing.
    let mut units = HashSet::new();
    for line in result.stdout.lines().filter(|l| !l.trim().is_empty()) {
        let mut parts = line.split_whitespace();
        if let Some(name) = parts.next() {
            let masked = parts
                .next()
                .map(|s| s.starts_with("masked"))
                .unwrap_or(false);
            if !masked {
                units.insert(name.to_string());
            }
        }
    }
    Some(units)
}

/// '' when the tweak can run here, else a short why-not string.
pub fn unavailability_reason(
    tweak: &Value,
    family: &str,
    units: Option<&HashSet<String>>,
) -> String {
    let families = tweak["families"].as_array().cloned().unwrap_or_default();
    if !families.iter().any(|f| f.as_str() == Some(family)) {
        let list = families
            .iter()
            .filter_map(|f| f.as_str())
            .collect::<Vec<_>>()
            .join("/");
        return format!("only for {list}");
    }
    for need in tweak
        .get("requires")
        .and_then(|r| r.as_array())
        .cloned()
        .unwrap_or_default()
    {
        let need = need.as_str().unwrap_or("");
        // Python: kind, _, name = need.partition(":") — name is everything after the first colon.
        let (kind, name) = match need.split_once(':') {
            Some((k, rest)) => (k, rest),
            None => (need, ""),
        };
        // units None means systemd could not be asked: assume the unit exists.
        if kind == "unit" {
            if let Some(units) = units {
                if !units.contains(name) {
                    return format!("needs {name}");
                }
            }
        } else if kind == "cmd" {
            // A desktop user's PATH often lacks the sbin folders, where tools like ufw live.
            let path = format!(
                "{}:/usr/sbin:/sbin",
                std::env::var("PATH").unwrap_or_default()
            );
            if system::which_in(name, std::ffi::OsString::from(path)).is_none() {
                return format!("needs {name}");
            }
        }
    }
    String::new()
}

/// True/False from the check command's exit code, or None if it cannot run.
pub fn applied(tweak: &Value) -> Option<bool> {
    let check: Vec<String> = tweak["check"]
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect()
        })
        .unwrap_or_default();
    let result = system::query(&check, std::time::Duration::from_secs(10));
    if result.code == 127 {
        return None;
    }
    Some(result.code == 0)
}

pub fn view(tweak: &Value, family: &str, units: Option<&HashSet<String>>) -> Value {
    let reason = unavailability_reason(tweak, family, units);
    json!({
        "id": tweak["id"],
        "name": tweak["name"],
        "category": tweak["category"],
        "description": tweak["description"],
        "risk": tweak["risk"],
        "applied": if reason.is_empty() { applied(tweak) } else { None },
        "available": reason.is_empty(),
        "reason": reason,
    })
}

pub fn cmd_list(distro: &system::Distro, as_json: bool) -> Result<i32, CliErr> {
    let catalog = load().map_err(CliErr::Msg)?;
    let units = unit_files(); // one query for the whole listing, not one per tweak
    let rows: Vec<Value> = catalog
        .iter()
        .map(|t| view(t, &distro.family, units.as_ref()))
        .collect();
    if as_json {
        println!("{}", serde_json::to_string_pretty(&rows).unwrap());
        return Ok(0);
    }
    for row in &rows {
        let s = |k: &str| row[k].as_str().unwrap_or_default();
        let state = if !row["available"].as_bool().unwrap() {
            format!("unavailable ({})", s("reason"))
        } else {
            match &row["applied"] {
                Value::Null => "unknown".to_string(),
                v if v.as_bool().unwrap() => "applied".to_string(),
                _ => "not applied".to_string(),
            }
        };
        println!("{}\t{}\t{}\t{}", s("id"), s("name"), s("risk"), state);
    }
    Ok(0)
}

pub fn run_actions(distro: &system::Distro, ids: &[String], key: &str) -> Result<i32, CliErr> {
    let catalog = load().map_err(CliErr::Msg)?;
    let chosen = select(&catalog, ids).map_err(CliErr::Msg)?;
    let units = unit_files();
    let reasons: Vec<(String, String)> = chosen
        .iter()
        .map(|t| {
            (
                t["id"].as_str().unwrap_or_default().to_string(),
                unavailability_reason(t, &distro.family, units.as_ref()),
            )
        })
        .collect();
    let missing: Vec<String> = reasons
        .iter()
        .filter(|(_, r)| !r.is_empty())
        .map(|(id, r)| format!("{id} ({r})"))
        .collect();
    if !missing.is_empty() {
        return Err(CliErr::Msg(format!(
            "Not available on {}: {}",
            distro.family,
            missing.join(", ")
        )));
    }

    let mut runnable = Vec::new();
    for tweak in &chosen {
        let state = applied(tweak);
        let id = tweak["id"].as_str().unwrap_or_default();
        if key == "apply" && state == Some(true) {
            println!("skipping {id}: already applied");
            continue;
        }
        if key == "undo" && state == Some(false) {
            println!("skipping {id}: not applied");
            continue;
        }
        // None means the check could not run, so proceed either way.
        runnable.push(tweak);
    }
    if runnable.is_empty() {
        system::progress(100, "nothing to do");
        return Ok(0);
    }

    type Step = (String, Vec<String>, bool);
    type Group = (bool, Vec<(String, Vec<String>)>);
    let mut steps: Vec<Step> = Vec::new();
    for tweak in &runnable {
        let root = tweak.get("root").and_then(|r| r.as_bool()).unwrap_or(true);
        if let Some(cmds) = tweak.get(key).and_then(|c| c.as_array()) {
            for cmd in cmds {
                let argv: Vec<String> = cmd
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .filter_map(|v| v.as_str().map(String::from))
                            .collect()
                    })
                    .unwrap_or_default();
                steps.push((
                    tweak["id"].as_str().unwrap_or_default().to_string(),
                    argv,
                    root,
                ));
            }
        }
    }
    let mut groups: Vec<Group> = Vec::new();
    for (tweak_id, cmd, root) in steps {
        if !groups.is_empty() && groups.last().unwrap().0 == root {
            groups.last_mut().unwrap().1.push((tweak_id, cmd));
        } else {
            groups.push((root, vec![(tweak_id, cmd)]));
        }
    }

    system::progress(0, &format!("{key} {} tweak(s)", runnable.len()));
    let total = groups.len();
    for (index, (root, items)) in groups.iter().enumerate() {
        let mut seen: Vec<&str> = Vec::new();
        for (id, _) in items {
            if !seen.contains(&id.as_str()) {
                seen.push(id);
            }
        }
        let label = seen.join(",");
        system::progress(((index + 1) as i64) * 100 / (total as i64 + 1), &label);
        let cmds: Vec<Vec<String>> = items.iter().map(|(_, c)| c.clone()).collect();
        if *root {
            let joined = system::as_root_all(&cmds).map_err(CliErr::Msg)?;
            system::run(&joined, true, false)?;
        } else {
            for cmd in &cmds {
                system::run(cmd, true, false)?;
            }
        }
    }
    system::progress(100, "done");
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_loads_and_is_the_shared_file() {
        let catalog = load().unwrap();
        assert_eq!(catalog.len(), 32);
    }

    #[test]
    fn reason_for_family_and_requires() {
        let t = json!({"id":"x","families":["fedora","suse"],"requires":["unit:firewalld.service","cmd:ufw"]});
        assert_eq!(
            unavailability_reason(&t, "arch", None),
            "only for fedora/suse"
        );
        let mut units = HashSet::new();
        assert_eq!(
            unavailability_reason(&t, "fedora", Some(&units)),
            "needs firewalld.service"
        );
        units.insert("firewalld.service".to_string());
        // cmd:ufw is looked up on PATH + sbin folders; this test env may or may not have it
        let reason = unavailability_reason(&t, "fedora", Some(&units));
        assert!(reason.is_empty() || reason == "needs ufw", "{reason}");
    }

    #[test]
    fn cmd_requirement_missing_from_path_and_sbin_is_unavailable() {
        // A tool name no machine has: deterministic on any host, unlike ufw/flatpak
        // which some machines really do carry in /usr/sbin.
        let t =
            json!({"id":"x","families":["arch"],"requires":["cmd:definitely-not-a-real-tool-xyz"]});
        assert_eq!(
            unavailability_reason(&t, "arch", None),
            "needs definitely-not-a-real-tool-xyz"
        );
    }

    #[test]
    fn masked_units_count_as_missing() {
        // unit_files parsing is exercised through the integration tests' systemctl stub;
        // here pin the reason logic: a masked unit is not in the set.
        let t = json!({"id":"x","families":["arch"],"requires":["unit:masked.service"]});
        let mut units = HashSet::new();
        units.insert("other.service".to_string());
        assert_eq!(
            unavailability_reason(&t, "arch", Some(&units)),
            "needs masked.service"
        );
        // None (systemd unaskable): assume present
        assert_eq!(unavailability_reason(&t, "arch", None), "");
    }

    #[test]
    fn view_shape() {
        let t = json!({
            "id": "fstrim-timer", "name": "Enable weekly SSD trim", "category": "storage",
            "description": "d", "risk": "low", "families": ["arch"],
            "apply": [["systemctl", "enable", "--now", "fstrim.timer"]],
            "undo": [["systemctl", "disable", "--now", "fstrim.timer"]],
            "check": ["/bin/true"], // absolute: immune to the PATH-mutating tests running in parallel
        });
        let v = view(&t, "arch", None);
        assert_eq!(v["available"], true);
        assert_eq!(v["applied"], true); // check exits 0
        assert_eq!(v["reason"], "");
        let v = view(&t, "nixos", None);
        assert_eq!(v["available"], false);
        assert_eq!(v["reason"], "only for arch");
        assert_eq!(v["applied"], Value::Null);
    }

    #[test]
    fn select_reports_unknown_ids() {
        let catalog = load().unwrap();
        let err = select(&catalog, &["bogus".to_string()]).unwrap_err();
        assert_eq!(err, "Unknown tweak(s): bogus");
    }
}
