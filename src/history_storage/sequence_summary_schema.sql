CREATE TABLE IF NOT EXISTS repository_history_sequence_summary_blocks (
    source_node_id TEXT NOT NULL,
    source_epoch INTEGER NOT NULL,
    stream TEXT NOT NULL,
    block_index INTEGER NOT NULL,
    first_sequence INTEGER NOT NULL,
    last_sequence INTEGER NOT NULL,
    record_count INTEGER NOT NULL,
    digest BLOB NOT NULL,
    dirty INTEGER NOT NULL DEFAULT 1,
    dirty_at INTEGER NOT NULL DEFAULT 0,
    append_only INTEGER NOT NULL DEFAULT 0,
    digest_version INTEGER NOT NULL DEFAULT 2,
    PRIMARY KEY (source_node_id, source_epoch, stream, block_index)
);
CREATE INDEX IF NOT EXISTS repository_history_sequence_summary_blocks_dirty
    ON repository_history_sequence_summary_blocks (dirty, source_node_id, source_epoch, stream, block_index);
