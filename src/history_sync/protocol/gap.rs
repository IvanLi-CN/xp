use super::*;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CursorGap {
    pub(super) requested: Cursor,
    pub(super) earliest_available: Cursor,
}
impl CursorGap {
    pub(crate) fn requested(&self) -> &Cursor {
        &self.requested
    }

    pub(crate) fn earliest_available(&self) -> &Cursor {
        &self.earliest_available
    }
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum CursorAvailability {
    Available,
    Expired(CursorGap),
}
pub(crate) fn cursor_availability(
    requested: Cursor,
    earliest_available: Cursor,
) -> Result<CursorAvailability, ProtocolError> {
    if requested.stream_key() != earliest_available.stream_key() {
        return Err(ProtocolError::CursorIdentityMismatch);
    }
    if requested.source_epoch < earliest_available.source_epoch
        || (requested.source_epoch == earliest_available.source_epoch
            && requested.sequence < earliest_available.sequence)
    {
        Ok(CursorAvailability::Expired(CursorGap {
            requested,
            earliest_available,
        }))
    } else {
        Ok(CursorAvailability::Available)
    }
}
