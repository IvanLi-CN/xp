# Cluster History Repository (superseded)

Status: superseded by [ADR 0062](../../adr/0062-remove-history-repository.md) on 2027-01-01.

The cluster-wide History Repository was removed as a one-way breaking change. XP no longer has
repository roles, membership, replica databases, delivery outboxes, sync/backfill/repair
protocols, history streams, or repository API/CLI/Web surfaces. Local history buffers and local
history windows now live with their owning topics:

- `resource-monitoring/SPEC.md`
- `uptime-monitoring/SPEC.md`
- `tcp-connection-history/SPEC.md`
- `metrics-publication/SPEC.md`

The previous long-term repository contract is intentionally not retained here; see ADR 0062 for
the decision, cleanup procedure, and consequences.
