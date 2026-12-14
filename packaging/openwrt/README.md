# OpenWrt package tree

`files/` is copied verbatim into the package root by
`scripts/build-openwrt-package.sh`. `luci/` adds the LuCI menu entry and view.

Layout after assembly:

```text
dist/openwrt-xp-client/
├── usr/bin/xp-client
├── usr/libexec/xp-client-routing     # LAN steering glue
├── etc/init.d/xp-client
├── etc/config/xp-client              # process knobs + steering policy
├── etc/xp-client/config.json         # endpoint truth (replace placeholders)
├── etc/uci-defaults/90-xp-client-firewall
├── etc/hotplug.d/net/90-xp-client    # applies steering when the TUN appears
├── etc/hotplug.d/iface/90-xp-client  # re-applies on LAN ifup
└── usr/lib/lua/luci/…                # LuCI controller, menu and view
```

The init script runs `xp-client --role daemon`; the daemon spawns and supervises
`--role core`. `/etc/config/xp-client` carries `enabled`, `listen`, `config`,
`control_socket` and the steering policy; every endpoint and transport setting
lives in `/etc/xp-client/config.json`.

## LAN steering

No client process touches routing, marks or the firewall (REQ-TUN-ENGINE). The
package steers forwarded LAN traffic with `ip rule pref 5215 iif <lan> lookup 100`
plus a `default dev xp0` in table 100:

- only packets _arriving_ on the LAN device take table 100, so locally generated
  sockets (including the core's dial to the node) never re-enter the tunnel;
- the LAN prefix is added as a `throw` route so client-to-client forwarding
  stays on the main table;
- `net.ipv4.conf.xp0.rp_filter=0` keeps the core's reply packets, which carry a
  LAN source but arrive on the TUN, from being filtered;
- each `dns_vip` gets `<vip>/32 dev xp0 src <vip_source>`; the source address is
  added to `lo` because the TUN deliberately carries no kernel address (ADR 0049).

`dns_hijack=1` additionally points dnsmasq at the VIP with `noresolv=1`, which
resolves nothing while the tunnel is down (no plaintext fallback). Turning it off
and re-applying, or stopping the service, removes that entry again and restores
`noresolv=0`; only the VIP this script added is removed, so a hand-written
upstream that happens to name it stays.

The firewall zone `xp` on device `xp0` with `lan <-> xp` forwardings is created
by `/etc/uci-defaults/90-xp-client-firewall`; an existing zone named `xp` is
reused instead of doubled. `masq` stays off: the core re-originates every flow.

Build the tree with:

```sh
scripts/build-openwrt-package.sh <path-to-musl-xp-client>
```

The script checks every shell asset with `sh -n` and, when `luac` is installed,
syntax-checks the LuCI controller.
