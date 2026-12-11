# Implement Hysteria2 natively inside xp-proxy

XP serves Hysteria2 on host-managed native nodes as an inbound listener and exposes an explicit fixed-target TCP outbound client. Xray-core has no Hysteria2 inbound or outbound, so the protocol lives in `xp-proxy`; it uses `quinn + h3 + rustls`, quinn's built-in BBR, a custom Brutal controller, and native control protocol v4.

## Considered options

- Ship the official Go `hysteria` binary as a sidecar and let `xp-proxy` manage it: rejected because it breaks the single-binary native data plane, adds a second release-asset matrix and a Go runtime to the 64 MiB node budget, and splits per-membership accounting across two processes.
- Depend on a community Rust crate: rejected because none is complete. `shoes` provides a server with TCP and UDP support but no server-side Salamander or Brutal; `rsteria2` is client-only and the tested client fixture covers TCP only; the `hysteria2` crate has no UDP and its declared upstream is gone.
- Implement the QUIC stack ourselves: rejected; QUIC/TLS/H3 is not the differentiator and a hand-rolled stack would repeat the TLS-record-layer risk already carried by REALITY.
- Keep control protocol v3 and add an optional listener field: rejected because `ListenerSnapshot` is an internally tagged serde enum. An old v3 proxy fails to deserialize an unknown `protocol` tag, so the failure is not declarative and cannot be skipped safely. v4 keeps the existing equality gate honest.
- Use a root helper or a node-level redirect range for port hopping: rejected because the helper adds a privileged trigger surface and a node-level range cannot express per-endpoint ranges. `xp-proxy` instead binds every UDP port in the endpoint range directly, up to 128 ports, without `CAP_NET_ADMIN`, nftables, or a host redirect.
- Implement BBR from scratch: rejected after confirming `quinn-proto 0.11.15` exports `congestion::Bbr`/`BbrConfig`. Only Brutal needs a custom `Controller`.

## Consequences

- `CONTROL_PROTOCOL_VERSION` is 4. `xp` and `xp-proxy` are replaced and rolled back as a same-version pair; a rollback below v4 requires removing Hysteria2 endpoints and automatic assignments, then preparing Raft state, because older `xp` builds cannot deserialize the new `EndpointKind`.
- Port hopping requires no additional service capability: `xp-proxy` directly binds each UDP port in the configured range.
- Certificates are shared through `/var/lib/xp-hysteria2-tls/<endpoint_id>/` with `2750 xp:xp-proxy` directories and `0640 xp:xp-proxy` files; `xp` writes and `xp-proxy` reads. A self-signed certificate is issued on the owning node from its local key; only the certificate and pin travel back, so private keys never enter endpoint metadata, snapshots, status, or subscriptions.
- Relay targets reject loopback, link-local, multicast, unspecified, CGNAT and reserved addresses by default; private targets require the node-local `XP_HY2_ALLOWED_PRIVATE_CIDRS` allowlist. Loopback is allowed only for a loopback-bound listener or the authenticated self-test.
- Hysteria2 endpoints are native-only. Creation requires every voter to advertise `admin.endpoint-hysteria2` and the owning node to advertise `ingress.hysteria2-v1`. `xp-ops runtime switch --to xray` and an Xray-targeted `xp-ops deploy` refuse while the local node's persisted desired endpoint state contains Hysteria2. Runtime selection stays node-local and never enters Raft.
- The outbound surface provides a fixed target and local TCP listener; it has no SOCKS5 or UDP egress.
- Snapshot activation uses the shared stop-all/start-all lifecycle: all old listeners stop before candidate listeners bind and self-test. Existing QUIC connections are dropped on every snapshot activation. If candidate activation fails, `xp-proxy` stops it and attempts to rebuild the previous snapshot; if that recovery fails, the proxy stops rather than claiming readiness.
- Rust `h3` has no equivalent of quic-go's `StreamHijacker`. The data plane needs a stream dispatcher that peeks the first frame type and routes `0x401` to the TCP relay while replaying the prefix into the H3 driver. This adapter is part of the protocol layer, not a fork of `h3`.
- Mesh over Hysteria2 is deliberately deferred. It would need a dedicated node credential, a loopback-only target policy, and a routing preference contract; none of that belongs in the protocol landing.
