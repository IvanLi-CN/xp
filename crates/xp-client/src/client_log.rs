//! Credential-free rolling file logger with bounded rotation, redaction, and throttling.

use std::collections::HashMap;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Default per-file log cap before rotating `<path>` to `<path>.1` (2 MiB).
pub const DEFAULT_MAX_LOG_BYTES: u64 = 2 * 1024 * 1024;

/// Default rotated backup count (`xp-client.log` + `.1`..`.3` = 8 MiB total ceiling).
pub const DEFAULT_MAX_LOG_BACKUPS: usize = 3;

const MAX_LOG_LINE_BYTES: usize = 4_096;
const MAX_THROTTLE_KEYS: usize = 256;

struct LogSink {
    path: PathBuf,
    max_bytes: u64,
    max_backups: usize,
    size: u64,
    file: Option<File>,
    identity: Option<FileIdentity>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileIdentity {
    dev: u64,
    ino: u64,
}

struct ThrottleEntry {
    last_emit: Instant,
    suppressed: u64,
}

#[derive(Default)]
struct ThrottleTracker {
    entries: HashMap<String, ThrottleEntry>,
}

impl ThrottleTracker {
    fn check_at(&mut self, key: &str, now: Instant, window: Duration) -> Option<u64> {
        if let Some(entry) = self.entries.get_mut(key) {
            if now.saturating_duration_since(entry.last_emit) < window {
                entry.suppressed = entry.suppressed.saturating_add(1);
                return None;
            }
            let suppressed = entry.suppressed;
            entry.last_emit = now;
            entry.suppressed = 0;
            return Some(suppressed);
        }
        if self.entries.len() >= MAX_THROTTLE_KEYS
            && let Some(oldest) = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.last_emit)
                .map(|(k, _)| k.clone())
        {
            self.entries.remove(&oldest);
        }
        self.entries.insert(
            key.to_owned(),
            ThrottleEntry {
                last_emit: now,
                suppressed: 0,
            },
        );
        Some(0)
    }
}

static LOGGER: OnceLock<Mutex<Option<LogSink>>> = OnceLock::new();
static THROTTLER: OnceLock<Mutex<ThrottleTracker>> = OnceLock::new();

fn sink_cell() -> &'static Mutex<Option<LogSink>> {
    LOGGER.get_or_init(|| Mutex::new(None))
}

/// Clears the process-wide sink after a test that installed one.
#[cfg(test)]
pub(crate) fn clear_log_file_for_tests() {
    if let Some(cell) = LOGGER.get() {
        *cell.lock().expect("client_log lock") = None;
    }
}

fn throttle_cell() -> &'static Mutex<ThrottleTracker> {
    THROTTLER.get_or_init(|| Mutex::new(ThrottleTracker::default()))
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

fn open_truncate(path: &Path) -> io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.create(true).write(true).truncate(true);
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

fn prune_stale_backups(path: &Path, max_backups: usize) {
    let (Some(parent), Some(base_name)) =
        (path.parent(), path.file_name().and_then(|n| n.to_str()))
    else {
        return;
    };
    let dir = if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    };
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    let prefix = format!("{base_name}.");
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        let Some(suffix) = name_str.strip_prefix(&prefix) else {
            continue;
        };
        if !suffix.is_empty()
            && suffix.bytes().all(|b| b.is_ascii_digit())
            && let Ok(index) = suffix.parse::<usize>()
            && index > max_backups
        {
            let _ = fs::remove_file(entry.path());
        }
    }
}

impl LogSink {
    #[cfg(test)]
    fn open(path: PathBuf, max_bytes: u64) -> io::Result<Self> {
        Self::open_with_backups(path, max_bytes, DEFAULT_MAX_LOG_BACKUPS)
    }

    fn open_with_backups(path: PathBuf, max_bytes: u64, max_backups: usize) -> io::Result<Self> {
        ensure_parent_dir(&path)?;
        prune_stale_backups(&path, max_backups);
        let file = open_append(&path)?;
        let size = file.metadata().map(|m| m.len()).unwrap_or(0);
        let identity = path_identity(&path);
        Ok(Self {
            path,
            max_bytes: max_bytes.max(1024),
            max_backups,
            size,
            file: Some(file),
            identity,
        })
    }

    fn backup_path(&self, index: usize) -> PathBuf {
        let mut raw = self.path.as_os_str().to_os_string();
        raw.push(format!(".{index}"));
        PathBuf::from(raw)
    }

    fn rotate(&mut self) -> io::Result<()> {
        if self.max_backups == 0 {
            self.file = Some(open_truncate(&self.path)?);
            self.identity = path_identity(&self.path);
            self.size = 0;
            return Ok(());
        }
        let oldest = self.backup_path(self.max_backups);
        let _ = fs::remove_file(&oldest);
        for index in (1..self.max_backups).rev() {
            let src = self.backup_path(index);
            if src.exists() {
                let dst = self.backup_path(index + 1);
                fs::rename(&src, &dst)?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = fs::set_permissions(&dst, fs::Permissions::from_mode(0o600));
                }
            }
        }
        let first = self.backup_path(1);
        fs::rename(&self.path, &first)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&first, fs::Permissions::from_mode(0o600));
        }
        // The old handle is unlinked after a successful rename; drop it before reopening so
        // a failed reopen can never write through the unlinked file.
        self.file = None;
        self.identity = None;
        let file = open_append(&self.path)?;
        self.identity = path_identity(&self.path);
        self.file = Some(file);
        self.size = 0;
        Ok(())
    }

    fn reopen(&mut self) -> io::Result<()> {
        ensure_parent_dir(&self.path)?;
        let file = open_append(&self.path)?;
        self.size = file.metadata().map(|meta| meta.len()).unwrap_or(0);
        self.identity = path_identity(&self.path);
        self.file = Some(file);
        Ok(())
    }

    fn ensure_open(&mut self) -> io::Result<()> {
        let current = path_identity(&self.path);
        let valid = self.file.is_some() && current.is_some() && current == self.identity;
        if valid {
            return Ok(());
        }
        self.reopen()
    }

    fn write_line(&mut self, line: &str) -> io::Result<()> {
        let bytes = line.as_bytes();
        self.ensure_open()?;
        if self.size >= self.max_bytes
            || (self.size > 0 && self.size.saturating_add(bytes.len() as u64) > self.max_bytes)
        {
            self.rotate()?;
        }
        let file = self
            .file
            .as_mut()
            .ok_or_else(|| io::Error::other("log sink is not open"))?;
        file.write_all(bytes)?;
        let _ = file.flush();
        self.size = self.size.saturating_add(bytes.len() as u64);
        Ok(())
    }
}

fn path_identity(path: &Path) -> Option<FileIdentity> {
    let metadata = fs::metadata(path).ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some(FileIdentity {
            dev: metadata.dev(),
            ino: metadata.ino(),
        })
    }
    #[cfg(not(unix))]
    {
        let _ = metadata;
        Some(FileIdentity { dev: 0, ino: 0 })
    }
}

/// Installs or replaces the process-wide rolling log file sink (`0700` dir, `0600` files).
pub fn init_log_file(path: PathBuf, max_bytes: u64) -> io::Result<()> {
    init_log_file_with_backups(path, max_bytes, DEFAULT_MAX_LOG_BACKUPS)
}

/// Installs the rolling log sink with an explicit backup file count (`0` truncates in place).
pub fn init_log_file_with_backups(
    path: PathBuf,
    max_bytes: u64,
    max_backups: usize,
) -> io::Result<()> {
    let sink = LogSink::open_with_backups(path, max_bytes, max_backups)?;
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

/// Logs a warning at most once per `window` for `key`, reporting suppressed repeat counts.
pub fn warn_throttled(key: &str, window: Duration, msg: impl AsRef<str>) {
    let suppressed = {
        let mut guard = throttle_cell().lock().expect("client_log throttle lock");
        guard.check_at(key, Instant::now(), window)
    };
    let Some(suppressed) = suppressed else {
        return;
    };
    if suppressed == 0 {
        emit("WARN", msg.as_ref());
    } else {
        let annotated = format!(
            "{} (+{suppressed} suppressed in last {}s)",
            msg.as_ref(),
            window.as_secs()
        );
        emit("WARN", &annotated);
    }
}

fn is_token_delimiter(byte: u8) -> bool {
    byte.is_ascii_whitespace()
        || matches!(
            byte,
            b'/' | b'?' | b'#' | b'\'' | b'"' | b')' | b']' | b',' | b';'
        )
}

fn redact_marker(input: &str, marker: &str, case_insensitive: bool) -> String {
    let mut out = String::with_capacity(input.len());
    let marker_len = marker.len();
    let bytes = input.as_bytes();
    let mut cursor = 0usize;
    while cursor < bytes.len() {
        let rem = &input[cursor..];
        let matched = rem.len() >= marker_len
            && if case_insensitive {
                rem.as_bytes()[..marker_len].eq_ignore_ascii_case(marker.as_bytes())
            } else {
                rem.starts_with(marker)
            };
        if matched {
            out.push_str(&rem[..marker_len]);
            let mut end = cursor + marker_len;
            while end < bytes.len() && !is_token_delimiter(bytes[end]) {
                end += 1;
            }
            if end > cursor + marker_len {
                out.push_str("<redacted>");
            }
            cursor = end;
        } else {
            let ch = rem.chars().next().expect("non-empty remainder");
            out.push(ch);
            cursor += ch.len_utf8();
        }
    }
    out
}

fn clamp_utf8_bytes(input: &str, max_bytes: usize) -> String {
    if input.len() <= max_bytes {
        return input.to_owned();
    }
    const SUFFIX: &str = " ...[truncated]";
    let keep = max_bytes.saturating_sub(SUFFIX.len());
    let mut end = keep.min(input.len());
    while end > 0 && !input.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = String::with_capacity(end + SUFFIX.len());
    out.push_str(&input[..end]);
    out.push_str(SUFFIX);
    out
}

fn sanitize_single_line(raw: &str) -> String {
    let normalized: String = raw
        .chars()
        .map(|ch| match ch {
            '\r' | '\n' | '\t' => ' ',
            c if c.is_control() => ' ',
            c => c,
        })
        .collect();
    let redacted = redact_marker(&normalized, "/api/sub/", false);
    let redacted = redact_marker(&redacted, "/users/", false);
    let redacted = redact_marker(&redacted, "Bearer ", true);
    clamp_utf8_bytes(&redacted, MAX_LOG_LINE_BYTES)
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
    fn redacts_tokens_and_clamps_long_utf8_lines() {
        let raw = "fetch https://example.test/api/sub/secret-token-1?format=mihomo \
                   and https://example.test/users/u-secret-2/xp-client with bearer abc123.def";
        let clean = sanitize_single_line(raw);
        assert!(
            clean.contains("/api/sub/<redacted>?format=mihomo"),
            "{clean}"
        );
        assert!(clean.contains("/users/<redacted>/xp-client"), "{clean}");
        assert!(clean.contains("bearer <redacted>"), "{clean}");
        assert!(!clean.contains("secret-token-1"), "{clean}");
        assert!(!clean.contains("u-secret-2"), "{clean}");
        assert!(!clean.contains("abc123.def"), "{clean}");

        let long_utf8 = "节点".repeat(3_000);
        let clamped = sanitize_single_line(&long_utf8);
        assert!(clamped.len() <= MAX_LOG_LINE_BYTES);
        assert!(clamped.ends_with(" ...[truncated]"));
    }

    #[test]
    fn creates_private_log_and_rotates_to_single_backup() {
        let dir = scratch_dir("rotate");
        let path = dir.join("nested").join("xp-client.log");
        let mut sink = LogSink::open(path.clone(), 1024).expect("open sink");
        let big = format!("{}\n", "x".repeat(600));
        sink.write_line(&big).expect("write 1");
        sink.write_line(&big).expect("write 2");
        let bak1 = sink.backup_path(1);
        assert!(bak1.exists(), "backup file must exist after rotate");
        let cur = fs::read_to_string(&path).expect("read current");
        let bak = fs::read_to_string(&bak1).expect("read backup");
        assert_eq!(cur.len(), 601);
        assert_eq!(bak.len(), 601);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let cur_mode = fs::metadata(&path).expect("cur meta").permissions().mode() & 0o777;
            let bak_mode = fs::metadata(&bak1).expect("bak meta").permissions().mode() & 0o777;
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

    #[test]
    fn rebuilds_deleted_file_and_parent_directory() {
        let dir = scratch_dir("rebuild");
        let nested = dir.join("nested");
        let path = nested.join("xp-client.log");
        let mut sink = LogSink::open(path.clone(), 1024).expect("open sink");
        sink.write_line("first\n").expect("first write");
        fs::remove_file(&path).expect("unlink log");
        sink.write_line("second\n").expect("write after unlink");
        assert_eq!(fs::read_to_string(&path).unwrap(), "second\n");
        fs::remove_dir_all(&nested).expect("remove parent");
        sink.write_line("third\n").expect("write after dir delete");
        assert_eq!(fs::read_to_string(&path).unwrap(), "third\n");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let file_mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            let dir_mode = fs::metadata(&nested).unwrap().permissions().mode() & 0o777;
            assert_eq!(file_mode, 0o600);
            assert_eq!(dir_mode, 0o700);
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rebuilds_after_external_replacement() {
        let dir = scratch_dir("replace");
        fs::create_dir_all(&dir).expect("mkdir");
        let path = dir.join("xp-client.log");
        let mut sink = LogSink::open(path.clone(), 1024).expect("open sink");
        fs::remove_file(&path).expect("unlink");
        fs::write(&path, "external\n").expect("replace");
        sink.write_line("appended\n").expect("write");
        assert_eq!(fs::read_to_string(&path).unwrap(), "external\nappended\n");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rotation_rename_failure_does_not_write_unlinked_handle() {
        let dir = scratch_dir("rotate-fail");
        fs::create_dir_all(&dir).expect("mkdir");
        let path = dir.join("xp-client.log");
        let mut sink = LogSink::open_with_backups(path.clone(), 1024, 1).expect("open sink");
        let first = format!("{}\n", "a".repeat(600));
        sink.write_line(&first).expect("first write");
        fs::create_dir(sink.backup_path(1)).expect("block backup path");
        let second = format!("{}\n", "b".repeat(600));
        assert!(sink.write_line(&second).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), first);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rotates_multiple_backups_and_prunes_stale_generations() {
        let dir = scratch_dir("multi");
        fs::create_dir_all(&dir).expect("mkdir");
        let path = dir.join("xp-client.log");
        fs::write(dir.join("xp-client.log.4"), "stale").expect("write stale");
        let mut sink = LogSink::open_with_backups(path.clone(), 1024, 2).expect("open sink");
        assert!(
            !dir.join("xp-client.log.4").exists(),
            "stale backup above max_backups must be pruned on open"
        );
        for tag in ['a', 'b', 'c', 'd'] {
            sink.write_line(&format!("{}\n", tag.to_string().repeat(600)))
                .expect("write");
        }
        assert!(fs::read_to_string(&path).unwrap().starts_with('d'));
        assert!(
            fs::read_to_string(sink.backup_path(1))
                .unwrap()
                .starts_with('c')
        );
        assert!(
            fs::read_to_string(sink.backup_path(2))
                .unwrap()
                .starts_with('b')
        );
        assert!(!sink.backup_path(3).exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for p in [&path, &sink.backup_path(1), &sink.backup_path(2)] {
                let mode = fs::metadata(p).unwrap().permissions().mode() & 0o777;
                assert_eq!(mode, 0o600);
            }
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn zero_backups_truncates_active_file_in_place() {
        let dir = scratch_dir("zero");
        let path = dir.join("xp-client.log");
        let mut sink = LogSink::open_with_backups(path.clone(), 1024, 0).expect("open sink");
        sink.write_line(&format!("{}\n", "a".repeat(600)))
            .expect("write 1");
        sink.write_line(&format!("{}\n", "b".repeat(600)))
            .expect("write 2");
        assert!(fs::read_to_string(&path).unwrap().starts_with('b'));
        assert!(!sink.backup_path(1).exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn throttle_tracker_suppresses_repeats_and_caps_keys() {
        let mut tracker = ThrottleTracker::default();
        let t0 = Instant::now();
        let win = Duration::from_secs(10);
        assert_eq!(tracker.check_at("k", t0, win), Some(0));
        assert_eq!(
            tracker.check_at("k", t0 + Duration::from_secs(2), win),
            None
        );
        assert_eq!(
            tracker.check_at("k", t0 + Duration::from_secs(5), win),
            None
        );
        assert_eq!(
            tracker.check_at("k", t0 + Duration::from_secs(10), win),
            Some(2)
        );
        for i in 0..(MAX_THROTTLE_KEYS + 10) {
            tracker.check_at(
                &format!("key-{i}"),
                t0 + Duration::from_millis(i as u64),
                win,
            );
        }
        assert!(tracker.entries.len() <= MAX_THROTTLE_KEYS);
    }
}
