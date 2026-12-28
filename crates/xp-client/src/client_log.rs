//! Credential-free rolling file logger with stderr fallback for OpenWrt/CLI runs.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

/// Default per-file log cap before rotating `<path>` to `<path>.1` (2 MiB).
pub const DEFAULT_MAX_LOG_BYTES: u64 = 2 * 1024 * 1024;

struct LogSink {
    path: PathBuf,
    backup_path: PathBuf,
    max_bytes: u64,
    size: u64,
    file: File,
}

static LOGGER: OnceLock<Mutex<Option<LogSink>>> = OnceLock::new();

fn sink_cell() -> &'static Mutex<Option<LogSink>> {
    LOGGER.get_or_init(|| Mutex::new(None))
}

fn open_append(path: &Path) -> io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let file = opts.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
    Ok(file)
}

fn ensure_parent_dir(path: &Path) -> io::Result<()> {
    let Some(parent) = path.parent() else {
        return Ok(());
    };
    if parent.as_os_str().is_empty() {
        return Ok(());
    }
    fs::create_dir_all(parent)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(parent, fs::Permissions::from_mode(0o700));
    }
    Ok(())
}

impl LogSink {
    fn open(path: PathBuf, max_bytes: u64) -> io::Result<Self> {
        ensure_parent_dir(&path)?;
        let file = open_append(&path)?;
        let size = file.metadata().map(|m| m.len()).unwrap_or(0);
        let mut backup = path.as_os_str().to_os_string();
        backup.push(".1");
        Ok(Self {
            path,
            backup_path: PathBuf::from(backup),
            max_bytes: max_bytes.max(1024),
            size,
            file,
        })
    }

    fn rotate(&mut self) -> io::Result<()> {
        let _ = fs::remove_file(&self.backup_path);
        fs::rename(&self.path, &self.backup_path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&self.backup_path, fs::Permissions::from_mode(0o600));
        }
        self.file = open_append(&self.path)?;
        self.size = 0;
        Ok(())
    }

    fn write_line(&mut self, line: &str) -> io::Result<()> {
        let bytes = line.as_bytes();
        if self.size > 0 && self.size.saturating_add(bytes.len() as u64) > self.max_bytes {
            let _ = self.rotate();
        }
        self.file.write_all(bytes)?;
        let _ = self.file.flush();
        self.size = self.size.saturating_add(bytes.len() as u64);
        Ok(())
    }
}

/// Installs or replaces the process-wide rolling log file sink (`0700` dir, `0600` files).
pub fn init_log_file(path: PathBuf, max_bytes: u64) -> io::Result<()> {
    let sink = LogSink::open(path, max_bytes)?;
    *sink_cell().lock().expect("client_log lock") = Some(sink);
    Ok(())
}

/// Logs an informational runtime event.
pub fn info(msg: impl AsRef<str>) {
    emit("INFO", msg.as_ref());
}

/// Logs a warning runtime event.
pub fn warn(msg: impl AsRef<str>) {
    emit("WARN", msg.as_ref());
}

fn sanitize_single_line(raw: &str) -> String {
    raw.chars()
        .map(|ch| match ch {
            '\r' | '\n' | '\t' => ' ',
            c if c.is_control() => ' ',
            c => c,
        })
        .collect()
}

/// Converts Unix epoch seconds into `(year, month, day)` using Hinnant's civil algorithm.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let year = if m <= 2 { y + 1 } else { y };
    (year, m, d)
}

fn format_utc_now() -> String {
    let dur = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let total_secs = dur.as_secs() as i64;
    let millis = dur.subsec_millis();
    let days = total_secs.div_euclid(86_400);
    let sod = total_secs.rem_euclid(86_400) as u32;
    let hour = sod / 3_600;
    let minute = (sod % 3_600) / 60;
    let second = sod % 60;
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{millis:03}Z")
}

fn emit(level: &str, msg: &str) {
    let clean = sanitize_single_line(msg);
    let line = format!("{} [{level}] {clean}\n", format_utc_now());
    let mut guard = sink_cell().lock().expect("client_log lock");
    if let Some(sink) = guard.as_mut() {
        let _ = sink.write_line(&line);
    } else {
        eprintln!("xp-client: [{level}] {clean}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn scratch_dir(tag: &str) -> PathBuf {
        static NEXT: AtomicUsize = AtomicUsize::new(1);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("xp-client-log-{tag}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn civil_date_matches_known_epochs() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(20_815), (2026, 12, 28));
    }

    #[test]
    fn sanitizes_control_characters_into_single_line() {
        assert_eq!(sanitize_single_line("a\nb\rc\td\x07e"), "a b c d e");
    }

    #[test]
    fn creates_private_log_and_rotates_to_single_backup() {
        let dir = scratch_dir("rotate");
        let path = dir.join("nested").join("xp-client.log");
        let mut sink = LogSink::open(path.clone(), 1024).expect("open sink");
        let big = format!("{}\n", "x".repeat(600));
        sink.write_line(&big).expect("write 1");
        sink.write_line(&big).expect("write 2");
        assert!(
            sink.backup_path.exists(),
            "backup file must exist after rotate"
        );
        let cur = fs::read_to_string(&path).expect("read current");
        let bak = fs::read_to_string(&sink.backup_path).expect("read backup");
        assert_eq!(cur.len(), 601);
        assert_eq!(bak.len(), 601);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let cur_mode = fs::metadata(&path).expect("cur meta").permissions().mode() & 0o777;
            let bak_mode = fs::metadata(&sink.backup_path)
                .expect("bak meta")
                .permissions()
                .mode()
                & 0o777;
            let dir_mode = fs::metadata(path.parent().unwrap())
                .expect("dir meta")
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(cur_mode, 0o600);
            assert_eq!(bak_mode, 0o600);
            assert_eq!(dir_mode, 0o700);
        }
        let _ = fs::remove_dir_all(&dir);
    }
}
