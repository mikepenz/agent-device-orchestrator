// No console window on Windows release builds.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use devq::{db, pool};
use serde_json::Value;

/// `devq status --json` without the adb sync: the app only reads the database (plus `tick`,
/// so expired leases don't linger on screen). Agents' devq commands keep the device list fresh.
#[tauri::command]
async fn state(window: i64) -> Result<Value, String> {
    let home = pool::try_devq_home()?;
    let mut conn = db::open(&home).map_err(|e| e.to_string())?;
    pool::snapshot(&mut conn, &home, window, false).map_err(|e| e.to_string())
}

#[cfg(any(unix, test))]
const MARK: &[u8] = b"__DEVQ_HOME__";

#[cfg(any(unix, test))]
fn find(hay: &[u8], from: usize) -> Option<usize> {
    hay.get(from..)?.windows(MARK.len()).position(|w| w == MARK).map(|i| from + i)
}

/// Bytes between the first two markers; rc-file noise before or after is ignored.
/// Works on bytes so a path split across reads (or not UTF-8) survives intact.
#[cfg(any(unix, test))]
fn between_marks(out: &[u8]) -> Option<&[u8]> {
    let a = find(out, 0)? + MARK.len();
    let b = find(out, a)?;
    (b > a).then(|| &out[a..b])
}

/// GUI launches (Finder/Dock, desktop menus) don't see shell rc exports, so ask the login shell for DEVQ_HOME.
/// Bounded: a shell that hangs or never closes stdout (a daemon started from an rc file) is abandoned.
#[cfg(unix)]
fn load_devq_home() {
    use std::io::Read;
    use std::os::unix::ffi::OsStrExt;
    use std::process::{Command, Stdio};
    use std::time::Duration;
    if std::env::var_os("DEVQ_HOME").is_some_and(|h| !h.is_empty()) {
        return;
    }
    let fallback = if cfg!(target_os = "macos") { "/bin/zsh" } else { "/bin/sh" };
    let shell = std::env::var("SHELL").unwrap_or_else(|_| fallback.into());
    let m = std::str::from_utf8(MARK).unwrap();
    let script = format!("printf '%s%s%s' {m} \"$DEVQ_HOME\" {m}");
    let mut cmd = Command::new(shell);
    cmd.args(["-ilc", &script]).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
    devq::sys::prepare_grouped(&mut cmd); // own group, so whatever the rc files started dies with the shell
    let Ok(mut ch) = cmd.spawn() else { return };
    let Some(mut out) = ch.stdout.take() else { return };
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let (mut buf, mut chunk) = (Vec::new(), [0u8; 4096]);
        while let Ok(n @ 1..) = out.read(&mut chunk) {
            buf.extend_from_slice(&chunk[..n]);
            if between_marks(&buf).is_some() {
                break;
            }
        }
        let _ = tx.send(buf);
    });
    let got = rx.recv_timeout(Duration::from_secs(3)).ok();
    devq::sys::kill_tree(ch.id() as i64, true);
    let _ = ch.wait();
    if let Some(home) = got.as_deref().and_then(between_marks) {
        std::env::set_var("DEVQ_HOME", std::ffi::OsStr::from_bytes(home));
    }
}

fn main() {
    #[cfg(unix)]
    load_devq_home();
    tauri::Builder::default()
        .invoke_handler(tauri::generate_handler![state])
        .run(tauri::generate_context!())
        .expect("error running devq-live");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marks() {
        let m = |s: &str| between_marks(s.as_bytes()).map(|b| String::from_utf8_lossy(b).into_owned());
        assert_eq!(m("Welcome!\n__DEVQ_HOME__/work/devq__DEVQ_HOME__bye"), Some("/work/devq".into()));
        assert_eq!(m("__DEVQ_HOME__/Users/jörg/devq__DEVQ_HOME__"), Some("/Users/jörg/devq".into()));
        assert_eq!(m("__DEVQ_HOME____DEVQ_HOME__"), None); // unset in the shell
        assert_eq!(m("__DEVQ_HOME__/half"), None); // cut off
        assert_eq!(m("noise only"), None);
    }
}
