//! The client carries the version of the DiskDB it is released with: the
//! `version` of this crate and of the server crate in the parent directory
//! must be the same.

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

#[test]
fn the_version_is_that_of_the_server_crate() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../Cargo.toml");
    let Ok(manifest) = std::fs::read_to_string(&root) else {
        // Built from a copy of this directory alone.
        eprintln!("SKIPPED: no {}", root.display());
        return;
    };
    let server = package_version(&manifest).expect("a [package] version in ../Cargo.toml");
    assert_eq!(
        env!("CARGO_PKG_VERSION"),
        server,
        "cli/Cargo.toml and the root Cargo.toml must carry the same version"
    );
}

#[test]
fn the_binary_reports_that_version() {
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_diskdb-cli"))
        .arg("--version")
        .output()
        .expect("run diskdb-cli");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout).trim(),
        format!("diskdb-cli {}", env!("CARGO_PKG_VERSION"))
    );
}
