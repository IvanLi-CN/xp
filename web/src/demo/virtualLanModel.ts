import {
	errorResponse,
	jsonResponse,
} from "../../.storybook/mocks/mockResponses";
import type {
	AdminExportedSubnet,
	AdminPeerCandidate,
	AdminVirtualLan,
	AdminVirtualLanPeer,
} from "../api/adminVirtualLans";
import { fixtureCatalog } from "../fixture-policy/catalog";
import type { DemoControls } from "./shareState";
import type { DemoState } from "./types";

const KEY_HOME_GW = "AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE";
const KEY_MACBOOK = "AgICAgICAgICAgICAgICAgICAgICAgICAgICAgICAgI";
const KEY_OFFICE_GW = "AwMDAwMDAwMDAwMDAwMDAwMDAwMDAwMDAwMDAwMDAwM";
const KEY_CAND_STUDIO = "BAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQ";
const KEY_CAND_TRAVEL = "BQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQUFBQU";

const VLAN_ID_RE = /^[a-z0-9][a-z0-9_-]{0,63}$/;
const PEER_KEY_RE = /^[A-Za-z0-9_-]{43}$/;

function parseIpv4Cidr(cidr: string): { base: number; prefix: number } | null {
	const [addr, maskStr] = cidr.split("/");
	if (!addr || !maskStr || !/^\d+$/.test(maskStr)) return null;
	const prefix = Number(maskStr);
	if (prefix < 0 || prefix > 32) return null;
	const parts = addr.split(".");
	if (parts.length !== 4) return null;
	let value = 0;
	for (const part of parts) {
		if (!/^\d+$/.test(part)) return null;
		const octet = Number(part);
		if (octet < 0 || octet > 255) return null;
		value = ((value << 8) | octet) >>> 0;
	}
	const mask = prefix === 0 ? 0 : (0xffffffff << (32 - prefix)) >>> 0;
	return { base: (value & mask) >>> 0, prefix };
}

function formatIpv4(value: number): string {
	return [
		(value >>> 24) & 0xff,
		(value >>> 16) & 0xff,
		(value >>> 8) & 0xff,
		value & 0xff,
	].join(".");
}

function ipv4CidrsOverlap(a: string, b: string): boolean {
	const pa = parseIpv4Cidr(a);
	const pb = parseIpv4Cidr(b);
	if (!pa || !pb) return false;
	const minPrefix = Math.min(pa.prefix, pb.prefix);
	const mask = minPrefix === 0 ? 0 : (0xffffffff << (32 - minPrefix)) >>> 0;
	return (pa.base & mask) >>> 0 === (pb.base & mask) >>> 0;
}

function allocateIpv4(cidr: string, used: Set<string>): string | null {
	const parsed = parseIpv4Cidr(cidr);
	if (!parsed || parsed.prefix > 29) return null;
	const hostCount = 2 ** (32 - parsed.prefix);
	for (let offset = 1; offset < hostCount - 1; offset += 1) {
		const candidate = formatIpv4((parsed.base + offset) >>> 0);
		if (!used.has(candidate)) return candidate;
	}
	return null;
}

function ipv6PrefixBase(cidr: string): string | null {
	const [addr] = cidr.split("/");
	if (!addr || !addr.includes(":")) return null;
	return addr.replace(/::$/, "::");
}

function allocateIpv6(cidr: string, used: Set<string>): string | null {
	const base = ipv6PrefixBase(cidr);
	if (!base) return null;
	for (let host = 1; host < 255; host += 1) {
		const candidate = base.endsWith("::")
			? `${base}${host.toString(16)}`
			: `${base}:${host.toString(16)}`;
		if (!used.has(candidate)) return candidate;
	}
	return null;
}

function isIpv6Cidr(cidr: string): boolean {
	return cidr.includes(":");
}

function subnetListOverlaps(
	existing: AdminExportedSubnet[],
	next: AdminExportedSubnet[],
): boolean {
	for (const a of existing) {
		for (const b of next) {
			if (isIpv6Cidr(a.cidr) !== isIpv6Cidr(b.cidr)) continue;
			if (isIpv6Cidr(a.cidr)) {
				if (a.cidr.toLowerCase() === b.cidr.toLowerCase()) return true;
			} else if (ipv4CidrsOverlap(a.cidr, b.cidr)) {
				return true;
			}
		}
	}
	return false;
}

export function createDemoVirtualLanHandler(
	seed: DemoState,
	controls: DemoControls,
) {
	const node0 = seed.nodes[0]?.id ?? fixtureCatalog.nodeId.fixture32();
	const node1 = seed.nodes[1]?.id ?? fixtureCatalog.nodeId.fixture36();
	const node2 = seed.nodes[2]?.id ?? node1;
	const user0 = seed.users[0]?.id ?? fixtureCatalog.identifier.userPrimary();
	const user1 = seed.users[1]?.id ?? user0;
	const userIds = new Set(seed.users.map((user) => user.id));
	const unreachableNodes = controls.scene === "incident" ? [node2] : [];

	const vlans = new Map<string, AdminVirtualLan>();
	const peers = new Map<string, AdminVirtualLanPeer>();
	const candidates: AdminPeerCandidate[] = [];
	const hubUsers = new Map<string, Set<string>>([
		[node0, new Set([user0, user1])],
		[node1, new Set([user0, user1])],
		[node2, new Set()],
	]);
	let nextPeerNum = 10;

	if (controls.scene !== "empty") {
		vlans.set("vlan-home", {
			vlan_id: "vlan-home",
			name: "Home & Lab Overlay",
			virtual_ipv4_cidr: "100.64.10.0/24",
			virtual_ipv6_cidr: "fd7a:115c:a1e0:10::/64",
			hub_node_id: node0,
			payload_mtu: 1380,
		});
		vlans.set("vlan-office", {
			vlan_id: "vlan-office",
			name: "Office Branch",
			virtual_ipv4_cidr: "100.64.20.0/24",
			virtual_ipv6_cidr: null,
			hub_node_id: node1,
			payload_mtu: 1360,
		});
		peers.set("peer-home-gw", {
			peer_id: "peer-home-gw",
			vlan_id: "vlan-home",
			user_id: user0,
			name: "Home OpenWrt Gateway",
			public_key: KEY_HOME_GW,
			virtual_ipv4: "100.64.10.1",
			virtual_ipv6: "fd7a:115c:a1e0:10::1",
			exported_subnets: [
				{
					cidr: "192.168.31.0/24",
					label: "Home LAN",
					snat_mode: "masquerade",
				},
				{
					cidr: "fd7a:115c:31::/64",
					label: "Home IPv6",
					snat_mode: "preserve_source",
				},
			],
		});
		peers.set("peer-macbook", {
			peer_id: "peer-macbook",
			vlan_id: "vlan-home",
			user_id: user0,
			name: "MacBook Pro",
			public_key: KEY_MACBOOK,
			virtual_ipv4: "100.64.10.2",
			virtual_ipv6: "fd7a:115c:a1e0:10::2",
			exported_subnets: [],
		});
		peers.set("peer-office-gw", {
			peer_id: "peer-office-gw",
			vlan_id: "vlan-office",
			user_id: user1,
			name: "Office Router",
			public_key: KEY_OFFICE_GW,
			virtual_ipv4: "100.64.20.1",
			virtual_ipv6: null,
			exported_subnets: [
				{
					cidr: "10.10.0.0/24",
					label: "Office LAN",
					snat_mode: "masquerade",
				},
			],
		});
		candidates.push(
			{
				user_id: user0,
				public_key: KEY_CAND_STUDIO,
				peer_name: "Mac Studio",
				version: "0.2.0",
				first_seen_at: fixtureCatalog.timestamp.baseline(),
				last_seen_at: fixtureCatalog.timestamp.recent(),
				observed_node_ids: [node0, node1],
			},
			{
				user_id: user1,
				public_key: KEY_CAND_TRAVEL,
				peer_name: "Travel Laptop",
				version: "0.2.0",
				first_seen_at: fixtureCatalog.timestamp.baseline(),
				last_seen_at: fixtureCatalog.timestamp.recent(),
				observed_node_ids: [node1],
			},
		);
	}

	function peersOf(vlanId: string): AdminVirtualLanPeer[] {
		return [...peers.values()]
			.filter((peer) => peer.vlan_id === vlanId)
			.sort((a, b) => a.peer_id.localeCompare(b.peer_id));
	}

	function validatePoolOverlap(
		vlanId: string,
		v4?: string | null,
		v6?: string | null,
	): Response | null {
		for (const other of vlans.values()) {
			if (other.vlan_id === vlanId) continue;
			if (
				v4 &&
				other.virtual_ipv4_cidr &&
				ipv4CidrsOverlap(v4, other.virtual_ipv4_cidr)
			) {
				return errorResponse(
					409,
					"virtual_cidr_overlap",
					`IPv4 pool overlaps with ${other.vlan_id}.`,
				);
			}
			if (
				v6 &&
				other.virtual_ipv6_cidr &&
				v6.toLowerCase() === other.virtual_ipv6_cidr.toLowerCase()
			) {
				return errorResponse(
					409,
					"virtual_cidr_overlap",
					`IPv6 pool overlaps with ${other.vlan_id}.`,
				);
			}
		}
		return null;
	}

	function validateExports(
		vlan: AdminVirtualLan,
		vlanId: string,
		excludePeerId: string | null,
		subnets: AdminExportedSubnet[],
	): Response | null {
		for (const subnet of subnets) {
			if (isIpv6Cidr(subnet.cidr) && !vlan.virtual_ipv6_cidr) {
				return errorResponse(
					400,
					"subnet_family_mismatch",
					`Subnet ${subnet.cidr} requires an IPv6 virtual pool.`,
				);
			}
			if (!isIpv6Cidr(subnet.cidr) && !vlan.virtual_ipv4_cidr) {
				return errorResponse(
					400,
					"subnet_family_mismatch",
					`Subnet ${subnet.cidr} requires an IPv4 virtual pool.`,
				);
			}
		}
		for (const other of peersOf(vlanId)) {
			if (other.peer_id === excludePeerId) continue;
			if (subnetListOverlaps(other.exported_subnets, subnets)) {
				return errorResponse(
					409,
					"virtual_cidr_overlap",
					`Exported subnet overlaps with peer ${other.peer_id}.`,
				);
			}
		}
		return null;
	}

	return async (request: Request, url: URL): Promise<Response | null> => {
		const path = url.pathname;
		const method = request.method;

		if (path === "/api/admin/virtual-lans/candidates" && method === "GET") {
			const filterUser = url.searchParams.get("user_id");
			const items = filterUser
				? candidates.filter((item) => item.user_id === filterUser)
				: candidates;
			return jsonResponse({
				items: structuredClone(items),
				unreachable_nodes: [...unreachableNodes],
				partial: unreachableNodes.length > 0,
			});
		}

		const userCandidates = path.match(
			/^\/api\/admin\/users\/([^/]+)\/vlan-candidates$/,
		);
		if (userCandidates && method === "GET") {
			const userId = decodeURIComponent(userCandidates[1]);
			if (!userIds.has(userId)) {
				return errorResponse(404, "not_found", `Unknown user: ${userId}.`);
			}
			return jsonResponse({
				items: structuredClone(
					candidates.filter((item) => item.user_id === userId),
				),
				unreachable_nodes: [...unreachableNodes],
				partial: unreachableNodes.length > 0,
			});
		}

		const revokeMatch = path.match(
			/^\/api\/admin\/users\/([^/]+)\/vlan-peers\/revoke-key$/,
		);
		if (revokeMatch && method === "POST") {
			const userId = decodeURIComponent(revokeMatch[1]);
			const body = (await request.json()) as { public_key?: string };
			const key = body.public_key?.trim() ?? "";
			const revoked: string[] = [];
			for (const [peerId, peer] of peers.entries()) {
				if (peer.user_id === userId && peer.public_key === key) {
					peers.delete(peerId);
					revoked.push(peerId);
				}
			}
			revoked.sort();
			return jsonResponse({
				user_id: userId,
				public_key: key,
				revoked_peer_ids: revoked,
			});
		}

		if (path === "/api/admin/virtual-lans" && method === "GET") {
			const items = [...vlans.values()]
				.sort((a, b) => a.vlan_id.localeCompare(b.vlan_id))
				.map((vlan) => ({
					...structuredClone(vlan),
					peer_count: peersOf(vlan.vlan_id).length,
				}));
			return jsonResponse({ items });
		}

		if (path === "/api/admin/virtual-lans" && method === "POST") {
			const body = (await request.json()) as Partial<AdminVirtualLan>;
			const vlanId = body.vlan_id?.trim() ?? "";
			if (!VLAN_ID_RE.test(vlanId)) {
				return errorResponse(400, "invalid_request", "Invalid vlan_id format.");
			}
			if (vlans.has(vlanId)) {
				return errorResponse(
					409,
					"conflict",
					`Virtual LAN ${vlanId} already exists.`,
				);
			}
			const v4 = body.virtual_ipv4_cidr?.trim() || null;
			const v6 = body.virtual_ipv6_cidr?.trim() || null;
			if (!v4 && !v6) {
				return errorResponse(
					400,
					"invalid_request",
					"Enable at least one IPv4 or IPv6 virtual pool.",
				);
			}
			const overlap = validatePoolOverlap(vlanId, v4, v6);
			if (overlap) return overlap;
			const vlan: AdminVirtualLan = {
				vlan_id: vlanId,
				name: body.name?.trim() || vlanId,
				virtual_ipv4_cidr: v4,
				virtual_ipv6_cidr: v6,
				hub_node_id: body.hub_node_id?.trim() || node0,
				payload_mtu: body.payload_mtu ?? 1380,
			};
			vlans.set(vlanId, vlan);
			return jsonResponse({ vlan: structuredClone(vlan) });
		}

		const vlanMatch = path.match(/^\/api\/admin\/virtual-lans\/([^/]+)$/);
		if (vlanMatch) {
			const vlanId = decodeURIComponent(vlanMatch[1]);
			const vlan = vlans.get(vlanId);
			if (!vlan) {
				return errorResponse(404, "not_found", `Unknown VLAN: ${vlanId}.`);
			}
			if (method === "GET") {
				return jsonResponse({
					vlan: structuredClone(vlan),
					peers: structuredClone(peersOf(vlanId)),
				});
			}
			if (method === "PATCH") {
				const body = (await request.json()) as Partial<AdminVirtualLan>;
				const nextV4 = body.virtual_ipv4_cidr?.trim();
				const nextV6 = body.virtual_ipv6_cidr?.trim();
				if (nextV4 && vlan.virtual_ipv4_cidr) {
					return errorResponse(
						400,
						"invalid_request",
						"Existing IPv4 CIDR pool cannot be changed.",
					);
				}
				if (nextV6 && vlan.virtual_ipv6_cidr) {
					return errorResponse(
						400,
						"invalid_request",
						"Existing IPv6 CIDR pool cannot be changed.",
					);
				}
				const overlap = validatePoolOverlap(vlanId, nextV4, nextV6);
				if (overlap) return overlap;
				if (nextV4 && !vlan.virtual_ipv4_cidr) {
					const used = new Set<string>();
					for (const peer of peersOf(vlanId)) {
						const assigned = allocateIpv4(nextV4, used);
						if (!assigned) {
							return errorResponse(
								409,
								"conflict",
								"Insufficient IPv4 pool addresses for backfill.",
							);
						}
						peer.virtual_ipv4 = assigned;
						used.add(assigned);
					}
					vlan.virtual_ipv4_cidr = nextV4;
				}
				if (nextV6 && !vlan.virtual_ipv6_cidr) {
					const used = new Set<string>();
					for (const peer of peersOf(vlanId)) {
						const assigned = allocateIpv6(nextV6, used);
						if (!assigned) {
							return errorResponse(
								409,
								"conflict",
								"Insufficient IPv6 pool addresses for backfill.",
							);
						}
						peer.virtual_ipv6 = assigned;
						used.add(assigned);
					}
					vlan.virtual_ipv6_cidr = nextV6;
				}
				if (body.name?.trim()) vlan.name = body.name.trim();
				if (typeof body.payload_mtu === "number") {
					vlan.payload_mtu = body.payload_mtu;
				}
				if (body.hub_node_id?.trim()) {
					vlan.hub_node_id = body.hub_node_id.trim();
				}
				const allowed = hubUsers.get(vlan.hub_node_id) ?? new Set<string>();
				const missing = peersOf(vlanId)
					.filter((peer) => !allowed.has(peer.user_id))
					.map((peer) => peer.peer_id);
				return jsonResponse({
					vlan: structuredClone(vlan),
					peers_missing_hub_membership: missing,
				});
			}
			if (method === "DELETE") {
				vlans.delete(vlanId);
				for (const peer of peersOf(vlanId)) peers.delete(peer.peer_id);
				return jsonResponse({ deleted: true });
			}
		}

		const peersRoot = path.match(
			/^\/api\/admin\/virtual-lans\/([^/]+)\/peers$/,
		);
		if (peersRoot && method === "POST") {
			const vlanId = decodeURIComponent(peersRoot[1]);
			const vlan = vlans.get(vlanId);
			if (!vlan) {
				return errorResponse(404, "not_found", `Unknown VLAN: ${vlanId}.`);
			}
			const body = (await request.json()) as {
				user_id?: string;
				public_key?: string;
				name?: string;
				virtual_ipv4?: string;
				virtual_ipv6?: string;
				exported_subnets?: AdminExportedSubnet[];
			};
			const userId = body.user_id?.trim() ?? "";
			const publicKey = body.public_key?.trim() ?? "";
			if (!PEER_KEY_RE.test(publicKey)) {
				return errorResponse(
					400,
					"invalid_request",
					"Public key must be 43 unpadded base64url chars.",
				);
			}
			for (const existing of peers.values()) {
				if (existing.public_key === publicKey && existing.user_id !== userId) {
					return errorResponse(
						409,
						"peer_key_owned_by_other_user",
						"Public key is already bound to another user.",
					);
				}
			}
			const allowed = hubUsers.get(vlan.hub_node_id) ?? new Set<string>();
			if (!allowed.has(userId)) {
				return errorResponse(
					409,
					"user_missing_hub_membership",
					`User ${userId} lacks compatible membership on ${vlan.hub_node_id}.`,
				);
			}
			const subnets = body.exported_subnets ?? [];
			const exportErr = validateExports(vlan, vlanId, null, subnets);
			if (exportErr) return exportErr;
			const usedV4 = new Set(
				peersOf(vlanId)
					.map((peer) => peer.virtual_ipv4)
					.filter((ip): ip is string => Boolean(ip)),
			);
			const usedV6 = new Set(
				peersOf(vlanId)
					.map((peer) => peer.virtual_ipv6)
					.filter((ip): ip is string => Boolean(ip)),
			);
			const ipv4 = vlan.virtual_ipv4_cidr
				? body.virtual_ipv4?.trim() ||
					allocateIpv4(vlan.virtual_ipv4_cidr, usedV4)
				: null;
			const ipv6 = vlan.virtual_ipv6_cidr
				? body.virtual_ipv6?.trim() ||
					allocateIpv6(vlan.virtual_ipv6_cidr, usedV6)
				: null;
			const peerId = `peer-demo-${nextPeerNum}`;
			nextPeerNum += 1;
			const peer: AdminVirtualLanPeer = {
				peer_id: peerId,
				vlan_id: vlanId,
				user_id: userId,
				name: body.name?.trim() || peerId,
				public_key: publicKey,
				virtual_ipv4: ipv4,
				virtual_ipv6: ipv6,
				exported_subnets: subnets,
			};
			peers.set(peerId, peer);
			return jsonResponse({ peer: structuredClone(peer) });
		}

		const peerItem = path.match(
			/^\/api\/admin\/virtual-lans\/([^/]+)\/peers\/([^/]+)$/,
		);
		if (peerItem) {
			const vlanId = decodeURIComponent(peerItem[1]);
			const peerId = decodeURIComponent(peerItem[2]);
			const vlan = vlans.get(vlanId);
			const peer = peers.get(peerId);
			if (!vlan || !peer || peer.vlan_id !== vlanId) {
				return errorResponse(404, "not_found", `Unknown peer: ${peerId}.`);
			}
			if (method === "PATCH") {
				const body = (await request.json()) as {
					name?: string;
					virtual_ipv4?: string | null;
					virtual_ipv6?: string | null;
					exported_subnets?: AdminExportedSubnet[];
				};
				if (body.exported_subnets) {
					const exportErr = validateExports(
						vlan,
						vlanId,
						peerId,
						body.exported_subnets,
					);
					if (exportErr) return exportErr;
					peer.exported_subnets = body.exported_subnets;
				}
				if (body.name?.trim()) peer.name = body.name.trim();
				if (body.virtual_ipv4 !== undefined) {
					peer.virtual_ipv4 = body.virtual_ipv4;
				}
				if (body.virtual_ipv6 !== undefined) {
					peer.virtual_ipv6 = body.virtual_ipv6;
				}
				return jsonResponse({ peer: structuredClone(peer) });
			}
			if (method === "DELETE") {
				peers.delete(peerId);
				return jsonResponse({ deleted: true });
			}
		}

		return null;
	};
}
