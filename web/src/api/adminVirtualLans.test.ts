import { afterEach, describe, expect, it, vi } from "vitest";

import { fixtureCatalog } from "../fixture-policy/catalog";
import {
	createAdminVirtualLan,
	createAdminVirtualLanPeer,
	deleteAdminVirtualLan,
	deleteAdminVirtualLanPeer,
	fetchAdminUserVirtualLanCandidates,
	fetchAdminVirtualLan,
	fetchAdminVirtualLanCandidates,
	fetchAdminVirtualLans,
	patchAdminVirtualLan,
	patchAdminVirtualLanPeer,
	revokeAdminUserPeerKey,
} from "./adminVirtualLans";
import type { BackendApiError } from "./backendError";

const SAMPLE_KEY = "AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE";

afterEach(() => {
	vi.restoreAllMocks();
});

describe("adminVirtualLans API client", () => {
	it("fetches and mutates virtual lans with bearer auth", async () => {
		const fetchMock = vi.spyOn(globalThis, "fetch");
		const hubNodeId = fixtureCatalog.nodeId.fixture32();
		const userId = fixtureCatalog.identifier.userPrimary();
		const vlan = {
			vlan_id: "home-lan",
			name: "Home LAN",
			virtual_ipv4_cidr: "100.64.10.0/24",
			virtual_ipv6_cidr: null,
			hub_node_id: hubNodeId,
			payload_mtu: 1380,
		};
		const peer = {
			peer_id: "peer-1",
			vlan_id: "home-lan",
			user_id: userId,
			name: "macbook",
			public_key: SAMPLE_KEY,
			virtual_ipv4: "100.64.10.1",
			virtual_ipv6: null,
			exported_subnets: [
				{
					cidr: "192.168.31.0/24",
					label: "lan",
					snat_mode: "masquerade" as const,
				},
			],
		};

		fetchMock.mockResolvedValueOnce(
			Response.json({ items: [{ ...vlan, peer_count: 1 }] }),
		);
		const list = await fetchAdminVirtualLans("tok");
		expect(list.items).toHaveLength(1);
		expect(fetchMock).toHaveBeenLastCalledWith(
			"/api/admin/virtual-lans",
			expect.objectContaining({
				method: "GET",
				headers: expect.objectContaining({ Authorization: "Bearer tok" }),
			}),
		);

		fetchMock.mockResolvedValueOnce(Response.json({ vlan }));
		const created = await createAdminVirtualLan("tok", {
			vlan_id: "home-lan",
			name: "Home LAN",
			virtual_ipv4_cidr: "100.64.10.0/24",
			hub_node_id: hubNodeId,
			payload_mtu: 1380,
		});
		expect(created).toEqual(vlan);

		fetchMock.mockResolvedValueOnce(Response.json({ vlan, peers: [peer] }));
		const details = await fetchAdminVirtualLan("tok", "home-lan");
		expect(details.peers[0]?.public_key).toBe(SAMPLE_KEY);

		fetchMock.mockResolvedValueOnce(
			Response.json({ vlan, peers_missing_hub_membership: ["peer-1"] }),
		);
		const patched = await patchAdminVirtualLan("tok", "home-lan", {
			hub_node_id: hubNodeId,
		});
		expect(patched.peers_missing_hub_membership).toEqual(["peer-1"]);

		fetchMock.mockResolvedValueOnce(Response.json({ peer }));
		const addedPeer = await createAdminVirtualLanPeer("tok", "home-lan", {
			user_id: userId,
			public_key: SAMPLE_KEY,
			name: "macbook",
		});
		expect(addedPeer.peer_id).toBe("peer-1");

		fetchMock.mockResolvedValueOnce(Response.json({ peer }));
		await patchAdminVirtualLanPeer("tok", "home-lan", "peer-1", {
			name: "macbook-pro",
			virtual_ipv6: null,
		});
		expect(fetchMock).toHaveBeenLastCalledWith(
			"/api/admin/virtual-lans/home-lan/peers/peer-1",
			expect.objectContaining({ method: "PATCH" }),
		);

		fetchMock.mockResolvedValueOnce(Response.json({ deleted: true }));
		await deleteAdminVirtualLanPeer("tok", "home-lan", "peer-1");
		fetchMock.mockResolvedValueOnce(Response.json({ deleted: true }));
		await deleteAdminVirtualLan("tok", "home-lan");
	});

	it("queries candidates, revokes keys, and propagates structured errors", async () => {
		const fetchMock = vi.spyOn(globalThis, "fetch");
		const userId = fixtureCatalog.identifier.userPrimary();
		const nodeId = fixtureCatalog.nodeId.fixture32();
		const candidatePayload = {
			items: [
				{
					user_id: userId,
					public_key: SAMPLE_KEY,
					peer_name: "laptop",
					version: "0.2.0",
					first_seen_at: fixtureCatalog.timestamp.baseline(),
					last_seen_at: fixtureCatalog.timestamp.recent(),
					observed_node_ids: [nodeId],
				},
			],
			unreachable_nodes: [],
			partial: false,
		};

		fetchMock.mockResolvedValueOnce(Response.json(candidatePayload));
		const all = await fetchAdminVirtualLanCandidates("tok", userId);
		expect(all.items).toHaveLength(1);
		expect(fetchMock).toHaveBeenLastCalledWith(
			`/api/admin/virtual-lans/candidates?user_id=${encodeURIComponent(userId)}`,
			expect.objectContaining({ method: "GET" }),
		);

		fetchMock.mockResolvedValueOnce(Response.json(candidatePayload));
		await fetchAdminUserVirtualLanCandidates("tok", userId);
		expect(fetchMock).toHaveBeenLastCalledWith(
			`/api/admin/users/${encodeURIComponent(userId)}/vlan-candidates`,
			expect.objectContaining({ method: "GET" }),
		);

		fetchMock.mockResolvedValueOnce(
			Response.json({
				user_id: userId,
				public_key: SAMPLE_KEY,
				revoked_peer_ids: ["peer-1"],
			}),
		);
		const revoked = await revokeAdminUserPeerKey("tok", userId, SAMPLE_KEY);
		expect(revoked.revoked_peer_ids).toEqual(["peer-1"]);

		fetchMock.mockResolvedValueOnce(
			Response.json(
				{
					error: {
						code: "hub_node_not_eligible",
						message: "target hub is not eligible",
						details: {},
					},
				},
				{ status: 409 },
			),
		);
		await expect(
			createAdminVirtualLan("tok", {
				vlan_id: "bad-hub",
				name: "Bad",
				virtual_ipv4_cidr: "100.64.10.0/24",
				hub_node_id: nodeId,
			}),
		).rejects.toMatchObject({
			status: 409,
			code: "hub_node_not_eligible",
		} satisfies Partial<BackendApiError>);
	});
});
