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

/// The passwd home directory of a user name (getpwnam_r; libc is already a
/// dependency). None when the name is unknown or has no readable entry.
fn passwd_home(user: &str) -> Option<String> {
    use std::ffi::{CStr, CString};
    let name = CString::new(user).ok()?;
    // SAFETY: pwd/buf/result are valid, aligned, and live for the whole call;
    // getpwnam_r only writes through them when it returns 0.
    unsafe {
        let mut pwd: libc::passwd = std::mem::zeroed();
        let mut buf = vec![0u8; 16384];
        let mut result: *mut libc::passwd = std::ptr::null_mut();
        let rc = libc::getpwnam_r(
            name.as_ptr(),
            &mut pwd,
            buf.as_mut_ptr() as *mut libc::c_char,
            buf.len(),
            &mut result,
        );
        if rc == 0 && !result.is_null() && !(*result).pw_dir.is_null() {
            return Some(
                CStr::from_ptr((*result).pw_dir)
                    .to_string_lossy()
                    .into_owned(),
            );
        }
    }
    None
}

/// Python's Path.home(): $HOME when set and non-empty, else the current uid's
/// passwd entry (getpwuid_r). None when neither works.
fn home_dir() -> Option<String> {
    use std::ffi::CStr;
    if let Some(home) = std::env::var_os("HOME") {
        if !home.is_empty() {
            return Some(home.to_string_lossy().into_owned());
        }
    }
    // SAFETY: same pattern as passwd_home.
    unsafe {
        let mut pwd: libc::passwd = std::mem::zeroed();
        let mut buf = vec![0u8; 16384];
        let mut result: *mut libc::passwd = std::ptr::null_mut();
        let rc = libc::getpwuid_r(
            libc::getuid(),
            &mut pwd,
            buf.as_mut_ptr() as *mut libc::c_char,
            buf.len(),
            &mut result,
        );
        if rc == 0 && !result.is_null() && !(*result).pw_dir.is_null() {
            return Some(
                CStr::from_ptr((*result).pw_dir)
                    .to_string_lossy()
                    .into_owned(),
            );
        }
    }
    None
}

/// Like Python's Path.expanduser(): ~ and ~/... use the home directory, ~user
/// resolves through the passwd database (an unknown user stays literal), and
/// anything else — including plain relative paths — is returned unchanged.
fn expanduser(path: &str) -> String {
    if path == "~" {
        return home_dir().unwrap_or_else(|| path.to_string());
    }
    if let Some(rest) = path.strip_prefix("~/") {
        return match home_dir() {
            Some(home) => format!("{home}/{rest}"),
            None => path.to_string(),
        };
    }
    if let Some(rest) = path.strip_prefix('~') {
        let (user, tail) = match rest.find('/') {
            Some(i) => (&rest[..i], &rest[i..]),
            None => (rest, ""),
        };
        if !user.is_empty() {
            if let Some(dir) = passwd_home(user) {
                return format!("{dir}{tail}");
            }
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
            // Python's Path.home() / "Downloads": fall back to the passwd
            // entry when HOME is unset, and refuse when there is no home at all.
            None => match home_dir() {
                Some(home) => format!("{home}/Downloads"),
                None => {
                    return Err(fail(
                        "cannot determine the home directory (HOME is unset and no passwd entry); pass --dir"
                            .to_string(),
                    ))
                }
            },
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

    /// Env-mutating tests (HOME) must not run concurrently.
    fn env_lock() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: std::sync::OnceLock<std::sync::Mutex<()>> = std::sync::OnceLock::new();
        LOCK.get_or_init(|| std::sync::Mutex::new(()))
            .lock()
            .unwrap_or_else(|e| e.into_inner())
    }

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
        let _g = env_lock();
        std::env::set_var("HOME", "/home/tester");
        assert_eq!(expanduser("~/x.iso"), "/home/tester/x.iso");
        assert_eq!(expanduser("~"), "/home/tester");
        assert_eq!(expanduser("/abs/x.iso"), "/abs/x.iso");
        assert_eq!(expanduser("rel/x.iso"), "rel/x.iso");
        assert_eq!(
            absolute("rel.iso"),
            format!("{}/rel.iso", std::env::current_dir().unwrap().display())
        );
        assert_eq!(absolute("/abs.iso"), "/abs.iso");
    }

    #[test]
    fn expanduser_resolves_named_users_via_passwd() {
        let _g = env_lock();
        std::env::set_var("HOME", "/home/tester");
        // root exists in every passwd database and its pw_dir is /root.
        assert_eq!(expanduser("~root/x.iso"), "/root/x.iso");
        assert_eq!(expanduser("~root"), "/root");
        // An unknown user stays literal, like Python's expanduser.
        assert_eq!(
            expanduser("~no-such-user-tuxutil/x.iso"),
            "~no-such-user-tuxutil/x.iso"
        );
        // ~/ still uses HOME, not the passwd entry.
        assert_eq!(expanduser("~/x.iso"), "/home/tester/x.iso");
    }

    #[test]
    fn home_dir_falls_back_to_the_passwd_entry_when_home_is_unset() {
        let _g = env_lock();
        std::env::remove_var("HOME");
        let via_passwd = home_dir().expect("passwd entry for the current uid");
        assert!(via_passwd.starts_with('/'), "{via_passwd}");
        // Empty HOME counts as unset too.
        std::env::set_var("HOME", "");
        assert_eq!(home_dir().as_deref(), Some(via_passwd.as_str()));
        std::env::set_var("HOME", "/home/tester");
        assert_eq!(home_dir().as_deref(), Some("/home/tester"));
        // With no HOME at all, ~/ uses the passwd home.
        std::env::remove_var("HOME");
        assert_eq!(expanduser("~/x.iso"), format!("{via_passwd}/x.iso"));
    }
}
