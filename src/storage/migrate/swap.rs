//! Where a migration builds its destination, how the destination replaces
//! the source, and what a directory left by an interrupted migration means.
//!
//! For a database at `<path>`:
//!
//! - `<path>.migrating` is the destination while it is built and verified.
//!   While it is being built it holds a file named
//!   [`SENTINEL`]; a directory with that file (or an empty one) is
//!   unfinished and worthless, and may be removed.
//! - When the destination is complete and verified, the sentinel is
//!   removed. Then `<path>` is renamed to
//!   `<path>.pre-migration-v<format>-<unix seconds>` and `<path>.migrating`
//!   to `<path>`, with the parent directory synced after each rename.
//!
//! A rename within one directory is atomic, so at every instant the names
//! say which step was reached. The server refuses to start while
//! `<path>.migrating` exists ([`unfinished_migration`]).

use crate::error::{DiskDBError, Result};
use crate::storage::format::{FormatMarker, FORMAT_MARKER_KEY};
use rocksdb::{Options, DB};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// The file that marks `<path>.migrating` as unfinished.
pub const SENTINEL: &str = "MIGRATION_IN_PROGRESS";

/// The marker a destination carries while it is built: no binary opens it.
pub fn in_progress_marker(target_format: u32) -> FormatMarker {
    FormatMarker { format_version: target_format, min_reader_version: u32::MAX }
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    // Rebuilding from components drops any trailing separator.
    let normalized: PathBuf = path.components().collect();
    let mut name: OsString = normalized.into_os_string();
    name.push(suffix);
    PathBuf::from(name)
}

/// `<path>.migrating`.
pub fn migrating_path(path: &Path) -> PathBuf {
    with_suffix(path, ".migrating")
}

/// The directory that holds `path`.
pub fn parent_of(path: &Path) -> PathBuf {
    let normalized: PathBuf = path.components().collect();
    match normalized.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
        _ => PathBuf::from("."),
    }
}

/// A name that does not exist yet for the source database to be kept
/// under: `<path>.pre-migration-v<format>-<unix seconds>`.
pub fn backup_path(path: &Path, source_format: u32) -> PathBuf {
    let seconds = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let base = format!(".pre-migration-v{}-{}", source_format, seconds);
    let mut candidate = with_suffix(path, &base);
    let mut attempt = 1;
    while candidate.symlink_metadata().is_ok() {
        candidate = with_suffix(path, &format!("{}-{}", base, attempt));
        attempt += 1;
    }
    candidate
}

/// Every `<path>.pre-migration-*` directory, oldest name first.
pub fn backups_of(path: &Path) -> Vec<PathBuf> {
    let prefix = with_suffix(path, ".pre-migration-");
    let Some(prefix_name) = prefix.file_name().map(|name| name.to_string_lossy().into_owned()) else {
        return Vec::new();
    };
    let mut found: Vec<PathBuf> = match std::fs::read_dir(parent_of(path)) {
        Ok(entries) => entries
            .filter_map(|entry| entry.ok())
            .filter(|entry| entry.file_name().to_string_lossy().starts_with(&prefix_name))
            .map(|entry| entry.path())
            .collect(),
        Err(_) => Vec::new(),
    };
    found.sort();
    found
}

/// Make the directory entries of `dir` durable.
pub fn sync_dir(dir: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        std::fs::File::open(dir)?.sync_all()?;
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
    }
    Ok(())
}

/// Rename `from` to `to`, both in `parent`, and make the rename durable.
pub fn rename_durably(from: &Path, to: &Path, parent: &Path) -> Result<()> {
    std::fs::rename(from, to).map_err(|error| {
        DiskDBError::Database(format!("Cannot rename {} to {}: {}", from.display(), to.display(), error))
    })?;
    sync_dir(parent)
}

/// Total size of the files under `dir`.
pub fn dir_size(dir: &Path) -> u64 {
    let mut total = 0;
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            match entry.metadata() {
                Ok(metadata) if metadata.is_dir() => total += dir_size(&entry.path()),
                Ok(metadata) => total += metadata.len(),
                Err(_) => {}
            }
        }
    }
    total
}

/// What lies at `<path>.migrating`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Leftover {
    /// Nothing.
    Absent,
    /// The destination of a migration that did not finish building it:
    /// worthless, and safe to remove.
    Incomplete,
    /// A complete, verified destination that was not swapped in (or was
    /// only half swapped in).
    Complete(FormatMarker),
    /// Something this code did not make. It is never touched.
    Unrecognised(String),
}

/// Read the storage format marker of the database at `path` without
/// changing anything.
pub fn read_marker(path: &Path) -> Result<Option<FormatMarker>> {
    let db = DB::open_for_read_only(&Options::default(), path, false)?;
    let marker = match db.get_pinned(FORMAT_MARKER_KEY)? {
        Some(bytes) => Some(FormatMarker::decode(&bytes)?),
        None => None,
    };
    Ok(marker)
}

/// Classify `<path>.migrating`. Nothing is changed.
pub fn inspect(migrating: &Path) -> Leftover {
    let metadata = match migrating.symlink_metadata() {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Leftover::Absent,
        Err(error) => return Leftover::Unrecognised(format!("it cannot be examined: {}", error)),
    };
    if !metadata.is_dir() {
        return Leftover::Unrecognised("it is not a directory".to_string());
    }
    if migrating.join(SENTINEL).symlink_metadata().is_ok() {
        return Leftover::Incomplete;
    }
    match std::fs::read_dir(migrating) {
        Ok(mut entries) => {
            if entries.next().is_none() {
                return Leftover::Incomplete;
            }
        }
        Err(error) => return Leftover::Unrecognised(format!("it cannot be read: {}", error)),
    }
    if !migrating.join("CURRENT").is_file() {
        return Leftover::Unrecognised("it holds files that are not a migration's".to_string());
    }
    match read_marker(migrating) {
        Ok(Some(marker)) if marker == FormatMarker::for_new_database(1) || marker == FormatMarker::for_new_database(2) => {
            Leftover::Complete(marker)
        }
        Ok(Some(marker)) => Leftover::Unrecognised(format!("it is a database marked {}, which no finished migration leaves", marker)),
        Ok(None) => Leftover::Unrecognised("it is a database without a storage format marker".to_string()),
        Err(error) => Leftover::Unrecognised(format!("it does not open as a database: {}", error)),
    }
}

/// If a migration of the database at `path` was left unfinished, the
/// message to give instead of opening the database; `None` otherwise.
///
/// The server calls this before it opens (and so before it could create)
/// the database: between the two renames that end a migration, `path`
/// does not exist, and opening it would create an empty database there.
pub fn unfinished_migration(path: &Path) -> Option<String> {
    let migrating = migrating_path(path);
    if migrating.symlink_metadata().is_err() {
        return None;
    }
    let state = match (inspect(&migrating), path.exists()) {
        (Leftover::Incomplete, true) => "A migration was interrupted before its new copy was complete. The database itself is unchanged.".to_string(),
        (Leftover::Incomplete, false) => "A migration left an incomplete copy, and the database directory itself is missing.".to_string(),
        (Leftover::Complete(marker), true) => format!(
            "A migration finished building a copy in {} but did not put it in place. The database itself is unchanged.",
            marker
        ),
        (Leftover::Complete(marker), false) => format!(
            "A migration was interrupted while putting its new copy ({}) in place: the old database has been moved aside and the new one is not yet at its path.",
            marker
        ),
        (Leftover::Unrecognised(why), _) => format!("It is not something a migration left ({}).", why),
        (Leftover::Absent, _) => return None,
    };
    Some(format!(
        "{} exists, so the database at {} is not opened. {} Run `diskdb migrate --resume --path {}` to finish or clean up, then start the server again.",
        migrating.display(),
        path.display(),
        state,
        path.display()
    ))
}
