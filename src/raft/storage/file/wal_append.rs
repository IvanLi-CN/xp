use super::*;

pub(super) const WAL_FORMAT_PREFIX: &str = "xp-wal-v2";
pub(super) const WAL_COMPACT_BYTES: u64 = 4 * 1024 * 1024;

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub(super) enum WalRecord {
    Append {
        generation: u64,
        entries: Vec<openraft::impls::Entry<TypeConfig>>,
    },
    Truncate {
        generation: u64,
        index: u64,
    },
    Purge {
        generation: u64,
        log_id: LogId<NodeId>,
    },
}

pub(super) async fn load_wal(
    paths: &StorePaths,
    last_applied_index: Option<u64>,
) -> Result<PersistedWal, std::io::Error> {
    match read_wal_records(&paths.wal_json).await {
        Ok(Some((generation, records))) => {
            let base_path = paths.wal_base_path(generation);
            let mut wal = read_json::<PersistedWal>(&base_path)
                .await
                .map_err(|error| {
                    std::io::Error::other(format!(
                        "read raft wal base {}: {error}",
                        base_path.display()
                    ))
                })?
                .ok_or_else(|| std::io::Error::other("raft wal base is missing"))?;
            if wal.generation != generation {
                return Err(std::io::Error::other(
                    "raft wal base generation does not match its header",
                ));
            }
            for record in records {
                apply_wal_record(&mut wal, record)?;
            }
            Ok(wal)
        }
        Ok(None) => migrate_legacy_wal(paths, last_applied_index).await,
        Err(error) => {
            // A crash before the header rewrite leaves the legacy JSON object in log.json.
            if read_json::<serde_json::Value>(&paths.wal_json)
                .await
                .is_ok()
            {
                migrate_legacy_wal(paths, last_applied_index).await
            } else {
                Err(error)
            }
        }
    }
}

async fn migrate_legacy_wal(
    paths: &StorePaths,
    last_applied_index: Option<u64>,
) -> Result<PersistedWal, std::io::Error> {
    let mut legacy = if paths.wal_json.exists() {
        match read_wal_with_compat(&paths.wal_json, last_applied_index).await {
            Ok((wal, _rewritten)) => wal,
            Err(_error) if std::fs::metadata(&paths.wal_json)?.len() == 0 => PersistedWal::empty(),
            Err(error) => return Err(error),
        }
    } else {
        PersistedWal::empty()
    };
    legacy.generation = 1;
    write_wal_base(&paths.wal_base_path(1), &legacy).await?;
    write_wal_header(&paths.wal_json, legacy.generation).await?;
    Ok(legacy)
}

fn apply_wal_record(wal: &mut PersistedWal, record: WalRecord) -> Result<(), std::io::Error> {
    let generation = match &record {
        WalRecord::Append { generation, .. }
        | WalRecord::Truncate { generation, .. }
        | WalRecord::Purge { generation, .. } => *generation,
    };
    if generation != wal.generation {
        return Err(std::io::Error::other(format!(
            "raft wal record generation mismatch: record={generation} base={}",
            wal.generation
        )));
    }
    match record {
        WalRecord::Append { entries, .. } => wal.entries.extend(entries),
        WalRecord::Truncate { index, .. } => {
            wal.entries.retain(|entry| entry.log_id.index < index);
        }
        WalRecord::Purge { log_id, .. } => {
            wal.entries
                .retain(|entry| entry.log_id.index > log_id.index);
            wal.last_purged_log_id = Some(log_id);
        }
    }
    Ok(())
}

fn parse_wal_record(line: &[u8]) -> Result<WalRecord, std::io::Error> {
    let value: serde_json::Value = serde_json::from_slice(line).map_err(std::io::Error::other)?;
    let generation = value
        .get("generation")
        .and_then(serde_json::Value::as_u64)
        .ok_or_else(|| std::io::Error::other("raft wal record generation is missing"))?;
    match value.get("op").and_then(serde_json::Value::as_str) {
        Some("append") => {
            let entries = value
                .get("entries")
                .and_then(serde_json::Value::as_array)
                .ok_or_else(|| std::io::Error::other("raft wal append entries are missing"))?
                .iter()
                .cloned()
                .map(serde_json::from_value::<openraft::impls::Entry<TypeConfig>>)
                .collect::<Result<Vec<_>, _>>()
                .map_err(std::io::Error::other)?;
            Ok(WalRecord::Append {
                generation,
                entries,
            })
        }
        Some("truncate") => Ok(WalRecord::Truncate {
            generation,
            index: value
                .get("index")
                .and_then(serde_json::Value::as_u64)
                .ok_or_else(|| std::io::Error::other("raft wal truncate index is missing"))?,
        }),
        Some("purge") => Ok(WalRecord::Purge {
            generation,
            log_id: value
                .get("log_id")
                .cloned()
                .map(serde_json::from_value)
                .transpose()
                .map_err(std::io::Error::other)?
                .ok_or_else(|| std::io::Error::other("raft wal purge log id is missing"))?,
        }),
        _ => Err(std::io::Error::other(
            "raft wal record operation is unknown",
        )),
    }
}

async fn read_wal_records(path: &Path) -> Result<Option<(u64, Vec<WalRecord>)>, std::io::Error> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error),
        };
        if bytes.is_empty() {
            return Ok(None);
        }
        let Some(header_end) = bytes.iter().position(|byte| *byte == b'\n') else {
            return Err(std::io::Error::other("raft wal header is missing"));
        };
        let Some(header) = std::str::from_utf8(&bytes[..header_end]).ok() else {
            return Err(std::io::Error::other("raft wal header is not utf-8"));
        };
        let Some(generation) = header
            .strip_prefix(WAL_FORMAT_PREFIX)
            .and_then(|value| value.trim().parse::<u64>().ok())
        else {
            return Err(std::io::Error::other("raft wal header is missing"));
        };
        let complete_len = bytes
            .iter()
            .rposition(|byte| *byte == b'\n')
            .map_or(0, |position| position + 1);
        if complete_len < bytes.len() {
            let file = std::fs::OpenOptions::new().write(true).open(&path)?;
            file.set_len(complete_len as u64)?;
            file.sync_all()?;
        }
        let mut records = Vec::new();
        for line in bytes[header_end + 1..complete_len]
            .split(|byte| *byte == b'\n')
            .filter(|line| !line.is_empty())
        {
            records.push(parse_wal_record(line)?);
        }
        Ok(Some((generation, records)))
    })
    .await
    .expect("spawn_blocking read_wal_records")
}

pub(super) async fn append_wal_record(
    path: &Path,
    record: &WalRecord,
) -> Result<(), std::io::Error> {
    let path = path.to_path_buf();
    let mut line = serde_json::to_vec(record).map_err(std::io::Error::other)?;
    line.push(b'\n');
    tokio::task::spawn_blocking(move || {
        use std::io::Write as _;
        let mut file = std::fs::OpenOptions::new().append(true).open(&path)?;
        file.write_all(&line)?;
        file.sync_all()?;
        Ok::<(), std::io::Error>(())
    })
    .await
    .expect("spawn_blocking append_wal_record")
}

pub(super) async fn write_wal_base(path: &Path, wal: &PersistedWal) -> Result<(), std::io::Error> {
    let path = path.to_path_buf();
    let bytes = serde_json::to_vec_pretty(wal).map_err(std::io::Error::other)?;
    write_wal_bytes(path, bytes).await
}

pub(super) async fn write_wal_header(path: &Path, generation: u64) -> Result<(), std::io::Error> {
    let path = path.to_path_buf();
    let bytes = format!("{WAL_FORMAT_PREFIX} {generation}\n").into_bytes();
    write_wal_bytes(path, bytes).await
}

async fn write_wal_bytes(path: PathBuf, bytes: Vec<u8>) -> Result<(), std::io::Error> {
    tokio::task::spawn_blocking(move || {
        use std::io::Write as _;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let tmp = path.with_extension("tmp");
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(true)
            .write(true)
            .open(&tmp)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        drop(file);
        std::fs::rename(tmp, path)?;
        Ok::<(), std::io::Error>(())
    })
    .await
    .expect("spawn_blocking write_wal_bytes")
}

pub(super) fn extract_entry_log_index(entry: &serde_json::Value) -> Option<u64> {
    entry
        .pointer("/log_id/index")
        .and_then(|value| value.as_u64())
        .or_else(|| {
            entry
                .get("log_id")
                .and_then(|log_id| log_id.get("index"))
                .and_then(|value| value.as_u64())
        })
}

pub(super) fn extract_entry_command_type(entry: &serde_json::Value) -> Option<String> {
    fn find_type(value: &serde_json::Value) -> Option<String> {
        match value {
            serde_json::Value::Object(map) => {
                if let Some(serde_json::Value::String(cmd_type)) = map.get("type") {
                    return Some(cmd_type.clone());
                }
                for child in map.values() {
                    if let Some(cmd_type) = find_type(child) {
                        return Some(cmd_type);
                    }
                }
                None
            }
            serde_json::Value::Array(items) => {
                for child in items {
                    if let Some(cmd_type) = find_type(child) {
                        return Some(cmd_type);
                    }
                }
                None
            }
            _ => None,
        }
    }

    entry.get("payload").and_then(find_type)
}

pub(super) fn is_retired_grant_group_command(cmd_type: &str) -> bool {
    matches!(
        cmd_type,
        "create_grant_group" | "replace_grant_group" | "delete_grant_group"
    )
}

pub(super) fn rewrite_entry_payload_to_blank(
    entry: &mut serde_json::Value,
) -> Result<(), std::io::Error> {
    let blank_payload =
        serde_json::to_value(EntryPayload::<TypeConfig>::Blank).map_err(std::io::Error::other)?;
    let Some(entry_obj) = entry.as_object_mut() else {
        return Err(std::io::Error::other("wal entry is not an object"));
    };
    entry_obj.insert("payload".to_string(), blank_payload);
    Ok(())
}
