//! The two things a migration needs from the operating system that the
//! standard library does not offer: the advisory lock RocksDB takes on a
//! database's `LOCK` file, and the free space of a filesystem.
//!
//! RocksDB marks a database as in use with a POSIX record lock (`fcntl`
//! `F_SETLK`) on `<database>/LOCK`. A read-only open does not take it, so a
//! migration takes the same lock itself: that fails while a server has the
//! database open, and while the migration holds it no server can start on
//! the database. On Linux this goes through the `libc` crate, which is a
//! dependency there already. On macOS, where it is not, the one function
//! and one structure are declared here. On any other platform there is no
//! lock, and the caller is told so.
//!
//! A POSIX record lock belongs to the process, not to the file handle. Two
//! consequences: a migration cannot notice that its *own* process has the
//! database open, and dropping the lock taken here would also drop a lock
//! the same process holds through RocksDB. A process must therefore close
//! a database before it migrates it.

use std::fs::{File, OpenOptions};
use std::io;
use std::path::Path;

/// Holds the lock on a database's `LOCK` file until dropped.
#[derive(Debug)]
pub struct DatabaseLock {
    // Closing the file releases the lock.
    _file: Option<File>,
}

/// The result of trying to lock a database.
#[derive(Debug)]
pub enum LockOutcome {
    /// The lock is held.
    Locked(DatabaseLock),
    /// Another process holds the lock: the database is in use.
    InUse,
    /// This platform has no lock this code can take, or the directory has
    /// no `LOCK` file and none can be created. The reason is for the user.
    Unavailable(DatabaseLock, String),
}

/// Take the lock a running server holds on the database at `path`.
pub fn lock_database(path: &Path) -> io::Result<LockOutcome> {
    let lock_path = path.join("LOCK");
    // A write lock needs a handle opened for writing. In a directory that
    // cannot be written to, a read lock still conflicts with a server's
    // write lock, and still keeps a server from taking one.
    let (file, exclusive) = match OpenOptions::new().read(true).write(true).create(true).truncate(false).open(&lock_path) {
        Ok(file) => (file, true),
        Err(error) if error.kind() == io::ErrorKind::PermissionDenied || error.raw_os_error() == Some(30) => {
            match File::open(&lock_path) {
                Ok(file) => (file, false),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    return Ok(LockOutcome::Unavailable(
                        DatabaseLock { _file: None },
                        "the database directory has no LOCK file and is not writable".to_string(),
                    ));
                }
                Err(error) => return Err(error),
            }
        }
        Err(error) => return Err(error),
    };
    match imp::try_lock(&file, exclusive) {
        Ok(Some(true)) => Ok(LockOutcome::Locked(DatabaseLock { _file: Some(file) })),
        Ok(Some(false)) => Ok(LockOutcome::InUse),
        Ok(None) => Ok(LockOutcome::Unavailable(
            DatabaseLock { _file: Some(file) },
            "this platform has no database lock that the migration can take".to_string(),
        )),
        Err(error) => Err(error),
    }
}

/// Bytes available to this user on the filesystem holding `path`, if the
/// platform can say.
pub fn available_bytes(path: &Path) -> Option<u64> {
    imp::available_bytes(path)
}

#[cfg(target_os = "linux")]
mod imp {
    use std::fs::File;
    use std::io;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::io::AsRawFd;
    use std::path::Path;

    /// `Some(true)` locked, `Some(false)` held by another process.
    pub fn try_lock(file: &File, exclusive: bool) -> io::Result<Option<bool>> {
        // SAFETY: `flock` is plain data for which all-zero is a valid value,
        // and `fcntl(F_SETLK)` only reads it. The descriptor is open.
        let result = unsafe {
            let mut lock: libc::flock = std::mem::zeroed();
            lock.l_type = (if exclusive { libc::F_WRLCK } else { libc::F_RDLCK }) as _;
            lock.l_whence = libc::SEEK_SET as _;
            libc::fcntl(file.as_raw_fd(), libc::F_SETLK, &lock as *const libc::flock)
        };
        if result == 0 {
            return Ok(Some(true));
        }
        let error = io::Error::last_os_error();
        match error.raw_os_error() {
            Some(code) if code == libc::EACCES || code == libc::EAGAIN => Ok(Some(false)),
            _ => Err(error),
        }
    }

    pub fn available_bytes(path: &Path) -> Option<u64> {
        let path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
        // SAFETY: `statvfs` is plain data, the path is NUL-terminated, and
        // the call only writes into the structure it is given.
        unsafe {
            let mut stat: libc::statvfs = std::mem::zeroed();
            if libc::statvfs(path.as_ptr(), &mut stat) != 0 {
                return None;
            }
            Some((stat.f_bavail as u64).saturating_mul(stat.f_frsize as u64))
        }
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use std::fs::File;
    use std::io;
    use std::os::unix::io::AsRawFd;
    use std::path::Path;

    /// `struct flock` of macOS (`<sys/fcntl.h>`), the same on Intel and
    /// Apple silicon.
    #[repr(C)]
    struct Flock {
        l_start: i64,
        l_len: i64,
        l_pid: i32,
        l_type: i16,
        l_whence: i16,
    }

    const F_SETLK: i32 = 8;
    const F_RDLCK: i16 = 1;
    const F_WRLCK: i16 = 3;
    const SEEK_SET: i16 = 0;
    const EAGAIN: i32 = 35;
    const EACCES: i32 = 13;

    extern "C" {
        fn fcntl(fd: i32, cmd: i32, ...) -> i32;
    }

    /// `Some(true)` locked, `Some(false)` held by another process.
    pub fn try_lock(file: &File, exclusive: bool) -> io::Result<Option<bool>> {
        let lock = Flock { l_start: 0, l_len: 0, l_pid: 0, l_type: if exclusive { F_WRLCK } else { F_RDLCK }, l_whence: SEEK_SET };
        // SAFETY: the structure has the layout the system call expects,
        // `F_SETLK` only reads it, and the descriptor is open.
        let result = unsafe { fcntl(file.as_raw_fd(), F_SETLK, &lock as *const Flock) };
        if result == 0 {
            return Ok(Some(true));
        }
        let error = io::Error::last_os_error();
        match error.raw_os_error() {
            Some(EAGAIN) | Some(EACCES) => Ok(Some(false)),
            _ => Err(error),
        }
    }

    /// Not available without a system-interface dependency on this
    /// platform; the space check is skipped.
    pub fn available_bytes(_path: &Path) -> Option<u64> {
        None
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
mod imp {
    use std::fs::File;
    use std::io;
    use std::path::Path;

    pub fn try_lock(_file: &File, _exclusive: bool) -> io::Result<Option<bool>> {
        Ok(None)
    }

    pub fn available_bytes(_path: &Path) -> Option<u64> {
        None
    }
}
