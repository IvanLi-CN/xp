# Implement Shadowsocks 2022 inside xp-proxy over shadowsocks-crypto primitives

`xp-proxy` must serve `ss2022-2022-blake3-aes-128-gcm` endpoints, because the native data
plane could previously serve only VLESS XHTTP while endpoint kinds are cluster-scoped and
unconstrained by the node's runtime (`#527`). We implement the Shadowsocks 2022 server and a
thin client inside `xp-proxy-core`, reusing only the audited cipher primitives from
`shadowsocks-crypto` (`v2::tcp::TcpCipher`, `v2::udp::UdpCipher`, `CipherKind`) and writing
the EIH multi-user path, address headers, framing, and replay cache ourselves. The control
protocol bumps to v3 and carries per-listener protocol tags.

The reason this is not "just use the `shadowsocks` crate" is attribution: `ProxyServerStream`
accepts a `ServerUserManager` but exposes no authenticated-user accessor (`CryptoStream`
surfaces only `method()`, and neither type hands out the wrapped `DecryptedReader`, whose
`user_key` itself is public), so an SS session could not be charged to a
`(user_id, endpoint_id)` membership. The server's AEAD-2022 TCP framing and UDP payload
helpers also live in private `aead_2022` modules, so adopting the crate's server stream would
still require assembling the record layer. `xp` samples those counters as its only quota and
traffic source for `xp-proxy` nodes (`#518`), so losing them would silently recreate the class
of bug `#518` fixed.

## Considered options

- Depend on `shadowsocks` 1.24's `ProxyServerStream` with `ServerUserManager`: rejected
  because no public stream accessor exposes the authenticated user, so per-membership traffic
  and fail-closed membership authorization become impossible, while the record layer would
  still have to be assembled by hand because the server framing and UDP payload helpers are
  private (`relay/tcprelay/aead_2022` and `relay/udprelay/aead_2022` are private modules).
- Vendor or fork `shadowsocks-rust` to add a user-key accessor: rejected because a maintained
  fork of a crypto stack is a supply-chain and review burden worse than owning roughly 600
  lines of framing over unchanged primitives.
- Implement BLAKE3 KDF, AES-GCM nonce rules, and EIH from the specification without the
  crate: rejected because the v2 primitives already encode the exact subkey and nonce
  derivations the locked Xray/Mihomo baseline uses, and re-deriving them adds conformance
  risk for no benefit.
- Keep Xray running next to `xp-proxy` for SS endpoints: rejected earlier by
  [ADR 0035](./0035-xp-proxy-exclusive-node-runtime.md); two ingress data planes on one node
  break the single-owner port contract.
- Route SS by byte-peeking heuristics on a shared listener: rejected because a 16-byte random
  salt can begin with `0x16`, `PRI`, or an HTTP method byte, so TLS, h2, and fallback
  handlers would randomly capture SS sessions.

## Consequences

- `CONTROL_PROTOCOL_VERSION` becomes 3 and `ListenerSnapshot` becomes a protocol-tagged
  union. A version mismatch fails activation instead of half-reading a foreign snapshot, so
  `xp` and `xp-proxy` must be replaced and rolled back as a same-version pair.
- SS authorization is fail-closed per endpoint membership, which is stricter than the current
  VLESS path that authorizes against the snapshot-wide user list; the VLESS gap is tracked
  separately rather than copied.
- Activation gains a per-listener loopback self-test driven by a minimal in-core SS client; a
  zero-member bind-only listener skips it and reports `Status.self_test_skipped`. That client
  stays in-process (no SOCKS, no DNS, no control operation, no mesh use) and is not a
  general-purpose proxy.
- Per-listener replay caches need a bounded memory budget; the reference implementation's
  unbounded expiry cache cannot be copied.
- Follow-ups that reuse this work rather than being required here: replacing
  `endpoint_probe`'s spawned-Xray SS probe, and an upstream issue requesting a public
  authenticated-user accessor on `ProxyServerStream` plus server framing/UDP payload exposure
  so the hand-written EIH and framing can later be dropped.
