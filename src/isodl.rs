//! Download supported live Linux ISOs and open-source Windows download pages.
//! Port of `tuxutil/isodl.py`. Phase 1 milestone: `iso list --json` and the
//! `--dry-run` plan of `iso download`; the downloader itself is phase 5.

use serde_json::{json, Value};

use crate::cli::CliErr;
use crate::system;

/// Shared catalog: embedded from the Python package's data file.
pub const CATALOG_JSON: &str = include_str!("../tuxutil/isodl.json");

pub fn load() -> Result<Vec<Value>, String> {
    let data: Value = serde_json::from_str(CATALOG_JSON)
        .map_err(|e| format!("The ISO catalog isodl.json is not valid JSON: {e}"))?;
    let list = data
        .as_array()
        .ok_or("The ISO catalog isodl.json should be a JSON list of objects.")?;
    if !list.iter().all(|it| it.is_object()) {
        return Err("The ISO catalog isodl.json should be a JSON list of objects.".into());
    }
    Ok(list.clone())
}

pub fn cmd_list() -> Result<i32, CliErr> {
    let catalog = load().map_err(CliErr::Msg)?;
    let rows: Vec<Value> = catalog
        .iter()
        .map(|item| {
            json!({
                "id": item["id"],
                "name": item["name"],
                "kind": item["kind"],
                "direct": item["direct"],
                "page": item["page"],
                "notes": item["notes"],
            })
        })
        .collect();
    println!("{}", serde_json::to_string(&rows).unwrap());
    Ok(0)
}

/// (url, entry): a catalog ID resolves to its entry (None url), anything else
/// must be an http(s) URL.
fn target<'a>(
    value: &str,
    catalog: &'a [Value],
) -> Result<(Option<String>, Option<&'a Value>), String> {
    if let Some(entry) = catalog.iter().find(|e| e["id"].as_str() == Some(value)) {
        if !entry["direct"].as_bool().unwrap_or(false) {
            return Err(format!(
                "{} has no direct download; open {} in a browser.",
                entry["name"].as_str().unwrap_or(value),
                entry["page"].as_str().unwrap_or("")
            ));
        }
        return Ok((None, Some(entry)));
    }
    let parsed = reqwest::Url::parse(value)
        .map_err(|_| "TARGET must be a direct catalog ID or an http(s) URL.".to_string())?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return Err("TARGET must be a direct catalog ID or an http(s) URL.".to_string());
    }
    Ok((Some(value.to_string()), None))
}

fn expanduser(path: &str) -> String {
    if let Some(rest) = path.strip_prefix("~/") {
        if let Some(home) = std::env::var_os("HOME") {
            return format!("{}/{}", home.to_string_lossy(), rest);
        }
    } else if path == "~" {
        if let Some(home) = std::env::var_os("HOME") {
            return home.to_string_lossy().into_owned();
        }
    }
    path.to_string()
}

fn absolute(path: &str) -> String {
    let p = std::path::Path::new(path);
    if p.is_absolute() {
        path.to_string()
    } else {
        std::env::current_dir()
            .unwrap_or_default()
            .join(p)
            .to_string_lossy()
            .into_owned()
    }
}

pub struct DownloadArgs {
    pub target: Option<String>,
    pub output: Option<String>,
    pub dir: Option<String>,
    pub sha256: Option<String>,
}

pub fn cmd_download(args: &DownloadArgs) -> Result<i32, CliErr> {
    let fail = |msg: String| CliErr::Msg(format!("Download failed: {msg}"));
    // The GUI sends pasted links here, because a signed link in argv is readable by other local users.
    let target_value = match &args.target {
        Some(t) => t.clone(),
        None => match std::env::var("TUXUTIL_DOWNLOAD_URL") {
            Ok(t) => t,
            Err(_) => {
                return Err(fail(
                    "TARGET is required: a catalog ID or an http(s) URL.".to_string(),
                ))
            }
        },
    };
    let catalog = load().map_err(CliErr::Msg)?;
    let (url, entry) = target(&target_value, &catalog).map_err(fail)?;
    let expected = args.sha256.as_ref().map(|s| s.trim().to_lowercase());
    // "is not None": a hash of only spaces strips to "" and must be refused, not skipped.
    if let Some(expected) = &expected {
        if expected.len() != 64
            || !expected
                .chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
        {
            return Err(fail(
                "--sha256 must contain exactly 64 hexadecimal characters.".to_string(),
            ));
        }
    }
    let output = args.output.as_ref().map(|o| expanduser(o));
    let folder = match &output {
        Some(o) => std::path::Path::new(o)
            .parent()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default(),
        None => match &args.dir {
            Some(d) => expanduser(d),
            None => format!(
                "{}/Downloads",
                std::env::var("HOME").unwrap_or_else(|_| ".".into())
            ),
        },
    };
    if system::dry_run() {
        let name = match &entry {
            Some(e) => e["id"].as_str().unwrap_or("").to_string(),
            None => reqwest::Url::parse(url.as_deref().unwrap())
                .ok()
                .and_then(|u| u.host_str().map(String::from))
                .unwrap_or_default(),
        };
        println!(
            "Would download {name} to {}",
            absolute(&(output.unwrap_or(folder)))
        );
        return Ok(0);
    }
    // Phase 5 ports the resumable, lock-filed, sha256-verified downloader.
    Err(fail(
        "iso download is not ported to Rust yet (phase 5); use the Python app. The target and checksum were validated.".to_string(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalog_loads_and_is_the_shared_file() {
        let catalog = load().unwrap();
        assert_eq!(catalog.len(), 11);
        assert!(catalog
            .iter()
            .any(|e| e["id"] == "windows-11" && e["direct"] == false));
    }

    #[test]
    fn target_accepts_catalog_ids_and_urls() {
        let catalog = load().unwrap();
        let (url, entry) = target("arch", &catalog).unwrap();
        assert!(url.is_none() && entry.unwrap()["id"] == "arch");
        let (url, entry) = target("https://example.com/x.iso?a=b", &catalog).unwrap();
        assert_eq!(url.unwrap(), "https://example.com/x.iso?a=b");
        assert!(entry.is_none());
        assert!(target("ftp://example.com/x", &catalog).is_err());
        assert!(target("not a url", &catalog).is_err());
        // windows-11 has no direct download
        let err = target("windows-11", &catalog).unwrap_err();
        assert!(err.contains("has no direct download; open https://www.microsoft.com/software-download/windows11"), "{err}");
    }

    #[test]
    fn sha256_must_be_64_lowercase_hex() {
        let ok = "a".repeat(64);
        assert!(ok
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
        assert!(!"A"
            .repeat(64)
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
        assert!(!"z".repeat(64).chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn expanduser_and_absolute() {
        std::env::set_var("HOME", "/home/tester");
        assert_eq!(expanduser("~/x.iso"), "/home/tester/x.iso");
        assert_eq!(expanduser("/abs/x.iso"), "/abs/x.iso");
        assert_eq!(
            absolute("rel.iso"),
            format!("{}/rel.iso", std::env::current_dir().unwrap().display())
        );
        assert_eq!(absolute("/abs.iso"), "/abs.iso");
    }
}
