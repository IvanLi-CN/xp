//! O(1) EIH identity-hash lookup table.

use std::collections::HashMap;

use super::{EIH_LEN, ServerConfig, ServerUser};

/// Precomputed EIH identity hash index for a listener's authorized users.
///
/// Build it once per listener and pass it to the indexed accept/decode entry
/// points so one connection never hashes the whole user list.
pub struct UserIndex {
    by_hash: HashMap<[u8; EIH_LEN], usize>,
}

impl UserIndex {
    pub fn build(cfg: &ServerConfig) -> Self {
        let mut by_hash = HashMap::with_capacity(cfg.users.len());
        for (index, user) in cfg.users.iter().enumerate() {
            let hash = blake3::hash(&user.psk);
            let mut identity = [0u8; EIH_LEN];
            identity.copy_from_slice(&hash.as_bytes()[..EIH_LEN]);
            by_hash.insert(identity, index);
        }
        Self { by_hash }
    }

    pub(crate) fn lookup<'a>(
        &self,
        cfg: &'a ServerConfig,
        hash: &[u8; EIH_LEN],
    ) -> Option<&'a ServerUser> {
        self.by_hash
            .get(hash)
            .and_then(|index| cfg.users.get(*index))
    }
}

impl ServerConfig {
    pub fn user_index(&self) -> UserIndex {
        UserIndex::build(self)
    }
}
