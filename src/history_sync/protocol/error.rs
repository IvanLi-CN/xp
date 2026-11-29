use super::StreamQuarantine;
use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ProtocolError {
    InvalidSegment(&'static str),
    SegmentRecordLimit { actual: usize },
    SegmentCanonicalLimit { actual: usize },
    SegmentDurationLimit,
    ResponseCanonicalLimit { actual: usize },
    WireLimit { actual: usize },
    CompressionFailed,
    CompressionExpansionLimit,
    InvalidWire,
    NonCanonicalWire,
    InvalidSignature,
    InvalidSigningKey,
    SourceIdentityMismatch,
    ClusterMismatch,
    UnknownSchemaBacklogFull,
    CursorIdentityMismatch,
    SequenceGap { expected: u64, actual: u64 },
    EpochGap { expected: u64, actual: u64 },
    HashChainMismatch,
    ForkDetected { quarantine: StreamQuarantine },
    Quarantined { quarantine: StreamQuarantine },
    PermanentGap,
    ResurrectionPrevented,
    CheckpointLimit,
    EncodingDecision,
}
impl fmt::Display for ProtocolError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "history sync protocol error: {self:?}")
    }
}
impl std::error::Error for ProtocolError {}

impl ProtocolError {
    pub(crate) fn stream_quarantine(&self) -> Option<&StreamQuarantine> {
        match self {
            Self::ForkDetected { quarantine } | Self::Quarantined { quarantine } => {
                Some(quarantine)
            }
            _ => None,
        }
    }
}
