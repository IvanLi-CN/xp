-- Recreated on every startup so an upgraded binary replaces predecessor trigger bodies.
DROP TRIGGER IF EXISTS repository_history_sequence_summary_insert;
DROP TRIGGER IF EXISTS repository_history_sequence_summary_update;
DROP TRIGGER IF EXISTS repository_history_sequence_summary_delete;
CREATE TRIGGER repository_history_sequence_summary_insert
AFTER INSERT ON repository_history_records WHEN NEW.is_tombstone = 0
BEGIN
    INSERT INTO repository_history_sequence_summary_blocks
      (source_node_id, source_epoch, stream, block_index, first_sequence, last_sequence,
       record_count, digest, dirty, dirty_at, append_only)
    VALUES (NEW.source_node_id, NEW.source_epoch, NEW.stream, NEW.sequence / 4096,
            NEW.sequence, NEW.sequence, 0, zeroblob(32), 1, unixepoch(), 0)
    ON CONFLICT(source_node_id, source_epoch, stream, block_index) DO UPDATE SET
      dirty = 1,
      append_only = CASE
          WHEN dirty = 0 THEN CASE
              WHEN digest_version = 3
               AND length(digest) = 33
               AND NEW.sequence > last_sequence
              THEN 1
              ELSE 0
          END
          WHEN append_only = 1
           AND digest_version = 3
           AND length(digest) = 33
           AND NEW.sequence > last_sequence
          THEN 1
          ELSE 0
      END,
      dirty_at = CASE WHEN dirty = 0 THEN unixepoch() ELSE dirty_at END
    WHERE dirty = 0 OR append_only = 0 OR NEW.sequence <= last_sequence;
END;
CREATE TRIGGER repository_history_sequence_summary_update
AFTER UPDATE OF source_node_id, source_epoch, stream, sequence, is_tombstone, subject_node_id,
    observer_node_id, schema_id, schema_version, record_key, observed_start, observed_end,
    received_at, aggregate_complete, aggregate_start, aggregate_end, payload
    ON repository_history_records
BEGIN
    UPDATE repository_history_sequence_summary_blocks
       SET dirty = 1,
           append_only = 0,
           dirty_at = CASE WHEN dirty = 0 THEN unixepoch() ELSE dirty_at END
     WHERE source_node_id = OLD.source_node_id AND source_epoch = OLD.source_epoch
       AND stream = OLD.stream AND block_index = OLD.sequence / 4096;
    INSERT INTO repository_history_sequence_summary_blocks
      (source_node_id, source_epoch, stream, block_index, first_sequence, last_sequence,
       record_count, digest, dirty, dirty_at, append_only)
    SELECT NEW.source_node_id, NEW.source_epoch, NEW.stream, NEW.sequence / 4096,
           NEW.sequence, NEW.sequence, 0, zeroblob(32), 1, unixepoch(), 0
     WHERE NEW.is_tombstone = 0
    ON CONFLICT(source_node_id, source_epoch, stream, block_index) DO UPDATE SET
      dirty = 1,
      append_only = CASE
          WHEN dirty = 0 THEN CASE
              WHEN digest_version = 3
               AND length(digest) = 33
               AND NEW.sequence > last_sequence
              THEN 1
              ELSE 0
          END
          WHEN append_only = 1
           AND digest_version = 3
           AND length(digest) = 33
           AND NEW.sequence > last_sequence
          THEN 1
          ELSE 0
      END,
      dirty_at = CASE WHEN dirty = 0 THEN unixepoch() ELSE dirty_at END;
END;
CREATE TRIGGER repository_history_sequence_summary_delete
AFTER DELETE ON repository_history_records WHEN OLD.is_tombstone = 0
BEGIN
    UPDATE repository_history_sequence_summary_blocks
       SET dirty = 1,
           append_only = 0,
           dirty_at = CASE WHEN dirty = 0 THEN unixepoch() ELSE dirty_at END
     WHERE source_node_id = OLD.source_node_id AND source_epoch = OLD.source_epoch
       AND stream = OLD.stream AND block_index = OLD.sequence / 4096;
END;
