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

fn main() {
    tauri::Builder::default()
        .invoke_handler(tauri::generate_handler![state])
        .run(tauri::generate_context!())
        .expect("error running devq-live");
}
