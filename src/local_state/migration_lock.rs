use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use super::{Result, io_error};

pub(super) const LOCK_FILE: &str = "local_state.sqlite3.migration.lock";

pub(super) fn lock_path(data_dir: &Path) -> PathBuf {
    data_dir.join(LOCK_FILE)
}

fn lock_busy(error: &io::Error) -> bool {
    matches!(error.raw_os_error(), Some(code)
        if code == libc::EWOULDBLOCK || code == libc::EAGAIN)
}

pub(super) struct MigrationLock {
    _file: fs::File,
}

impl MigrationLock {
    pub(super) fn try_acquire(data_dir: &Path) -> Result<Option<Self>> {
        use std::os::fd::AsRawFd;
        let path = lock_path(data_dir);
        let file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(path)
            .map_err(io_error)?;
        let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if result == 0 {
            return Ok(Some(Self { _file: file }));
        }
        let error = io::Error::last_os_error();
        if lock_busy(&error) {
            Ok(None)
        } else {
            Err(io_error(error))
        }
    }

    pub(super) fn is_held(data_dir: &Path) -> Result<bool> {
        use std::os::fd::AsRawFd;
        let file = match fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(lock_path(data_dir))
        {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(io_error(error)),
        };
        let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if result == 0 {
            unsafe {
                libc::flock(file.as_raw_fd(), libc::LOCK_UN);
            }
            return Ok(false);
        }
        let error = io::Error::last_os_error();
        if lock_busy(&error) {
            Ok(true)
        } else {
            Err(io_error(error))
        }
    }

    pub(super) fn acquire(data_dir: &Path) -> Result<Self> {
        loop {
            if let Some(lock) = Self::try_acquire(data_dir)? {
                return Ok(lock);
            }
            std::thread::sleep(std::time::Duration::from_millis(25));
        }
    }
}
