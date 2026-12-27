# Final Mihomo Config Contract

This document defines the owner-facing Mihomo topology that `xp` must render after all mixin replay, system group injection, and final normalization.

## Region Group Graph

By default (unless disabled via `x-xp.region-groups: false`; see `Mixin Render Directives (x-xp)`),
for every managed region in `{Japan, HongKong, Taiwan, Korea, Singapore, US, Other}`, the generated
region groups must obey the same one-way graph:

```text
🌟 {Region}  --hidden fallback-->  🔒 {Region}  --visible select-->  leaf proxies
```

Required constraints:

- `🔒 {Region}` is the owner-facing manual selection group.
- `🔒 {Region}` must be `type: select`.
- `🔒 {Region}` must not be hidden.
- `🔒 {Region}` must contain only direct region candidates.
- `🔒 {Region}` must not contain `🛬 {base}` landing groups.
- `🔒 {Region}` must not contain `*-ss-chain` or `*-reality-chain`.
- `🌟 {Region}` is a hidden wrapper group.
- `🌟 {Region}` must be `type: fallback`.
- `🌟 {Region}` must contain exactly one proxy reference: `🔒 {Region}`.
- No region-level `🤯 {Region}` group is generated.
- `🔒 {Region}` may only be referenced by its corresponding `🌟 {Region}` system wrapper.

## High Quality And Node Selector

The generated system aggregate groups must obey these contracts:

- `🔒 高质量` is visible and owner-facing.
- `🔒 高质量` must be `type: select`.
- `🔒 高质量` must include hidden region wrapper groups `🌟 {Region}` by default (omitted when
  `x-xp.region-groups: false`).
- `🔒 高质量` must include landing groups `🛬 {base}` when present.
- On the non-provider route, `🔒 高质量` must include raw managed reality proxies
  `{base}-reality` when present.
- On the provider route, its system-provider filter must include the same Reality candidates.
- `🔒 高质量` must not be hidden.
- `💎 高质量` is hidden.
- `💎 高质量` must be `type: fallback`.
- `💎 高质量` must contain `["🔒 高质量", "🤯 落地", "🤯 All", "DIRECT"]` in that order;
  `🤯 落地` is omitted only when the profile has no Access Points.
- `💎 高质量` must end with `DIRECT` as the escape member.
- `🤯 All` is hidden.
- `🤯 All` must be `type: url-test`.
- `🤯 All` must reference each generated `🛬 {base}` first in deterministic base order, followed
  by hidden region wrapper groups `🌟 {Region}` in canonical region order by default (omitted when
  `x-xp.region-groups: false`).
- `🚀 节点选择` is the visible owner-facing node selector.
- `🚀 节点选择` must be `type: select`.
- `🚀 节点选择` must contain hidden region wrapper groups `🌟 {Region}` by default (omitted when
  `x-xp.region-groups: false`).
- `🚀 节点选择` must contain all `🛬 {base}` landing groups before direct Reality
  candidates.
- On the non-provider route, direct Reality candidates are raw managed proxies `{base}-reality`.
- On the provider route, `🚀 节点选择` must consume the same raw managed proxies through
  `use: [xp-system-generated]` and an exact Reality-only filter.
- `🚀 节点选择` must contain every direct Reality candidate when present. It must not add
  `{base}-ss` as a direct candidate.
- A base with a Reality direct proxy produces `🛬 {base}` even when no chain proxy exists. Reality
  remains the first candidate in that landing group.
- `🚀 节点选择` must retain `💎 高质量` after system landing and direct Reality
  candidates.
- `💎 节点选择` is hidden.
- `💎 节点选择` must be `type: fallback`.
- `💎 节点选择` must contain `["🚀 节点选择", "🤯 落地", "🤯 All", "DIRECT"]` in that order;
  `🤯 落地` is omitted only when the profile has no Access Points.
- `💎 节点选择` must end with `DIRECT` as the escape member.

## System Proxy Group Sequence

The generated system-managed `proxy-groups` block must be deterministic after final normalization.

Required constraints:

- The system-owned sequence must be ordered as (region-group blocks are omitted when
  `x-xp.region-groups: false`):
  `🔒 高质量`
  `-> 💎 高质量`
  `-> all visible region groups in canonical region order`
  `-> all hidden fallback region groups in canonical region order`
- `-> all landing groups \`🛬 {base}\` in deterministic base order`
- `-> 🔒 落地`
- `-> 🤯 All`
- `-> 🚀 节点选择`
- `-> 💎 节点选择`
- `-> hidden per-base relay groups \`🛣️ {relay-base}\` at the tail`
- The canonical region order is exactly:
  `Japan`, `HongKong`, `Taiwan`, `Korea`, `Singapore`, `US`, `Other`.
- User-defined groups must remain outside that system-owned sequence.
- Hidden relay groups must not be interleaved into the high-quality / region / landing / node-selector sequence.

## Fail-Closed Empty Fallback And Escape Direct

System groups whose members are derived entirely from a provider `use` + `filter` pair have no
static member to keep them non-empty.

- `🛬 {base}`, the hidden Automatic Landing Pool `🤯 落地`, and every visible `🔒 {Region}` must
  declare `empty-fallback: REJECT`.
- No such group may rely on Mihomo's implicit `COMPATIBLE` placeholder, and none may fall back to
  `DIRECT` through an empty member list.
- `💎 高质量` and `💎 节点选择` must end with `DIRECT`. The escape member is reachable only when
  every preceding member is unavailable; it is the single authorized way for the rendered graph to
  keep working while the system provider payload is empty.
- A missing or unavailable system provider is therefore an explicit `REJECT` at group level plus a
  direct escape at the two hidden aggregate entries, never a silent direct substitution inside a
  landing or region group.

## Per-Base Relay Fail-Closed Contract

Per-base relay groups are transit-only groups for generated `*-chain` proxies.

- A relay group must include the exact `*-reality` Access Point candidates for every other
  Subscription Node in the current user's output. It must exclude the Target Node's own Access
  Point, every `*-chain`, `DIRECT`, and any node absent from that user's endpoint memberships.
- On the provider route, the main config may consume these system candidates through
  `use: [xp-system-generated]` and an exact filter; external third-party providers may add
  candidates but cannot be the only source satisfying the other-node requirement.
- If no other Subscription Node has a qualifying Reality Access Point, the relay group must
  contain only static `REJECT` and set `empty-fallback: REJECT`, regardless of external provider
  availability. The chain proxy remains fail-closed and cannot become equivalent to its direct
  Reality proxy.
- A relay group must never expose Mihomo's `COMPATIBLE` placeholder or use `DIRECT` as a fallback.
- The explicit `{base}-reality` direct proxy remains available independently of relay-group
  candidates.

## User Mixin Normalization

System normalization must preserve user intent while mapping legacy region references onto the current visible contract.

Required constraints:

- Legacy `🌟 {Region}` references from helper sections or user groups must normalize to canonical `🌟 {Region}`.
- Legacy `🤯 {Region}` references from helper sections or user groups must normalize to canonical `🌟 {Region}`.
- Exact user proxy-group entries `🌟 <region>` and `🛬 <node>` expand during final rendering.
  They resolve to available hidden region groups and generated landing groups; the stored mixin remains unchanged.
- No generated system group named `🌟 节点选择` may appear.
- `💎 节点选择` must remain the only hidden fallback wrapper for node selection.
- User groups such as `🐟 漏网之鱼` and `🤖 AI` may reference `💎 节点选择`, but must not be rewritten to `🚀 节点选择` unless the user explicitly authored that visible selector.

## Mixin Render Directives (`x-xp`)

A user's `mixin_yaml` may declare a top-level `x-xp` mapping to opt out of managed region groups:

```yaml
x-xp:
  region-groups: false
```

Required constraints:

- When present, `x-xp` must be a mapping containing only string keys; `region-groups` is the only
  accepted key and its value must be a boolean. Unknown keys, non-mapping values, or non-boolean
  values fail validation with `400 invalid_request`.
- Omitting `x-xp`, passing `x-xp: {}`, or setting `x-xp.region-groups: true` preserves the default
  region-group graph unchanged.
- `x-xp` is a render directive only: stored `mixin_yaml` retains it verbatim, and every rendered
  Mihomo output strips `x-xp` before emitting YAML.
- When `x-xp.region-groups` is `false`:
  - None of the 14 managed `🔒 {Region}` or `🌟 {Region}` groups are injected, and stale region
    groups from legacy mixins remain stripped. Ordinary custom user groups remain intact.
  - `🔒 高质量` omits `🌟 {Region}` references while keeping `landing_groups`, `use`, direct
    access filters, and `exclude-filter`. With zero nodes, stale `proxies` are removed; on the
    provider route, `empty-fallback: REJECT` is set so the group stays fail-closed.
  - `🚀 节点选择` omits `🌟 {Region}` references while keeping `landing_groups`, `💎 高质量`, and
    direct access `use`/`filter` (or direct proxy names on the non-provider route).
  - `🤯 All` omits `🌟 {Region}` references while keeping `landing_groups` (falling back to
    `["DIRECT"]` when there are zero nodes).
  - System groups `🛬 {base}`, `🛣️ {relay-base}`, `🔒 落地`, `🤯 落地`, `💎 高质量`, and
    `💎 节点选择` retain system ownership.
  - Exact `🌟 <region>` placeholders expand to empty without emitting dangling references.
  - Residual `🌟 {Region}`, `🔒 {Region}`, or `🤯 {Region}` references in user `proxy-groups` or
    `rules` are not silently stripped and fail final reference validation with
    `400 invalid_request`.

## Provider Route Equivalence

The provider main config and the non-provider rendered config must expose the same owner-facing group graph.

Required constraints:

- The visible and hidden region-group relationship must be identical on both routes.
- The high-quality and node-selector aggregate contracts must be semantically identical on both
  routes.
  Provider mode consumes raw Reality candidates through the system provider because those nodes only
  exist in provider payloads.
- Provider mode must not reintroduce `🛬 {base}` or chain proxies into `🔒 {Region}`.
- Provider mode must keep hidden relay groups outside the visible region/high-quality cluster.
- Provider and non-provider routes must expose the same landing candidate order: reality direct,
  ss-chain, reality-chain.
