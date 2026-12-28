//! The viewer carries the version of the DiskDB it is released with. Its
//! three version numbers (`src-tauri/Cargo.toml`, `src-tauri/tauri.conf.json`
//! and `package.json`) must be the same, and the same as the server's in the
//! `Cargo.toml` of the repository root.

use std::path::Path;

/// The `version` of the `[package]` table of a `Cargo.toml`.
fn package_version(manifest: &str) -> Option<String> {
    let mut in_package = false;
    for line in manifest.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_package = line == "[package]";
        } else if in_package {
            if let Some((name, value)) = line.split_once('=') {
                if name.trim() == "version" {
                    return Some(value.trim().trim_matches('"').to_string());
                }
            }
        }
    }
    None
}

fn json_version(path: &Path) -> String {
    let text = std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let json: serde_json::Value = serde_json::from_str(&text).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    json["version"].as_str().unwrap_or_else(|| panic!("{}: no version", path.display())).to_string()
}

#[test]
fn the_viewer_has_one_version() {
    let here = Path::new(env!("CARGO_MANIFEST_DIR"));
    let ours = env!("CARGO_PKG_VERSION");
    assert_eq!(json_version(&here.join("tauri.conf.json")), ours, "src-tauri/tauri.conf.json");
    assert_eq!(json_version(&here.join("../package.json")), ours, "package.json");
}

#[test]
fn the_version_is_that_of_the_server_crate() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../Cargo.toml");
    let Ok(manifest) = std::fs::read_to_string(&root) else {
        // Built from a copy of this directory alone.
        eprintln!("SKIPPED: no {}", root.display());
        return;
    };
    let server = package_version(&manifest).expect("a [package] version in the root Cargo.toml");
    assert_eq!(
        env!("CARGO_PKG_VERSION"),
        server,
        "viewer/src-tauri/Cargo.toml and the root Cargo.toml must carry the same version"
    );
}
