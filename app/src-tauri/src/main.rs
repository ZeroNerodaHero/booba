mod folders;
mod pty;
mod shell;
mod updates;

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, OnceLock};

use portable_pty::PtySize;
use serde::Serialize;
use tauri::ipc::{Channel, InvokeResponseBody};
use tauri::menu::{Menu, MenuBuilder, MenuEvent, MenuItemBuilder, SubmenuBuilder};
use tauri::window::Color;
use tauri::{
    AppHandle, Emitter, EventTarget, Manager, RunEvent, State, Theme, WebviewUrl, WebviewWindow,
    WebviewWindowBuilder, Window, WindowEvent,
};
use tauri_plugin_dialog::DialogExt;

static LOGIN_ENV: OnceLock<HashMap<String, String>> = OnceLock::new();

#[derive(Default)]
struct Windows {
    /// The folder each window shows, by window label, in the order they opened. Windows
    /// missing here show the welcome screen.
    folders: Mutex<Vec<(String, PathBuf)>>,
    sessions: Mutex<HashMap<String, pty::Session>>,
    next: AtomicU32,
}

impl Windows {
    fn folder(&self, label: &str) -> Option<PathBuf> {
        self.folders
            .lock()
            .unwrap()
            .iter()
            .find(|(l, _)| l == label)
            .map(|(_, f)| f.clone())
    }

    fn showing(&self, folder: &Path) -> Option<String> {
        self.folders
            .lock()
            .unwrap()
            .iter()
            .find(|(_, f)| f == folder)
            .map(|(l, _)| l.clone())
    }

    fn set_folder(&self, label: &str, folder: &Path) {
        let mut folders = self.folders.lock().unwrap();
        folders.retain(|(l, _)| l != label);
        folders.push((label.to_string(), folder.to_path_buf()));
    }

    fn forget(&self, label: &str) {
        self.folders.lock().unwrap().retain(|(l, _)| l != label);
    }

    fn save(&self, app: &AppHandle) {
        let open: Vec<String> = self
            .folders
            .lock()
            .unwrap()
            .iter()
            .map(|(_, f)| f.display().to_string())
            .collect();
        folders::save_open(app, &open);
    }
}

#[derive(Serialize)]
struct WindowState {
    version: String,
    update: Option<String>,
    folder: Option<String>,
    recent: Vec<String>,
}

#[tauri::command]
fn window_state(app: AppHandle, window: Window, windows: State<Windows>) -> WindowState {
    WindowState {
        version: app.package_info().version.to_string(),
        update: app.state::<updates::Ready>().0.lock().unwrap().clone(),
        folder: windows
            .folder(window.label())
            .map(|f| f.display().to_string()),
        recent: folders::recent(&app),
    }
}

#[tauri::command]
fn open_folder(app: AppHandle, window: Window, path: String) -> Result<(), String> {
    show_folder(&app, Some(window.label()), Path::new(&path))
}

#[tauri::command]
fn choose_folder(app: AppHandle, window: Window) {
    pick_folder(&app, Some(window.label().to_string()));
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
fn pty_start(
    window: Window,
    windows: State<Windows>,
    cols: u16,
    rows: u16,
    width: u16,
    height: u16,
    output: Channel<InvokeResponseBody>,
    exit: Channel<()>,
) -> Result<(), String> {
    let folder = windows
        .folder(window.label())
        .ok_or("this window has no folder")?;
    let cli = std::env::current_exe()
        .map_err(|e| e.to_string())?
        .with_file_name("booba-cli");
    let env = LOGIN_ENV.get_or_init(shell::login_env);
    let size = PtySize {
        rows,
        cols,
        pixel_width: width,
        pixel_height: height,
    };
    let session = pty::Session::start(
        &cli,
        &folder,
        env,
        size,
        move |bytes| {
            let _ = output.send(InvokeResponseBody::Raw(bytes));
        },
        move || {
            let _ = exit.send(());
        },
    )
    .map_err(|e| format!("couldn't start {}: {e:#}", cli.display()))?;
    windows
        .sessions
        .lock()
        .unwrap()
        .insert(window.label().to_string(), session);
    Ok(())
}

#[tauri::command]
fn pty_write(window: Window, windows: State<Windows>, data: String) -> Result<(), String> {
    let mut sessions = windows.sessions.lock().unwrap();
    let session = sessions
        .get_mut(window.label())
        .ok_or("booba isn't running in this window")?;
    session.write(data.as_bytes()).map_err(|e| e.to_string())
}

#[tauri::command]
fn pty_resize(
    window: Window,
    windows: State<Windows>,
    cols: u16,
    rows: u16,
    width: u16,
    height: u16,
) -> Result<(), String> {
    let sessions = windows.sessions.lock().unwrap();
    let session = sessions
        .get(window.label())
        .ok_or("booba isn't running in this window")?;
    session
        .resize(PtySize {
            rows,
            cols,
            pixel_width: width,
            pixel_height: height,
        })
        .map_err(|e| e.to_string())
}

#[tauri::command]
fn restart(app: AppHandle) {
    app.request_restart();
}

fn title(folder: &Path) -> String {
    let name = folder.file_name().map_or_else(
        || folder.display().to_string(),
        |n| n.to_string_lossy().into_owned(),
    );
    format!("{name} — booba")
}

fn new_window(app: &AppHandle, folder: Option<&Path>) -> tauri::Result<WebviewWindow> {
    let windows = app.state::<Windows>();
    let label = format!("w{}", windows.next.fetch_add(1, Ordering::Relaxed));
    if let Some(folder) = folder {
        windows.set_folder(&label, folder);
    }
    WebviewWindowBuilder::new(app, &label, WebviewUrl::default())
        .title(folder.map_or_else(|| "booba".to_string(), title))
        .inner_size(1280.0, 820.0)
        .min_inner_size(640.0, 400.0)
        .theme(Some(Theme::Dark))
        .background_color(Color(0x16, 0x18, 0x1d, 0xff))
        .build()
}

/// Shows `path` in the window already showing it, else in `asking` or another window still on
/// the welcome screen, else in a new window.
fn show_folder(app: &AppHandle, asking: Option<&str>, path: &Path) -> Result<(), String> {
    let path = path
        .canonicalize()
        .map_err(|e| format!("{}: {e}", path.display()))?;
    if !path.is_dir() {
        return Err(format!("{} is not a folder", path.display()));
    }
    folders::remember(app, &path.display().to_string());
    let windows = app.state::<Windows>();
    if let Some(label) = windows.showing(&path) {
        if let Some(window) = app.get_webview_window(&label) {
            let _ = window.unminimize();
            let _ = window.set_focus();
        }
        return Ok(());
    }
    let welcome = asking
        .filter(|label| windows.folder(label).is_none())
        .map(str::to_string)
        .or_else(|| {
            app.webview_windows()
                .into_keys()
                .find(|label| windows.folder(label).is_none())
        });
    match welcome.and_then(|label| app.get_webview_window(&label)) {
        Some(window) => {
            windows.set_folder(window.label(), &path);
            let _ = window.set_title(&title(&path));
            let _ = app.emit_to(EventTarget::webview_window(window.label()), "folder", ());
            let _ = window.set_focus();
        }
        None => {
            new_window(app, Some(&path)).map_err(|e| e.to_string())?;
        }
    }
    windows.save(app);
    Ok(())
}

fn pick_folder(app: &AppHandle, asking: Option<String>) {
    let mut dialog = app.dialog().file().set_title("Open Folder");
    if let Some(window) = asking
        .as_deref()
        .and_then(|label| app.get_webview_window(label))
    {
        dialog = dialog.set_parent(&window);
    }
    let app = app.clone();
    dialog.pick_folder(move |picked| {
        let Some(path) = picked.and_then(|p| p.into_path().ok()) else {
            return;
        };
        if let Err(e) = show_folder(&app, asking.as_deref(), &path) {
            app.dialog()
                .message(e)
                .title("Couldn't open folder")
                .show(|_| {});
        }
    });
}

fn install_command(app: &AppHandle) {
    let app = app.clone();
    std::thread::spawn(move || {
        let message = link_command().unwrap_or_else(|e| e);
        app.dialog()
            .message(message)
            .title("booba command")
            .blocking_show();
    });
}

fn link_command() -> Result<String, String> {
    let cli = std::env::current_exe()
        .map_err(|e| e.to_string())?
        .with_file_name("booba-cli");
    let quoted = format!("'{}'", cli.display().to_string().replace('\'', r"'\''"));
    let shell = format!("mkdir -p /usr/local/bin && ln -sf {quoted} /usr/local/bin/booba");
    let script = format!(
        "do shell script \"{}\" with administrator privileges",
        shell.replace('\\', r"\\").replace('"', "\\\"")
    );
    let out = Command::new("osascript")
        .args(["-e", &script])
        .output()
        .map_err(|e| e.to_string())?;
    if out.status.success() {
        return Ok("Installed /usr/local/bin/booba. Run booba in any folder to open its session in your terminal.".into());
    }
    let err = String::from_utf8_lossy(&out.stderr);
    Err(if err.contains("-128") {
        "Cancelled.".into()
    } else {
        format!("Couldn't install the command: {}", err.trim())
    })
}

fn menu(app: &AppHandle) -> tauri::Result<Menu<tauri::Wry>> {
    let item = |id: &str, text: &str, keys: &str| {
        MenuItemBuilder::with_id(id, text)
            .accelerator(keys)
            .build(app)
    };
    let booba = SubmenuBuilder::new(app, "booba")
        .about(None)
        .separator()
        .text("check-updates", "Check for Updates…")
        .text("install-command", "Install booba Command…")
        .separator()
        .services()
        .separator()
        // Not the stock Hide item, which takes ⌘H from Keyboard Shortcuts.
        .text("hide", "Hide booba")
        .hide_others()
        .show_all()
        .separator()
        .quit()
        .build()?;
    let file = SubmenuBuilder::new(app, "File")
        .item(&item("new-window", "New Window", "CmdOrCtrl+N")?)
        .item(&item("open-folder", "Open Folder…", "CmdOrCtrl+O")?)
        .separator()
        .close_window()
        .build()?;
    let edit = SubmenuBuilder::new(app, "Edit").copy().paste().build()?;
    let view = SubmenuBuilder::new(app, "View")
        .item(&item("zoom-in", "Bigger", "CmdOrCtrl+=")?)
        .item(&item("zoom-out", "Smaller", "CmdOrCtrl+-")?)
        .item(&item("zoom-reset", "Actual Size", "CmdOrCtrl+0")?)
        .separator()
        .fullscreen()
        .build()?;
    let window = SubmenuBuilder::new(app, "Window")
        .minimize()
        .maximize()
        .separator()
        .bring_all_to_front()
        .build()?;
    let help = SubmenuBuilder::new(app, "Help")
        .item(&item("keys", "Keyboard Shortcuts", "CmdOrCtrl+H")?)
        .build()?;
    MenuBuilder::new(app)
        .items(&[&booba, &file, &edit, &view, &window, &help])
        .build()
}

fn focused(app: &AppHandle) -> Option<String> {
    app.webview_windows()
        .into_iter()
        .find(|(_, w)| w.is_focused().unwrap_or(false))
        .map(|(label, _)| label)
}

fn on_menu(app: &AppHandle, event: MenuEvent) {
    match event.id().as_ref() {
        "new-window" => {
            let _ = new_window(app, None);
        }
        "open-folder" => pick_folder(app, focused(app)),
        "check-updates" => updates::check_now(app),
        "install-command" => install_command(app),
        "hide" => {
            let _ = app.hide();
        }
        "keys" => {
            if let Some(label) = focused(app) {
                let _ = app.emit_to(EventTarget::webview_window(label), "keys", ());
            }
        }
        zoom @ ("zoom-in" | "zoom-out" | "zoom-reset") => {
            if let Some(label) = focused(app) {
                let _ = app.emit_to(EventTarget::webview_window(label), "zoom", zoom);
            }
        }
        _ => {}
    }
}

fn main() {
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .manage(Windows::default())
        .manage(updates::Ready::default())
        .menu(menu)
        .on_menu_event(on_menu)
        .on_window_event(|window, event| {
            let windows = window.state::<Windows>();
            match event {
                // Only closing a window by hand drops it from the folders reopened at launch.
                WindowEvent::CloseRequested { .. } => {
                    windows.forget(window.label());
                    windows.save(window.app_handle());
                }
                WindowEvent::Destroyed => {
                    windows.forget(window.label());
                    windows.sessions.lock().unwrap().remove(window.label());
                }
                _ => {}
            }
        })
        .invoke_handler(tauri::generate_handler![
            window_state,
            open_folder,
            choose_folder,
            pty_start,
            pty_write,
            pty_resize,
            restart
        ])
        .setup(|app| {
            std::thread::spawn(|| LOGIN_ENV.get_or_init(shell::login_env));
            let app = app.handle();
            let open = folders::last_open(app);
            if open.is_empty() {
                new_window(app, None)?;
            }
            for folder in &open {
                new_window(app, Some(folder))?;
            }
            updates::watch(app);
            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("booba failed to start")
        .run(|app, event| {
            if let RunEvent::Opened { urls } = event {
                for path in urls.iter().filter_map(|url| url.to_file_path().ok()) {
                    if let Err(e) = show_folder(app, None, &path) {
                        eprintln!("booba: {e}");
                    }
                }
            }
        });
}
