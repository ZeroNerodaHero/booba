//! Installs new GitHub releases in the background. They take effect on the next launch, or
//! right away when the person clicks Restart; agents keep running in the daemon either way.

use std::sync::Mutex;
use std::time::Duration;

use tauri::{AppHandle, Emitter, Manager};
use tauri_plugin_dialog::{DialogExt, MessageDialogButtons};
use tauri_plugin_updater::UpdaterExt;

const EVERY: Duration = Duration::from_secs(3 * 60 * 60);

/// The version that is installed and waiting for a restart.
#[derive(Default)]
pub struct Ready(pub Mutex<Option<String>>);

/// Dev builds run from `target/`, where an installed update would land somewhere odd.
pub const ENABLED: bool = !cfg!(debug_assertions);

pub fn watch(app: &AppHandle) {
    if !ENABLED {
        return;
    }
    let app = app.clone();
    std::thread::spawn(move || {
        loop {
            if let Err(e) = tauri::async_runtime::block_on(install_newer(&app)) {
                eprintln!("booba: update check failed: {e}");
            }
            std::thread::sleep(EVERY);
        }
    });
}

/// Downloads and installs a newer release if there is one, returning its version.
async fn install_newer(app: &AppHandle) -> Result<Option<String>, String> {
    if let Some(version) = app.state::<Ready>().0.lock().unwrap().clone() {
        return Ok(Some(version));
    }
    let updater = app.updater().map_err(|e| e.to_string())?;
    let Some(update) = updater.check().await.map_err(|e| e.to_string())? else {
        return Ok(None);
    };
    update
        .download_and_install(|_, _| {}, || {})
        .await
        .map_err(|e| e.to_string())?;
    *app.state::<Ready>().0.lock().unwrap() = Some(update.version.clone());
    let _ = app.emit("update-ready", &update.version);
    Ok(Some(update.version))
}

pub fn check_now(app: &AppHandle) {
    let app = app.clone();
    std::thread::spawn(move || {
        let current = app.package_info().version.to_string();
        let result = if ENABLED {
            tauri::async_runtime::block_on(install_newer(&app))
        } else {
            Err("dev builds don't update themselves".into())
        };
        let dialog = app.dialog();
        match result {
            Ok(Some(version)) => {
                let restart = dialog
                    .message(format!("booba {version} is installed. Restart now to use it? Your agents keep running."))
                    .title("Update ready")
                    .buttons(MessageDialogButtons::OkCancelCustom("Restart".into(), "Later".into()))
                    .blocking_show();
                if restart {
                    app.request_restart();
                }
            }
            Ok(None) => {
                dialog
                    .message(format!("booba {current} is the newest version."))
                    .title("No updates")
                    .blocking_show();
            }
            Err(e) => {
                dialog
                    .message(format!("Couldn't check for updates: {e}"))
                    .title("Update check failed")
                    .blocking_show();
            }
        }
    });
}
