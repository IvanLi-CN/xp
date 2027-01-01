use std::fs;
use std::io;
use std::path::Path;

use super::{Result, io_error};

pub(super) struct MigrationLock {
    _file: fs::File,
}

impl MigrationLock {
    pub(super) fn try_acquire(data_dir: &Path) -> Result<Option<Self>> {
        use std::os::fd::AsRawFd;
        let path = data_dir.join("local_state.sqlite3.migration.lock");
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
        let lock_busy = matches!(error.raw_os_error(), Some(code)
            if code == libc::EWOULDBLOCK || code == libc::EAGAIN);
        if lock_busy {
            Ok(None)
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
