// No console window on Windows release builds.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use devq::{db, pool};
use serde_json::Value;

/// `devq status --json` without the adb sync: the app only reads the database (plus `tick`,
/// so expired leases don't linger on screen). Agents' devq commands keep the device list fresh.
#[tauri::command]
async fn state(window: i64) -> Result<Value, String> {
    let home = pool::devq_home();
    let mut conn = db::open(&home).map_err(|e| e.to_string())?;
    pool::snapshot(&mut conn, &home, window, false).map_err(|e| e.to_string())
}

#[cfg(any(target_os = "macos", test))]
const MARK: &str = "__DEVQ_HOME__";

#[cfg(any(target_os = "macos", test))]
/// Value between the first two markers; rc-file noise before or after is ignored.
fn between_marks(out: &str) -> Option<&str> {
    let mut parts = out.split(MARK);
    parts.next()?;
    let v = parts.next()?;
    parts.next()?; // closing marker must be there too
    (!v.is_empty()).then_some(v)
}

/// Finder/Dock launches don't see shell exports, so ask the login shell for DEVQ_HOME.
/// Bounded: a shell that hangs or never closes stdout (a daemon started from an rc file) is abandoned.
#[cfg(target_os = "macos")]
fn load_devq_home() {
    use std::io::Read;
    use std::process::{Command, Stdio};
    use std::time::Duration;
    if std::env::var_os("DEVQ_HOME").is_some_and(|h| !h.is_empty()) {
        return;
    }
    let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/zsh".into());
    let script = format!("printf '%s%s%s' {MARK} \"$DEVQ_HOME\" {MARK}");
    let mut cmd = Command::new(shell);
    cmd.args(["-ilc", &script]).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
    devq::sys::prepare_grouped(&mut cmd); // own group, so whatever the rc files started dies with the shell
    let Ok(mut ch) = cmd.spawn() else { return };
    let Some(mut out) = ch.stdout.take() else { return };
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let (mut buf, mut chunk) = (String::new(), [0u8; 4096]);
        while let Ok(n @ 1..) = out.read(&mut chunk) {
            buf.push_str(&String::from_utf8_lossy(&chunk[..n]));
            if buf.matches(MARK).count() >= 2 {
                break;
            }
        }
        let _ = tx.send(buf);
    });
    let got = rx.recv_timeout(Duration::from_secs(3)).ok();
    devq::sys::kill_tree(ch.id() as i64, true);
    let _ = ch.wait();
    if let Some(home) = got.as_deref().and_then(between_marks) {
        std::env::set_var("DEVQ_HOME", home);
    }
}

fn main() {
    #[cfg(target_os = "macos")]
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
        assert_eq!(between_marks("Welcome!\n__DEVQ_HOME__/work/devq__DEVQ_HOME__"), Some("/work/devq"));
        assert_eq!(between_marks("__DEVQ_HOME____DEVQ_HOME__"), None); // unset in the shell
        assert_eq!(between_marks("__DEVQ_HOME__/half"), None); // cut off
        assert_eq!(between_marks("noise only"), None);
    }
}
