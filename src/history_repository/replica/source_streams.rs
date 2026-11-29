//! One authoritative list of durable source streams.
//!
//! A stream that carries history is a `(schema, stream)` pair from `KNOWN_SCHEMAS`, plus the
//! `tombstone` stream, which is a stream name rather than a schema: a tombstone record keeps the
//! schema of the record it deletes. Backfill streams carry a separate handoff contract and are
//! derived from these names, never equal to them.
use super::runtime::{KNOWN_SCHEMAS, source_stream_for_schema};

/// Whether `stream` is a durable live source stream that may become terminal through a collector
/// quarantine and may be abandoned through an explicit operator reset.
///
/// This is the single definition shared by receiver-side quarantine recording and the
/// `history-stream-reset` endpoint; the two used to keep separate copies that could drift.
pub(crate) fn is_resettable_source_stream(stream: &str) -> bool {
    if stream.is_empty() || stream.contains("-backfill-") {
        return false;
    }
    if stream == "tombstone" {
        return true;
    }
    KNOWN_SCHEMAS
        .iter()
        .filter_map(|(schema, _)| source_stream_for_schema(schema))
        .any(|candidate| candidate == stream)
}
