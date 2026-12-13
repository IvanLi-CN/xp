# OpenWrt package tree

`files/` is copied verbatim into the package root by
`scripts/build-openwrt-package.sh`. `luci/` adds the LuCI menu entry and view.

Layout after assembly:

```text
dist/openwrt-xp-client/
├── usr/bin/xp-client
├── etc/init.d/xp-client
├── etc/config/xp-client          # process knobs only
├── etc/xp-client/config.json     # endpoint truth (replace placeholders)
└── usr/lib/lua/luci/…            # LuCI controller, menu and view
```

The init script runs `xp-client --role daemon`; the daemon spawns and supervises
`--role core`. `/etc/config/xp-client` only carries `enabled`, `listen`,
`config` and `control_socket`; every endpoint and transport setting lives in
`/etc/xp-client/config.json`.

Build the tree with:

```sh
scripts/build-openwrt-package.sh <path-to-aarch64-musl-xp-client>
```

The script checks the init script with `sh -n` and, when `luac` is installed,
syntax-checks the LuCI controller.
