//! Check GitHub for a newer tuxutil release. The releases/latest page redirects
//! to .../releases/tag/vX.Y.Z, so no API (60 req/hour) is spent. Port of
//! `tuxutil/selfupdate.py`; the version source is Cargo.toml (CARGO_PKG_VERSION).

use serde::Serialize;

pub const RELEASES_URL: &str = "https://github.com/SusieeTheLinuxUser/tuxutil/releases/latest";

/// Bare "0.2.7" style version, like pyproject.toml's (compile-time here).
pub fn current_version() -> String {
    env!("CARGO_PKG_VERSION").to_string()
}

/// 'v0.2.10' or '0.2.10' -> [0, 2, 10]; anything else -> None.
pub fn parse_version(text: &str) -> Option<Vec<u64>> {
    let text = text.trim().strip_prefix('v').unwrap_or(text.trim());
    if text.is_empty() || !text.chars().all(|c| c.is_ascii_digit() || c == '.') {
        return None;
    }
    let parts: Option<Vec<u64>> = text.split('.').map(|p| p.parse().ok()).collect();
    parts
}

/// The version in a .../releases/tag/vX.Y.Z redirect target, or None.
pub fn version_from_location(location: &str) -> Option<Vec<u64>> {
    if location.is_empty() {
        return None;
    }
    parse_version(location.trim_end_matches('/').rsplit('/').next()?)
}

/// Latest release version, or None when the check fails. Never raises.
pub fn latest_version() -> Option<Vec<u64>> {
    // TUXUTIL_RELEASES_URL is a test hook (the Python tests stub urllib instead).
    let url = std::env::var("TUXUTIL_RELEASES_URL").unwrap_or_else(|_| RELEASES_URL.into());
    latest_version_from(&url)
}

fn latest_version_from(url: &str) -> Option<Vec<u64>> {
    let client = reqwest::blocking::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(10))
        .build()
        .ok()?;
    // The 302 itself names the tag; Policy::none() returns it instead of following.
    let resp = client.head(url).send().ok()?;
    let location = resp
        .headers()
        .get(reqwest::header::LOCATION)?
        .to_str()
        .ok()?;
    version_from_location(location)
}

#[derive(Serialize)]
pub struct Status {
    pub version: String,
    pub latest: Option<String>,
    pub update_available: bool,
    pub update_url: String,
}

/// One struct about tuxutil itself, for doctor's JSON and text line.
pub fn status() -> Status {
    status_with(&current_version(), latest_version())
}

fn status_with(current: &str, latest: Option<Vec<u64>>) -> Status {
    let cur = parse_version(current); // None for e.g. a "0.2.3.dev0" build: no update claimed
    let update_available = match (&latest, &cur) {
        (Some(latest), Some(cur)) => {
            // 1.0 and 1.0.0 are the same release: pad the shorter before comparing.
            let width = latest.len().max(cur.len());
            let l: Vec<u64> = latest
                .iter()
                .copied()
                .chain(std::iter::repeat(0))
                .take(width)
                .collect();
            let c: Vec<u64> = cur
                .iter()
                .copied()
                .chain(std::iter::repeat(0))
                .take(width)
                .collect();
            l > c
        }
        _ => false,
    };
    Status {
        version: current.to_string(),
        latest: latest.map(|v| {
            v.iter()
                .map(|p| p.to_string())
                .collect::<Vec<_>>()
                .join(".")
        }),
        update_available,
        update_url: RELEASES_URL.to_string(),
    }
}

/// The one doctor line: up to date, out of date, or couldn't check.
pub fn describe(st: &Status) -> String {
    match &st.latest {
        None => format!("tuxutil {} (couldn't check for updates)", st.version),
        Some(latest) if st.update_available => {
            format!(
                "tuxutil {}, {} is out: {}",
                st.version, latest, st.update_url
            )
        }
        Some(_) => format!("tuxutil {} (latest)", st.version),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_version_accepts_bare_and_tagged() {
        assert_eq!(parse_version("0.2.10"), Some(vec![0, 2, 10]));
        assert_eq!(parse_version("v0.2.10"), Some(vec![0, 2, 10]));
        assert_eq!(parse_version("v1"), Some(vec![1]));
        assert_eq!(parse_version("0.2.3.dev0"), None);
        assert_eq!(parse_version("latest"), None);
        assert_eq!(parse_version(""), None);
    }

    #[test]
    fn version_from_redirect_location() {
        assert_eq!(
            version_from_location(
                "https://github.com/SusieeTheLinuxUser/tuxutil/releases/tag/v0.2.7"
            ),
            Some(vec![0, 2, 7])
        );
        assert_eq!(version_from_location(""), None);
        assert_eq!(
            version_from_location("https://example.com/releases/tag/latest"),
            None
        );
    }

    #[test]
    fn latest_version_reads_the_redirect_and_stops_there() {
        use std::io::{BufRead, BufReader, Write};
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let home = format!("http://{}", server.local_addr().unwrap());
        let answer = format!(
            "HTTP/1.1 302 Found\r\nLocation: {home}/releases/tag/v9.8.7\r\n\
             Content-Length: 0\r\nConnection: close\r\n\r\n"
        );
        // It answers once and is gone, so a second request would fail.
        let served = std::thread::spawn(move || {
            let (mut client, _) = server.accept().unwrap();
            let lines = BufReader::new(&client).lines().map(Result::unwrap);
            let request: Vec<String> = lines.take_while(|line| !line.is_empty()).collect();
            client.write_all(answer.as_bytes()).unwrap();
            request[0].clone()
        });
        let latest = latest_version_from(&format!("{home}/latest"));
        assert_eq!(served.join().unwrap(), "HEAD /latest HTTP/1.1");
        assert_eq!(latest, Some(vec![9, 8, 7]));
    }

    #[test]
    fn status_pads_shorter_tuple() {
        let st = status_with("1.0", Some(vec![1, 0, 0]));
        assert!(!st.update_available); // 1.0 == 1.0.0
        let st = status_with("0.2.7", Some(vec![0, 2, 10]));
        assert!(st.update_available);
        let st = status_with("0.2.7", None);
        assert!(!st.update_available);
        assert_eq!(st.latest, None);
        let st = status_with("0.2.3.dev0", Some(vec![9, 9, 9]));
        assert!(!st.update_available); // unparsable current version claims nothing
    }

    #[test]
    fn describe_lines() {
        let st = status_with("0.2.7", None);
        assert_eq!(describe(&st), "tuxutil 0.2.7 (couldn't check for updates)");
        let st = status_with("0.2.7", Some(vec![0, 2, 8]));
        assert_eq!(
            describe(&st),
            format!("tuxutil 0.2.7, 0.2.8 is out: {RELEASES_URL}")
        );
        let st = status_with("0.2.8", Some(vec![0, 2, 8]));
        assert_eq!(describe(&st), "tuxutil 0.2.8 (latest)");
    }
}
