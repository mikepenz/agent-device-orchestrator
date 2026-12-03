// No console window on Windows release builds.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use devq::{db, pool};
use serde_json::Value;

/// Same snapshot `devq status --json` prints; the page polls it once a second.
#[tauri::command]
async fn state(window: i64) -> Result<Value, String> {
    let home = pool::devq_home();
    let mut conn = db::open(&home).map_err(|e| e.to_string())?;
    pool::snapshot(&mut conn, &home, window).map_err(|e| e.to_string())
}

// Finder/Dock launches get a minimal PATH; adopt the login shell's so `adb` is found.
#[cfg(target_os = "macos")]
fn load_shell_path() {
    let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/zsh".into());
    let out = std::process::Command::new(shell).args(["-ilc", "printf %s \"$PATH\""]).stdin(std::process::Stdio::null()).output();
    if let Ok(o) = out {
        let path = String::from_utf8_lossy(&o.stdout);
        if o.status.success() && !path.is_empty() {
            std::env::set_var("PATH", path.as_ref());
        }
    }
}

fn main() {
    #[cfg(target_os = "macos")]
    load_shell_path();
    tauri::Builder::default()
        .invoke_handler(tauri::generate_handler![state])
        .run(tauri::generate_context!())
        .expect("error running devq-live");
}
