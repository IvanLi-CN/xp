# Retired Control-Plane Proxy Contract

This topic is retired. The local control-plane proxy, its configuration, static Xray listener,
runtime status, clients, compatibility behavior, and tests have been removed.

Reality Mesh and the peer public HTTPS origin remain supported peer-direct paths for control-plane
callers. Local history fan-out uses signed Mesh/internal paths; History Repository synchronization
was removed by ADR 0062.

## Related ADRs

None

## References

- `../reality-fallback-control-plane-mesh/SPEC.md`
- `../../adr/0062-remove-history-repository.md`
