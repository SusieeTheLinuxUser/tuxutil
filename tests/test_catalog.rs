//! Data rules for both catalogs, as in tests/test_catalog.py. One bad entry
//! fails here, not at runtime. A wrong type already fails the parse.

use std::collections::{BTreeMap, HashSet};

use serde::Deserialize;
use tuxutil::system::FAMILIES;

#[derive(Deserialize)]
struct App {
    id: String,
    name: String,
    category: String,
    description: String,
    packages: BTreeMap<String, Vec<String>>,
    flatpak: Option<String>,
}

#[derive(Deserialize)]
struct Tweak {
    id: String,
    name: String,
    category: String,
    description: String,
    risk: String,
    apply: Vec<Vec<String>>,
    undo: Vec<Vec<String>>,
    check: Vec<String>,
    families: Vec<String>,
    #[serde(default)]
    requires: Vec<String>,
    #[serde(default, rename = "root")]
    _root: bool,
}

/// Not empty, and no part is blank.
fn filled<S: AsRef<str>>(parts: &[S]) -> bool {
    !parts.is_empty() && parts.iter().all(|part| !part.as_ref().trim().is_empty())
}

#[test]
fn every_app_follows_the_data_rules() {
    let apps: Vec<App> = serde_json::from_str(tuxutil::apps::CATALOG_JSON).unwrap();
    let mut ids = HashSet::new();
    for app in &apps {
        let id = &app.id;
        assert!(ids.insert(id), "duplicate id {id:?}");
        let texts = [id, &app.name, &app.category, &app.description];
        assert!(filled(&texts), "{id}: empty text");
        // An empty "ubuntu" list is fine: Ubuntu then gets the Flatpak, not Debian's package.
        let mut native = app.packages.clone();
        let ubuntu = native.remove("ubuntu").unwrap_or_default();
        assert!(ubuntu.is_empty() || filled(&ubuntu), "{id}: bad ubuntu");
        for (family, names) in &native {
            assert!(FAMILIES.contains(&family.as_str()), "{id}: family {family}");
            assert!(filled(names), "{id}: bad package list for {family}");
        }
        assert!(app.flatpak.iter().all(|f| filled(&[f])), "{id}: flatpak");
        let somewhere = !native.is_empty() || app.flatpak.is_some();
        assert!(somewhere, "{id}: neither packages nor flatpak");
    }
}

#[test]
fn every_tweak_follows_the_data_rules() {
    let tweaks: Vec<Tweak> = serde_json::from_str(tuxutil::tweaks::CATALOG_JSON).unwrap();
    let mut ids = HashSet::new();
    for tweak in &tweaks {
        let id = &tweak.id;
        assert!(ids.insert(id), "duplicate id {id:?}");
        let texts = [id, &tweak.name, &tweak.category, &tweak.description];
        assert!(filled(&texts), "{id}: empty text");
        let risk = tweak.risk.as_str();
        assert!(["low", "medium", "high"].contains(&risk), "{id}: {risk}");
        for steps in [&tweak.apply, &tweak.undo] {
            let good = !steps.is_empty() && steps.iter().all(|step| filled(step));
            assert!(good, "{id}: bad apply or undo {steps:?}");
        }
        assert!(filled(&tweak.check), "{id}: bad check");
        assert!(!tweak.families.is_empty(), "{id}: no families");
        for family in &tweak.families {
            assert!(FAMILIES.contains(&family.as_str()), "{id}: family {family}");
        }
        for need in &tweak.requires {
            let name = need.strip_prefix("unit:").or(need.strip_prefix("cmd:"));
            assert!(name.is_some_and(|n| !n.is_empty()), "{id}: requires {need}");
        }
    }
}
