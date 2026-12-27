use super::*;

impl PersistedInboundIpUsage {
    pub fn clear_node(&mut self, node_id: &str) -> bool {
        let mut changed = false;
        let before = self.memberships.len();
        self.memberships
            .retain(|_, membership| membership.node_id != node_id);
        changed |= self.memberships.len() != before;
        changed |= self.sampled_minutes_by_node.remove(node_id).is_some();
        if changed {
            let mut sampled = zero_bitmap();
            for record in self
                .memberships
                .values()
                .flat_map(|membership| membership.ips.values())
            {
                for index in 0..MINUTES_WINDOW {
                    if get_bit(&record.bitmap, index) {
                        set_bit(&mut sampled, index, true);
                    }
                }
            }
            for bitmap in self.sampled_minutes_by_node.values() {
                if bitmap.len() == BITMAP_BYTES {
                    for index in 0..MINUTES_WINDOW {
                        if get_bit(bitmap, index) {
                            set_bit(&mut sampled, index, true);
                        }
                    }
                }
            }
            self.sampled_minutes = sampled;
        }
        changed
    }
}
