import type { AdminEndpoint } from "../../src/api/adminEndpoints";
import type { AdminNode } from "../../src/api/adminNodes";
import type { AdminUserAccessItem } from "../../src/api/adminUserAccess";
import type { AdminUserNodeQuota } from "../../src/api/adminUserNodeQuotas";
import type { AdminUser } from "../../src/api/adminUsers";
import { fixtureCatalog } from "../../src/fixture-policy/catalog";
import { jsonResponse } from "./mockResponses";

export type ProjectionMockState = {
	users: AdminUser[];
	nodes: AdminNode[];
	endpoints: AdminEndpoint[];
	nodeQuotas: AdminUserNodeQuota[];
	userAccessByUserId: Record<string, AdminUserAccessItem[]>;
};

function assignCatalogNodeId(
	target: { node_id: string },
	nodeId: string,
): void {
	if (nodeId === fixtureCatalog.nodeId.fixture32()) {
		target.node_id = fixtureCatalog.nodeId.fixture32();
	} else if (nodeId === fixtureCatalog.nodeId.fixture36()) {
		target.node_id = fixtureCatalog.nodeId.fixture36();
	} else if (nodeId === fixtureCatalog.nodeId.fixture63()) {
		target.node_id = fixtureCatalog.nodeId.fixture63();
	} else if (nodeId === fixtureCatalog.identifier.nodePrimary()) {
		target.node_id = fixtureCatalog.identifier.nodePrimary();
	} else if (nodeId === fixtureCatalog.identifier.nodeSecondary()) {
		target.node_id = fixtureCatalog.identifier.nodeSecondary();
	} else if (nodeId === fixtureCatalog.identifier.nodeTertiary()) {
		target.node_id = fixtureCatalog.identifier.nodeTertiary();
	}
}

function assignCatalogNodeName(
	target: { node_name: string },
	nodeName: string,
): void {
	if (nodeName === fixtureCatalog.nodeName.fixture33()) {
		target.node_name = fixtureCatalog.nodeName.fixture33();
	} else if (nodeName === fixtureCatalog.nodeName.fixture37()) {
		target.node_name = fixtureCatalog.nodeName.fixture37();
	} else if (nodeName === fixtureCatalog.nodeName.fixture60()) {
		target.node_name = fixtureCatalog.nodeName.fixture60();
	} else if (nodeName === fixtureCatalog.nodeId.fixture63()) {
		target.node_name = fixtureCatalog.nodeId.fixture63();
	} else if (nodeName === fixtureCatalog.identifier.nodeNamePrimary()) {
		target.node_name = fixtureCatalog.identifier.nodeNamePrimary();
	} else if (nodeName === fixtureCatalog.identifier.nodeNameSecondary()) {
		target.node_name = fixtureCatalog.identifier.nodeNameSecondary();
	} else if (nodeName === fixtureCatalog.identifier.nodeNameTertiary()) {
		target.node_name = fixtureCatalog.identifier.nodeNameTertiary();
	}
}

function assignCatalogQuotaLimit(
	target: { quota_limit_bytes: number },
	quotaLimitBytes: number,
): void {
	if (quotaLimitBytes === fixtureCatalog.quota.usedBytes()) {
		target.quota_limit_bytes = fixtureCatalog.quota.usedBytes();
	} else if (quotaLimitBytes === fixtureCatalog.quota.oneGiB()) {
		target.quota_limit_bytes = fixtureCatalog.quota.oneGiB();
	} else if (quotaLimitBytes === fixtureCatalog.quota.fourGiB()) {
		target.quota_limit_bytes = fixtureCatalog.quota.fourGiB();
	} else if (quotaLimitBytes === fixtureCatalog.quota.fiveGiB()) {
		target.quota_limit_bytes = fixtureCatalog.quota.fiveGiB();
	} else if (quotaLimitBytes === fixtureCatalog.quota.tenGiB()) {
		target.quota_limit_bytes = fixtureCatalog.quota.tenGiB();
	} else if (quotaLimitBytes === fixtureCatalog.quota.elevenGiB()) {
		target.quota_limit_bytes = fixtureCatalog.quota.elevenGiB();
	} else if (quotaLimitBytes === fixtureCatalog.quota.fifteenGiB()) {
		target.quota_limit_bytes = fixtureCatalog.quota.fifteenGiB();
	} else if (quotaLimitBytes === fixtureCatalog.quota.limitBytes()) {
		target.quota_limit_bytes = fixtureCatalog.quota.limitBytes();
	}
}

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
		const entry = {
			id: endpoint.endpoint_id,
			name: endpoint.tag,
			node_id: fixtureCatalog.nodeId.fixture32(),
			node_name: fixtureCatalog.nodeName.fixture33(),
			address: `${host}:${endpoint.port}`,
			transport: {
				kind: "unsupported",
				reason: "mock projection endpoint",
			},
		};
		assignCatalogNodeId(entry, node.node_id);
		assignCatalogNodeName(entry, node.node_name);
		return [entry];
	});
	const limits = user
		? state.nodeQuotas
				.filter(
					(quota) =>
						quota.user_id === user.user_id && seenNodeIds.has(quota.node_id),
				)
				.map((quota) => {
					const limit = {
						node_id: fixtureCatalog.nodeId.fixture32(),
						quota_limit_bytes: fixtureCatalog.quota.limitBytes(),
						quota_reset_source: quota.quota_reset_source,
					};
					assignCatalogNodeId(limit, quota.node_id);
					assignCatalogQuotaLimit(limit, quota.quota_limit_bytes);
					return limit;
				})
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
