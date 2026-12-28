//! Test-only support, compiled with `--features selftest` and never part of
//! a normal build.
//!
//! When `DISKDB_VIEWER_SELFTEST_SCRIPT` names a JavaScript file, the file is
//! run in the window once the page has loaded. The script drives the real
//! user interface and can call three extra commands: save a picture of the
//! web view, write a text file, and quit. This is how the application is
//! checked end to end where the screen cannot be captured.

use tauri::Runtime;

pub fn install<R: Runtime>(builder: tauri::Builder<R>) -> tauri::Builder<R> {
    builder.on_page_load(|webview, payload| {
        if payload.event() != tauri::webview::PageLoadEvent::Finished {
            return;
        }
        if let Ok(path) = std::env::var("DISKDB_VIEWER_SELFTEST_SCRIPT") {
            match std::fs::read_to_string(&path) {
                Ok(script) => {
                    let _ = webview.eval(&script);
                }
                Err(e) => eprintln!("selftest: cannot read {path}: {e}"),
            }
        }
    })
}

#[tauri::command]
pub async fn selftest_snapshot(window: tauri::WebviewWindow, path: String) -> Result<(), String> {
    let _ = std::fs::remove_file(&path);
    #[cfg(target_os = "macos")]
    {
        let target = path.clone();
        window
            .with_webview(move |wv| unsafe { macos::snapshot(wv.inner(), target) })
            .map_err(|e| e.to_string())?;
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = &window;
        return Err("snapshots are implemented on macOS only".into());
    }
    for _ in 0..100 {
        if std::path::Path::new(&path).exists() {
            return Ok(());
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    Err("the snapshot was not written".into())
}

#[tauri::command]
pub fn selftest_write(path: String, text: String) -> Result<(), String> {
    std::fs::write(&path, text).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn selftest_exit(app: tauri::AppHandle) {
    app.exit(0);
}

#[cfg(target_os = "macos")]
mod macos {
    use block2::RcBlock;
    use objc2::runtime::AnyObject;
    use objc2::{class, msg_send};
    use std::ffi::c_void;

    /// Asks the WKWebView for a picture of itself and writes it as PNG.
    ///
    /// # Safety
    /// `webview` must be a live WKWebView and this must run on the main
    /// thread.
    pub unsafe fn snapshot(webview: *mut c_void, path: String) {
        let webview = webview as *mut AnyObject;
        let done = RcBlock::new(move |image: *mut AnyObject, _error: *mut AnyObject| {
            if image.is_null() {
                eprintln!("selftest: no image for {path}");
                return;
            }
            let tiff: *mut AnyObject = msg_send![image, TIFFRepresentation];
            let rep: *mut AnyObject = msg_send![class!(NSBitmapImageRep), imageRepWithData: tiff];
            let props: *mut AnyObject = msg_send![class!(NSDictionary), dictionary];
            // 4 is NSBitmapImageFileTypePNG.
            let png: *mut AnyObject = msg_send![rep, representationUsingType: 4usize, properties: props];
            if png.is_null() {
                eprintln!("selftest: cannot encode {path}");
                return;
            }
            let bytes: *const c_void = msg_send![png, bytes];
            let len: usize = msg_send![png, length];
            let data = std::slice::from_raw_parts(bytes as *const u8, len);
            if let Err(e) = std::fs::write(&path, data) {
                eprintln!("selftest: cannot write {path}: {e}");
            }
        });
        let none: *mut AnyObject = std::ptr::null_mut();
        let _: () = msg_send![webview, takeSnapshotWithConfiguration: none, completionHandler: &*done];
    }
}
