//! Integration tests for `tuxutil iso`: same assertions as tests/test_isodl.py's
//! listing/dry-run tests, driven through the compiled binary, plus real downloads
//! from a fake HTTP server on 127.0.0.1 (never the internet).

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::{Mutex, OnceLock};

use sha2::{Digest, Sha256};

fn run(args: &[&str], extra_env: &[(&str, &str)]) -> Output {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_tuxutil"));
    cmd.args(args)
        .env_remove("TUXUTIL_DOWNLOAD_URL")
        .env_remove("TUXUTIL_ISO_CATALOG");
    // The fake server is on 127.0.0.1; a proxy from the environment must not get in the way.
    for var in [
        "http_proxy",
        "https_proxy",
        "all_proxy",
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "ALL_PROXY",
        // Without these two, a test of the proxy itself would skip it.
        "no_proxy",
        "NO_PROXY",
    ] {
        cmd.env_remove(var);
    }
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    cmd.output().expect("run tuxutil")
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

#[test]
fn iso_list_json_shape() {
    let out = run(&["iso", "list", "--json"], &[]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let rows: serde_json::Value = serde_json::from_str(&stdout(&out)).unwrap();
    let rows = rows.as_array().unwrap();
    assert_eq!(rows.len(), 11);
    for row in rows {
        for key in ["id", "name", "kind", "direct", "page", "notes"] {
            assert!(row.get(key).is_some(), "missing {key} in {row}");
        }
        assert!(matches!(row["kind"].as_str(), Some("linux" | "windows")));
    }
    let win = rows.iter().find(|r| r["id"] == "windows-11").unwrap();
    assert_eq!(win["direct"], false);
    assert_eq!(win["kind"], "windows");
}

#[test]
fn iso_list_requires_json_flag_like_python() {
    // argparse has required=True for --json here; keep the same contract.
    let out = run(&["iso", "list"], &[]);
    assert_eq!(out.status.code(), Some(2));
}

#[test]
fn dry_run_download_catalog_id() {
    let dir = std::env::temp_dir().join(format!("tuxutil-iso-test-{}", std::process::id()));
    let out = run(
        &[
            "--dry-run",
            "iso",
            "download",
            "arch",
            "-o",
            dir.join("a.iso").to_str().unwrap(),
        ],
        &[("HOME", "/home/tester")],
    );
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let dest = dir.join("a.iso").to_string_lossy().into_owned();
    assert_eq!(stdout(&out), format!("Would download arch to {dest}\n"));
}

#[test]
fn dry_run_download_url_uses_the_host_name() {
    let out = run(
        &[
            "--dry-run",
            "iso",
            "download",
            "https://example.com/files/win.iso",
            "--dir",
            "/tmp/dl",
        ],
        &[("HOME", "/home/tester")],
    );
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(stdout(&out), "Would download example.com to /tmp/dl\n");
}

#[test]
fn dry_run_download_defaults_to_downloads_folder() {
    let out = run(
        &["--dry-run", "iso", "download", "arch"],
        &[("HOME", "/home/tester")],
    );
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(
        stdout(&out),
        "Would download arch to /home/tester/Downloads\n"
    );
}

#[test]
fn download_target_from_env() {
    let out = run(
        &["--dry-run", "iso", "download"],
        &[
            ("TUXUTIL_DOWNLOAD_URL", "https://example.com/x.iso"),
            ("HOME", "/home/tester"),
        ],
    );
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(
        stdout(&out),
        "Would download example.com to /home/tester/Downloads\n"
    );
}

#[test]
fn missing_target_is_an_error() {
    let out = run(
        &["--dry-run", "iso", "download"],
        &[("HOME", "/home/tester")],
    );
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr(&out)
            .contains("Download failed: TARGET is required: a catalog ID or an http(s) URL."),
        "{}",
        stderr(&out)
    );
}

#[test]
fn non_direct_catalog_entry_is_refused() {
    let out = run(&["--dry-run", "iso", "download", "windows-11"], &[]);
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("Windows 11 has no direct download; open https://www.microsoft.com/software-download/windows11 in a browser."), "{}", stderr(&out));
}

#[test]
fn bad_target_and_bad_sha256_are_refused() {
    let out = run(&["--dry-run", "iso", "download", "ftp://x/y.iso"], &[]);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr(&out).contains("TARGET must be a direct catalog ID or an http(s) URL."),
        "{}",
        stderr(&out)
    );

    // A blank one must not count as "no checksum": the file would be saved unchecked.
    for sha256 in ["xyz", "  "] {
        let out = run(
            &["--dry-run", "iso", "download", "arch", "--sha256", sha256],
            &[],
        );
        assert_eq!(out.status.code(), Some(1));
        assert!(
            stderr(&out).contains("--sha256 must contain exactly 64 hexadecimal characters."),
            "{}",
            stderr(&out)
        );
    }

    // 64 hex chars passes validation and reaches the dry-run line
    let ok = "0123456789abcdef".repeat(4);
    let out = run(
        &[
            "--dry-run",
            "iso",
            "download",
            "arch",
            "--sha256",
            &ok,
            "-o",
            "/tmp/x.iso",
        ],
        &[],
    );
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert!(
        stdout(&out).contains("Would download arch to /tmp/x.iso"),
        "{}",
        stdout(&out)
    );
}

#[test]
fn dry_run_download_expands_named_user_in_output() {
    // ~root resolves through the passwd database to /root (dry-run only prints).
    let out = run(
        &["--dry-run", "iso", "download", "arch", "-o", "~root/x.iso"],
        &[("HOME", "/home/tester")],
    );
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(stdout(&out), "Would download arch to /root/x.iso\n");
}

#[test]
fn empty_target_is_the_required_error_not_a_url_error() {
    // Python: `if not target: raise ValueError("TARGET is required: ...")` —
    // for an empty argv TARGET and for an empty TUXUTIL_DOWNLOAD_URL alike.
    let out = run(
        &["--dry-run", "iso", "download", ""],
        &[("HOME", "/home/tester")],
    );
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr(&out)
            .contains("Download failed: TARGET is required: a catalog ID or an http(s) URL."),
        "{}",
        stderr(&out)
    );
    let out = run(
        &["--dry-run", "iso", "download"],
        &[("TUXUTIL_DOWNLOAD_URL", "")],
    );
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr(&out).contains("TARGET is required: a catalog ID or an http(s) URL."),
        "{}",
        stderr(&out)
    );
    // an empty argv TARGET falls back to the env var, like Python's `or`
    let out = run(
        &["--dry-run", "iso", "download", ""],
        &[
            ("TUXUTIL_DOWNLOAD_URL", "https://example.com/x.iso"),
            ("HOME", "/home/tester"),
        ],
    );
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(
        stdout(&out),
        "Would download example.com to /home/tester/Downloads\n"
    );
}

#[test]
fn empty_output_and_dir_fall_back_to_downloads_like_python() {
    // Python: `if args.output` / `if args.dir` — "" counts as unset.
    let out = run(
        &["--dry-run", "iso", "download", "arch", "-o", ""],
        &[("HOME", "/home/tester")],
    );
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(
        stdout(&out),
        "Would download arch to /home/tester/Downloads\n"
    );
    let out = run(
        &["--dry-run", "iso", "download", "arch", "--dir", ""],
        &[("HOME", "/home/tester")],
    );
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(
        stdout(&out),
        "Would download arch to /home/tester/Downloads\n"
    );
}

#[test]
fn url_validation_matches_urlsplit_and_refuses_userinfo() {
    // urlsplit rejects these (empty netloc); WHATWG Url accepted https:///x.iso.
    for bad in ["https:///x.iso", "https:example.com/x.iso", "https://"] {
        let out = run(&["--dry-run", "iso", "download", bad], &[]);
        assert_eq!(out.status.code(), Some(1), "{bad}");
        assert!(
            stderr(&out).contains("TARGET must be a direct catalog ID or an http(s) URL."),
            "{bad}: {}",
            stderr(&out)
        );
    }
    // userinfo is refused (Python's _check_url does the same at request time)
    let out = run(
        &[
            "--dry-run",
            "iso",
            "download",
            "https://user:pw@example.com/x.iso",
        ],
        &[],
    );
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr(&out).contains("Links with a user name or password are not supported."),
        "{}",
        stderr(&out)
    );
    // a space in the host is accepted by urlsplit and printed un-punycoded
    let out = run(
        &[
            "--dry-run",
            "iso",
            "download",
            "https://exa mple.com/x.iso",
            "--dir",
            "/tmp/dl",
        ],
        &[("HOME", "/home/tester")],
    );
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(stdout(&out), "Would download exa mple.com to /tmp/dl\n");
    // an unbalanced bracket in the authority is refused; balanced IPv6 is fine
    for bad in ["https://ex[ample.com/x.iso", "https://example.com]/x.iso"] {
        let out = run(&["--dry-run", "iso", "download", bad], &[]);
        assert_eq!(out.status.code(), Some(1), "{bad}");
        assert!(
            stderr(&out).contains("TARGET must be a direct catalog ID or an http(s) URL."),
            "{bad}: {}",
            stderr(&out)
        );
    }
    let out = run(
        &[
            "--dry-run",
            "iso",
            "download",
            "http://[::1]:8080/x.iso",
            "--dir",
            "/tmp/dl",
        ],
        &[("HOME", "/home/tester")],
    );
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(stdout(&out), "Would download ::1 to /tmp/dl\n");
    // leading whitespace is stripped before URL validation
    let out = run(
        &[
            "--dry-run",
            "iso",
            "download",
            "  https://example.com/x.iso",
            "--dir",
            "/tmp/dl",
        ],
        &[("HOME", "/home/tester")],
    );
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(stdout(&out), "Would download example.com to /tmp/dl\n");
}

// ---- real downloads against a fake server -------------------------------------

fn data() -> Vec<u8> {
    b"test ISO bytes".repeat(100)
}

fn sha(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// The files that /appears.iso and /swapped.iso change. The tests name them here and not in
/// the link, because any program on this computer can send the server a link.
static APPEARS: OnceLock<PathBuf> = OnceLock::new();
static SWAPPED: OnceLock<PathBuf> = OnceLock::new();

/// Every request the server saw, as "PATH RANGE" ("-" without a Range header).
fn requests() -> &'static Mutex<Vec<String>> {
    static LOG: OnceLock<Mutex<Vec<String>>> = OnceLock::new();
    LOG.get_or_init(|| Mutex::new(Vec::new()))
}

/// Base URL of a fake HTTP server shared by all tests in this file.
fn server() -> &'static str {
    static BASE: OnceLock<String> = OnceLock::new();
    BASE.get_or_init(|| {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let own = base.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming().flatten() {
                let own = own.clone();
                std::thread::spawn(move || handle(stream, &own));
            }
        });
        base
    })
}

fn respond(stream: &mut TcpStream, status: &str, headers: &[(&str, String)], body: &[u8]) {
    let mut head = format!("HTTP/1.1 {status}\r\nConnection: close\r\n");
    for (k, v) in headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body);
}

fn handle(mut stream: TcpStream, base: &str) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    let path = line.split(' ').nth(1).unwrap_or("").to_string();
    let mut range: Option<u64> = None;
    loop {
        let mut h = String::new();
        if reader.read_line(&mut h).unwrap_or(0) == 0 || h == "\r\n" {
            break;
        }
        if let Some(v) = h.to_ascii_lowercase().strip_prefix("range: bytes=") {
            range = v.trim().trim_end_matches('-').parse().ok();
        }
        if h.to_ascii_lowercase().starts_with("referer:") {
            requests()
                .lock()
                .unwrap()
                .push(format!("referer {}", h.trim()));
        }
        if h.to_ascii_lowercase().starts_with("user-agent:") {
            requests().lock().unwrap().push(format!("ua {}", h.trim()));
        }
    }
    requests().lock().unwrap().push(format!(
        "{path} {}",
        range.map_or("-".to_string(), |r| r.to_string())
    ));
    let data = data();
    let hash = sha(&data);
    let text = |stream: &mut TcpStream, body: String| {
        respond(
            stream,
            "200 OK",
            &[("Content-Length", body.len().to_string())],
            body.as_bytes(),
        )
    };
    let redirect = |stream: &mut TcpStream, to: &str| {
        respond(
            stream,
            "302 Found",
            &[("Location", to.to_string()), ("Content-Length", "0".into())],
            b"",
        )
    };
    match path.as_str() {
        "/to-password" => return redirect(&mut stream, "http://alice:hunter2@example.test/a.iso"),
        "/to-ftp" => return redirect(&mut stream, "ftp://example.test/a.iso"),
        "/moved" => return redirect(&mut stream, "/files/moved.iso"),
        "/signed?sig=SECRET" => return redirect(&mut stream, "/files/signed.iso"),
        // checksum_url catalog entry: the newest listed name wins, whatever the order
        "/sums/SUMS" => {
            return text(
                &mut stream,
                format!(
                    "{} *distro-1.0.iso\n{hash} *distro-1.1.iso\n{} *distro-server-1.1.iso\n",
                    "1".repeat(64),
                    "2".repeat(64)
                ),
            )
        }
        // a listing whose hash does not match the file it names
        "/lying/SUMS" => return text(&mut stream, format!("{}  liar-1.iso\n", "3".repeat(64))),
        // index_url entry: 12 has no matching ISO, the sums file of 11 is not up yet (404),
        // 10 wins over 9
        "/index/" => {
            return text(
                &mut stream,
                r#"<a href="../"></a><a href="9/"></a><a href="11/"></a><a href="10/"></a><a href="12/"></a><a href="SUMS"></a>"#.into(),
            )
        }
        "/index/12/SUMS" => return text(&mut stream, format!("{hash}  d-12-beta.img\n")),
        "/index/10/SUMS" => return text(&mut stream, format!("{hash}  d-10.iso\n")),
        "/index/9/SUMS" => return text(&mut stream, format!("{}  d-9.iso\n", "9".repeat(64))),
        "/releases.json" => {
            return text(
                &mut stream,
                serde_json::json!([
                    {"version": "9", "arch": "x86_64", "variant": "KDE", "link": format!("{base}/files/old.iso"), "sha256": "b".repeat(64)},
                    {"version": "10", "arch": "x86_64", "variant": "KDE", "link": format!("{base}/files/fedora-10.iso"), "sha256": hash.to_uppercase()},
                    {"version": "11 Beta", "arch": "x86_64", "variant": "KDE", "link": format!("{base}/files/beta.iso"), "sha256": "c".repeat(64)},
                    {"version": "11", "arch": "aarch64", "variant": "KDE", "link": format!("{base}/files/arm.iso"), "sha256": "c".repeat(64)}
                ])
                .to_string(),
            )
        }
        "/build.json" => {
            return text(
                &mut stream,
                serde_json::json!({"url": format!("{base}/files/pop_20.iso"), "sha_sum": hash.to_uppercase()}).to_string(),
            )
        }
        "/empty-build.json" => {
            return text(
                &mut stream,
                serde_json::json!({"url": format!("{base}/files/x.iso"), "sha_sum": ""}).to_string(),
            )
        }
        "/page.html" => {
            return text(
                &mut stream,
                format!(r#"<a href="{base}/files/distro-2.iso">get it</a>"#),
            )
        }
        "/files/distro-2.iso.sha256" => return text(&mut stream, format!("{hash}  distro-2.iso\n")),
        // While these two download, something happens to a file on this side.
        "/appears.iso" => std::fs::write(APPEARS.get().unwrap(), "mine").unwrap(),
        "/swapped.iso" => {
            let part = SWAPPED.get().unwrap();
            std::fs::remove_file(part).unwrap();
            std::os::unix::fs::symlink(part.with_file_name("keep.txt"), part).unwrap();
        }
        _ => {}
    }
    if path.ends_with("/SUMS") {
        return respond(
            &mut stream,
            "404 Not Found",
            &[("Content-Length", "0".into())],
            b"",
        );
    }
    let len = data.len();
    // First request without Range: announce the whole file, send 600 bytes, hang up.
    if path.starts_with("/cut/") && range.is_none() {
        return respond(
            &mut stream,
            "200 OK",
            &[("Content-Length", len.to_string())],
            &data[..600],
        );
    }
    // A 206 to a request that asked for the whole file.
    if path.starts_with("/always-206/") {
        return respond(
            &mut stream,
            "206 Partial Content",
            &[("Content-Range", format!("bytes 5-9/{len}"))],
            &data[5..10],
        );
    }
    // A resume answered with a range that stops short of the end of the file.
    if let (true, Some(start)) = (path.starts_with("/short-range/"), range) {
        let start = start as usize;
        return respond(
            &mut stream,
            "206 Partial Content",
            &[(
                "Content-Range",
                format!("bytes {start}-{}/{len}", start + 1),
            )],
            &data[start..],
        );
    }
    // 206 with an unknown total and a body cut short.
    if path.starts_with("/unknown-total/") {
        let start = range.unwrap_or(0) as usize;
        return respond(
            &mut stream,
            "206 Partial Content",
            &[("Content-Range", format!("bytes {start}-{}/*", len - 1))],
            &data[start..start + 50],
        );
    }
    let start = if path.starts_with("/ignore-range/") {
        None
    } else {
        range
    };
    let start = start.map(|s| s as usize);
    if start.is_some_and(|s| s >= len) {
        return respond(
            &mut stream,
            "416 Range Not Satisfiable",
            &[
                ("Content-Range", format!("bytes */{len}")),
                ("Content-Length", "0".into()),
            ],
            b"",
        );
    }
    let mut headers = vec![("Content-Length", (len - start.unwrap_or(0)).to_string())];
    if let Some(s) = start {
        headers.push(("Content-Range", format!("bytes {s}-{}/{len}", len - 1)));
    }
    if path.starts_with("/empty-name/") {
        headers.push(("Content-Disposition", "attachment; filename=\"\"".into()));
    }
    if path == "/disposition" {
        headers.push((
            "Content-Disposition",
            r#"attachment; filename="../unsafe\folder.iso""#.into(),
        ));
    }
    let status = if start.is_some() {
        "206 Partial Content"
    } else {
        "200 OK"
    };
    respond(&mut stream, status, &headers, &data[start.unwrap_or(0)..]);
}

/// A fresh, empty, test-owned folder.
fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "tuxutil-isodl-{name}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn listing(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

fn download(target: &str, dir: &Path, extra: &[&str], env: &[(&str, &str)]) -> Output {
    let mut args = vec!["iso", "download", target, "--dir", dir.to_str().unwrap()];
    args.extend_from_slice(extra);
    run(&args, env)
}

#[test]
fn url_download_with_checksum_saves_the_verified_file() {
    let dir = scratch("ok");
    let url = format!("{}/files/ok.iso", server());
    // a checksum pasted with spaces and a newline is fine
    let pasted = format!("  {}\n", sha(&data()));
    let out = download(&url, &dir, &["--sha256", &pasted], &[]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(std::fs::read(dir.join("ok.iso")).unwrap(), data());
    assert_eq!(listing(&dir), ["ok.iso"]);
    let text = stdout(&out);
    assert!(text.contains("@progress 98 Downloading ok.iso"), "{text}");
    assert!(
        text.contains("@progress 99 Checking the download"),
        "{text}"
    );
    assert!(text.contains("@progress 100 Download complete"), "{text}");
    assert!(
        text.ends_with(&format!("@saved {}\n", dir.join("ok.iso").display())),
        "{text}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn bad_checksum_deletes_the_partial_file_and_saves_nothing() {
    let dir = scratch("bad");
    let url = format!("{}/files/bad.iso", server());
    let out = download(&url, &dir, &["--sha256", &"0".repeat(64)], &[]);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr(&out).contains(&format!(
            "Download failed: SHA-256 mismatch: expected {}, got {}; partial file deleted.",
            "0".repeat(64),
            sha(&data())
        )),
        "{}",
        stderr(&out)
    );
    assert!(listing(&dir).is_empty(), "{:?}", listing(&dir));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn interrupted_download_keeps_the_part_and_the_next_run_resumes_it() {
    let dir = scratch("cut");
    // The query string stands in for a signed link's secret: it must never be printed.
    let url = format!("{}/cut/cut.iso?sig=SECRET", server());
    let hash = sha(&data());
    let out = download(&url, &dir, &["--sha256", &hash], &[]);
    assert_eq!(out.status.code(), Some(1));
    let err = stderr(&out);
    assert!(
        err.contains("Download interrupted after 600 bytes"),
        "{err}"
    );
    assert!(err.contains("partial file kept"), "{err}");
    assert!(!err.contains("SECRET"), "{err}");
    assert_eq!(listing(&dir), ["cut.iso.part"]);
    assert_eq!(
        std::fs::read(dir.join("cut.iso.part")).unwrap(),
        &data()[..600]
    );

    let out = download(&url, &dir, &["--sha256", &hash], &[]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(std::fs::read(dir.join("cut.iso")).unwrap(), data());
    assert_eq!(listing(&dir), ["cut.iso"]);
    // the second run asked only for the missing bytes
    assert!(requests()
        .lock()
        .unwrap()
        .contains(&"/cut/cut.iso?sig=SECRET 600".to_string()));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn resume_works_and_a_server_ignoring_range_starts_over() {
    for path in ["/files/resume.iso", "/ignore-range/resume.iso"] {
        let dir = scratch("resume");
        std::fs::write(dir.join("resume.iso.part"), &data()[..20]).unwrap();
        let url = format!("{}{path}", server());
        let out = download(&url, &dir, &["--sha256", &sha(&data())], &[]);
        assert_eq!(out.status.code(), Some(0), "{path}: {}", stderr(&out));
        assert_eq!(
            std::fs::read(dir.join("resume.iso")).unwrap(),
            data(),
            "{path}"
        );
        assert_eq!(listing(&dir), ["resume.iso"]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[test]
fn a_file_that_appears_during_the_download_is_not_replaced() {
    let dir = scratch("appears");
    let iso = dir.join("a.iso");
    APPEARS.set(iso.clone()).unwrap();
    let url = format!("{}/appears.iso", server());
    let out = run(&["iso", "download", &url, "-o", iso.to_str().unwrap()], &[]);
    assert_eq!(out.status.code(), Some(1), "{}", stdout(&out));
    assert!(
        stderr(&out).contains(&format!(
            "Refusing to overwrite existing file: {}; partial file kept.",
            iso.display()
        )),
        "{}",
        stderr(&out)
    );
    assert_eq!(std::fs::read(&iso).unwrap(), b"mine");
    assert_eq!(std::fs::read(dir.join("a.iso.part")).unwrap(), data());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_part_swapped_during_the_download_is_never_saved() {
    let dir = scratch("swapped");
    std::fs::write(dir.join("keep.txt"), "keep this").unwrap();
    let (iso, part) = (dir.join("a.iso"), dir.join("a.iso.part"));
    SWAPPED.set(part).unwrap();
    let url = format!("{}/swapped.iso", server());
    let out = run(&["iso", "download", &url, "-o", iso.to_str().unwrap()], &[]);
    assert_eq!(out.status.code(), Some(1), "{}", stdout(&out));
    assert!(
        stderr(&out).contains("was replaced while downloading; nothing was saved"),
        "{}",
        stderr(&out)
    );
    assert_eq!(listing(&dir), ["a.iso.part", "keep.txt"]);
    assert_eq!(std::fs::read(dir.join("keep.txt")).unwrap(), b"keep this");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_finished_part_answered_with_416_is_checked_and_saved() {
    let dir = scratch("whole");
    std::fs::write(dir.join("whole.iso.part"), data()).unwrap();
    let url = format!("{}/files/whole.iso", server());
    let out = download(&url, &dir, &["--sha256", &sha(&data())], &[]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(std::fs::read(dir.join("whole.iso")).unwrap(), data());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_part_larger_than_the_file_starts_over() {
    let dir = scratch("stale");
    let mut stale = data();
    stale.extend_from_slice(b"old version");
    std::fs::write(dir.join("stale.iso.part"), stale).unwrap();
    let url = format!("{}/files/stale.iso", server());
    let out = download(&url, &dir, &["--sha256", &sha(&data())], &[]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(std::fs::read(dir.join("stale.iso")).unwrap(), data());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_unknown_range_total_still_refuses_a_short_body() {
    let dir = scratch("unknown");
    std::fs::write(dir.join("u.iso.part"), &data()[..20]).unwrap();
    let url = format!("{}/unknown-total/u.iso", server());
    let out = download(&url, &dir, &[], &[]);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr(&out).contains("Download incomplete"),
        "{}",
        stderr(&out)
    );
    assert_eq!(listing(&dir), ["u.iso.part"]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn resume_without_a_checksum_warns_and_prints_the_hash() {
    let dir = scratch("nosum");
    std::fs::write(dir.join("a.iso.part"), &data()[..10]).unwrap();
    let out = download(&format!("{}/files/a.iso", server()), &dir, &[], &[]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(std::fs::read(dir.join("a.iso")).unwrap(), data());
    let text = stdout(&out);
    assert!(
        text.contains(&format!("SHA-256 {}", sha(&data()))),
        "{text}"
    );
    assert!(text.contains("Could not verify"), "{text}");
    assert!(text.contains("was resumed"), "{text}");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn existing_file_needs_a_matching_checksum() {
    let dir = scratch("exists");
    let url = format!("{}/files/already.iso", server());
    std::fs::write(dir.join("already.iso"), data()).unwrap();
    let out = download(&url, &dir, &["--sha256", &sha(&data())], &[]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert!(stdout(&out).contains("@saved"), "{}", stdout(&out));
    std::fs::write(dir.join("already.iso"), b"keep me").unwrap();
    let out = download(&url, &dir, &["--sha256", &sha(&data())], &[]);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr(&out).contains("Refusing to overwrite"),
        "{}",
        stderr(&out)
    );
    assert_eq!(std::fs::read(dir.join("already.iso")).unwrap(), b"keep me");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn content_disposition_is_reduced_to_a_bare_name_and_still_resumes() {
    let dir = scratch("disposition");
    std::fs::write(dir.join("disposition.part"), &data()[..20]).unwrap();
    let url = format!("{}/disposition", server());
    let out = download(&url, &dir, &["--sha256", &sha(&data())], &[]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(listing(&dir), ["folder.iso"]);
    assert_eq!(std::fs::read(dir.join("folder.iso")).unwrap(), data());
    assert!(stdout(&out).contains("Downloading folder.iso"));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn link_from_the_environment_downloads() {
    let dir = scratch("env");
    let url = format!("{}/files/env.iso", server());
    let out = run(
        &[
            "iso",
            "download",
            "--dir",
            dir.to_str().unwrap(),
            "--sha256",
            &sha(&data()),
        ],
        &[("TUXUTIL_DOWNLOAD_URL", &url)],
    );
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(std::fs::read(dir.join("env.iso")).unwrap(), data());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn output_flag_names_the_file() {
    let dir = scratch("output");
    let target = dir.join("sub/mine.iso");
    let out = run(
        &[
            "iso",
            "download",
            &format!("{}/files/x.iso", server()),
            "-o",
            target.to_str().unwrap(),
            "--sha256",
            &sha(&data()),
        ],
        &[],
    );
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(std::fs::read(&target).unwrap(), data());
    assert_eq!(listing(&dir.join("sub")), ["mine.iso"]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn redirects_are_checked_and_plain_ones_followed() {
    for (path, message) in [
        ("/to-password", "user name or password"),
        ("/to-ftp", "http and https"),
    ] {
        let dir = scratch("redirect");
        let out = download(&format!("{}{path}", server()), &dir, &[], &[]);
        assert_eq!(out.status.code(), Some(1), "{path}");
        assert!(stderr(&out).contains(message), "{path}: {}", stderr(&out));
        assert!(!stderr(&out).contains("hunter2"), "{}", stderr(&out));
        assert!(listing(&dir).is_empty(), "{:?}", listing(&dir));
        let _ = std::fs::remove_dir_all(&dir);
    }
    let dir = scratch("moved");
    let out = download(&format!("{}/moved", server()), &dir, &[], &[]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    // no Content-Disposition: the name comes from the URL the redirect ended at
    assert_eq!(std::fs::read(dir.join("moved.iso")).unwrap(), data());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn invalid_link_error_does_not_quote_it() {
    let dir = scratch("invalid");
    let out = download("http://exa mple.test/a.iso?sig=SECRET", &dir, &[], &[]);
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("not a valid URL"), "{}", stderr(&out));
    assert!(!stderr(&out).contains("SECRET"), "{}", stderr(&out));
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_part_symlink_is_never_written_through() {
    let dir = scratch("symlink");
    std::fs::write(dir.join("keep.txt"), "keep this").unwrap();
    std::os::unix::fs::symlink(dir.join("keep.txt"), dir.join("a.iso.part")).unwrap();
    let out = download(&format!("{}/files/a.iso", server()), &dir, &[], &[]);
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("symbolic link"), "{}", stderr(&out));
    assert_eq!(
        std::fs::read_to_string(dir.join("keep.txt")).unwrap(),
        "keep this"
    );
    assert!(!dir.join("a.iso").exists());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_second_download_of_the_same_file_is_refused() {
    use std::os::fd::AsRawFd;
    let dir = scratch("locked");
    let part = dir.join("a.iso.part");
    std::fs::write(&part, &data()[..10]).unwrap();
    let held = std::fs::File::open(&part).unwrap();
    // SAFETY: flock on an fd this test owns.
    assert_eq!(unsafe { libc::flock(held.as_raw_fd(), libc::LOCK_EX) }, 0);
    let out = download(&format!("{}/files/a.iso", server()), &dir, &[], &[]);
    assert_eq!(out.status.code(), Some(1));
    assert!(stderr(&out).contains("already writing"), "{}", stderr(&out));
    assert_eq!(std::fs::read(&part).unwrap(), &data()[..10]);
    drop(held);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_failed_start_leaves_no_empty_part_file() {
    let dir = scratch("refused");
    // port 1: nothing listens there, the connection is refused
    let out = download("http://127.0.0.1:1/a.iso", &dir, &[], &[]);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr(&out).starts_with("Download failed: "),
        "{}",
        stderr(&out)
    );
    assert!(listing(&dir).is_empty(), "{:?}", listing(&dir));
    let _ = std::fs::remove_dir_all(&dir);
}

/// Run a catalog download with a one-entry catalog (TUXUTIL_ISO_CATALOG).
fn catalog_download(name: &str, entry: serde_json::Value) -> (Output, PathBuf) {
    let dir = scratch(name);
    let mut entry = entry;
    for (k, v) in [
        ("id", "d"),
        ("name", "D"),
        ("kind", "linux"),
        ("page", "https://example.test/"),
        ("notes", ""),
    ] {
        if entry.get(k).is_none() {
            entry[k] = v.into();
        }
    }
    entry["direct"] = true.into();
    let catalog = dir.join("catalog.json");
    std::fs::write(&catalog, serde_json::json!([entry]).to_string()).unwrap();
    let dest = dir.join("out");
    let out = download(
        "d",
        &dest,
        &[],
        &[("TUXUTIL_ISO_CATALOG", catalog.to_str().unwrap())],
    );
    (out, dir)
}

#[test]
fn catalog_downloads_take_the_newest_listed_iso_and_its_checksum() {
    let base = server();
    let cases = [
        (
            serde_json::json!({"checksum_url": format!("{base}/sums/SUMS"), "pattern": r"distro-[\d.]+\.iso"}),
            "distro-1.1.iso",
        ),
        (
            serde_json::json!({"index_url": format!("{base}/index/"), "sums": "SUMS", "pattern": r"d-\d+\.iso"}),
            "d-10.iso",
        ),
        (
            serde_json::json!({"releases_url": format!("{base}/releases.json"), "variant": "KDE"}),
            "fedora-10.iso",
        ),
        (
            serde_json::json!({"build_url": format!("{base}/build.json")}),
            "pop_20.iso",
        ),
        (
            serde_json::json!({"page": format!("{base}/page.html"), "page_regex": r"http://[^/]+/files/distro-\d+\.iso"}),
            "distro-2.iso",
        ),
    ];
    for (entry, expected) in cases {
        let (out, dir) = catalog_download("catalog", entry.clone());
        assert_eq!(out.status.code(), Some(0), "{entry}: {}", stderr(&out));
        assert_eq!(listing(&dir.join("out")), [expected], "{entry}");
        assert_eq!(
            std::fs::read(dir.join("out").join(expected)).unwrap(),
            data()
        );
        // verified against the listing: no "could not verify" line
        assert!(
            !stdout(&out).contains("Could not verify"),
            "{}",
            stdout(&out)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
    // the index walk skipped 12 (no matching ISO) and 11 (sums file 404), and never needed 9
    let log = requests().lock().unwrap().clone();
    assert!(log.contains(&"/index/12/SUMS -".to_string()), "{log:?}");
    assert!(log.contains(&"/index/11/SUMS -".to_string()), "{log:?}");
    assert!(!log.contains(&"/index/9/SUMS -".to_string()), "{log:?}");
}

#[test]
fn catalog_download_with_a_wrong_listed_hash_saves_nothing() {
    let base = server();
    let (out, dir) = catalog_download(
        "lying",
        serde_json::json!({"checksum_url": format!("{base}/lying/SUMS"), "pattern": r"liar-\d+\.iso"}),
    );
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr(&out).contains("SHA-256 mismatch"),
        "{}",
        stderr(&out)
    );
    assert!(listing(&dir.join("out")).is_empty());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn catalog_listing_without_a_usable_hash_never_downloads_unverified() {
    let base = server();
    for entry in [
        serde_json::json!({"build_url": format!("{base}/empty-build.json")}),
        serde_json::json!({"build_url": format!("{base}/page.html")}), // not JSON
        serde_json::json!({"releases_url": format!("{base}/build.json"), "variant": "KDE"}), // not a list
        serde_json::json!({"page": format!("{base}/page.html"), "page_regex": r"https://nothing-here\.iso"}),
    ] {
        let (out, dir) = catalog_download("nohash", entry.clone());
        assert_eq!(out.status.code(), Some(1), "{entry}");
        assert!(
            stderr(&out).contains("D's official site no longer lists a matching ISO; open"),
            "{entry}: {}",
            stderr(&out)
        );
        assert!(!dir.join("out").exists(), "{entry}");
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[test]
fn a_redirect_never_passes_the_signed_link_on_in_referer() {
    let dir = scratch("referer");
    let out = download(&format!("{}/signed?sig=SECRET", server()), &dir, &[], &[]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(std::fs::read(dir.join("signed.iso")).unwrap(), data());
    let log = requests().lock().unwrap().clone();
    assert!(log.iter().all(|r| !r.starts_with("referer ")), "{log:?}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// Mirrors such as ftp.icm.edu.pl 403 known client User-Agents, so every request
/// must carry the bare product token (no URL, no client name).
#[test]
fn every_request_carries_the_bare_product_user_agent() {
    let dir = scratch("useragent");
    let out = download(&format!("{}/files/ua.iso", server()), &dir, &[], &[]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    let log = requests().lock().unwrap().clone();
    let uas: Vec<&String> = log.iter().filter(|r| r.starts_with("ua ")).collect();
    assert!(!uas.is_empty(), "{log:?}");
    let expected = format!("tuxutil/{}", env!("CARGO_PKG_VERSION"));
    assert!(
        uas.iter()
            .all(|u| u.to_ascii_lowercase().ends_with(&expected)),
        "{log:?}"
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn output_with_a_trailing_slash_names_a_file_like_pathlib() {
    let dir = scratch("slash");
    let target = format!("{}/isos/", dir.display());
    let out = run(
        &[
            "iso",
            "download",
            &format!("{}/files/s.iso", server()),
            "-o",
            &target,
        ],
        &[],
    );
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(std::fs::read(dir.join("isos")).unwrap(), data());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn an_empty_server_file_name_falls_back_to_the_link() {
    let dir = scratch("emptyname");
    let out = download(&format!("{}/empty-name/e.iso", server()), &dir, &[], &[]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(listing(&dir), ["e.iso"]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn malformed_partial_responses_are_refused() {
    let dir = scratch("always206");
    let out = download(&format!("{}/always-206/x.iso", server()), &dir, &[], &[]);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr(&out).contains("part of the file"),
        "{}",
        stderr(&out)
    );
    assert!(listing(&dir).is_empty(), "{:?}", listing(&dir));
    let _ = std::fs::remove_dir_all(&dir);

    let dir = scratch("shortrange");
    std::fs::write(dir.join("r.iso.part"), &data()[..20]).unwrap();
    let out = download(&format!("{}/short-range/r.iso", server()), &dir, &[], &[]);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        stderr(&out).contains("invalid Range response"),
        "{}",
        stderr(&out)
    );
    assert_eq!(
        std::fs::read(dir.join("r.iso.part")).unwrap(),
        &data()[..20]
    );
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_socks_proxy_from_the_environment_is_used() {
    // Behind an SSH tunnel or Tor, ALL_PROXY=socks5h://... is often the only proxy variable set.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let proxy = format!("socks5h://{}", listener.local_addr().unwrap());
    let asked_for = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut hello = [0; 2]; // version, how many login methods follow
        stream.read_exact(&mut hello).unwrap();
        stream.read_exact(&mut vec![0; hello[1].into()]).unwrap();
        stream.write_all(&[5, 0]).unwrap(); // no login needed
        let mut connect = [0; 5]; // version, connect, 0, "a host name", its length
        stream.read_exact(&mut connect).unwrap();
        let mut host = vec![0; connect[4].into()];
        stream.read_exact(&mut host).unwrap();
        stream.read_exact(&mut [0; 2]).unwrap(); // port
        stream.write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0]).unwrap(); // connected
        handle(stream, "");
        String::from_utf8(host).unwrap()
    });
    let dir = scratch("socks");
    let url = "http://iso.example.test/files/socks.iso";
    let out = download(url, &dir, &[], &[("ALL_PROXY", &proxy)]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert_eq!(asked_for.join().unwrap(), "iso.example.test");
    assert_eq!(std::fs::read(dir.join("socks.iso")).unwrap(), data());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_distros_certificate_store_is_read() {
    // That is where a company or school puts its own CA. There is no TLS server here, so a store
    // with nothing but a broken certificate stands in: it can only cause an error if it is read.
    let dir = scratch("castore");
    let store = dir.join("ca.pem");
    let broken = "-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n";
    std::fs::write(&store, broken).unwrap();
    let url = format!("{}/files/castore.iso", server());
    // cargo sets SSL_CERT_DIR for the tests it starts.
    let env = [
        ("SSL_CERT_FILE", store.to_str().unwrap()),
        ("SSL_CERT_DIR", ""),
    ];
    let out = download(&url, &dir, &[], &env);
    assert_eq!(out.status.code(), Some(1), "{}", stdout(&out));
    assert!(stderr(&out).contains("builder error"), "{}", stderr(&out));
    let _ = std::fs::remove_dir_all(&dir);
}
