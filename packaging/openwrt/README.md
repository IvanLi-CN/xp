# OpenWrt package tree

`files/` is copied verbatim into the package root by
`scripts/build-openwrt-package.sh`. `luci/` adds the LuCI menu entry and view.

Layout after assembly:

```text
dist/openwrt-xp-client/
├── usr/bin/xp-client
├── usr/libexec/xp-client-routing     # LAN steering glue
├── usr/libexec/xp-client-uninstall   # removes everything opkg does not own
├── etc/init.d/xp-client
├── etc/config/xp-client              # process knobs + steering policy
├── etc/xp-client/config.json         # endpoint truth (replace placeholders)
├── etc/uci-defaults/90-xp-client-firewall
├── etc/hotplug.d/net/90-xp-client    # applies steering when the TUN appears
├── etc/hotplug.d/iface/90-xp-client  # re-applies on LAN ifup
├── usr/lib/lua/luci/controller/xp-client.lua
├── usr/share/luci/menu.d/luci-app-xp-client.json
├── usr/share/rpcd/acl.d/luci-app-xp-client.json  # ACL group the menu names
└── www/luci-static/resources/view/xp-client.js
```

The init script runs `xp-client --role daemon`; the daemon spawns and supervises
`--role core`. `/etc/config/xp-client` carries `enabled`, `listen`, `config`,
`control_socket`, `profile` and the steering policy; every endpoint and transport
setting lives in `/etc/xp-client/config.json`.

## Resource profiles

`option profile 'auto'` (default) picks a startup resource profile for the
router class:

- `auto`: reads `/proc/meminfo` `MemTotal`; below 256 MiB selects `hard`,
  otherwise `soft`; an unreadable value falls back to `hard`.
- `soft`: soft routers with ample RAM/disk. Ceilings are 10000 connections,
  1024 KiB TCP buffers, 65536 DNS cache entries, 4096 rules, 4096 Redir-Host
  mappings, 1000 Fake-IP entries per direction, 128 sniffer failure entries,
  64 KiB sniff buffers, 64 in-flight DNS queries, 64 management connections and
  default tokio workers.
- `hard`: memory-constrained routers around 128 MiB. Ceilings are 256
  connections, 16 KiB TCP buffers, 512 DNS cache entries, 1024 rules, 1024
  Redir-Host mappings, 512 Fake-IP entries per direction, 128 sniffer failure
  entries, 16 KiB sniff buffers, 16 in-flight DNS queries, 16 management
  connections and one tokio worker per process.

The profile is a ceiling, not a silent clamp for local configuration: a
`config.json` value above the selected profile is rejected at startup, `Prepare`,
API writes and subscription installs with the field, profile and limit named for numeric
limits; local rule ceilings report the field, profile and limit, while malformed local
rules report the rule line and reason.
Subscription rules above the rule ceiling are truncated with diagnostics rather
than rejecting the whole feed. `/api/status` reports the resolved `profile`.
Changing the profile needs a service restart; routing mode and rule changes
still hot-apply. The profile is node-local and never enters `config.json`, the
cluster projection or Raft.

Operator preferences:

- **Hard router (128–255 MiB), `hard` (auto)**: keep the shipped
  `config.json` (256 connections, 8 KiB buffers, 512 DNS cache entries,
  `fake-ip` and sniffer enabled); the hard profile ceilings above remain
  authoritative.
  Keep rules ≤1024 and avoid oversized rule subscriptions. Do not raise the
  limits or force `soft`.
- **Soft router (ample RAM/disk), `soft` (auto)**: start from the shipped
  defaults, then raise `max_connections`, `tcp_buffer_kib` (64 KiB is a
  reasonable high-RTT starting point), `dns.cache-max-size` (4096–16384) and
  rules (up to 4096) as needed. Disk is for upgrade staging/backups, not for
  DNS caches.

Both classes keep the same upgrade/rollback rules and reserve enough free space
for the upgrade transaction. Before copying a `config.json` between routers,
check it against the target profile's ceilings.

Before downgrading to a core that predates ADR 0062, restore `dns.upstream`
(for example `1.1.1.1:53`) and `dns.cache_entries` (for example `512`) in
`/etc/xp-client/config.json`; the old core requires both fields. Optionally
restore `dns.bootstrap_upstream` as well. The new Mihomo `dns`/`sniffer` fields
are ignored by the old core.

`stop_service` delegates to `xp-client-uninstall --stop-only`, so stopping the
service and removing the package share one process-cleanup sequence instead of
two copies that can drift apart.

## Uninstall

`opkg remove` deletes the files the package lists and nothing else. Everything
created at install or run time therefore has to be undone by the package:

```sh
/usr/libexec/xp-client-uninstall                # full removal
/usr/libexec/xp-client-uninstall --keep-config  # keep credentials for a reinstall
```

It removes the steering rule, table 100, the DNS VIP, the `xp` firewall zone and
its two forwardings, the `/etc/rc.d` enable link, the owned dnsmasq drop-in,
`/var/run/xp-client`, and `/etc/xp-client` with the admin token. The temp/backup files an
interrupted upgrade may leave beside the binary (`.new`, `.prev`, `.prev.new`, `.upgrade`) go
too. Objects the
package cannot prove it wrote survive: an operator zone named `xp` that no longer
matches `firewall.xp_client`, and a hand-written drop-in with our filename.

The sequence is idempotent, so running it twice is safe. After removal the
persistent file set is identical to a rootfs that never had the package;
`scripts/xp-client-uninstall-gate.sh` asserts exactly that in a chroot of the
official rootfs, together with the absence of every runtime object.

`/etc/xp-client` ships as `0700` and `config.json` as `0600`: the document holds
the endpoint credentials. `/etc/uci-defaults/90-xp-client-firewall` enables the
procd service on first boot unless `xp-client.main.enabled` is `0`; because
uci-defaults run once, a later change to that option needs an explicit
`/etc/init.d/xp-client enable|disable`.

The admin API binds `127.0.0.1:6170` by default. It carries the token login and
`/api/upgrade`, so exposing it on the LAN with `option listen '0.0.0.0:6170'`
is a deliberate operator choice; the LuCI view needs that when it is opened
from another host.

The LuCI view is a link, not an embed: the page is served on its own port with
`frame-ancestors 'none'`, so an iframe would stay blank. Opening the link in a
new tab keeps the page and LuCI under separate origins.

## Product limits

- v1 proxies TCP only. UDP is not relayed, so HTTP/3, QUIC, WireGuard and every
  other UDP protocol do not traverse the tunnel; unhandled UDP answers ICMP port
  unreachable instead of being silently dropped. DNS still works because the
  core answers it locally on port 53 (TCP and UDP).
- Hysteria2 QUIC UDP sockets are covered by `SocketProtector` / WAN interface
  binding, so hysteria2 endpoints can coexist with `wan_iface`; operators do
  not need to clear the binding.
- The shipped configuration leaves `fallback-filter.geoip` disabled because no
  GeoIP table is bundled. To enable geoip fallback filtering, provide a
  `routing.geoip` table and set `fallback-filter.geoip: true`; without a table
  and without `fallback`, validation rejects the missing table, while with
  `fallback` configured geoip filtering stays disabled and logs a throttled
  warning. Manual local rules must provide the table first. Profile imports
  fetch the country table only when `subscription.import_profile_network` is
  enabled.

## LAN steering

No client process touches routing, marks or the firewall (REQ-TUN-ENGINE). The
package steers forwarded LAN traffic with `ip rule pref 5215 iif <lan> lookup 100`
plus a `default dev <tun>` in table 100, where `<tun>` is `tun.name` from
`/etc/xp-client/config.json` (resolved with `jsonfilter`, `xp0` when the field is
missing):

- only packets _arriving_ on the LAN device take table 100, so locally generated
  sockets (including the core's dial to the node) never re-enter the tunnel;
- the LAN prefix is added as a `throw` route so client-to-client forwarding
  stays on the main table;
- `net.ipv4.conf.<tun>.rp_filter=0` keeps the core's reply packets, which carry a
  LAN source but arrive on the TUN, from being filtered; because the effective value is
  `max(all, iface)`, `apply` also relaxes `net.ipv4.conf.all.rp_filter` and restores the
  previous value on teardown;
- each `dns_vip` gets `<vip>/32 dev <tun> src <vip_source>`; the source address
  is added to `lo` because the TUN deliberately carries no kernel address
  (ADR 0049). Ownership of the `lo` address, the applied VIP list and the saved `rp_filter`
  value is recorded in `/var/run/xp-client/routing.state`; a re-apply or teardown removes
  only objects this script added, and `add` refuses to overwrite a hand-written dnsmasq
  drop-in.

`dns_hijack=1` writes one owned dnsmasq drop-in (`xp-client.conf`, in the
directory the running instance loads; `/tmp/dnsmasq.d` by default) carrying
`server=/#/<vip>`: the VIP becomes dnsmasq's default upstream. Operator
`server=` entries are never deleted and `noresolv` is never changed. The first
line of the drop-in is an ownership marker; re-applying rewrites the same file,
and `teardown`, stopping the service, or turning the hijack off removes only a
file carrying that marker.

The firewall zone `xp` on device `<tun>` with `lan <-> xp` forwardings is created
by `/etc/uci-defaults/90-xp-client-firewall`; an existing zone named `xp` is
reused instead of doubled, and `apply` moves the zone to the configured TUN name
when `tun.name` changes. `masq` stays off: the core re-originates every flow.

Build the tree with:

```sh
scripts/build-openwrt-package.sh <path-to-musl-xp-client>
```

The script checks every shell asset with `sh -n` and, when `luac` is installed,
syntax-checks the LuCI controller. `luac` and `python3` are required: the
controller is always syntax-checked, and the packaged JSON assets (menu entry,
ACL, `config.json`) are parsed instead of shipped on trust.
