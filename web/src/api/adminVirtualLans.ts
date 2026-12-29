import { z } from "zod";

import { throwIfNotOk } from "./backendError";
import { fetchJsonWithTimeout } from "./request";

export const ExportedSubnetSnatModeSchema = z.enum([
	"masquerade",
	"preserve_source",
]);

export type ExportedSubnetSnatMode = z.infer<
	typeof ExportedSubnetSnatModeSchema
>;

export const AdminExportedSubnetSchema = z.object({
	cidr: z.string(),
	label: z.string().nullable().optional(),
	snat_mode: ExportedSubnetSnatModeSchema.default("masquerade"),
});

export type AdminExportedSubnet = z.infer<typeof AdminExportedSubnetSchema>;

export const AdminVirtualLanSchema = z.object({
	vlan_id: z.string(),
	name: z.string(),
	virtual_ipv4_cidr: z.string().nullable().optional(),
	virtual_ipv6_cidr: z.string().nullable().optional(),
	hub_node_id: z.string(),
	payload_mtu: z.number().int(),
});

export type AdminVirtualLan = z.infer<typeof AdminVirtualLanSchema>;

export const AdminVirtualLanSummarySchema = AdminVirtualLanSchema.extend({
	peer_count: z.number().int().nonnegative(),
});

export type AdminVirtualLanSummary = z.infer<
	typeof AdminVirtualLanSummarySchema
>;

export const AdminVirtualLanListResponseSchema = z.object({
	items: z.array(AdminVirtualLanSummarySchema),
});

export type AdminVirtualLanListResponse = z.infer<
	typeof AdminVirtualLanListResponseSchema
>;

export const AdminVirtualLanPeerSchema = z.object({
	peer_id: z.string(),
	vlan_id: z.string(),
	user_id: z.string(),
	name: z.string(),
	public_key: z.string(),
	virtual_ipv4: z.string().nullable().optional(),
	virtual_ipv6: z.string().nullable().optional(),
	exported_subnets: z.array(AdminExportedSubnetSchema),
});

export type AdminVirtualLanPeer = z.infer<typeof AdminVirtualLanPeerSchema>;

export const AdminVirtualLanDetailsResponseSchema = z.object({
	vlan: AdminVirtualLanSchema,
	peers: z.array(AdminVirtualLanPeerSchema),
});

export type AdminVirtualLanDetailsResponse = z.infer<
	typeof AdminVirtualLanDetailsResponseSchema
>;

export const AdminVirtualLanMutationResponseSchema = z.object({
	vlan: AdminVirtualLanSchema,
});

export const AdminVirtualLanPatchResponseSchema = z.object({
	vlan: AdminVirtualLanSchema,
	peers_missing_hub_membership: z.array(z.string()),
});

export type AdminVirtualLanPatchResponse = z.infer<
	typeof AdminVirtualLanPatchResponseSchema
>;

export const AdminVirtualLanPeerMutationResponseSchema = z.object({
	peer: AdminVirtualLanPeerSchema,
});

export const AdminPeerCandidateSchema = z.object({
	user_id: z.string(),
	public_key: z.string(),
	peer_name: z.string().nullable().optional(),
	version: z.string(),
	first_seen_at: z.string(),
	last_seen_at: z.string(),
	observed_node_ids: z.array(z.string()),
});

export type AdminPeerCandidate = z.infer<typeof AdminPeerCandidateSchema>;

export const AdminPeerCandidatesResponseSchema = z.object({
	items: z.array(AdminPeerCandidateSchema),
	unreachable_nodes: z.array(z.string()),
	partial: z.boolean(),
});

export type AdminPeerCandidatesResponse = z.infer<
	typeof AdminPeerCandidatesResponseSchema
>;

export const AdminRevokePeerKeyResponseSchema = z.object({
	user_id: z.string(),
	public_key: z.string(),
	revoked_peer_ids: z.array(z.string()),
});

export type AdminRevokePeerKeyResponse = z.infer<
	typeof AdminRevokePeerKeyResponseSchema
>;

export type AdminVirtualLanCreateRequest = {
	vlan_id: string;
	name: string;
	virtual_ipv4_cidr?: string;
	virtual_ipv6_cidr?: string;
	hub_node_id: string;
	payload_mtu?: number;
};

export type AdminVirtualLanPatchRequest = {
	name?: string;
	payload_mtu?: number;
	hub_node_id?: string;
	virtual_ipv4_cidr?: string;
	virtual_ipv6_cidr?: string;
};

export type AdminVirtualLanPeerCreateRequest = {
	user_id: string;
	public_key: string;
	name?: string;
	virtual_ipv4?: string;
	virtual_ipv6?: string;
	exported_subnets?: AdminExportedSubnet[];
};

export type AdminVirtualLanPeerPatchRequest = {
	name?: string;
	virtual_ipv4?: string | null;
	virtual_ipv6?: string | null;
	exported_subnets?: AdminExportedSubnet[];
};

function authHeaders(adminToken: string, json = false): Record<string, string> {
	return {
		Accept: "application/json",
		Authorization: `Bearer ${adminToken}`,
		...(json ? { "Content-Type": "application/json" } : {}),
	};
}

export async function fetchAdminVirtualLans(
	adminToken: string,
	signal?: AbortSignal,
): Promise<AdminVirtualLanListResponse> {
	return fetchJsonWithTimeout(
		"/api/admin/virtual-lans",
		{
			method: "GET",
			headers: authHeaders(adminToken),
			signal,
		},
		(value) => AdminVirtualLanListResponseSchema.parse(value),
	);
}

export async function createAdminVirtualLan(
	adminToken: string,
	payload: AdminVirtualLanCreateRequest,
	signal?: AbortSignal,
): Promise<AdminVirtualLan> {
	const res = await fetch("/api/admin/virtual-lans", {
		method: "POST",
		headers: authHeaders(adminToken, true),
		body: JSON.stringify(payload),
		signal,
	});
	await throwIfNotOk(res);
	const json: unknown = await res.json();
	return AdminVirtualLanMutationResponseSchema.parse(json).vlan;
}

export async function fetchAdminVirtualLan(
	adminToken: string,
	vlanId: string,
	signal?: AbortSignal,
): Promise<AdminVirtualLanDetailsResponse> {
	return fetchJsonWithTimeout(
		`/api/admin/virtual-lans/${encodeURIComponent(vlanId)}`,
		{
			method: "GET",
			headers: authHeaders(adminToken),
			signal,
		},
		(value) => AdminVirtualLanDetailsResponseSchema.parse(value),
	);
}

export async function patchAdminVirtualLan(
	adminToken: string,
	vlanId: string,
	payload: AdminVirtualLanPatchRequest,
	signal?: AbortSignal,
): Promise<AdminVirtualLanPatchResponse> {
	const res = await fetch(
		`/api/admin/virtual-lans/${encodeURIComponent(vlanId)}`,
		{
			method: "PATCH",
			headers: authHeaders(adminToken, true),
			body: JSON.stringify(payload),
			signal,
		},
	);
	await throwIfNotOk(res);
	const json: unknown = await res.json();
	return AdminVirtualLanPatchResponseSchema.parse(json);
}

export async function deleteAdminVirtualLan(
	adminToken: string,
	vlanId: string,
	signal?: AbortSignal,
): Promise<void> {
	const res = await fetch(
		`/api/admin/virtual-lans/${encodeURIComponent(vlanId)}`,
		{
			method: "DELETE",
			headers: authHeaders(adminToken),
			signal,
		},
	);
	await throwIfNotOk(res);
}

export async function createAdminVirtualLanPeer(
	adminToken: string,
	vlanId: string,
	payload: AdminVirtualLanPeerCreateRequest,
	signal?: AbortSignal,
): Promise<AdminVirtualLanPeer> {
	const res = await fetch(
		`/api/admin/virtual-lans/${encodeURIComponent(vlanId)}/peers`,
		{
			method: "POST",
			headers: authHeaders(adminToken, true),
			body: JSON.stringify(payload),
			signal,
		},
	);
	await throwIfNotOk(res);
	const json: unknown = await res.json();
	return AdminVirtualLanPeerMutationResponseSchema.parse(json).peer;
}

export async function patchAdminVirtualLanPeer(
	adminToken: string,
	vlanId: string,
	peerId: string,
	payload: AdminVirtualLanPeerPatchRequest,
	signal?: AbortSignal,
): Promise<AdminVirtualLanPeer> {
	const res = await fetch(
		`/api/admin/virtual-lans/${encodeURIComponent(vlanId)}` +
			`/peers/${encodeURIComponent(peerId)}`,
		{
			method: "PATCH",
			headers: authHeaders(adminToken, true),
			body: JSON.stringify(payload),
			signal,
		},
	);
	await throwIfNotOk(res);
	const json: unknown = await res.json();
	return AdminVirtualLanPeerMutationResponseSchema.parse(json).peer;
}

export async function deleteAdminVirtualLanPeer(
	adminToken: string,
	vlanId: string,
	peerId: string,
	signal?: AbortSignal,
): Promise<void> {
	const res = await fetch(
		`/api/admin/virtual-lans/${encodeURIComponent(vlanId)}` +
			`/peers/${encodeURIComponent(peerId)}`,
		{
			method: "DELETE",
			headers: authHeaders(adminToken),
			signal,
		},
	);
	await throwIfNotOk(res);
}

export async function fetchAdminVirtualLanCandidates(
	adminToken: string,
	userId?: string,
	signal?: AbortSignal,
): Promise<AdminPeerCandidatesResponse> {
	const query = userId ? `?user_id=${encodeURIComponent(userId)}` : "";
	return fetchJsonWithTimeout(
		`/api/admin/virtual-lans/candidates${query}`,
		{
			method: "GET",
			headers: authHeaders(adminToken),
			signal,
		},
		(value) => AdminPeerCandidatesResponseSchema.parse(value),
	);
}

export async function fetchAdminUserVirtualLanCandidates(
	adminToken: string,
	userId: string,
	signal?: AbortSignal,
): Promise<AdminPeerCandidatesResponse> {
	return fetchJsonWithTimeout(
		`/api/admin/users/${encodeURIComponent(userId)}/vlan-candidates`,
		{
			method: "GET",
			headers: authHeaders(adminToken),
			signal,
		},
		(value) => AdminPeerCandidatesResponseSchema.parse(value),
	);
}

export async function revokeAdminUserPeerKey(
	adminToken: string,
	userId: string,
	publicKey: string,
	signal?: AbortSignal,
): Promise<AdminRevokePeerKeyResponse> {
	const res = await fetch(
		`/api/admin/users/${encodeURIComponent(userId)}/vlan-peers/revoke-key`,
		{
			method: "POST",
			headers: authHeaders(adminToken, true),
			body: JSON.stringify({ public_key: publicKey }),
			signal,
		},
	);
	await throwIfNotOk(res);
	const json: unknown = await res.json();
	return AdminRevokePeerKeyResponseSchema.parse(json);
}
