import { z } from "zod";
import type { MihomoXmuxConfig } from "../utils/mihomoXmux";

import { throwIfNotOk } from "./backendError";
import { fetchJsonWithTimeout } from "./request";

/**
 * Kinds the panel renders and creates. `hysteria2` is listed here so a response
 * containing one endpoint of that kind still parses: an omitted kind made the
 * whole list fail its schema and surfaced as "invalid JSON".
 */
export const AdminEndpointKindSchema = z.enum([
	"vless_reality_vision_tcp",
	"ss2022_2022_blake3_aes_128_gcm",
	"hysteria2",
]);

export type AdminEndpointKind = z.infer<typeof AdminEndpointKindSchema>;

export const VlessRealityTransportSchema = z.enum(["vision_tcp", "xhttp"]);

export type VlessRealityTransport = z.infer<typeof VlessRealityTransportSchema>;

export function parseVlessRealityTransport(
	value: unknown,
): VlessRealityTransport {
	const parsed = VlessRealityTransportSchema.safeParse(value);
	return parsed.success ? parsed.data : "vision_tcp";
}

export const EndpointProbeStatusSchema = z.enum([
	"missing",
	"up",
	"degraded",
	"down",
]);

export type EndpointProbeStatus = z.infer<typeof EndpointProbeStatusSchema>;

export const AdminEndpointProbeSlotSchema = z.object({
	hour: z.string(),
	status: EndpointProbeStatusSchema,
	checked_at: z.string().optional(),
	latency_ms_p50: z.number().int().nonnegative().optional(),
});

export type AdminEndpointProbeSlot = z.infer<
	typeof AdminEndpointProbeSlotSchema
>;

export const AdminEndpointProbeSummarySchema = z.object({
	latest_checked_at: z.string().optional(),
	latest_latency_ms_p50: z.number().int().nonnegative().optional(),
	slots: z.array(AdminEndpointProbeSlotSchema),
});

export type AdminEndpointProbeSummary = z.infer<
	typeof AdminEndpointProbeSummarySchema
>;

export const RealityConfigSchema = z.object({
	dest: z.string(),
	server_names: z.array(z.string()),
	server_names_source: z.enum(["manual", "global"]).default("manual"),
	fingerprint: z.string(),
});

export type RealityConfig = z.infer<typeof RealityConfigSchema>;

export const CanaryUpstreamModeSchema = z.enum(["auto", "http1", "h2c"]);
export type CanaryUpstreamMode = z.infer<typeof CanaryUpstreamModeSchema>;

export const CanaryUpstreamConfigSchema = z.object({
	url: z.string(),
	mode: CanaryUpstreamModeSchema.default("auto"),
});

export type CanaryUpstreamConfig = z.infer<typeof CanaryUpstreamConfigSchema>;

export const AcceptedAuthoritiesSchema = z.array(z.string());
export type AcceptedAuthorities = z.infer<typeof AcceptedAuthoritiesSchema>;

export const MihomoSmuxConfigSchema = z.object({
	enabled: z.boolean(),
	max_connections: z.number().int().min(1).max(16),
	min_streams: z.number().int().min(1).max(64),
	only_tcp: z.boolean(),
});

export type MihomoSmuxConfig = z.infer<typeof MihomoSmuxConfigSchema>;

export const DEFAULT_MIHOMO_SMUX_CONFIG: MihomoSmuxConfig = {
	enabled: true,
	max_connections: 4,
	min_streams: 4,
	only_tcp: true,
};

export function parseMihomoSmuxConfig(value: unknown): MihomoSmuxConfig {
	const parsed = MihomoSmuxConfigSchema.safeParse(value);
	return parsed.success ? parsed.data : DEFAULT_MIHOMO_SMUX_CONFIG;
}

export const AdminEndpointSchema = z.object({
	endpoint_id: z.string(),
	node_id: z.string(),
	tag: z.string(),
	kind: AdminEndpointKindSchema,
	port: z.number().int().nonnegative(),
	meta: z.record(z.string(), z.unknown()),
	probe: AdminEndpointProbeSummarySchema.optional(),
});

export type AdminEndpoint = z.infer<typeof AdminEndpointSchema>;

export const AdminEndpointsResponseSchema = z.object({
	items: z.array(AdminEndpointSchema),
});

export type AdminEndpointsResponse = z.infer<
	typeof AdminEndpointsResponseSchema
>;

export const Hysteria2TlsModeSchema = z.enum(["managed", "self_signed"]);
export type Hysteria2TlsMode = z.infer<typeof Hysteria2TlsModeSchema>;

export const Hysteria2BandwidthSchema = z.object({
	up_mbps: z.number().int().positive(),
	down_mbps: z.number().int().positive(),
});
export type Hysteria2Bandwidth = z.infer<typeof Hysteria2BandwidthSchema>;

export const Hysteria2MasqueradeModeSchema = z.enum([
	"proxy",
	"file",
	"string",
	"not_found",
]);
export type Hysteria2MasqueradeMode = z.infer<
	typeof Hysteria2MasqueradeModeSchema
>;

export const Hysteria2MasqueradeSchema = z.object({
	mode: Hysteria2MasqueradeModeSchema,
	target: z.string(),
	status: z.number().int().min(100).max(599),
});
export type Hysteria2Masquerade = z.infer<typeof Hysteria2MasqueradeSchema>;

export const Hysteria2PortRangeSchema = z.object({
	start: z.number().int().min(1024).max(65535),
	end: z.number().int().min(1024).max(65535),
});
export type Hysteria2PortRange = z.infer<typeof Hysteria2PortRangeSchema>;

/**
 * The `meta` payload the API stores for a Hysteria2 endpoint. Only the fields the
 * panel edits are parsed strictly; the server may add more later.
 */
export const Hysteria2MetaSchema = z.object({
	tls_mode: Hysteria2TlsModeSchema.default("managed"),
	cert_pin_sha256: z.string().optional(),
	obfs_password: z.string().optional(),
	bandwidth: Hysteria2BandwidthSchema.optional(),
	masquerade: Hysteria2MasqueradeSchema,
	ports: Hysteria2PortRangeSchema.optional(),
	hop_interval_secs: z.number().int(),
});
export type Hysteria2Meta = z.infer<typeof Hysteria2MetaSchema>;

export function parseHysteria2Meta(value: unknown): Hysteria2Meta | null {
	const parsed = Hysteria2MetaSchema.safeParse(value);
	return parsed.success ? parsed.data : null;
}
export const AdminEndpointRotateResponseSchema = z.object({
	endpoint_id: z.string(),
	active_short_id: z.string(),
	short_ids: z.array(z.string()),
});

export type AdminEndpointRotateResponse = z.infer<
	typeof AdminEndpointRotateResponseSchema
>;

export type AdminEndpointCreateRequest =
	| {
			kind: "vless_reality_vision_tcp";
			node_id: string;
			port: number;
			reality: RealityConfig;
			canary_upstream?: never;
			accepted_authorities?: never;
			mihomo_smux?: MihomoSmuxConfig;
			transport?: VlessRealityTransport;
			mihomo_xmux?: MihomoXmuxConfig;
	  }
	| {
			kind: "vless_reality_vision_tcp";
			node_id: string;
			port: number;
			reality?: never;
			canary_upstream?: CanaryUpstreamConfig | null;
			accepted_authorities?: string[] | null;
			mihomo_smux?: MihomoSmuxConfig;
			transport?: VlessRealityTransport;
			mihomo_xmux?: MihomoXmuxConfig;
	  }
	| {
			kind: "ss2022_2022_blake3_aes_128_gcm";
			node_id: string;
			port: number;
			mihomo_smux?: MihomoSmuxConfig;
	  }
	| {
			kind: "hysteria2";
			node_id: string;
			port: number;
			tls_mode?: Hysteria2TlsMode;
			obfs_enabled?: boolean;
			bandwidth?: Hysteria2Bandwidth;
			masquerade?: Hysteria2Masquerade;
			ports?: Hysteria2PortRange;
			hop_interval_secs?: number;
	  };

export type AdminEndpointPatchRequest = {
	port?: number;
	reality?: RealityConfig;
	canary_upstream?: CanaryUpstreamConfig | null;
	accepted_authorities?: string[] | null;
	mihomo_smux?: MihomoSmuxConfig;
	transport?: VlessRealityTransport;
	mihomo_xmux?: MihomoXmuxConfig | null;
	bandwidth?: Hysteria2Bandwidth;
	masquerade?: Hysteria2Masquerade;
	ports?: Hysteria2PortRange;
	hop_interval_secs?: number;
};

export async function fetchAdminEndpoints(
	adminToken: string,
	signal?: AbortSignal,
): Promise<AdminEndpointsResponse> {
	return fetchJsonWithTimeout(
		"/api/admin/endpoints",
		{
			method: "GET",
			headers: {
				Accept: "application/json",
				Authorization: `Bearer ${adminToken}`,
			},
			signal,
		},
		(value) => AdminEndpointsResponseSchema.parse(value),
	);
}

export async function fetchAdminEndpoint(
	adminToken: string,
	endpointId: string,
	signal?: AbortSignal,
): Promise<AdminEndpoint> {
	return fetchJsonWithTimeout(
		`/api/admin/endpoints/${endpointId}`,
		{
			method: "GET",
			headers: {
				Accept: "application/json",
				Authorization: `Bearer ${adminToken}`,
			},
			signal,
		},
		(value) => AdminEndpointSchema.parse(value),
	);
}

export async function createAdminEndpoint(
	adminToken: string,
	payload: AdminEndpointCreateRequest,
	signal?: AbortSignal,
): Promise<AdminEndpoint> {
	const res = await fetch("/api/admin/endpoints", {
		method: "POST",
		headers: {
			Accept: "application/json",
			Authorization: `Bearer ${adminToken}`,
			"Content-Type": "application/json",
		},
		body: JSON.stringify(payload),
		signal,
	});

	await throwIfNotOk(res);

	const json: unknown = await res.json();
	return AdminEndpointSchema.parse(json);
}

export async function patchAdminEndpoint(
	adminToken: string,
	endpointId: string,
	payload: AdminEndpointPatchRequest,
	signal?: AbortSignal,
): Promise<AdminEndpoint> {
	const res = await fetch(`/api/admin/endpoints/${endpointId}`, {
		method: "PATCH",
		headers: {
			Accept: "application/json",
			Authorization: `Bearer ${adminToken}`,
			"Content-Type": "application/json",
		},
		body: JSON.stringify(payload),
		signal,
	});

	await throwIfNotOk(res);

	const json: unknown = await res.json();
	return AdminEndpointSchema.parse(json);
}

export async function deleteAdminEndpoint(
	adminToken: string,
	endpointId: string,
	signal?: AbortSignal,
): Promise<void> {
	const res = await fetch(`/api/admin/endpoints/${endpointId}`, {
		method: "DELETE",
		headers: {
			Accept: "application/json",
			Authorization: `Bearer ${adminToken}`,
		},
		signal,
	});

	await throwIfNotOk(res);
}

export async function rotateAdminEndpointShortId(
	adminToken: string,
	endpointId: string,
	signal?: AbortSignal,
): Promise<AdminEndpointRotateResponse> {
	const res = await fetch(`/api/admin/endpoints/${endpointId}/rotate-shortid`, {
		method: "POST",
		headers: {
			Accept: "application/json",
			Authorization: `Bearer ${adminToken}`,
		},
		signal,
	});

	await throwIfNotOk(res);

	const json: unknown = await res.json();
	return AdminEndpointRotateResponseSchema.parse(json);
}
