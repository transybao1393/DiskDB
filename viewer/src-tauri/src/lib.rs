//! DiskDB Viewer back end.
//!
//! The web view never opens a socket. It calls the typed commands below,
//! and every server command they cause goes through
//! [`session::Session::exec`], which enforces the read-only policy in
//! [`policy`].

pub mod blob;
pub mod client;
pub mod error;
pub mod policy;
pub mod resp;
pub mod session;
#[cfg(feature = "selftest")]
mod selftest;
pub mod store;

use blob::Blob;
use client::{Endpoint, Timeouts};
use error::{ErrorKind, Result, ViewerError};
use session::{
    HashPage, InfoSection, KeyMeta, ListPage, ScanPage, Session, SetPage, SlowLog, Status, StreamEntry,
    StreamPage, StringValue, ZsetPage,
};
use std::path::PathBuf;
use store::SavedConnection;
use tauri::{Manager, State};
use tokio::sync::Mutex;

#[derive(Default)]
struct AppState {
    session: Mutex<Option<Session>>,
}

fn not_connected() -> ViewerError {
    ViewerError::new(ErrorKind::NotConnected, "Not connected to a server.")
}

/// Runs `$body` with `$s` bound to the open session.
macro_rules! with_session {
    ($state:expr, |$s:ident| $body:expr) => {{
        let mut guard = $state.session.lock().await;
        let $s = guard.as_mut().ok_or_else(not_connected)?;
        $body
    }};
}

fn config_dir(app: &tauri::AppHandle) -> Result<PathBuf> {
    app.path()
        .app_config_dir()
        .map_err(|e| ViewerError::new(ErrorKind::Io, format!("No configuration directory: {e}")))
}

// ---- saved connections ----------------------------------------------------

#[tauri::command]
fn connections_list(app: tauri::AppHandle) -> Result<Vec<SavedConnection>> {
    store::load(&config_dir(&app)?)
}

#[tauri::command]
fn connections_save(app: tauri::AppHandle, connection: SavedConnection) -> Result<SavedConnection> {
    store::save(&config_dir(&app)?, connection)
}

#[tauri::command]
fn connections_delete(app: tauri::AppHandle, id: String) -> Result<()> {
    store::delete(&config_dir(&app)?, &id)
}

/// Opens the system's file chooser for the CA or server certificate of a
/// TLS connection and returns the chosen path; `None` when the user cancels.
/// The file is not read here: its path goes into the form, and connecting
/// reads it. The web view cannot ask for any other kind of dialog.
#[tauri::command]
async fn choose_ca_file(app: tauri::AppHandle) -> Result<Option<String>> {
    use tauri_plugin_dialog::DialogExt;
    let (chosen, choice) = tokio::sync::oneshot::channel();
    app.dialog()
        .file()
        .set_title("CA or server certificate (PEM)")
        .add_filter("Certificates", &["pem", "crt", "cer", "cert"])
        .add_filter("All files", &["*"])
        .pick_file(move |file| {
            let _ = chosen.send(file);
        });
    let file = choice
        .await
        .map_err(|_| ViewerError::new(ErrorKind::Io, "The file chooser closed without an answer."))?;
    match file {
        None => Ok(None),
        Some(file) => file
            .into_path()
            .map(|path| Some(path.to_string_lossy().into_owned()))
            .map_err(|e| ViewerError::new(ErrorKind::Io, format!("That file cannot be used: {e}"))),
    }
}

// ---- connection -----------------------------------------------------------

/// Opens a connection, replacing any open one. The password is kept in
/// memory for reconnecting and is never written anywhere.
#[tauri::command]
async fn connect(state: State<'_, AppState>, endpoint: Endpoint, password: Option<String>) -> Result<Status> {
    let mut session = Session::connect(endpoint, password, Timeouts::default()).await?;
    let status = session.status().await?;
    *state.session.lock().await = Some(session);
    Ok(status)
}

#[tauri::command]
async fn disconnect(state: State<'_, AppState>) -> Result<()> {
    *state.session.lock().await = None;
    Ok(())
}

/// Turns editing on or off. Returns the new state.
#[tauri::command]
async fn set_editing(state: State<'_, AppState>, on: bool) -> Result<bool> {
    with_session!(state, |s| {
        s.set_editing(on);
        Ok(s.editing())
    })
}

#[tauri::command]
async fn status(state: State<'_, AppState>) -> Result<Status> {
    with_session!(state, |s| s.status().await)
}

#[tauri::command]
async fn server_info(state: State<'_, AppState>) -> Result<Vec<InfoSection>> {
    with_session!(state, |s| s.server_info().await)
}

#[tauri::command]
async fn slowlog(state: State<'_, AppState>, count: u32) -> Result<SlowLog> {
    with_session!(state, |s| s.slowlog(count).await)
}

// ---- keys -----------------------------------------------------------------

#[tauri::command]
async fn total_keys(state: State<'_, AppState>) -> Result<u64> {
    with_session!(state, |s| s.total_keys().await)
}

#[tauri::command]
async fn scan_page(
    state: State<'_, AppState>,
    cursor: String,
    pattern: Option<String>,
    type_filter: Option<String>,
    want: u32,
) -> Result<ScanPage> {
    with_session!(state, |s| s.scan_page(&cursor, pattern.as_deref(), type_filter.as_deref(), want).await)
}

#[tauri::command]
async fn key_meta(state: State<'_, AppState>, keys: Vec<Blob>) -> Result<Vec<KeyMeta>> {
    with_session!(state, |s| s.key_meta(&keys).await)
}

// ---- values ---------------------------------------------------------------

#[tauri::command]
async fn read_string(state: State<'_, AppState>, key: Blob, max_bytes: u32, force: bool) -> Result<StringValue> {
    with_session!(state, |s| s.read_string(&key, max_bytes, force).await)
}

#[tauri::command]
async fn read_json(state: State<'_, AppState>, key: Blob, max_bytes: u32) -> Result<StringValue> {
    with_session!(state, |s| s.read_json(&key, max_bytes).await)
}

#[tauri::command]
async fn read_hash(state: State<'_, AppState>, key: Blob, cursor: String, count: u32) -> Result<HashPage> {
    with_session!(state, |s| s.read_hash(&key, &cursor, count).await)
}

#[tauri::command]
async fn read_hash_field(state: State<'_, AppState>, key: Blob, field: Blob) -> Result<Blob> {
    with_session!(state, |s| s.read_hash_field(&key, &field).await)
}

#[tauri::command]
async fn read_list(state: State<'_, AppState>, key: Blob, start: u64, count: u32) -> Result<ListPage> {
    with_session!(state, |s| s.read_list(&key, start, count).await)
}

#[tauri::command]
async fn read_list_item(state: State<'_, AppState>, key: Blob, index: u64) -> Result<Blob> {
    with_session!(state, |s| s.read_list_item(&key, index).await)
}

#[tauri::command]
async fn read_set(state: State<'_, AppState>, key: Blob, cursor: String, count: u32) -> Result<SetPage> {
    with_session!(state, |s| s.read_set(&key, &cursor, count).await)
}

#[tauri::command]
async fn read_zset(
    state: State<'_, AppState>,
    key: Blob,
    offset: u64,
    count: u32,
    descending: bool,
) -> Result<ZsetPage> {
    with_session!(state, |s| s.read_zset(&key, offset, count, descending).await)
}

#[tauri::command]
async fn read_stream(
    state: State<'_, AppState>,
    key: Blob,
    edge: Option<String>,
    count: u32,
) -> Result<StreamPage> {
    with_session!(state, |s| s.read_stream(&key, edge.as_deref(), count).await)
}

#[tauri::command]
async fn read_stream_entry(state: State<'_, AppState>, key: Blob, id: String) -> Result<StreamEntry> {
    with_session!(state, |s| s.read_stream_entry(&key, &id).await)
}

// ---- edits (the session refuses these unless editing is on) -----------------

#[tauri::command]
async fn delete_key(state: State<'_, AppState>, key: Blob) -> Result<bool> {
    with_session!(state, |s| s.delete_key(&key).await)
}

#[tauri::command]
async fn set_expiry(state: State<'_, AppState>, key: Blob, seconds: u64) -> Result<()> {
    with_session!(state, |s| s.set_expiry(&key, seconds).await)
}

#[tauri::command]
async fn remove_expiry(state: State<'_, AppState>, key: Blob) -> Result<bool> {
    with_session!(state, |s| s.remove_expiry(&key).await)
}

#[tauri::command]
async fn set_string(state: State<'_, AppState>, key: Blob, value: Blob) -> Result<()> {
    with_session!(state, |s| s.set_string(&key, &value).await)
}

#[tauri::command]
async fn hash_set(state: State<'_, AppState>, key: Blob, field: Blob, value: Blob) -> Result<bool> {
    with_session!(state, |s| s.hash_set(&key, &field, &value).await)
}

#[tauri::command]
async fn hash_del(state: State<'_, AppState>, key: Blob, field: Blob) -> Result<bool> {
    with_session!(state, |s| s.hash_del(&key, &field).await)
}

/// On macOS the default menu binds Cmd+W to "Close Window", which would
/// close the whole application when the user means to close a tab. This
/// menu keeps the standard items (so copy and paste work) and turns Cmd+W
/// into "Close Tab", which is handed to the web view as a DOM event.
#[cfg(target_os = "macos")]
fn install_menu(app: &tauri::App) -> tauri::Result<()> {
    use tauri::menu::{MenuBuilder, MenuItemBuilder, SubmenuBuilder};
    let close_tab = MenuItemBuilder::with_id("close_tab", "Close Tab")
        .accelerator("CmdOrCtrl+W")
        .build(app)?;
    let app_menu = SubmenuBuilder::new(app, "DiskDB Viewer")
        .about(None)
        .separator()
        .hide()
        .hide_others()
        .show_all()
        .separator()
        .quit()
        .build()?;
    let edit = SubmenuBuilder::new(app, "Edit")
        .undo()
        .redo()
        .separator()
        .cut()
        .copy()
        .paste()
        .select_all()
        .build()?;
    let window = SubmenuBuilder::new(app, "Window")
        .minimize()
        .fullscreen()
        .separator()
        .item(&close_tab)
        .build()?;
    let menu = MenuBuilder::new(app).items(&[&app_menu, &edit, &window]).build()?;
    app.set_menu(menu)?;
    app.on_menu_event(|app, event| {
        if event.id().as_ref() == "close_tab" {
            if let Some(w) = app.get_webview_window("main") {
                // A fixed script with no data in it.
                let _ = w.eval("window.dispatchEvent(new Event('viewer:close-tab'))");
            }
        }
    });
    Ok(())
}

/// Every command the web view may call. The test-only build adds its own.
macro_rules! handlers {
    ($($extra:path),*) => {
        tauri::generate_handler![
            connections_list,
            connections_save,
            connections_delete,
            choose_ca_file,
            connect,
            disconnect,
            set_editing,
            status,
            server_info,
            slowlog,
            total_keys,
            scan_page,
            key_meta,
            read_string,
            read_json,
            read_hash,
            read_hash_field,
            read_list,
            read_list_item,
            read_set,
            read_zset,
            read_stream,
            read_stream_entry,
            delete_key,
            set_expiry,
            remove_expiry,
            set_string,
            hash_set,
            hash_del,
            $($extra),*
        ]
    };
}

pub fn run() {
    let builder = tauri::Builder::default();
    #[cfg(not(feature = "selftest"))]
    let builder = builder.invoke_handler(handlers!());
    #[cfg(feature = "selftest")]
    let builder = selftest::install(builder).invoke_handler(handlers!(
        selftest::selftest_snapshot,
        selftest::selftest_write,
        selftest::selftest_exit
    ));
    builder
        .plugin(tauri_plugin_dialog::init())
        .manage(AppState::default())
        .setup(|_app| {
            #[cfg(target_os = "macos")]
            install_menu(_app)?;
            Ok(())
        })
        .run(tauri::generate_context!())
        .expect("error while running DiskDB Viewer");
}
