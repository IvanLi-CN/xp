import type { AdminEndpoint } from "../../src/api/adminEndpoints";
import type { AdminNode } from "../../src/api/adminNodes";
import type { AdminUserAccessItem } from "../../src/api/adminUserAccess";
import type { AdminUserNodeQuota } from "../../src/api/adminUserNodeQuotas";
import type { AdminUser } from "../../src/api/adminUsers";
import { jsonResponse } from "./mockResponses";

export type ProjectionMockState = {
	users: AdminUser[];
	nodes: AdminNode[];
	endpoints: AdminEndpoint[];
	nodeQuotas: AdminUserNodeQuota[];
	userAccessByUserId: Record<string, AdminUserAccessItem[]>;
};

export function buildXpClientProjectionResponse(
	state: ProjectionMockState,
	token: string,
): Response {
	const user = state.users.find((item) => item.subscription_token === token);
	const grants = user ? (state.userAccessByUserId[user.user_id] ?? []) : [];
	const nodeById = new Map(state.nodes.map((node) => [node.node_id, node]));
	const endpointById = new Map(
		state.endpoints.map((endpoint) => [endpoint.endpoint_id, endpoint]),
	);
	const seenNodeIds = new Set<string>();
	const endpoints = grants.flatMap((grant) => {
		const endpoint = endpointById.get(grant.endpoint_id);
		const node = nodeById.get(grant.node_id);
		if (!endpoint || !node) return [];
		seenNodeIds.add(node.node_id);
		const host = node.access_host.includes(":")
			? `[${node.access_host}]`
			: node.access_host;
		return [
			{
				id: endpoint.endpoint_id,
				name: endpoint.tag,
				node_id: node.node_id,
				node_name: node.node_name,
				address: `${host}:${endpoint.port}`,
				transport: {
					kind: "unsupported",
					reason: "mock projection endpoint",
				},
			},
		];
	});
	const limits = user
		? state.nodeQuotas
				.filter(
					(quota) =>
						quota.user_id === user.user_id && seenNodeIds.has(quota.node_id),
				)
				.map((quota) => ({
					node_id: quota.node_id,
					quota_limit_bytes: quota.quota_limit_bytes,
					quota_reset_source: quota.quota_reset_source,
				}))
		: [];
	return jsonResponse(
		{
			schema_version: 1,
			generation: endpoints.length > 0 ? `mock-${endpoints.length}` : "empty",
			endpoints,
			policy: { interval_secs: 86400, names: {} },
			quota: { read_only: true, usage_included: false, limits },
		},
		{ headers: { "Cache-Control": "no-store" } },
	);
}
