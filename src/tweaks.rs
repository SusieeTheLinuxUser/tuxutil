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
    validate(list)?;
    Ok(list.clone())
}

/// The catalog is trusted data, but a bad edit must fail with one error line,
/// not a panic in Command::new(&cmd[0]): "check" is one command (a non-empty
/// array of strings) and "apply"/"undo" are non-empty lists of those.
fn validate(list: &[Value]) -> Result<(), String> {
    for tweak in list {
        let id = tweak["id"].as_str().unwrap_or("?");
        if !is_argv(&tweak["check"]) {
            return Err(format!(
                "The tweak catalog tweaks.json entry '{id}' must have a non-empty \"check\" command (an array of strings)."
            ));
        }
        for key in ["apply", "undo"] {
            let bad = tweak.get(key).is_some_and(|v| !is_cmd_list(v));
            if bad {
                return Err(format!(
                    "The tweak catalog tweaks.json entry '{id}' has an invalid \"{key}\": expected a non-empty list of non-empty command arrays."
                ));
            }
        }
    }
    Ok(())
}

/// One command: a non-empty array of string parts.
fn is_argv(value: &Value) -> bool {
    value
        .as_array()
        .is_some_and(|argv| !argv.is_empty() && argv.iter().all(|part| part.is_string()))
}

/// A list of commands.
fn is_cmd_list(value: &Value) -> bool {
    value
        .as_array()
        .is_some_and(|cmds| !cmds.is_empty() && cmds.iter().all(is_argv))
}

/// Python's bool() on a JSON value: only false, 0, "", [], {} and null are false.
fn py_bool(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64() != Some(0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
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
    if check.is_empty() {
        // load() rejects this; a direct call must not panic in Command::new(&cmd[0]).
        return None;
    }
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
        crate::outln!("{}", serde_json::to_string_pretty(&rows).unwrap());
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
        crate::outln!("{}\t{}\t{}\t{}", s("id"), s("name"), s("risk"), state);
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
            crate::outln!("skipping {id}: already applied");
            continue;
        }
        if key == "undo" && state == Some(false) {
            crate::outln!("skipping {id}: not applied");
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
        // Python: bool(tweak.get("root", True)) — 0 and null are false there too.
        let root = tweak.get("root").map(py_bool).unwrap_or(true);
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
                // load() rejects empty argv; a direct call must not panic in Command::new(&cmd[0]).
                if argv.is_empty() {
                    continue;
                }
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

    #[test]
    fn py_bool_mirrors_python_truthiness() {
        assert!(py_bool(&json!(true)));
        assert!(!py_bool(&json!(false)));
        assert!(!py_bool(&json!(0)));
        assert!(!py_bool(&json!(0.0)));
        assert!(py_bool(&json!(2)));
        assert!(!py_bool(&json!("")));
        assert!(py_bool(&json!("false"))); // Python: bool("false") is True
        assert!(!py_bool(&json!(null)));
        assert!(!py_bool(&json!([])));
        assert!(py_bool(&json!([0])));
        assert!(!py_bool(&json!({})));
    }

    #[test]
    fn catalog_validation_rejects_empty_or_non_string_commands() {
        let ok =
            json!({"id":"a","check":["/bin/true"],"apply":[["/bin/true"]],"undo":[["/bin/false"]]});
        assert!(validate(&[ok]).is_ok());
        // no check at all (applied() runs it unconditionally)
        let bad = json!({"id":"b","apply":[["/bin/true"]]});
        let err = validate(&[bad]).unwrap_err();
        assert!(err.contains("'b'") && err.contains("check"), "{err}");
        // empty or malformed check / apply / undo
        for bad in [
            json!({"id":"c","check":[]}),
            json!({"id":"d","check":[[]]}),
            json!({"id":"e","check":["/bin/true", 5]}),
            json!({"id":"f","check":["/bin/true"],"apply":[[]]}),
            json!({"id":"g","check":["/bin/true"],"undo":"yes"}),
            json!({"id":"h","check":["/bin/true"],"apply":[]}),
        ] {
            assert!(validate(std::slice::from_ref(&bad)).is_err(), "{bad}");
        }
        // the shipped catalog passes
        assert!(validate(&load().unwrap()).is_ok());
    }
}
