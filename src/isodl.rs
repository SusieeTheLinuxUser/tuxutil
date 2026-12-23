//! Download supported live Linux ISOs and open-source Windows download pages.
//! Port of `tuxutil/isodl.py`: the catalog, `iso list --json`, and `iso download`
//! (newest ISO from the official listing, resumable download into a locked `.part`,
//! SHA-256 check, rename only after it passes).

use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::cli::CliErr;
use crate::system;

/// Shared catalog: embedded from the Python package's data file.
pub const CATALOG_JSON: &str = include_str!("../tuxutil/isodl.json");

pub fn load() -> Result<Vec<Value>, String> {
    // TUXUTIL_ISO_CATALOG is a test hook: a catalog whose sources are a local test server.
    let text = match std::env::var_os("TUXUTIL_ISO_CATALOG") {
        Some(path) => std::fs::read_to_string(&path).map_err(|e| {
            format!(
                "Cannot read the ISO catalog {}: {e}",
                path.to_string_lossy()
            )
        })?,
        None => CATALOG_JSON.to_string(),
    };
    let data: Value = serde_json::from_str(&text)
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
    crate::outln!("{}", serde_json::to_string(&rows).unwrap());
    Ok(0)
}

/// urllib.parse.urlsplit-style validation of a TARGET URL: scheme http/https
/// (case-insensitive) and a non-empty authority. reqwest's WHATWG Url is
/// stricter in some ways and looser in others (it parses `https:///x.iso` as
/// host x.iso, and punycodes non-ASCII hosts), so split by hand like Python.
fn split_target_url(value: &str) -> Result<(String, String), String> {
    let invalid = || "TARGET must be a direct catalog ID or an http(s) URL.".to_string();
    let Some(colon) = value.find(':') else {
        return Err(invalid());
    };
    let scheme = &value[..colon];
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return Err(invalid());
    }
    let rest = &value[colon + 1..];
    if !rest.starts_with("//") {
        return Err(invalid());
    }
    let authority = rest[2..].split(['/', '?', '#']).next().unwrap_or("");
    if authority.is_empty() {
        return Err(invalid());
    }
    // An unbalanced bracket can never be a host (IPv6 literals are bracketed);
    // refuse it instead of handing it to DNS in a later phase.
    if authority.matches('[').count() != authority.matches(']').count() {
        return Err(invalid());
    }
    // Python's _check_url refuses userinfo: urllib would look up
    // "user:password@host" as a host name and send the password to DNS.
    if authority.contains('@') {
        return Err("Links with a user name or password are not supported.".to_string());
    }
    Ok((scheme.to_ascii_lowercase(), authority.to_string()))
}

/// urlsplit().hostname: the authority without port or IPv6 brackets, lowercased.
fn url_host(authority: &str) -> String {
    let host = authority.rsplit('@').next().unwrap_or(authority);
    let host = if let Some(rest) = host.strip_prefix('[') {
        rest.split(']').next().unwrap_or(rest)
    } else {
        host.split(':').next().unwrap_or(host)
    };
    host.to_lowercase()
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
    // Newer urlsplit/WHATWG strip leading control characters and spaces before
    // parsing; do the same for URLs, but keep catalog ID matching exact.
    let trimmed = value.trim_start_matches(|c: char| c.is_ascii_control() || c == ' ');
    split_target_url(trimmed)?;
    Ok((Some(trimmed.to_string()), None))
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
    // Python: args.target or os.environ.pop("TUXUTIL_DOWNLOAD_URL", "") — an
    // empty TARGET (or empty env value) counts as "no target".
    let target_value = match &args.target {
        Some(t) if !t.is_empty() => t.clone(),
        _ => std::env::var("TUXUTIL_DOWNLOAD_URL").unwrap_or_default(),
    };
    if target_value.is_empty() {
        return Err(fail(
            "TARGET is required: a catalog ID or an http(s) URL.".to_string(),
        ));
    }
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
    // Python: `if args.output` / `if args.dir` — an empty string counts as unset.
    let output = args
        .output
        .as_deref()
        .filter(|o| !o.is_empty())
        .map(expanduser)
        // Like pathlib: "isos/" names the file "isos", it isn't a folder to download into.
        .map(|o| match o.trim_end_matches('/') {
            "" => o,
            trimmed => trimmed.to_string(),
        });
    let folder = match &output {
        Some(o) => std::path::Path::new(o)
            .parent()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default(),
        None => match args.dir.as_deref().filter(|d| !d.is_empty()) {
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
            None => split_target_url(url.as_deref().unwrap())
                .map(|(_, authority)| url_host(&authority))
                .unwrap_or_default(),
        };
        crate::outln!(
            "Would download {name} to {}",
            absolute(&(output.unwrap_or(folder)))
        );
        return Ok(0);
    }
    let mut expected = expected;
    let (url, name) = match entry {
        Some(entry) => {
            let (url, name, listed) = latest(entry).map_err(fail)?;
            expected = expected.or(Some(listed));
            (url, Some(name))
        }
        None => (url.unwrap(), None),
    };
    let folder = PathBuf::from(if folder.is_empty() { "." } else { &folder });
    let final_path = match &output {
        Some(o) => PathBuf::from(o),
        None => {
            let path = url_path(&url).trim_end_matches('/');
            folder.join(
                safe_name(name.as_deref().unwrap_or(if path.is_empty() {
                    "download.iso"
                } else {
                    path
                }))
                .map_err(fail)?,
            )
        }
    };
    download(
        &url,
        &folder,
        final_path,
        expected,
        output.is_some() || entry.is_some(),
    )
    .map_err(fail)
}

// A bare product token: the Fedora mirror ftp.icm.edu.pl answered 403 to the old
// "TuxUtil (+https://github.com/...)" User-Agent; "TuxUtil/<version>" gets 200.
const USER_AGENT: &str = concat!("TuxUtil/", env!("CARGO_PKG_VERSION"));
const MAX_LISTING: u64 = 5_000_000;

/// Every URL we open, the first and each redirect: http(s) only, no userinfo.
fn check_url(url: &reqwest::Url) -> Result<(), String> {
    if !matches!(url.scheme(), "http" | "https") || !url.has_host() {
        return Err("Only http and https URLs are allowed.".into());
    }
    // A password in a link would be sent to whatever host it names.
    if !url.username().is_empty() || url.password().is_some() {
        return Err("Links with a user name or password are not supported.".into());
    }
    Ok(())
}

fn client() -> Result<reqwest::blocking::Client, String> {
    reqwest::blocking::Client::builder()
        .user_agent(USER_AGENT)
        // A signed link's query string is its password: never pass it on in Referer.
        .referer(false)
        // Blocking reqwest applies this per connect/read, like Python's socket timeout,
        // so a multi-GB download is never cut off as a whole.
        .timeout(std::time::Duration::from_secs(30))
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            if attempt.previous().len() >= 10 {
                return attempt.error("too many redirects");
            }
            match check_url(attempt.url()) {
                Ok(()) => attempt.follow(),
                Err(msg) => attempt.error(msg),
            }
        }))
        .build()
        .map_err(|e| e.to_string())
}

/// An error and its causes, never the URL: a signed link's query string is its password.
fn describe(err: reqwest::Error) -> String {
    if err.is_builder() {
        return "the link is not a valid URL. Spaces must be written as %20.".into();
    }
    chain(&err.without_url())
}

fn chain(err: &dyn std::error::Error) -> String {
    let mut msg = err.to_string();
    let mut source = err.source();
    while let Some(cause) = source {
        msg = format!("{msg}: {cause}");
        source = cause.source();
    }
    msg
}

/// GET url (any status comes back), optionally from a byte offset.
fn get(
    client: &reqwest::blocking::Client,
    url: &str,
    from: Option<u64>,
) -> Result<reqwest::blocking::Response, String> {
    let parsed = reqwest::Url::parse(url)
        .map_err(|_| "the link is not a valid URL. Spaces must be written as %20.".to_string())?;
    check_url(&parsed)?;
    let mut request = client.get(parsed);
    if let Some(offset) = from {
        request = request.header(reqwest::header::RANGE, format!("bytes={offset}-"));
    }
    request.send().map_err(describe)
}

fn http_error(response: &reqwest::blocking::Response) -> String {
    let status = response.status();
    format!(
        "HTTP Error {}: {}",
        status.as_u16(),
        status.canonical_reason().unwrap_or("")
    )
}

/// A listing's text, or None for a 404 (a folder whose files aren't up yet).
fn fetch_text(client: &reqwest::blocking::Client, url: &str) -> Result<Option<String>, String> {
    let response = get(client, url, None)?;
    if response.status() == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    if !response.status().is_success() {
        return Err(http_error(&response));
    }
    let mut body = Vec::new();
    response
        .take(MAX_LISTING + 1)
        .read_to_end(&mut body)
        .map_err(|e| chain(&e))?;
    // Picking "the newest" from a cut-off list could pick an older one.
    if body.len() as u64 > MAX_LISTING {
        return Err(format!("The listing is larger than {MAX_LISTING} bytes."));
    }
    Ok(Some(String::from_utf8_lossy(&body).into_owned()))
}

fn read_text(client: &reqwest::blocking::Client, url: &str) -> Result<String, String> {
    fetch_text(client, url)?.ok_or_else(|| "HTTP Error 404: Not Found".to_string())
}

fn regex(pattern: &str) -> Result<regex_lite::Regex, String> {
    regex_lite::Regex::new(pattern).map_err(|e| format!("bad pattern in the ISO catalog: {e}"))
}

fn last_segment(url: &str) -> String {
    url.rsplit('/').next().unwrap_or("").to_string()
}

fn is_sha256(hex: &str) -> bool {
    hex.len() == 64
        && hex
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Only ASCII digits, then a number: "+5" or "²" are not versions.
fn digits(text: &str) -> Option<u64> {
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}

/// (file name, SHA-256) of the newest file a checksum list names that fits the pattern.
fn from_sums(text: &str, pattern: &str) -> Result<Option<(String, String)>, String> {
    let line_re = regex(r"^([0-9a-fA-F]{64})\s+\*?(.+?)\s*$")?;
    let name_re = regex(&format!("^(?:{pattern})$"))?;
    let version_re = regex(r"\d+(?:\.\d+)*")?;
    let revision_re = regex(r"-r(\d+)\.iso$")?;
    let mut found = None;
    let mut newest: Option<(Vec<u64>, u64)> = None;
    for line in text.lines() {
        let Some(caps) = line_re.captures(line) else {
            continue;
        };
        let name = last_segment(&caps[2]);
        if !name_re.is_match(&name) {
            continue;
        }
        // Not file order: Zorin lists -r3, -r2, -r1, then the first build of the same version.
        let version = version_re.find(&name).map_or(vec![], |m| {
            m.as_str()
                .split('.')
                .map(|p| p.parse().unwrap_or(u64::MAX))
                .collect()
        });
        let revision = revision_re
            .captures(&name)
            .map_or(0, |c| c[1].parse().unwrap_or(u64::MAX));
        let rank = (version, revision);
        if newest.as_ref().is_none_or(|n| rank >= *n) {
            newest = Some(rank);
            found = Some((name, caps[1].to_lowercase()));
        }
    }
    Ok(found)
}

/// The version folders of a directory listing, newest first, at most three.
fn index_folders(listing: &str, lts: bool) -> Vec<String> {
    let href = regex(r#"href="([^"?/]+)/""#).unwrap();
    let mut folders: Vec<(Vec<u64>, String)> = href
        .captures_iter(listing)
        .filter_map(|caps| {
            let name = caps[1].to_string();
            let parts: Option<Vec<u64>> = name.split('.').map(digits).collect();
            let parts = parts?;
            // Ubuntu LTS: even year, .04 release.
            if lts && (parts[0] % 2 == 1 || name.split('.').nth(1) != Some("04")) {
                return None;
            }
            Some((parts, name))
        })
        .collect();
    folders.sort_by(|a, b| b.cmp(a));
    folders.into_iter().take(3).map(|(_, name)| name).collect()
}

/// Fedora's releases.json: the newest stable x86_64 ISO of a variant, (link, sha256).
fn newest_release(rows: &Value, variant: &str) -> Option<(String, String)> {
    let mut best: Option<(u64, &Value)> = None;
    for row in rows.as_array()? {
        let link = row["link"].as_str().unwrap_or("");
        if row["arch"] != "x86_64" || row["variant"] != variant || !link.ends_with(".iso") {
            continue;
        }
        let Some(version) = row["version"].as_str().and_then(digits) else {
            continue;
        };
        if best.is_none_or(|(b, _)| version > b) {
            best = Some((version, row));
        }
    }
    let row = best?.1;
    Some((
        row["link"].as_str()?.to_string(),
        row["sha256"].as_str()?.to_lowercase(),
    ))
}

/// (url, file name, SHA-256) of a catalog entry's newest ISO, as its official site lists it.
fn latest(entry: &Value) -> Result<(String, String, String), String> {
    let field = |key: &str| entry[key].as_str().unwrap_or("");
    let client = client()?;
    let mut url = entry["url"].as_str().map(str::to_string);
    // A listing that doesn't parse counts as "no match", never as an unverified download.
    let found = if entry.get("releases_url").is_some() {
        let rows = serde_json::from_str(&read_text(&client, field("releases_url"))?)
            .unwrap_or(Value::Null);
        newest_release(&rows, field("variant")).map(|(link, sha)| {
            let name = last_segment(&link);
            url = Some(link);
            (name, sha)
        })
    } else if entry.get("build_url").is_some() {
        let build: Value =
            serde_json::from_str(&read_text(&client, field("build_url"))?).unwrap_or(Value::Null);
        match (build["url"].as_str(), build["sha_sum"].as_str()) {
            (Some(link), Some(sha)) => {
                url = Some(link.to_string());
                Some((last_segment(link), sha.to_lowercase()))
            }
            _ => None,
        }
    } else if let Some(page_regex) = entry["page_regex"].as_str() {
        let page = read_text(&client, field("page"))?;
        match regex(page_regex)?.find(&page) {
            Some(link) => {
                let link = link.as_str().to_string();
                let name = regex_lite::escape(&last_segment(&link));
                let sums = read_text(&client, &format!("{link}.sha256"))?;
                url = Some(link);
                from_sums(&sums, &name)?
            }
            None => None,
        }
    } else if let Some(index) = entry["index_url"].as_str() {
        let listing = read_text(&client, index)?;
        let mut found = None;
        // A newest folder can exist before its ISO does, so a 404 or no match falls through.
        for folder in index_folders(&listing, entry["lts"].as_bool().unwrap_or(false)) {
            let sums_url = format!("{index}{folder}/{}", field("sums"));
            let Some(sums) = fetch_text(&client, &sums_url)? else {
                continue;
            };
            if let Some(hit) = from_sums(&sums, field("pattern"))? {
                url = Some(format!("{index}{folder}/{}", hit.0));
                found = Some(hit);
                break;
            }
        }
        found
    } else {
        from_sums(
            &read_text(&client, field("checksum_url"))?,
            field("pattern"),
        )?
    };
    match found {
        // An empty hash here would turn a catalog download into an unverified one.
        Some((name, sha)) if is_sha256(&sha) => {
            let url = url.unwrap_or_else(|| {
                let base = field("checksum_url").rsplit_once('/').map_or("", |p| p.0);
                format!("{base}/{name}")
            });
            Ok((url, name, sha))
        }
        _ => Err(format!(
            "{}'s official site no longer lists a matching ISO; open {} in a browser.",
            field("name"),
            field("page")
        )),
    }
}

/// urlsplit().path of a URL that passed split_target_url.
fn url_path(url: &str) -> &str {
    let rest = url.split_once("//").map_or("", |(_, rest)| rest);
    let rest = rest.split(['?', '#']).next().unwrap_or("");
    rest.find('/').map_or("", |i| &rest[i..])
}

/// urllib.parse.unquote: %XX bytes decoded as UTF-8, anything else kept.
fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let hex = bytes
            .get(i + 1..i + 3)
            .and_then(|h| u8::from_str_radix(std::str::from_utf8(h).ok()?, 16).ok());
        match (bytes[i], hex) {
            (b'%', Some(byte)) => {
                out.push(byte);
                i += 3;
            }
            (byte, _) => {
                out.push(byte);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// A bare file name: no folders, no control characters, never "" "." "..".
fn safe_name(value: &str) -> Result<String, String> {
    let decoded = percent_decode(value).replace('\\', "/");
    let name: String = decoded
        .rsplit('/')
        .next()
        .unwrap_or("")
        .chars()
        .filter(|&c| c >= ' ' && c != '\x7f')
        .collect();
    if matches!(name.as_str(), "" | "." | "..") {
        return Err("The server did not provide a usable file name.".into());
    }
    Ok(name)
}

/// The filename a Content-Disposition header names (RFC 6266), still percent-encoded
/// for filename*; safe_name decodes it.
// ponytail: splits on every ';', so a quoted name containing ';' is cut; RFC 2231
// continuations (filename*0=) are ignored and fall back to the URL's name.
fn disposition_filename(value: &str) -> Option<String> {
    let mut plain = None;
    for param in value.split(';').skip(1) {
        let Some((key, val)) = param.split_once('=') else {
            continue;
        };
        let (key, val) = (key.trim().to_ascii_lowercase(), val.trim());
        if key == "filename*" {
            // charset'language'percent-encoded
            return Some(val.splitn(3, '\'').nth(2).unwrap_or(val).to_string());
        }
        if key == "filename" {
            let unquoted = match val.strip_prefix('"').and_then(|v| v.strip_suffix('"')) {
                Some(inner) => inner.replace("\\\\", "\\").replace("\\\"", "\""),
                None => val.to_string(),
            };
            plain = Some(unquoted);
        }
    }
    plain
}

/// The server's name for the file: Content-Disposition, else the last part of the final URL.
fn response_name(response: &reqwest::blocking::Response) -> Result<String, String> {
    let name = response
        .headers()
        .get(reqwest::header::CONTENT_DISPOSITION)
        .and_then(|v| v.to_str().ok())
        .and_then(disposition_filename)
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| last_segment(response.url().path()));
    safe_name(&name)
}

/// "bytes START-END/TOTAL" or "bytes START-END/*" -> (start, end, total).
fn parse_content_range(value: &str) -> Option<(u64, u64, Option<u64>)> {
    let (range, total) = value.strip_prefix("bytes ")?.split_once('/')?;
    let (start, end) = range.split_once('-')?;
    let total = if total == "*" {
        None
    } else {
        Some(digits(total)?)
    };
    Some((digits(start)?, digits(end)?, total))
}

fn header(response: &reqwest::blocking::Response, name: reqwest::header::HeaderName) -> &str {
    response
        .headers()
        .get(name)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
}

fn sha256_of(mut file: &File) -> Result<String, String> {
    file.seek(SeekFrom::Start(0)).map_err(|e| e.to_string())?;
    let mut digest = Sha256::new();
    let mut block = vec![0u8; 1 << 20];
    loop {
        let n = file.read(&mut block).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        digest.update(&block[..n]);
    }
    Ok(digest
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect())
}

#[allow(clippy::unnecessary_cast)] // statvfs field types differ between targets
fn free_bytes(dir: &Path) -> Result<u64, String> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(dir.as_os_str().as_bytes()).map_err(|e| e.to_string())?;
    // SAFETY: path is a valid C string and st a properly sized out-parameter.
    unsafe {
        let mut st: libc::statvfs = std::mem::zeroed();
        if libc::statvfs(path.as_ptr(), &mut st) != 0 {
            return Err(std::io::Error::last_os_error().to_string());
        }
        Ok((st.f_bavail as u64).saturating_mul(st.f_frsize as u64))
    }
}

/// The .part file, open and flock'ed for this run so two downloads can't write
/// into it at once. Dropping it removes an empty .part (the download never started).
struct PartLock {
    file: File,
    path: PathBuf,
}

impl PartLock {
    fn open(path: &Path) -> Result<PartLock, String> {
        let is_link = std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink());
        if is_link {
            return Err(format!(
                "Refusing to write through a symbolic link: {}",
                path.display()
            ));
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o666)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path)
            .map_err(|e| format!("{e}: {}", path.display()))?;
        // SAFETY: flock on an fd we own.
        if unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) } != 0 {
            return Err(format!(
                "Another download is already writing {}.",
                path.display()
            ));
        }
        Ok(PartLock {
            file,
            path: path.to_path_buf(),
        })
    }

    /// The path still names the very file we hold (not swapped for a link or another file).
    fn still_pinned(&self) -> bool {
        let (Ok(held), Ok(now)) = (self.file.metadata(), std::fs::symlink_metadata(&self.path))
        else {
            return false;
        };
        !now.file_type().is_symlink() && now.ino() == held.ino() && now.dev() == held.dev()
    }
}

impl Drop for PartLock {
    fn drop(&mut self) {
        if self.file.metadata().is_ok_and(|m| m.len() == 0) && self.still_pinned() {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// Download url to final_path through final_path.part: resume what's there, check the
/// SHA-256, and rename only a verified (or, with no checksum, a complete) file.
/// `fixed_name`: the name is the user's (-o) or the checksum list's, never the server's.
fn download(
    url: &str,
    folder: &Path,
    mut final_path: PathBuf,
    expected: Option<String>,
    fixed_name: bool,
) -> Result<i32, String> {
    let file_name = final_path
        .file_name()
        .ok_or_else(|| format!("{} is not a file name.", final_path.display()))?
        .to_string_lossy()
        .into_owned();
    std::fs::create_dir_all(folder).map_err(|e| format!("{e}: {}", folder.display()))?;
    let part = final_path.with_file_name(format!("{file_name}.part"));
    let exists = |p: &Path| std::fs::symlink_metadata(p).is_ok();
    if exists(&final_path) {
        if let Some(expected) = &expected {
            if let Ok(file) = File::open(&final_path) {
                if sha256_of(&file)? == *expected {
                    crate::outln!("@saved {}", absolute(&final_path.to_string_lossy()));
                    return Ok(0);
                }
            }
        }
        return Err(format!(
            "Refusing to overwrite existing file: {}",
            final_path.display()
        ));
    }
    // ponytail: a pasted link whose file changed, or another link with the same name,
    // resumes into a mixed file. Only a checksum catches that, so a resume without one
    // warns below. Needs an ETag check.
    let lock = PartLock::open(&part)?;
    let mut offset = lock.file.metadata().map_err(|e| e.to_string())?.len();
    let client = client()?;
    let mut response = Some(get(&client, url, (offset > 0).then_some(offset))?);
    if let Some(r) = &response {
        if r.status() == reqwest::StatusCode::RANGE_NOT_SATISFIABLE && offset > 0 {
            // Nothing past the end: killed while checking the finished file, or the file
            // on the server changed (then start over).
            if header(r, reqwest::header::CONTENT_RANGE) == format!("bytes */{offset}") {
                response = None;
            } else {
                lock.file.set_len(0).map_err(|e| e.to_string())?;
                offset = 0;
                response = Some(get(&client, url, None)?);
            }
        }
    }
    if let Some(mut response) = response {
        if !response.status().is_success() {
            return Err(http_error(&response));
        }
        if offset > 0 && response.status() != reqwest::StatusCode::PARTIAL_CONTENT {
            offset = 0; // the server ignored Range: start over
        } else if offset == 0 && response.status() == reqwest::StatusCode::PARTIAL_CONTENT {
            return Err("Server sent part of the file when asked for all of it.".into());
        }
        let total = if offset > 0 {
            match parse_content_range(header(&response, reqwest::header::CONTENT_RANGE)) {
                // We asked for everything from offset on, so the range must run to the end
                // of the file. A "*" total is unknown, but the end byte still bounds the body.
                Some((start, end, total))
                    if start == offset
                        && end >= start
                        && end < u64::MAX
                        && total.is_none_or(|t| t == end + 1) =>
                {
                    Some(end + 1)
                }
                _ => {
                    return Err(
                        "Server returned an invalid Range response; partial file was kept.".into(),
                    )
                }
            }
        } else {
            response.content_length()
        };
        if let Some(total) = total {
            let (free, needed) = (free_bytes(folder)?, total.saturating_sub(offset));
            if free < needed {
                return Err(format!(
                    "Not enough free space: need {needed} bytes, have {free}."
                ));
            }
        }
        if !fixed_name {
            // The server's name beats the link's. The .part keeps the link's name,
            // because that's what the next run looks for to resume.
            final_path = folder.join(response_name(&response)?);
            if exists(&final_path) {
                return Err(format!(
                    "Refusing to overwrite existing file: {}",
                    final_path.display()
                ));
            }
        }
        let mut out = &lock.file;
        if offset > 0 {
            out.seek(SeekFrom::End(0))
        } else {
            lock.file
                .set_len(0)
                .and_then(|_| out.seek(SeekFrom::Start(0)))
        }
        .map_err(|e| e.to_string())?;
        let shown_name = final_path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let mut received = offset;
        let mut shown = None;
        let mut block = vec![0u8; 1 << 20];
        loop {
            let n = match response.read(&mut block) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    return Err(format!(
                        "Download interrupted after {received} bytes ({}); partial file kept, run the same download again to resume.",
                        chain(&e)
                    ))
                }
            };
            out.write_all(&block[..n])
                .map_err(|e| format!("{e}: {}", part.display()))?;
            received += n as u64;
            let percent = match total {
                Some(total) if total > 0 => (received * 100 / total).min(98) as i64,
                _ => 0,
            };
            if shown != Some(percent) {
                system::progress(percent, &format!("Downloading {shown_name}"));
                shown = Some(percent);
            }
        }
        if let Some(total) = total {
            if received != total {
                return Err(format!(
                    "Download incomplete: expected {total} bytes, received {received}; partial file kept."
                ));
            }
        }
    }
    let replaced =
        || "The partial file was replaced while downloading; nothing was saved.".to_string();
    // The lock pins the real .part: a path swapped in mid-download is never hashed or renamed.
    if !lock.still_pinned() {
        return Err(replaced());
    }
    system::progress(99, "Checking the download");
    let actual = sha256_of(&lock.file)?;
    match &expected {
        Some(expected) if actual != *expected => {
            let removed = match std::fs::remove_file(&part) {
                Ok(()) => "partial file deleted".to_string(),
                Err(e) => format!("could not delete the partial file {} ({e})", part.display()),
            };
            return Err(format!(
                "SHA-256 mismatch: expected {expected}, got {actual}; {removed}."
            ));
        }
        Some(_) => {}
        None => {
            crate::outln!("SHA-256 {actual}");
            crate::outln!("Could not verify: no SHA-256 was provided or available.");
            if offset > 0 {
                crate::outln!("Warning: this download was resumed. If the file changed on the server, the result is corrupt.");
            }
        }
    }
    // ponytail: a file created between this check and the rename is still replaced;
    // RENAME_NOREPLACE isn't supported on every filesystem (FAT, exFAT).
    if exists(&final_path) {
        return Err(format!(
            "Refusing to overwrite existing file: {}; partial file kept.",
            final_path.display()
        ));
    }
    if !lock.still_pinned() {
        return Err(replaced());
    }
    std::fs::rename(&part, &final_path).map_err(|e| format!("{e}: {}", final_path.display()))?;
    system::progress(100, "Download complete");
    crate::outln!("@saved {}", absolute(&final_path.to_string_lossy()));
    Ok(0)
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
    fn checksum_list_gives_the_newest_whatever_the_file_order() {
        let names = [
            "Zorin-OS-18-Core-64-bit-r3.iso",
            "Zorin-OS-18-Core-64-bit.iso",
            "Zorin-OS-18.1-Core-64-bit-r1.iso",
            "Zorin-OS-18.1-Core-64-bit.iso",
            "Zorin-OS-18.1-Lite-64-bit.iso",
        ];
        let text: String = names
            .iter()
            .enumerate()
            .map(|(i, n)| format!("{i:064x}  {n}\n"))
            .collect();
        let pattern = r"Zorin-OS-\d+(\.\d+)?-Core-64-bit(-r\d+)?\.iso";
        assert_eq!(
            from_sums(&text, pattern).unwrap(),
            Some((names[2].to_string(), format!("{:064x}", 2)))
        );
    }

    #[test]
    fn checksum_list_shapes_real_mirrors_serve() {
        // uppercase hex, the * binary marker, pathed names, CRLF and stray spaces
        let text = format!(
            "{}  *sub/dir.iso\r\n{}   d-2.iso  \n",
            "ABCDEF0123456789".repeat(4),
            "ab".repeat(32)
        );
        assert_eq!(
            from_sums(&text, r"d-2\.iso").unwrap(),
            Some(("d-2.iso".to_string(), "ab".repeat(32)))
        );
        assert_eq!(
            from_sums(&text, r"dir\.iso").unwrap().unwrap().1,
            "abcdef0123456789".repeat(4)
        );
        // a bare digest names no file, so nothing is verified
        assert_eq!(
            from_sums(&format!("{}\n", "ab".repeat(32)), ".*").unwrap(),
            None
        );
        // the pattern must match the whole name
        assert_eq!(from_sums(&text, r"d-2").unwrap(), None);
        assert!(from_sums(&text, "(").is_err());
    }

    #[test]
    fn index_folders_sort_numerically_and_keep_three() {
        let listing = r#"<a href="../"></a><a href="9/"></a><a href="10/"></a><a href="public/"></a>
            <a href="²/"></a><a href="8/"></a><a href="7/"></a><a href="sha256sum.txt"></a><a href="1.x/"></a>"#;
        assert_eq!(index_folders(listing, false), ["10", "9", "8"]);
    }

    #[test]
    fn ubuntu_index_keeps_to_lts_folders() {
        let listing = r#"<a href="26.04.1/"></a><a href="26.04/"></a><a href="26.10/"></a><a href="25.10/"></a><a href="25.04/"></a>"#;
        assert_eq!(index_folders(listing, true), ["26.04.1", "26.04"]);
        assert!(index_folders(r#"<a href="26.10/"></a>"#, true).is_empty());
    }

    #[test]
    fn newest_release_picks_the_newest_stable_x86_iso() {
        let rows = json!([
            {"version": "9", "arch": "x86_64", "variant": "KDE", "link": "https://x.test/old.iso", "sha256": "b"},
            {"version": "10", "arch": "x86_64", "variant": "KDE", "link": "https://x.test/new.iso", "sha256": "A"},
            {"version": "11 Beta", "arch": "x86_64", "variant": "KDE", "link": "https://x.test/beta.iso", "sha256": "c"},
            {"version": "²", "arch": "x86_64", "variant": "KDE", "link": "https://x.test/weird.iso", "sha256": "c"},
            {"version": "11", "arch": "aarch64", "variant": "KDE", "link": "https://x.test/arm.iso", "sha256": "c"},
            {"version": "11", "arch": "x86_64", "variant": "Labs", "link": "https://x.test/labs.iso", "sha256": "c"},
            {"version": "11", "arch": "x86_64", "variant": "KDE", "link": "https://x.test/disk.raw.xz", "sha256": "c"}
        ]);
        assert_eq!(
            newest_release(&rows, "KDE"),
            Some(("https://x.test/new.iso".to_string(), "a".to_string()))
        );
        assert_eq!(newest_release(&json!({}), "KDE"), None);
    }

    #[test]
    fn names_reduce_to_a_bare_safe_file_name() {
        assert_eq!(safe_name("../unsafe\\folder.iso").unwrap(), "folder.iso");
        assert_eq!(safe_name("/a/b%20c.iso").unwrap(), "b c.iso");
        assert_eq!(safe_name("x%2F..%2Fy.iso").unwrap(), "y.iso");
        assert_eq!(safe_name("a\x01b\x7f.iso").unwrap(), "ab.iso");
        assert_eq!(safe_name("%zz.iso").unwrap(), "%zz.iso");
        for bad in ["", ".", "..", "dir/", "%2E%2E"] {
            assert!(safe_name(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn content_disposition_filenames() {
        assert_eq!(
            disposition_filename(r#"attachment; filename="../unsafe\folder.iso""#).as_deref(),
            Some(r"../unsafe\folder.iso")
        );
        assert_eq!(
            disposition_filename("attachment; filename=plain.iso").as_deref(),
            Some("plain.iso")
        );
        // filename* wins and stays encoded for safe_name to decode
        assert_eq!(
            disposition_filename("attachment; filename=\"a.iso\"; filename*=UTF-8''b%C3%BC.iso")
                .as_deref(),
            Some("b%C3%BC.iso")
        );
        assert_eq!(disposition_filename("attachment"), None);
    }

    #[test]
    fn content_range_and_url_path() {
        assert_eq!(parse_content_range("bytes 5-9/10"), Some((5, 9, Some(10))));
        assert_eq!(parse_content_range("bytes 5-9/*"), Some((5, 9, None)));
        assert_eq!(parse_content_range("bytes +5-9/10"), None);
        assert_eq!(parse_content_range("bytes */10"), None);
        assert_eq!(url_path("https://h.test/a/b.iso?x=/y#z"), "/a/b.iso");
        assert_eq!(url_path("https://h.test?x=/y"), "");
        assert_eq!(url_path("https://h.test"), "");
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
    fn target_url_validation_matches_urlsplit_not_whatwg() {
        let catalog = load().unwrap();
        // urlsplit rejects these (empty netloc); reqwest's WHATWG Url accepted them.
        assert!(target("https:///x.iso", &catalog).is_err());
        assert!(target("https:example.com/x.iso", &catalog).is_err());
        assert!(target("https://", &catalog).is_err());
        // urlsplit accepts a space in the host; WHATWG Url rejected it.
        let (url, entry) = target("https://exa mple.com/x.iso", &catalog).unwrap();
        assert_eq!(url.unwrap(), "https://exa mple.com/x.iso");
        assert!(entry.is_none());
        // the scheme check is case-insensitive, like urlsplit().scheme.lower()
        assert!(target("HTTPS://EXAMPLE.COM/x.iso", &catalog).is_ok());
        // userinfo is refused, like Python's _check_url at request time
        let err = target("https://user:pw@example.com/x.iso", &catalog).unwrap_err();
        assert!(err.contains("user name or password"), "{err}");
        // the dry-run host name: no port, no IPv6 brackets, lowercased, not punycoded
        let (_, authority) = split_target_url("https://BÜCHER.de:8443/x.iso").unwrap();
        assert_eq!(url_host(&authority), "bücher.de");
        let (_, authority) = split_target_url("http://[::1]:8080/x").unwrap();
        assert_eq!(url_host(&authority), "::1");
        let (_, authority) = split_target_url("https://Example.COM/x").unwrap();
        assert_eq!(url_host(&authority), "example.com");
        // an unbalanced bracket in the authority is refused; balanced IPv6 stays ok
        assert!(target("https://ex[ample.com/x.iso", &catalog).is_err());
        assert!(target("https://example.com]/x.iso", &catalog).is_err());
        assert!(target("http://[::1]:8080/x", &catalog).is_ok());
        // leading spaces/control chars are stripped before URL validation,
        // and the trimmed URL is what gets used; catalog IDs stay exact
        let (url, _) = target("  https://example.com/x.iso", &catalog).unwrap();
        assert_eq!(url.unwrap(), "https://example.com/x.iso");
        let (url, _) = target("\thttps://example.com/x.iso", &catalog).unwrap();
        assert_eq!(url.unwrap(), "https://example.com/x.iso");
        assert!(target(" arch", &catalog).is_err()); // no catalog match, not a URL
    }

    #[test]
    fn every_direct_entry_names_a_source_the_app_knows() {
        for entry in load().unwrap() {
            let has = |key: &str| entry[key].as_str().is_some_and(|v| !v.is_empty());
            // The same order and fields as in latest().
            let source = has("releases_url") && has("variant")
                || has("build_url")
                || has("page_regex")
                || has("index_url") && has("sums") && has("pattern")
                || has("checksum_url") && has("pattern");
            assert_eq!(entry["direct"], source, "{entry}");
            for key in ["pattern", "page_regex"] {
                assert!(regex(entry[key].as_str().unwrap_or("")).is_ok(), "{entry}");
            }
            assert!(entry["page"].as_str().unwrap().starts_with("https://"));
        }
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
