use super::Capability;

impl Capability {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Supported => "supported",
            Self::Partial => "partial",
            Self::Unsupported => "unsupported",
        }
    }

    pub(super) fn worst(self, other: Self) -> Self {
        self.max(other)
    }
}
