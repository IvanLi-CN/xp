# Implement Hysteria2 natively inside xp-proxy

> Implementation note: the delivered port-hopping path binds every UDP port in the endpoint range
> (at most 128) instead of taking `CAP_NET_ADMIN` and installing an nftables redirect table. Brutal
> is a fixed-rate window approximation because quinn's pacer ignores controller pacing rates.

XP needs Hysteria2 as a first-class protocol on host-managed native nodes, both as an inbound
listener and as an explicit outbound client. Xray-core has no Hysteria2 inbound or outbound, so the
protocol cannot ride the existing Xray path; it must live in `xp-proxy`. We implement it on
`quinn + h3 + rustls`, reuse quinn's built-in BBR, write only the Brutal controller ourselves, and
bump the native control protocol to v4.

## Considered options

- Ship the official Go `hysteria` binary as a sidecar and let `xp-proxy` manage it: rejected because
  it breaks the single-binary native data plane, adds a second release-asset matrix and a Go runtime
  to the 64 MiB node budget, and splits per-membership accounting across two processes.
- Depend on a community Rust crate: rejected because none is complete. `shoes` has a server but no
  server-side Salamander and no Brutal; `rsteria2` is client-only; the `hysteria2` crate has no UDP
  and its declared upstream is gone.
- Implement the QUIC stack ourselves: rejected; QUIC/TLS/H3 is not the differentiator and a
  hand-rolled stack would repeat the TLS-record-layer risk already carried by REALITY.
- Keep control protocol v3 and add an optional listener field: rejected because
  `ListenerSnapshot` is an internally tagged serde enum. An old v3 proxy fails to deserialize an
  unknown `protocol` tag, so the failure is not declarative and cannot be skipped safely. v4 keeps
  the existing equality gate honest.
- Give `xp-proxy` a root helper or a static node-level port range for hopping: rejected. The former
  adds a privileged trigger surface; the latter cannot express per-endpoint ranges. `xp-proxy`
  instead receives `CAP_NET_ADMIN` and owns one fixed nftables table for its own listeners.
- Implement BBR from scratch: rejected after confirming `quinn-proto 0.11.15` exports
  `congestion::Bbr`/`BbrConfig`. Only Brutal needs a custom `Controller`.

## Consequences

- `CONTROL_PROTOCOL_VERSION` becomes 4. `xp` and `xp-proxy` are replaced and rolled back as a
  same-version pair; a rollback below v4 requires deleting every Hysteria2 endpoint first because
  older `xp` builds cannot deserialize the new `EndpointKind`.
- `xp-proxy` gains `CAP_NET_ADMIN` on systemd and OpenRC so it can install and remove its own
  nftables redirect table. The capability is only required when an endpoint declares a port range.
- Certificates are shared through `/var/lib/xp-proxy/tls/hysteria2/<endpoint_id>/` with
  `2770 xp-proxy:xp-proxy` directories and `0640 xp:xp-proxy` files; `xp` keeps owning ACME,
  `xp-proxy` only reads.
- Hysteria2 endpoints are native-only. Creation requires every voter to advertise the build
  capability and the target node to advertise `ingress.hysteria2-v1`. The command
  `xp-ops runtime switch --to xray` refuses while such endpoints exist. Runtime selection therefore
  stays node-local and never enters Raft.
- The outbound surface mirrors the existing VLESS outbound: fixed target, local TCP listener, no
  SOCKS5 and no UDP egress.
- Hysteria2 listeners are long-lived per bind. A generation swap updates auth/membership state on
  the existing `quinn::Endpoint` instead of the stop-all/start-all path used by TCP listeners;
  otherwise every snapshot change would drop every QUIC connection. A bind change drains the old
  endpoint and binds the new one.
- Rust `h3` has no equivalent of quic-go's `StreamHijacker`. The data plane needs a stream
  dispatcher that peeks the first frame type and routes `0x401` to the TCP relay while replaying
  the prefix into the H3 driver. This adapter is part of the protocol layer, not a fork of `h3`.
- Mesh over Hysteria2 is deliberately deferred. It would need a dedicated node credential, a
  loopback-only target policy, and a routing preference contract; none of that belongs in the
  protocol landing.
