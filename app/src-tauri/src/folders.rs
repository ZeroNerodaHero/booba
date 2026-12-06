//! Recent folders for the welcome screen, and the folders open at quit so a restart reopens them.

use std::fs;
use std::path::PathBuf;

use tauri::{AppHandle, Manager};

const RECENT_MAX: usize = 12;

fn file(app: &AppHandle, name: &str) -> Option<PathBuf> {
    let dir = app.path().app_config_dir().ok()?;
    fs::create_dir_all(&dir).ok()?;
    Some(dir.join(name))
}

fn load(app: &AppHandle, name: &str) -> Vec<String> {
    file(app, name)
        .and_then(|f| fs::read(f).ok())
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

fn store(app: &AppHandle, name: &str, folders: &[String]) {
    if let (Some(f), Ok(json)) = (file(app, name), serde_json::to_vec_pretty(folders)) {
        let _ = fs::write(f, json);
    }
}

pub fn recent(app: &AppHandle) -> Vec<String> {
    load(app, "recent.json")
        .into_iter()
        .filter(|f| PathBuf::from(f).is_dir())
        .collect()
}

pub fn remember(app: &AppHandle, folder: &str) {
    let mut recent = load(app, "recent.json");
    recent.retain(|f| f != folder);
    recent.insert(0, folder.to_string());
    recent.truncate(RECENT_MAX);
    store(app, "recent.json", &recent);
}

pub fn last_open(app: &AppHandle) -> Vec<PathBuf> {
    load(app, "open.json")
        .into_iter()
        .map(PathBuf::from)
        .filter(|f| f.is_dir())
        .collect()
}

pub fn save_open(app: &AppHandle, folders: &[String]) {
    store(app, "open.json", folders);
}
