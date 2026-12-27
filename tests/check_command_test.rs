//! `diskdb check` on a database with a damaged table file: the problem is
//! printed on standard output and the exit status is 3, in both formats.

use diskdb::config::SyncMode;
use diskdb::data_types::DataType;
use diskdb::storage::rocksdb_storage::{RocksDBStorage, StorageOptions};
use diskdb::storage::Storage;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use tempfile::TempDir;

fn check(path: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_diskdb"))
        .arg("check")
        .arg("--path")
        .arg(path)
        .env_remove("DISKDB_PATH")
        .env_remove("RUST_LOG")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap()
        .wait_with_output()
        .unwrap()
}

/// A stopped database of `format` whose data is in table files.
async fn build(path: &Path, format: u32) {
    let options = StorageOptions { new_database_format: format, sync_mode: SyncMode::No, ..StorageOptions::default() };
    let storage = RocksDBStorage::with_options(path, &options).unwrap();
    // Values that do not compress away, so that the file has many blocks.
    let mut state = 0x9e37_79b9_7f4a_7c15u64;
    for i in 0..4000 {
        let mut value = String::new();
        for _ in 0..12 {
            state = state.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            value.push_str(&format!("{:016x}", state));
        }
        storage.set(&format!("key{:05}", i), DataType::String(value)).await.unwrap();
    }
    storage.set("list", DataType::List((0..500).map(|n| format!("item{}", n)).collect())).await.unwrap();
    storage.flush().await.unwrap();
}

fn table_files(path: &Path) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = std::fs::read_dir(path)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|file| file.extension().is_some_and(|extension| extension == "sst"))
        .collect();
    files.sort();
    files
}

#[tokio::test]
async fn check_reports_a_damaged_table_file_with_status_3_in_both_formats() {
    for format in [1u32, 2] {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("db");
        build(&path, format).await;

        let sound = check(&path);
        assert_eq!(sound.status.code(), Some(0), "format {}: {:?}", format, sound);
        assert!(sound.stdout.is_empty(), "format {}: {:?}", format, sound);

        // Overwrite a stretch in the middle of the largest table file: a
        // data block that no longer matches its checksum.
        let file = table_files(&path)
            .into_iter()
            .max_by_key(|file| std::fs::metadata(file).unwrap().len())
            .expect("a table file");
        let mut bytes = std::fs::read(&file).unwrap();
        assert!(bytes.len() > 100_000, "format {}: the table file has {} bytes", format, bytes.len());
        let middle = bytes.len() / 2;
        for byte in &mut bytes[middle..middle + 64] {
            *byte ^= 0x5a;
        }
        std::fs::write(&file, &bytes).unwrap();

        let damaged = check(&path);
        let stdout = String::from_utf8_lossy(&damaged.stdout);
        let stderr = String::from_utf8_lossy(&damaged.stderr);
        assert_eq!(damaged.status.code(), Some(3), "format {}: stdout {:?} stderr {:?}", format, stdout, stderr);
        assert!(stdout.contains("Corruption"), "format {}: the problem belongs on standard output: {:?}", format, stdout);
        assert!(stderr.contains("problem(s) found"), "format {}: {:?}", format, stderr);
        assert!(!stderr.contains("check failed"), "format {}: {:?}", format, stderr);
        // The check changed nothing.
        assert_eq!(std::fs::read(&file).unwrap(), bytes);
    }
}

/// Damage where RocksDB reads when it opens a table file (the end, where
/// the footer and the index are): the database cannot be opened at all,
/// which is still a finding, not a failure of the check.
#[tokio::test]
async fn check_reports_a_table_file_that_cannot_be_opened_with_status_3_in_both_formats() {
    for format in [1u32, 2] {
        let dir = TempDir::new().unwrap();
        let path = dir.path().join("db");
        build(&path, format).await;
        for file in table_files(&path) {
            let mut bytes = std::fs::read(&file).unwrap();
            let end = bytes.len();
            for byte in &mut bytes[end - 400..end - 60] {
                *byte ^= 0x5a;
            }
            std::fs::write(&file, &bytes).unwrap();
        }
        let damaged = check(&path);
        let stdout = String::from_utf8_lossy(&damaged.stdout);
        let stderr = String::from_utf8_lossy(&damaged.stderr);
        assert_eq!(damaged.status.code(), Some(3), "format {}: stdout {:?} stderr {:?}", format, stdout, stderr);
        assert!(stdout.contains("Corruption"), "format {}: {:?}", format, stdout);
        assert!(stderr.contains("problem(s) found"), "format {}: {:?}", format, stderr);

        // A directory that is no database is still an error, not a finding.
        let missing = check(&dir.path().join("nothing-here"));
        assert_eq!(missing.status.code(), Some(1), "format {}: {:?}", format, missing);
        assert!(missing.stdout.is_empty(), "format {}: {:?}", format, missing);
    }
}
