//! Saved connections, kept as one JSON file in the application's
//! configuration directory. The stored type has no password field, so a
//! password cannot end up on disk by accident.

use crate::client::Endpoint;
use crate::error::{ErrorKind, Result, ViewerError};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

const FILE_NAME: &str = "connections.json";
const MAX_CONNECTIONS: usize = 200;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedConnection {
    /// Empty when the connection has not been saved yet.
    #[serde(default)]
    pub id: String,
    pub name: String,
    #[serde(flatten)]
    pub endpoint: Endpoint,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct FileFormat {
    version: u32,
    connections: Vec<SavedConnection>,
}

fn io_error(what: &str, path: &Path, e: std::io::Error) -> ViewerError {
    ViewerError::new(ErrorKind::Io, format!("Cannot {what} {}: {e}", path.display()))
}

fn file(dir: &Path) -> PathBuf {
    dir.join(FILE_NAME)
}

fn new_id() -> String {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    format!("c{:x}{:x}", nanos, COUNTER.fetch_add(1, Ordering::Relaxed))
}

/// The saved connections, or an empty list when nothing was saved yet. A
/// file that cannot be parsed is reported, not overwritten.
pub fn load(dir: &Path) -> Result<Vec<SavedConnection>> {
    let path = file(dir);
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(io_error("read", &path, e)),
    };
    let parsed: FileFormat = serde_json::from_str(&text).map_err(|e| {
        ViewerError::new(ErrorKind::Io, format!("{} is not valid: {e}", path.display()))
    })?;
    Ok(parsed.connections)
}

fn write(dir: &Path, connections: Vec<SavedConnection>) -> Result<()> {
    std::fs::create_dir_all(dir).map_err(|e| io_error("create", dir, e))?;
    let path = file(dir);
    let tmp = dir.join(format!("{FILE_NAME}.tmp"));
    let body = serde_json::to_vec_pretty(&FileFormat { version: 1, connections })
        .map_err(|e| ViewerError::new(ErrorKind::Io, e.to_string()))?;
    std::fs::write(&tmp, body).map_err(|e| io_error("write", &tmp, e))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
    }
    std::fs::rename(&tmp, &path).map_err(|e| io_error("replace", &path, e))
}

/// Adds a connection, or replaces the one with the same id. Returns the
/// stored entry.
pub fn save(dir: &Path, mut conn: SavedConnection) -> Result<SavedConnection> {
    conn.name = conn.name.trim().to_string();
    if conn.name.is_empty() {
        conn.name = conn.endpoint.describe();
    }
    if conn.name.chars().count() > 80 {
        return Err(ViewerError::invalid("The name is longer than 80 characters."));
    }
    conn.endpoint.validate()?;
    let mut all = load(dir)?;
    match all.iter_mut().find(|c| !conn.id.is_empty() && c.id == conn.id) {
        Some(existing) => *existing = conn.clone(),
        None => {
            if all.len() >= MAX_CONNECTIONS {
                return Err(ViewerError::invalid("Too many saved connections."));
            }
            conn.id = new_id();
            all.push(conn.clone());
        }
    }
    write(dir, all)?;
    Ok(conn)
}

pub fn delete(dir: &Path, id: &str) -> Result<()> {
    let mut all = load(dir)?;
    all.retain(|c| c.id != id);
    write(dir, all)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("diskdb-viewer-store-{tag}-{}", new_id()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn sample(name: &str) -> SavedConnection {
        SavedConnection {
            id: String::new(),
            name: name.to_string(),
            endpoint: Endpoint { host: "127.0.0.1".into(), port: 6380, socket: None, tls: false, ca_file: None },
        }
    }

    #[test]
    fn save_load_update_delete() {
        let dir = temp_dir("crud");
        assert!(load(&dir).unwrap().is_empty());
        let a = save(&dir, sample("local")).unwrap();
        let b = save(&dir, sample("  ")).unwrap();
        assert!(!a.id.is_empty() && a.id != b.id);
        assert_eq!(b.name, "127.0.0.1:6380");
        let mut a2 = a.clone();
        a2.name = "renamed".into();
        a2.endpoint.tls = true;
        save(&dir, a2.clone()).unwrap();
        let all = load(&dir).unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(all[0], a2);
        delete(&dir, &a.id).unwrap();
        assert_eq!(load(&dir).unwrap(), vec![b]);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_password_sent_by_the_ui_is_never_written() {
        let dir = temp_dir("pw");
        // Even if the web view adds a password to the object, the stored
        // type has nowhere to keep it.
        let from_ui: SavedConnection = serde_json::from_str(
            r#"{"id":"","name":"x","host":"h","port":1,"tls":false,"password":"s3cret-value"}"#,
        )
        .unwrap();
        save(&dir, from_ui).unwrap();
        let text = std::fs::read_to_string(file(&dir)).unwrap();
        assert!(!text.contains("s3cret-value"));
        assert!(!text.contains("password"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn invalid_entries_and_files_are_reported() {
        let dir = temp_dir("bad");
        let mut c = sample("x");
        c.endpoint.host.clear();
        assert_eq!(save(&dir, c).unwrap_err().kind, ErrorKind::Invalid);
        std::fs::write(file(&dir), "{not json").unwrap();
        assert_eq!(load(&dir).unwrap_err().kind, ErrorKind::Io);
        // The broken file is left alone.
        assert!(save(&dir, sample("y")).is_err());
        assert_eq!(std::fs::read_to_string(file(&dir)).unwrap(), "{not json");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
