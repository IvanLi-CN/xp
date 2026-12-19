# Read TUN input through a packet seam over /dev/net/tun instead of a TUN crate

> Status note: privilege split and TUN ownership are superseded by
> [ADR 0052](0052-core-privilege-split.md); the netstack decision left open here is recorded in
> [ADR 0048](0048-netstack-smoltcp.md).

`xp-client` needs an entry that turns IP datagrams from a virtual interface into its flow
dispatcher, while everything above that entry stays testable without `CAP_NET_ADMIN` and without
a live interface. S1 therefore splits the entry in two: a `PacketIo` seam
(`read_packet`/`write_packet` over whole IP datagrams) and a Linux opener that does exactly four
things — open `/dev/net/tun` non-blocking, claim the interface with `TUNSETIFF` and
`IFF_TUN | IFF_NO_PI`, set the MTU, and bring it up. Readiness comes
from `tokio::io::unix::AsyncFd`, which the workspace already enables: the type is gated on
`all(unix, feature = "net")` and the workspace tokio feature set includes `net`.

Only Linux is implemented. The shipped target is OpenWrt, and every validation environment
(`agent-vm`, CI, real routers) is Linux; a macOS `utun` path would be code no shipped target
executes, with its own four-byte address-family framing and unit numbering. The seam exists so a
second backend can be added later without touching the dispatcher, not so one is added now.

Interface setup stays inside the daemon, traffic steering does not. The root daemon creates the
interface, sets MTU and `IFF_UP`, and hands a duplicated descriptor to the unprivileged core
(ADR 0052); the process that holds the fd is still the only one that can configure it. It assigns
no address on purpose:
the resolver VIP has to stay forwardable into the stack, and a local address would make the kernel
deliver those packets to itself. Routes, `ip rule` entries,
`SO_MARK` and nftables stay out of `xp-client`: S1's harness adds one scoped destination route,
and S4's packaging owns real steering next to netifd. This keeps a root daemon's writable surface
at "my own interface".

Packet handling is raw IP because `IFF_NO_PI` is set: no four-byte packet-information prefix, no
Ethernet header, no `IFF_TAP`. The default MTU is 1420, leaving headroom for the tunnel layers
above REALITY/XHTTP and QUIC. Both IPv4 and IPv6 packets are accepted; S1 dispatches TCP and
answers every other protocol with an ICMP unreachable rather than dropping silently, so a client
that was never carried fails visibly.

`libc` 0.2.186 — the version this workspace resolves — exports `TUNSETIFF` on Linux but defines
`ifreq` only for Android, L4Re, Apple, NetBSD and NTO; the glibc and musl Linux trees carry
`in6_ifreq` and no `ifreq`. The opener therefore declares its own `#[repr(C)]` layout, sized to
the 64-bit kernel struct (`40` bytes) and filling only the first eight bytes of the union,
so it is valid on a 32-bit target too; a size assertion against a literal could never fail, so
none is written. No new crate is added for this: the entry needs four ioctls and one struct.

## Considered options

- Depend on the `tun` crate: rejected because its configuration API owns MTU, address and route
  setup, which is the part that must stay under this project's control and testable separately,
  and because its macOS and Windows paths would enter the build and review surface without a
  shipped target behind them.
- Implement a macOS `utun` backend in S1: rejected because no shipped target runs it and it would
  be validated only by the desktop that already has a Linux VM and Linux CI available.
- Model the entry as a `TcpListener`-shaped API (accept sockets directly): rejected because it
  forces the netstack choice into the entry, and the netstack is a separate decision that consumes
  packets, not connections.
- Use `AF_PACKET` or a raw socket instead of TUN: rejected because it would require duplicating
  the host routing table and firewall state into the process, which is exactly the steering the
  client must not own.
- Let the netifd/hotplug layer create the device and pass an fd: rejected because the daemon
  itself creates the device and passes a duplicated fd to the core (ADR 0052); the `PacketIo` seam
  still abstracts packet I/O on both sides of the fd.
- Set up routes and `SO_MARK` rules inside `xp-client`: rejected because it turns a client into a
  partial network manager, needs the proxy endpoint's resolved address pinned before the first
  packet, and would collide with netifd on the router.

## Consequences

- The dispatcher and netstack integration can be tested with an in-memory `PacketIo` implementation
  (an `AF_UNIX` socket pair or a canned packet trace), so S1's engine work does not need root.
- The OpenWrt package must depend on `kmod-tun`; the device file does not exist otherwise. This is a
  packaging requirement of the S4 package, not a runtime fallback.
- The root daemon must run with `CAP_NET_ADMIN` to create the interface, set MTU and bring it up;
  the core receives only the inherited descriptor and no `CAP_NET_ADMIN` (ADR 0052). Nothing about
  this grants firewall or route delegation.
- The netstack decision is independent and recorded in [ADR 0048](0048-netstack-smoltcp.md): any
  userspace TCP/IP stack consumes the seam as datagrams.
- Reusing the existing outbound stack is not free: the client-side carriers
  (`outbound`, `reality_tls`, `reality_stream`, `hysteria2_h3`) live inside the bin-only
  `xp-proxy` crate, and `Pool::relay` hardcodes the configured fixed destination. S1 extracts
  those modules into a library crate and adds a per-flow destination entry point (ADR 0050);
  `dial` and `xhttp_h2` are server relay paths and stay in `xp-proxy`.
