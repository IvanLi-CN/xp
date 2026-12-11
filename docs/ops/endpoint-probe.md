# Ops: Endpoint probe (availability / latency)

`xp` runs a cluster-wide endpoint probe to measure **reachability** and **latency** for every ingress endpoint.
Results are recorded per-hour (UTC) and surfaced in the Admin UI (last 24 hours). The Web console
exposes the manual trigger and that history on the endpoint panel's **Details** tab.

This document is an ops-oriented companion to the canonical Specs:

- `docs/specs/endpoint-probe-online-participants/SPEC.md`
- `docs/specs/endpoint-probe-skip-self-test/SPEC.md`

## What is being tested

For each endpoint, each node runs a probe runner that:

1. Builds an Xray client config for the endpoint (VLESS REALITY / SS2022).
2. Brings up a local SOCKS proxy (ephemeral port on `127.0.0.1`).
3. Sends HTTPS requests **through the endpoint path** to fixed public targets.

Required target (canonical latency):

- `https://www.gstatic.com/generate_204` (expects HTTP `204`)

Optional target:

- `https://www.cloudflare.com/cdn-cgi/trace` (expects HTTP `200` + `fl=` body prefix)

The endpoint latency shown in UI is derived from the **first required target** (stable and comparable).

## Probe child-process lifecycle

The temporary Xray process used by the probe is configured to terminate when its Rust child handle
is dropped. On Linux it also receives `PR_SET_PDEATHSIG=SIGKILL`, so an XP crash or OOM kill cannot
leave the probe Xray process running after its parent has exited. This is required on low-memory
nodes because orphaned probe processes can consume the same memory budget as the supervised XP
process and cause repeated recovery failures.

If a node was affected before this protection was installed, the existing orphaned probe processes
must be removed during explicit node maintenance; deploying the fix does not retroactively remove
running processes.

## Managed VLESS canary probe

Managed VLESS endpoints also expose an immediate **Canary /generate_204** probe on the endpoint
panel's **Settings** tab. This probe is deliberately separate from the cluster-wide proxy path probe
above.

When triggered, each xp node sends an ordinary HTTPS request from its own network position to:

- `https://<access_host[:vless_port]>/generate_204`

Expected result:

- HTTP `204`

This checks each node's public ingress reachability, TLS certificate, REALITY fallback destination,
and xp canary handler for the selected endpoint authority. It does **not** build an Xray client
config, does **not** test proxy egress, and does **not** touch the endpoint `canary_upstream`.

The result is an immediate diagnostic only. It is not stored in the hourly endpoint probe history and
does not affect the endpoint list health score. The UI returns per-node status, latency, and error
details so NAT hairpinning, DNS, firewall, or ingress differences remain visible.

## Non-negotiable semantics (do NOT "fix" by cheating)

The probe is meant to test the _real_ ingress path. In particular:

- Self-test still uses `access_host` (no loopback special-casing).
- If `access_host` is `localhost` / `127.0.0.1` / `::1`, the probe must be rejected (record an error; do not send requests).

Operationally, this also means:

- Do NOT override `access_host` resolution to loopback via `/etc/hosts` or split DNS.
  - Example of a disallowed workaround: `127.0.0.1 <access_host>`.
  - Doing this makes the probe pass even when the real ingress path is broken, which defeats the purpose.

If a node cannot reach its own `access_host` due to provider/network restrictions (no hairpin), fix the
network/ingress design instead (see below).

## Escape hatch: skip self-test on a node (NAT hairpin)

Some providers/networks do not support NAT hairpin (a node cannot reach its own public ingress IP and
"hairpin" back to itself). In that case, the endpoint can be fully reachable from **other nodes**,
but the hosting node's self-test will always fail and pollute the aggregated status.

To avoid false negatives, you can explicitly disable self-test **on that node only**:

- env: `XP_ENDPOINT_PROBE_SKIP_SELF_TEST=true`
- flag: `--endpoint-probe-skip-self-test true`

Behavior:

- For non-loopback endpoints hosted on the local node (`endpoint.node_id == local_node_id`), the
  node reports a sample with `skipped=true` (shown as `SKIP` in the Admin UI). Loopback
  `access_host` values remain rejected rather than skipped.
- Skipped samples count as "reported" but do not count as OK/FAIL. Aggregated status is computed from
  **tested** samples only.
- If an hour bucket has only skipped samples (for example, a single-node cluster with self-test
  skipped), the bucket status must be `missing` (never "up").

This is an escape hatch, not a loopback workaround. Do NOT override `access_host` resolution to
`127.0.0.1` via `/etc/hosts` or split DNS.

## Interpreting common errors

### `required targets failed: gstatic-204`

Meaning:

- The HTTPS request to `https://www.gstatic.com/generate_204` failed _through the endpoint_.

This can be caused by:

- Endpoint is not reachable (routing / firewall / port blocked).
- Xray inbound on the endpoint node is missing / stale / misconfigured.
- Egress from the probe runner node is blocked (or DNS returns an unreachable edge IP).

### `missing`

Meaning:

- No participating node samples were recorded for the hour bucket, or a node that did participate
  in that hour failed to report this endpoint.
- A node that never accepted/started that hour's probe run is treated as offline for that hour and
  does not count toward the endpoint denominator.

Typical causes:

- No node accepted the hour's probe run.
- A participating node crashed or lost connectivity before reporting this endpoint.
- The cluster was mid-upgrade and only part of the cluster had started the hour's probe run.

## Troubleshooting checklist

1. Confirm whether the failure is isolated to one node (degraded) or all nodes (down):

- Admin UI: the endpoint panel's **Details** tab shows per-node results and the exact error string.

2. Validate the required target from the failing node (direct egress sanity check):

```
curl -sS -o /dev/null -w "status=%{http_code} time=%{time_total}\n" \
  https://www.gstatic.com/generate_204
```

If the direct request times out, check:

- DNS resolution for `www.gstatic.com` on that node (some resolvers may return unreachable edge IPs).
- General egress connectivity (firewall / routing / upstream).

3. Validate that the node can reach its own ingress host _without_ loopback overrides:

- The node must be able to reach `access_host:<listen_port>` using the real network path.
- If the provider blocks hairpin to the node's own public IP, prefer using an ingress that is reachable
  from inside the node as well (for example, Cloudflare Tunnel or an external reverse proxy).

Do NOT "solve" this by mapping `access_host` to `127.0.0.1` locally.
