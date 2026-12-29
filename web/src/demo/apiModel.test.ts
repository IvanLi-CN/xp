import { describe, expect, it } from "vitest";

import {
	type AdminUser,
	AdminUserSchema,
	AdminUserTokenResponseSchema,
	AdminUsersResponseSchema,
} from "../api/adminUsers";
import { createDemoApi } from "./apiModel";
import { DEFAULT_DEMO_CONTROLS } from "./shareState";

describe("demo API model", () => {
	it("creates distinct users and resets tokens without exhausting seeded identities", async () => {
		const api = createDemoApi(DEFAULT_DEMO_CONTROLS);
		const baseUrl = "https://demo.example/api/admin/users";
		const seed = AdminUsersResponseSchema.parse(
			await (await api.handle(new Request(baseUrl))).json(),
		).items;
		const userIds = new Set(seed.map((user) => user.user_id));
		const tokens = new Set(seed.map((user) => user.subscription_token));
		const payload = { display_name: seed[0].display_name };
		const createRequest = () =>
			new Request(baseUrl, {
				method: "POST",
				headers: { "Content-Type": "application/json" },
				body: JSON.stringify(payload),
			});
		let firstCreated: AdminUser | undefined;
		for (let index = 0; index < 4; index += 1) {
			const response = await api.handle(createRequest());
			expect(response.ok).toBe(true);
			const created = AdminUserSchema.parse(await response.json());
			firstCreated ??= created;
			expect(userIds.has(created.user_id)).toBe(false);
			expect(tokens.has(created.subscription_token)).toBe(false);
			userIds.add(created.user_id);
			tokens.add(created.subscription_token);
			const userUrl = `${baseUrl}/${created.user_id}`;
			expect(await (await api.handle(new Request(userUrl))).json()).toEqual(
				created,
			);
			for (let reset = 0; reset < 2; reset += 1) {
				const resetResponse = await api.handle(
					new Request(`${userUrl}/reset-token`, { method: "POST" }),
				);
				expect(resetResponse.ok).toBe(true);
				const token = AdminUserTokenResponseSchema.parse(
					await resetResponse.json(),
				).subscription_token;
				expect(tokens.has(token)).toBe(false);
				tokens.add(token);
				expect(
					(await (await api.handle(new Request(userUrl))).json())
						.subscription_token,
				).toBe(token);
			}
		}
		const users = AdminUsersResponseSchema.parse(
			await (await api.handle(new Request(baseUrl))).json(),
		).items;
		expect(users).toHaveLength(seed.length + 4);
		expect(
			users.filter((user) =>
				seed.some((original) => original.user_id === user.user_id),
			),
		).toEqual(seed);
		const fresh = createDemoApi(DEFAULT_DEMO_CONTROLS);
		expect(await (await fresh.handle(createRequest())).json()).toEqual(
			firstCreated,
		);
	});

	it("keeps mesh config writes consistent with later status reads", async () => {
		const api = createDemoApi(DEFAULT_DEMO_CONTROLS);
		const url = "https://demo.example/api/admin/mesh/config";
		const write = await api.handle(
			new Request(url, {
				method: "PUT",
				headers: { "Content-Type": "application/json" },
				body: JSON.stringify({ enabled: false }),
			}),
		);
		const read = await api.handle(
			new Request("https://demo.example/api/admin/mesh/status"),
		);

		expect(await write.json()).toEqual({ enabled: false });
		expect((await read.json()).cluster_mesh_enabled).toBe(false);
	});

	it("rejects unsupported Mihomo mutations", async () => {
		const api = createDemoApi(DEFAULT_DEMO_CONTROLS);
		const response = await api.handle(
			new Request("https://demo.example/api/mihomo/resources/demo-resource", {
				method: "POST",
			}),
		);

		expect(response.status).toBe(405);
	});
	it("serves a read-only xp-client projection for a seeded token", async () => {
		const api = createDemoApi(DEFAULT_DEMO_CONTROLS);
		const seed = AdminUsersResponseSchema.parse(
			await (
				await api.handle(new Request("https://demo.example/api/admin/users"))
			).json(),
		).items;
		const token = encodeURIComponent(seed[0].subscription_token);
		const url = `https://demo.example/api/sub/${token}/xp-client`;

		const ok = await api.handle(new Request(url));
		expect(ok.status).toBe(200);
		expect(ok.headers.get("Cache-Control")).toBe("no-store");
		const body = await ok.json();
		expect(body.schema_version).toBe(1);
		expect(body.endpoints.length).toBeGreaterThan(0);
		expect(body.endpoints[0].node_id).toBeTruthy();
		expect(body.endpoints[0].node_name).toBeTruthy();
		expect(body.quota.read_only).toBe(true);

		const emptyApi = createDemoApi({
			...DEFAULT_DEMO_CONTROLS,
			scene: "empty",
		});
		const created = AdminUserSchema.parse(
			await (
				await emptyApi.handle(
					new Request("https://demo.example/api/admin/users", {
						method: "POST",
						headers: { "Content-Type": "application/json" },
						body: JSON.stringify({ display_name: seed[0].display_name }),
					}),
				)
			).json(),
		);
		const emptyToken = encodeURIComponent(created.subscription_token);
		const emptyUrl = `https://demo.example/api/sub/${emptyToken}/xp-client`;
		const emptyRes = await emptyApi.handle(new Request(emptyUrl));
		expect(emptyRes.status).toBe(200);
		expect((await emptyRes.json()).endpoints).toEqual([]);

		expect(
			(await api.handle(new Request(url, { method: "POST" }))).status,
		).toBe(405);
		const missing = await api.handle(
			new Request("https://demo.example/api/sub/unknown-token/xp-client"),
		);
		expect(missing.status).toBe(404);
	});

	it("supports stateful virtual lan crud, candidates, and key revocation", async () => {
		const api = createDemoApi(DEFAULT_DEMO_CONTROLS);
		const listRes = await api.handle(
			new Request("https://demo.example/api/admin/virtual-lans"),
		);
		expect(listRes.status).toBe(200);
		const list = (await listRes.json()) as {
			items: Array<{ vlan_id: string; peer_count: number }>;
		};
		expect(list.items.some((item) => item.vlan_id === "vlan-home")).toBe(true);

		const candRes = await api.handle(
			new Request("https://demo.example/api/admin/virtual-lans/candidates"),
		);
		const cands = (await candRes.json()) as {
			items: Array<{ user_id: string; public_key: string }>;
			partial: boolean;
		};
		expect(cands.items.length).toBeGreaterThanOrEqual(1);
		expect(cands.partial).toBe(false);

		const candidate = cands.items[0];
		const enrollRes = await api.handle(
			new Request(
				"https://demo.example/api/admin/virtual-lans/vlan-home/peers",
				{
					method: "POST",
					headers: { "Content-Type": "application/json" },
					body: JSON.stringify({
						user_id: candidate.user_id,
						public_key: candidate.public_key,
						name: "Studio",
					}),
				},
			),
		);
		expect(enrollRes.status).toBe(200);
		const enrolled = (await enrollRes.json()) as {
			peer: { peer_id: string; virtual_ipv4: string; virtual_ipv6: string };
		};
		expect(enrolled.peer.virtual_ipv4).toBe("100.64.10.3");
		expect(enrolled.peer.virtual_ipv6).toBe("fd7a:115c:a1e0:10::3");

		const revokeRes = await api.handle(
			new Request(
				`https://demo.example/api/admin/users/${candidate.user_id}/vlan-peers/revoke-key`,
				{
					method: "POST",
					headers: { "Content-Type": "application/json" },
					body: JSON.stringify({ public_key: candidate.public_key }),
				},
			),
		);
		expect(revokeRes.status).toBe(200);
		expect((await revokeRes.json()).revoked_peer_ids).toEqual([
			enrolled.peer.peer_id,
		]);
	});
});
