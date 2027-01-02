# XP Product Glossary

This glossary defines XP cluster terms and Mihomo subscription vocabulary.

## Language

### Cluster Nodes

**Registered Cluster Node**:
A node recorded in the current XP cluster's node directory.
_Avoid_: Available backend, subscription node

### Control-Plane Mesh

**Direct Mesh**:
A signed control-plane path from one XP node to another over that peer's managed-default
VLESS/Reality endpoint.
_Avoid_: Public Mesh, tunnel Mesh

**Public Fallback**:
The peer's registered public HTTPS `api_base_url` path, used by functional control-plane requests
when Direct Mesh is not selected or unavailable.
_Avoid_: Mesh path, direct peer link

**Direct Connectivity**:
Whether one node can reach another over Direct Mesh, independent of Public Fallback.
_Avoid_: End-to-end reachability, peer availability

**Direct Connectivity Probe**:
A periodic or manual signed health observation that is valid only when it traverses Direct Mesh
and never falls back to Public Fallback. The explicit Direct Mesh enablement preflight is a
separate mechanism; it may use Public Fallback for an owner-approved no-endpoint voter.
_Avoid_: Mesh probe with fallback, public probe

**Public Fallback Probe**:
A separate signed health observation over Public Fallback that measures fallback reachability
without claiming Direct Connectivity.
_Avoid_: Direct probe, Mesh probe

**Active Path**:
The control-plane route XP currently attributes to a peer for functional requests, derived from
functional routing evidence rather than a diagnostic probe.
_Avoid_: Last probe path, public fallback success

**End-to-End Control-Plane Success**:
A functional signed request that reaches its target through any permitted path; it is not evidence
of Direct Connectivity.
_Avoid_: Direct success, Mesh success

### Endpoints

**Endpoint**:
One protocol configuration owned by one node, identified by `endpoint_id`, with a kind, listening
port or ports, and protocol metadata. A **Membership** grants a user access through one **Endpoint**.
_Avoid_: Inbound, listener

### Endpoint Probing

**Endpoint Probe**:
The cluster-wide observation of one endpoint's reachability and latency, taken by every
participating Registered Cluster Node on an hourly schedule or on demand, and retained as
Endpoint Probe History. It is not a control-plane probe and never claims Direct Connectivity.
_Avoid_: Mesh probe, bare "probe", health check, port test

**Endpoint Probe History**:
The retained hourly Endpoint Probe results for one endpoint, with its per-node samples and the
participation denominator they are reported against.
_Avoid_: Metrics series, uptime history, raw samples

**Endpoint Canary Probe**:
An immediate, non-retained diagnostic that verifies ordinary HTTPS access to a managed VLESS
endpoint's Managed TLS Fallback `/generate_204` path, covering DNS, public ingress and TLS.
_Avoid_: Endpoint Probe, canary certificate, health check

### Raft Membership

**DesiredState Node**:
A node recorded in the cluster's authoritative node directory. It describes what the cluster
intends to manage, and it is distinct from whether that node currently holds a Raft identity.
_Avoid_: Cluster member, registered node

**Raft Voter**:
A node that holds a voting identity in the current Raft membership and can therefore participate
in quorum. Every voter maps to exactly one DesiredState Node.
_Avoid_: Node, member

**Orphan Voter**:
A Raft voter with no matching DesiredState Node. It is an incident shape, never steady state.
_Avoid_: Unexpected node

**Absent DesiredState Node**:
A DesiredState Node with no Raft identity. It is valid only as the target of a recorded removal, or
transiently while a single-node quorum recovery has not yet pruned it.
_Avoid_: Deleted node, missing node

**Rejoin**:
Bringing an Absent DesiredState Node back into the Raft membership under its existing identity and
existing endpoints, rather than admitting it as a new node.
_Avoid_: Fresh join, re-register

### Raft Leadership

**Leader Election Handoff**:
An explicit request for one current voter to campaign immediately and be observed as the Raft
leader.
_Avoid_: Target-directed transfer, forced election

**Automatic Election**:
Timeout-driven Raft campaigning that a **Raft Voter** starts on its own when it stops hearing
from a leader. Disabling it keeps the node a full **Raft Voter** participating in quorum,
voting, replication, and explicit **Leader Election Handoff**.
_Avoid_: Passive voter, standby voter, non-voter, priority voter

### Cluster History

**Repository**:
A node whose Raft membership records it as holding the cluster's long-term history union, together
with the retained records and segments that back that history.
_Avoid_: Database, archive server

**History Record**:
One retained observation of a subject, identified by source, epoch, stream and sequence, and
carrying the observation time range it actually covers.
_Avoid_: Row, sample, event

**Observation Span**:
The time range one History Record covers, from its observation start to its observation end. It is
bounded by the ingestion schedule of its stream and never equal to the query window that returned it.
_Avoid_: Retention window, sampling period

**Coverage**:
The observed and received time ranges a Repository actually holds. Coverage describes what exists;
it is not a promise about what was measured.

**Gap**:
A time range inside a source stream for which no History Record exists. A Gap is recoverable,
permanent or unclassified, and it is a durable signed fact rather than a transport error.
_Avoid_: Missing data, failure, error

**Completeness** (`complete` / `partial` / `local_only`):
Whether a query result was answered from a completeness-verified Repository, from a Repository with
a relevant permanent Gap, or only from a node's local history window.
_Avoid_: Success, freshness

**Query Window**:
The administrator-chosen time range a history query asks about. It is bounded by the request
contract and is distinct from any Coverage or Gap that the answer reports.
_Avoid_: Range, selection, span

### Subscription Nodes

**Subscription Node**:
A node with an endpoint membership in the current user's subscription.
_Avoid_: Unsubscribed node, invisible node

**Access Point**:
A direct, non-chained egress entry chosen by the subscription projection; protocol set is not fixed.
_Avoid_: Relay node, landing group

**Landing Group**:
The `🛬 {base}` group for one subscription node base and its direct and chain candidates.
_Avoid_: Access point group, relay group

**Manual Landing Group**:
The `🔒 落地` `url-test` group that health-tests the generated `🛬 {base}` groups.
_Avoid_: Automatic landing pool, access point pool

**Automatic Landing Pool**:
The hidden `🤯 落地` group that health-tests every subscribed Access Point, regardless of protocol.
_Avoid_: Manual landing group, `🤯 All`

**Empty Fallback**:
The explicit `REJECT` member a provider-derived system group exposes while it has no candidate.
_Avoid_: `COMPATIBLE` placeholder, silent direct

**Escape Direct**:
The trailing `DIRECT` member of `💎 高质量` and `💎 节点选择`, reachable only when no system
candidate is available.
_Avoid_: Silent direct, `COMPATIBLE`

**Mihomo Group Interpolation**:
The render-time expansion of reserved entries inside a user's Mihomo proxy group. It resolves to
generated groups and preserves surrounding literal references.
_Avoid_: YAML macro, provider substitution

**Region Placeholder**:
The reserved `🌟 <region>` entry that expands to hidden regional groups such as `🌟 Japan`.
_Avoid_: `🤯 {region}` group, literal wildcard

**Node Placeholder**:
The reserved `🛬 <node>` entry that expands to every available landing group.
_Avoid_: Node selector, relay placeholder

**Relay Group**:
The system `🛣️ {relay-base}` group used by chains; candidates are other nodes' Access Points.
_Avoid_: Landing group, external relay

**Target Node**:
The node a chain proxy ultimately reaches; its own Access Point is excluded from that Relay Group.
_Avoid_: Current node, serving node

### Subscription Import

**Import Source**:
A user-provided subscription URL or copied subscription text that is submitted for node conversion.
_Avoid_: Upstream proxy, source node

**Imported Node**:
A proxy node from an Import Source added to the current user's Mihomo profile.
_Avoid_: Subscription Node, external resource

**Static Node Snapshot**:
Imported Nodes stored in a user's Mihomo profile instead of refreshed from the source.
_Avoid_: Provider, live subscription

**Import Draft**:
A proposed change to a user's Mihomo profile that has not yet been saved.
_Avoid_: Saved profile, provider configuration

**Import Report**:
The outcome of an import attempt: converted nodes plus items that failed or were skipped.
_Avoid_: Import log, provider status

### Managed Client

**Managed Client**:
A client instance that pulls its endpoint set and policy from one user's subscription and never
becomes a cluster node; it owns no **Endpoint** and holds no membership in the cluster's node
directory.
_Avoid_: 节点精益模式, 精益节点, 客户端节点, client node

**Managed Client Device**:
One self-reported instance of a **Managed Client**, distinguished only for the purpose of reporting
when it last pulled successfully. It is a label rather than a credential, and it authorizes nothing.
_Avoid_: Device account, client node

**Endpoint Projection**:
One rendering of a user's **Membership** set for a specific consumer; the Mihomo subscription and
the **Managed Client** feed are two projections of the same membership state, not two sources.
_Avoid_: Second subscription, client-specific membership

### Virtual LAN

**Virtual LAN**:
An isolated private L3 overlay network defined by the **Control Plane**, with its own virtual peer
address pool, zero or more **Exported Subnets**, and a designated **Virtual LAN Hub**.
_Avoid_: Shared LAN, LAN gateway, Control-Plane Mesh

**Virtual LAN Hub**:
A host-managed **Registered Cluster Node** running `xp-proxy` whose **Data Plane** switches IP
datagrams among the **Virtual LAN Peers** of a **Virtual LAN** and enforces per-peer
source-prefix authorization; container and Xray nodes are ineligible.
_Avoid_: Exit node, Mesh peer, relay group

**Virtual LAN Peer**:
An admitted **Peer Candidate** bound to one user inside a **Virtual LAN**, assigned a unique
virtual IP and an explicit allowlist of **Exported Subnets**, whose relayed bytes attribute to that
user's **Membership** on the carrying **Endpoint** of the **Virtual LAN Hub**.
_Avoid_: Managed Client Device, DesiredState Node, Endpoint Owner

**Peer Candidate**:
A client-generated public-key identity reported through a user's subscription pull and awaiting
administrator admission as a **Virtual LAN Peer**; until admitted, it authorizes no overlay
traffic.
_Avoid_: Pending node, Managed Client Device, join reservation

**Exported Subnet**:
A physical IP prefix that the **Control Plane** authorizes one **Virtual LAN Peer** to route for
other peers in the same **Virtual LAN**.
_Avoid_: Unverified route announcement, local bypass subnet

**Subnet Route Mount**:
A client-local selection that controls whether one prefix of an enabled **Virtual LAN** is
installed into the local host routing table.
_Avoid_: Exported Subnet, global TUN mode

### External Resources

**External Resource**:
A Geo data file or provider document obtained outside XP's generated system provider.
_Avoid_: Subscription node, upstream proxy

**Resource Mirror**:
An XP-served address for an External Resource that lets Mihomo obtain the resource through XP.
_Avoid_: Generic reverse proxy, cached copy

**Mirror Mode**:
The explicit delivery mode that replaces eligible External Resource URLs with Resource Mirror URLs.
_Avoid_: Proxy mode, relay mode

**Original Resource URL**:
The source address for an External Resource before Mirror Mode is applied.
_Avoid_: Mirror URL, source node

**GeoX Resource**:
A Mihomo Geo data resource named in `geox-url`, such as `geoip`, `geosite`, `mmdb`, or `asn`.
_Avoid_: Geo proxy, Geo node

**Resource Directory**:
The set of External Resources currently available through XP's Resource Mirror addresses.
_Avoid_: Resource cache, URL registry

**Canonical Mihomo Subscription**:
The user-facing Mihomo configuration that references XP's system provider.
_Avoid_: System provider payload, raw subscription

**System Provider Payload**:
XP's generated proxy document loaded by the Canonical Mihomo Subscription.
_Avoid_: Canonical subscription, external resource

**Mirror Origin**:
The public HTTP origin used in a subscription response to construct Resource Mirror addresses.
_Avoid_: Upstream origin, cluster primary

**Mirrorable Resource**:
An External Resource eligible for access through XP's Resource Mirror.
_Avoid_: Any URL, proxied resource

### Client Routing

**Routing Mode**:
The client's selected policy for client flows: `global` sends every flow through the selected member
of the `GLOBAL` Policy Group, `rule` evaluates the ordered rule list, and `direct` sends every flow
over the WAN. DNS upstream traffic is direct by default and follows rules only when `respect-rules`
or `#RULES` selects its egress.
_Avoid_: Proxy mode, bypass mode, transparent flag

**Routing Rule**:
One ordered Mihomo-style match condition with a Policy Target. The first matching rule wins; a
terminal `MATCH` rule supplies the fallback when present; without one, rule mode falls back to
`DIRECT`.
_Avoid_: Filter, ACL, rule line

**Policy Target**:
The outcome a routing rule selects for a flow: `DIRECT`, `PROXY` (the selected endpoint), `REJECT` /
`REJECT-DROP`, a named Policy Group, or an endpoint.
_Avoid_: Node choice, policy action

**Policy Group**:
A named Mihomo-style collection of endpoints, other Policy Groups, `DIRECT`, `PROXY`, `REJECT`, or
`REJECT-DROP`. A `select` group exposes a manually chosen member; automatic group types pick a
member from the same list. Rules name a Policy Group and resolution walks the group graph to an
endpoint.
_Avoid_: Proxy pool, node list, strategy set

**GLOBAL Policy Group**:
The built-in `select` Policy Group containing every endpoint, user Policy Group, `DIRECT`, and
`REJECT`; the legacy `PROXY` alias is included for a legacy single-server configuration or when
both endpoints and user Policy Groups are empty.
`global` Routing Mode dials the selected member of `GLOBAL`.
_Avoid_: Global proxy, default group

**Subscription Rules**:
The routing rules carried by the current Mihomo profile or feed, kept separate from operator-authored
local rules and replaced only by a successful refresh or an explicit Mihomo import.
_Avoid_: Remote policy, provider rules, inherited rules

**DNS Enhanced Mode**:
How the client's local resolver answers queries and recovers a domain for inbound connections:
`normal` resolves and caches answers without recording IP-to-domain mappings or recovering domains,
`redir-host` records a bounded IP-to-domain mapping, and `fake-ip` returns a synthetic address that
maps back to the requested domain.
_Avoid_: DNS mode switch, fake DNS toggle

**Redir-Host Mapping**:
A bounded IP-to-domain association built from global-unicast A/AAAA answers returned by the client's
local resolver; its lifetime is bounded by a fixed 10-minute grace window and LRU eviction, not by
the DNS answer TTL, and it records the most recent domain for an address.
_Avoid_: Domain Association, reverse DNS, host cache

**Fake-IP**:
A synthetic address from the configured pool assigned to one hostname so an inbound connection to
that address recovers the hostname before rule matching; the host-to-address mapping is independent
of DNS TTL and bounded by LRU eviction.
_Avoid_: Synthetic DNS, virtual address, TUN address

**Sniffer**:
Bounded inspection of the initial TCP payload (TLS ClientHello SNI, HTTP/1 Host or absolute URI,
HTTP/2 authority) before rule matching to recover or override a hostname for TCP connections,
including pure-IP targets and DNS-mapped connections permitted by `force-dns-mapping`.
_Avoid_: Deep packet inspection, DNS snooping, protocol probe

**Rule Host**:
The hostname a domain rule matches against: the sniffed host when sniffing produced one, otherwise
the recovered or protocol-supplied host.
_Avoid_: Sniffed domain, connection host

**Default Resolver**:
The resolver role that applies `nameserver`, `fallback`, `fallback-filter`, and `nameserver-policy`
for rule GEOIP resolution, fake-ip real resolution, and direct dialing when no dedicated direct
resolver is configured.
_Avoid_: Main DNS, tunnel DNS

**Direct Resolver**:
The resolver role used for DIRECT outbound dialing and DIRECT health probes: `direct-nameserver`
when configured (with `direct-nameserver-follow-policy` deciding whether `nameserver-policy` still
applies), otherwise the Default Resolver.
_Avoid_: Bootstrap DNS, fallback DNS

**Proxy Server Resolver**:
The resolver role used for proxy endpoint hostnames, control-plane fetches, and VLAN bootstrap:
`proxy-server-nameserver-policy` overrides matched domains, `proxy-server-nameserver` applies when
configured, and otherwise the Default Resolver.
_Avoid_: Bootstrap DNS, node DNS

### Client Resource Profiles

**Resource Profile**:
A startup-selected resource budget for the client: `soft` for routers with ample memory and
disk, `hard` for memory-constrained routers. It caps settings and working sets; it never rewrites
operator configuration.
_Avoid_: Mode, tier, performance preset

**Soft Router**:
A router with enough memory and disk to run larger caches, buffers, connection counts, and rule
sets without memory pressure.
_Avoid_: x86 router, server

**Hard Router**:
A memory-constrained router, typically 128–255 MiB RAM (`auto` selects `hard` below 256 MiB),
that keeps working sets and concurrency small.
_Avoid_: Low-end, embedded mode

### Desktop and Mobile Client

**Client Ingress Mode**:
The mechanism an endpoint device uses to steer local application traffic into the client data
plane: **System Proxy Mode** directs cooperative apps to loopback HTTP/SOCKS listeners without
privilege escalation, while **TUN Mode** captures device-wide IP datagrams through a virtual
network interface.
_Avoid_: Global mode, routing mode

**Socket Protection**:
The platform-level exemption applied to each upstream socket initiated by the client before packet
transmission while **TUN Mode** is active, ensuring proxy and direct outbound traffic bypasses the
virtual interface instead of looping back into it.
_Avoid_: Firewall bypass, route hijack

**Privileged TUN Helper**:
A minimal elevated host component on desktop platforms without an unprivileged system VPN API; it
owns only virtual interface creation, host route and DNS steering, and deterministic restoration
when **TUN Mode** stops or the unprivileged client exits.
_Avoid_: Client daemon, embedded root UI

## DDNS

**DDNS Family Synchronization**:
Successful detection of a public address and synchronization of its DNS record. Both occur in the
current reconciliation round.
_Avoid_: Client reachability, historical address

**DDNS Health**:
The status of DDNS reconciliation. It is up when a family completes DDNS Family Synchronization in
the current round.
_Avoid_: Universal client availability

## Web Demo

**Demo Runtime**:
An explicit Web build/runtime that uses the formal XP page tree with an in-memory mock backend and
never falls back to a live backend.
_Avoid_: Demo mode query switch, fake page tree

**Demo Scene**:
A deterministic dataset and fault profile selected by the Demo URL and rebuilt in memory.
_Avoid_: Demo fixture page, saved demo workspace

**Demo Persona**:
A simulated authentication state used to exercise the formal permission surface, such as
administrator or unauthenticated.
_Avoid_: Demo role, demo account

**Demo Inspector**:
The local-only control surface for Demo scene, persona, network, data, actions and share state.
_Avoid_: Product settings, query-string toolbar

**Demo Share State**:
The allowlisted URL parameters that reproduce a Demo scene, persona, fault profile and product page
without carrying secrets or mutation payloads.
_Avoid_: Serialized demo state, shareable credentials

## Web Admin

**Primary Backend**:
The single same-cluster HTTPS node origin that receives the browser's API and status-stream
requests for the current Web/PWA session.
_Avoid_: Service node, current node, automatic failover node

**Backend Candidate**:
A same-cluster HTTPS origin already known to the browser from the current page, an authenticated
node profile, or an approved static-console runtime policy and eligible for manual selection.
_Avoid_: Arbitrary backend, relay node

**Pre-auth Backend Selection**:
A temporary Primary Backend choice made on the Login page before admin-token verification; it
becomes durable only after authentication succeeds.
_Avoid_: Login server switch, automatic failover

**Panel**:
The Web Admin view of exactly one resource — one endpoint, one node or one user — reached from
that resource's list in the primary navigation.
_Avoid_: Detail page, console, drawer, tab

**Endpoint Panel**:
The Panel for exactly one endpoint, identified by its endpoint id, presenting that endpoint's
configuration and its Endpoint Probe evidence as Panel Tabs.
_Avoid_: Endpoint detail page, probe page, endpoint console

**Panel Tab**:
One selectable view inside a Panel. Its selection is addressable state of that Panel rather than a
separate page, and it follows the administrator when switching between Panels of the same kind.
_Avoid_: Sub-page, section, step, route

## Native Data Plane

**xp-proxy**:
XP 的独立 Rust 代理数据面程序；在对比测试中以正式程序名区分于 Xray。
_Avoid_: 将 native、native64 当作正式程序名称

**Mainline Performance Baseline**:
与候选程序同场测量的主干 xp-proxy 对照程序；其版本在一次测试期间保持固定。
_Avoid_: 历史性能数值、最近发布版本

**Performance Gate Waiver**:
人工允许某个 PR 不受性能测试结论阻止合并的决定；不改变测试执行、真实结果或结果有效性。
_Avoid_: 跳过性能测试、性能通过

**Invalidated Performance Result**:
被人明确作废、保留原始记录但不再参与有效结果汇总或复用的一次性能测试结果。
_Avoid_: 测试失败、版本禁测、门禁豁免

**Performance Sample**:
一次性能验收中独立完成的冷/热成对测量；每个 sample 使用自己的缓存命名空间，因此
不与其他 sample 或上一次 attempt 共享缓存。
_Avoid_: 重试、平均值

**Required Gate**:
合并前必须成功的检查集合；只有 Required Gate 受墙钟预算约束，验收测量与发布流程不受。
_Avoid_: 全部 CI、建议检查

**Resource Evidence**:
在 128 MiB/no-swap cgroup 内针对某个精确 commit 取得的内存与吞吐证明，以及绑定该证明
与其工作负载日志的摘要。
_Avoid_: 性能测试、历史基线报告

**Resource Evidence Provenance**:
与一份 **Resource Evidence** 随同校验并保留的来源记录，用于证明该证据产自受保护主分支
对同一精确 commit 的已成功验证运行，而非手工拼接或跨分支搬运的文件。
_Avoid_: 证据提交、手工签名 commit

**Measurement Cache**:
按运行与 attempt 命名、仅服务于单次验收测量、事后必须回收的 Actions 缓存条目。
_Avoid_: 共享构建缓存、长期缓存

**Control Plane**:
The XP authority that stores and coordinates cluster, endpoint, user and membership state. It
produces the complete desired snapshot for a node's data plane.
_Avoid_: The process that accepts proxy traffic

**Data Plane**:
The runtime that accepts external proxy sessions, authenticates them, forwards traffic and reports
runtime state. In this topic the native data plane is `xp-proxy`; Xray remains a separate data-plane
implementation.
_Avoid_: Control plane, endpoint metadata

**Proxy Snapshot**:
A complete, versioned description of the listener, user, protocol, fallback and runtime settings
that XP authoritatively publishes to the local data plane.
_Avoid_: Partial config patch, local proxy cache

**Managed TLS Fallback**:
The loopback HTTPS path a managed-default XHTTP endpoint uses to terminate unauthenticated TLS and
serve `/generate_204`, signed control-plane Mesh ingress, and camouflage routing.
_Avoid_: REALITY dest, canary upstream, proxy fallback

**VLESS HTTPS Canary**:
The XP-owned loopback TLS server that implements the Managed TLS Fallback and owns its certificate
for the node's access host.
_Avoid_: Managed endpoint, upstream server

**Activation Readiness**:
The condition a runtime establishes through its own activation: an active Proxy Snapshot generation
with its listeners bound. It excludes capabilities derived from external inputs, such as a Managed
TLS Fallback certificate.
_Avoid_: Service ready, fallback ready, healthy node

**Membership**:
The association that grants one user access through one endpoint on one node. Credentials, quota
accounting and **Traffic Sample** attribution all share this unit.
_Avoid_: Subscription, access grant, user list entry

**Traffic Sample**:
One observation of the cumulative uplink and downlink byte counters of the **Memberships** in its
**Traffic Source**'s **Traffic Scope** on a node. Its value comes from a **Traffic Source**, never
from the query window that later reads it.
_Avoid_: Traffic row, usage record, metrics scrape

**Traffic Source**:
The data plane implementation a **Traffic Sample** is read from, either Xray or `xp-proxy`.
Samples from two sources are never summed into one series.
_Avoid_: Stats backend, metrics endpoint

**Traffic Scope**:
The set of **Memberships** a **Traffic Source** can attribute byte counters to, as declared by the
data plane itself. It is not inferred from endpoint kind, reachability or subscription state.
_Avoid_: Coverage (Repository), supported endpoints, sampling state

**Uncounted Membership**:
A current **Membership** outside its node's **Traffic Source**'s **Traffic Scope** when that source
answered its sample. Its bytes are not known to traffic analytics; it is not a zero-traffic
membership. A source that could not answer (`unavailable` / `unsupported`) produces unknown values,
not lower bounds.
_Avoid_: Unsupported membership, zero-traffic membership

**Traffic Lower Bound**:
A node or user traffic total that sums only the **Memberships** in the current **Traffic Scope**
while an **Uncounted Membership** exists. It is incomplete, and it is never reported as a complete
zero.
_Avoid_: Partial sample, estimated traffic

**Sampling State**:
Whether the current **Traffic Source** can produce a valid **Traffic Sample**: active when it can,
unavailable when the source exists but cannot be read now, and unsupported when that source cannot
report per-**Membership** counters at all. It describes whether the source answered, not whether its
**Traffic Scope** covers every **Membership**.
_Avoid_: Zero traffic, empty result, error flag

**Quota Ban**:
A node-local **Membership** state written by that node's quota worker when the user exhausts the
shared node quota in the current cycle. It is not cluster state; cycle rollover or auto-unban clears
it.
_Avoid_: Disabled user, global ban, Raft entitlement

**Effective Membership**:
A **Membership** that is not under a **Quota Ban**; this is the set a node's data plane is authorized
to accept.
_Avoid_: Enabled grant, active user

**Ingress Runtime**:
The single node-local choice of which data plane implementation, Xray or `xp-proxy`, serves that
node's ingress. It is persisted on the node and never derived from cluster state.
_Avoid_: Endpoint owner, installed binary, cluster runtime

**Ingress Owner**:
The data plane implementation an endpoint resolves to, derived from the node's **Ingress Runtime**
and that endpoint's protocol (its kind and, where applicable, its transport). Exactly one owner may
hold an endpoint port at a time.
_Avoid_: Runtime selection, per-endpoint mode, active process

**Hysteria2 Endpoint**:
An **Endpoint** served by the native data plane over QUIC/UDP, with one listening port and an
optional **Hysteria2 Port Range**.
_Avoid_: HY2 node, QUIC endpoint

**Hysteria2 Auth Identity**:
The `user:password` pair one **Membership** presents to a **Hysteria2 Endpoint**; the previous
password stops authenticating new sessions when the user's credential epoch advances.
_Avoid_: Endpoint password, shared secret

**Hysteria2 Port Range**:
The UDP port interval a client may hop across while the **Hysteria2 Endpoint** still listens on one
port.
_Avoid_: Listen range, firewall range

**Hysteria2 Masquerade**:
The ordinary website response an unauthenticated HTTP/3 request receives from a **Hysteria2
Endpoint**.
_Avoid_: Fallback, camouflage page

**Hysteria2 Certificate Mode**:
Whether a **Hysteria2 Endpoint** presents the node's managed canary certificate or a stable
self-signed certificate pinned by the subscription.
_Avoid_: TLS mode, cert source

**Hysteria2 Outbound**:
The `xp-proxy` client mode that forwards one local fixed target through a remote **Hysteria2
Endpoint**.
_Avoid_: Hysteria2 client, SOCKS mode

**Generation**:
The durable XP ordering value attached to a Proxy Snapshot. It lets XP and `xp-proxy` distinguish
the current snapshot, a stale snapshot and an explicitly authorized rollback.
_Avoid_: Process start time, request id

**Prepared Generation**:
A candidate snapshot that passed validation but does not yet own a public listener or accept new
external sessions.
_Avoid_: Ready ingress, active generation

**Active Generation**:
The snapshot whose listeners currently own their endpoint ports and are authorized to accept new
sessions.
_Avoid_: Prepared generation, installed release

**Drain**:
The bounded lifecycle period during which a data plane stops accepting new sessions while existing
sessions finish or are closed at the confirmed deadline.
_Avoid_: Immediate stop, automatic failback

**Listener Self-test**:
A data-plane-owned authenticated roundtrip against a listener at activation time, using a real
client identity and a loopback-only target, so that a bound port proves it speaks its protocol.
_Avoid_: Health probe, port-open check, external probe target

**Usable Ingress Point**:
An endpoint with explicit native owner, verified node capability, current active generation, all
listeners bound, listener self-test passed where the protocol defines one, and proof that no other
runtime owns the same port.
_Avoid_: Binary present, service process alive

**Compatibility Baseline**:
The exact Xray/Mihomo versions and fixtures against which native protocol and deployment behavior
are accepted. Current native design evidence is bound to Xray `26.3.27` and Mihomo `v1.19.29`.
_Avoid_: Any recent client, version range without fixtures

## Resource Monitoring

**Resource Domain**:
The boundary XP samples as one unit: CPU, memory, swap, filesystem capacity and inodes, and
attributable disk I/O. It is the host on a host-managed node and the container cgroup on a cgroup
node, never an arbitrary process.
_Avoid_: Machine, system panel, host metrics

**Managed Runtime Stack**:
The fixed set of processes XP supervises on a node: `xp`, the selected ingress runtime (`xray` or
`xp-proxy`), `cloudflared`, and the XP-owned canary. The set is structural; discovery never
enumerates any other process.
_Avoid_: Monitored process list, sidecar set, runtime inventory

**Resource Sample**:
One bounded point-in-time reading of a node's Resource Domain and Managed Runtime Stack, taken at
the supported 15-second sampling interval. Metrics Publication exports the current sample only.
_Avoid_: Metrics scrape, time-series point, probe result

**Measurement Capability**:
The explicit supported, partial or unsupported ability to provide one named measurement. An
unreadable measurement is never represented as zero; the published capability series projects
it to 0 or 1.
_Avoid_: Best-effort zero, permission error as utilization

## Metrics Publication

**Metrics Publication**:
The bounded read-only export that lets an external collector scrape one node's current Resource
Sample, together with the directory of scrape targets that each node derives from its own
DesiredState node records. It carries no history and owns no retention.
_Avoid_: Metrics platform, exporter stack, TSDB

**Scrape Credential**:
The read-only cluster-wide credential: the collector holds its plaintext, while every node holds
only its node-local argon2id hash. It authorizes Metrics Publication and grants nothing else.
_Avoid_: Admin token, per-node API key, proxy credential

**Metrics Target**:
A node eligible for scraping: a DesiredState Node with a registered HTTPS `api_base_url` and
the publication capability. Eligibility is a cluster-record fact, never a liveness claim.
_Short form_: scrape target.
_Avoid_: Monitoring node, live host, scrape host, Target Node

**Scrape Target Directory**:
A node-served service discovery document that lists Metrics Targets with their scrape labels,
built from that node's own DesiredState node records.
_Short form_: target directory.
_Avoid_: Static target list, inventory file, config export

## Node Connections

**Connection Count**:
The number of TCP sockets in one Connection Class from one sampling pass.
_Avoid_: Active connection, session count

**Connection Total**:
The same-pass sum of all Connection Classes for one node; a lower bound when the sample is
`truncated` or a class was not observed. It stays a node-level historical fact when endpoint detail
is filtered.
_Avoid_: Aggregate connection, session total

**Connection Class**:
One mutually exclusive attribution category of a sampled connection: `inbound`, `control_plane`,
`outbound_runtime`, or `outbound_other`.
_Avoid_: Connection type, traffic direction

**Inbound Connection**:
An `ESTABLISHED` TCP socket whose local port is a business endpoint listen port.
_Avoid_: Accepted session, online connection

**Outbound Connection**:
An `ESTABLISHED` TCP socket that is neither an Inbound Connection nor a Control-plane Connection;
it is attributed to `outbound_runtime` or `outbound_other`.
_Avoid_: Egress session, user connection

**Control-plane Connection**:
A connection whose matching local or remote side equals a configured XP API, Xray API, or Reverse
listener; an accepted socket matches its local side, an initiated socket its remote side, and a
wildcard listen address matches any local address. Classes resolve by fixed precedence: inbound,
control plane, ingress-runtime UID, remaining UID.
_Avoid_: API call, internal session

**Connection Rollup**:
The min/avg/max/sample-count aggregate of connection samples inside one Connection Bucket.
_Avoid_: Average session, connection total

**Connection Bucket**:
One fixed-resolution time slot of a connection series. Every Connection Rollup belongs to exactly
one bucket. A bucket that no sample falls into is absent from a total/class/subject rollup series
rather than reported as zero; dense per-endpoint count series still carry zero buckets.
_Avoid_: Data point, sample slot
