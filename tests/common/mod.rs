//! For the integration tests, and through src/lib.rs for the unit tests too.

use std::path::{Path, PathBuf};
use std::process::Command;

/// Write an executable `/bin/sh` script called `name` with the given body.
pub fn write_stub(dir: &Path, name: &str, body: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join(name);
    // Written by a child. While this process has a script open for writing, a child that
    // another test starts can inherit it, and running the script fails: "Text file busy".
    let sh = Command::new("/bin/sh")
        .args(["-c", r#"printf '#!/bin/sh\n%s\n' "$1" > "$0""#])
        .args([path.as_os_str(), body.as_ref()])
        .status();
    assert!(sh.unwrap().success());
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}
