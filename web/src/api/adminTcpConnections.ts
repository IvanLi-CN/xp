import { z } from "zod";

import { AdminNodeSchema } from "./adminNodes";
import { LARGE_READ_REQUEST_TIMEOUT_MS, fetchJsonWithTimeout } from "./request";

export const AdminTcpConnectionUsageWindowSchema = z.enum([
	"24h",
	"7d",
	"30d",
	"90d",
]);

export const AdminTcpConnectionHistoryWindowSchema =
	AdminTcpConnectionUsageWindowSchema;

export const AdminTcpConnectionUsageWarningSchema = z.object({
	code: z.string(),
	message: z.string(),
});

export const AdminTcpConnectionEndpointOptionSchema = z.object({
	endpoint_id: z.string(),
	endpoint_tag: z.string(),
	port: z.number().int().nonnegative(),
});

export const AdminTcpConnectionSeriesPointSchema = z.object({
	minute: z.string(),
	count: z.number().int().nonnegative(),
});

export const AdminTcpConnectionEndpointSeriesSchema = z.object({
	endpoint_id: z.string(),
	endpoint_tag: z.string(),
	port: z.number().int().nonnegative(),
	series: z.array(AdminTcpConnectionSeriesPointSchema),
});

export const AdminTcpConnectionHistoryPointSchema = z.object({
	bucket_start: z.string(),
	min: z.number().int().nonnegative(),
	avg: z.number().nonnegative(),
	max: z.number().int().nonnegative(),
	samples_expected: z.number().int().nonnegative(),
	samples_actual: z.number().int().nonnegative(),
	truncated: z.boolean(),
	partial: z.boolean(),
});

export const AdminTcpConnectionHistorySeriesSchema = z.object({
	approximate: z.boolean(),
	points: z.array(AdminTcpConnectionHistoryPointSchema),
});

export const AdminTcpConnectionHistoryClassSchema = z.object({
	class: z.string(),
	approximate: z.boolean(),
	points: z.array(AdminTcpConnectionHistoryPointSchema),
});

export const AdminTcpConnectionHistorySubjectSchema = z.object({
	class: z.string(),
	subject: z.string(),
	approximate: z.boolean(),
	points: z.array(AdminTcpConnectionHistoryPointSchema),
});

export const AdminTcpConnectionDeletedSubjectSchema = z.object({
	class: z.string(),
	subject: z.string(),
});

export const AdminTcpConnectionGapSchema = z.object({
	start: z.string(),
	end: z.string(),
	reason: z.string(),
});

export const AdminTcpConnectionPartialBucketSchema = z.object({
	bucket_start: z.string(),
	reason: z.string(),
});

export const AdminTcpConnectionHistorySchema = z.object({
	window: AdminTcpConnectionHistoryWindowSchema,
	resolution: z.enum(["1m", "5m", "daily"]),
	window_start: z.string(),
	window_end: z.string(),
	quality: z.enum(["complete", "partial", "unsupported"]),
	reasons: z.array(z.string()),
	truncated: z.boolean(),
	truncated_buckets: z.array(z.string()),
	partial_buckets: z.array(AdminTcpConnectionPartialBucketSchema),
	deleted_subjects: z.array(AdminTcpConnectionDeletedSubjectSchema),
	subjects_truncated: z.boolean(),
	subjects_omitted: z.boolean(),
	subjects_next_cursor: z.string().nullable(),
	watermark: z.string().nullable().optional(),
	gaps: z.array(AdminTcpConnectionGapSchema),
	total: AdminTcpConnectionHistorySeriesSchema,
	classes: z.array(AdminTcpConnectionHistoryClassSchema),
	subjects: z.array(AdminTcpConnectionHistorySubjectSchema),
});

const AdminTcpConnectionHistoryBaseSchema = z.object({
	node: AdminNodeSchema,
	window: AdminTcpConnectionHistoryWindowSchema,
	window_start: z.string(),
	window_end: z.string(),
	warnings: z.array(AdminTcpConnectionUsageWarningSchema),
	endpoints: z.array(AdminTcpConnectionEndpointOptionSchema),
	quality: z.enum(["complete", "partial", "unsupported"]).optional(),
	reasons: z.array(z.string()).optional(),
	truncated: z.boolean().optional(),
	deleted_subjects: z.array(AdminTcpConnectionDeletedSubjectSchema).optional(),
	subjects_truncated: z.boolean().optional(),
	subjects_omitted: z.boolean().optional(),
	subjects_next_cursor: z.string().nullable().optional(),
	resolution: z.enum(["1m", "5m", "daily"]).optional(),
	watermark: z.string().nullable().optional(),
	gaps: z.array(AdminTcpConnectionGapSchema).optional(),
});

/**
 * Additive contract: older nodes send only the legacy inbound fields, so every full-site field
 * defaults instead of failing the parse. `hasFullSiteHistory` distinguishes the two shapes.
 */
export const AdminNodeTcpConnectionsResponseSchema =
	AdminTcpConnectionHistoryBaseSchema.extend({
		per_endpoint_series: z.array(AdminTcpConnectionEndpointSeriesSchema),
		truncated_buckets: z.array(z.string()).optional(),
		partial_buckets: z.array(AdminTcpConnectionPartialBucketSchema).optional(),
		total: AdminTcpConnectionHistorySeriesSchema.optional(),
		classes: z.array(AdminTcpConnectionHistoryClassSchema).optional(),
		subjects: z.array(AdminTcpConnectionHistorySubjectSchema).optional(),
	});

export const AdminTcpConnectionCompactColumnsSchema = z.object({
	at: z.array(z.number().int().nonnegative()),
	max: z.array(z.number().int().nonnegative()),
	min: z.array(z.number().int().nonnegative()).optional(),
	avg: z.array(z.number()).optional(),
	actual: z.array(z.number().int().nonnegative()).optional(),
	expected: z
		.union([
			z.number().int().nonnegative(),
			z.array(z.number().int().nonnegative()),
		])
		.optional(),
});

export const AdminTcpConnectionCompactSeriesSchema =
	AdminTcpConnectionCompactColumnsSchema.extend({
		approximate: z.boolean(),
	});

export const AdminTcpConnectionCompactClassSchema =
	AdminTcpConnectionCompactSeriesSchema.extend({
		class: z.string(),
	});

export const AdminTcpConnectionCompactSubjectSchema =
	AdminTcpConnectionCompactClassSchema.extend({
		subject: z.string(),
	});

export const AdminTcpConnectionCompactEndpointSeriesSchema = z.object({
	endpoint_id: z.string(),
	endpoint_tag: z.string(),
	port: z.number().int().nonnegative(),
	start: z.number().int().nonnegative(),
	count: z.array(z.number().int().nonnegative()),
});

export const AdminTcpConnectionCompactPartialBucketSchema = z.object({
	index: z.number().int().nonnegative(),
	reason: z.string(),
});

const AdminTcpConnectionHistorySeriesUnionSchema = z.union([
	AdminTcpConnectionHistorySeriesSchema,
	AdminTcpConnectionCompactSeriesSchema,
]);
const AdminTcpConnectionHistoryClassUnionSchema = z.union([
	AdminTcpConnectionHistoryClassSchema,
	AdminTcpConnectionCompactClassSchema,
]);
const AdminTcpConnectionHistorySubjectUnionSchema = z.union([
	AdminTcpConnectionHistorySubjectSchema,
	AdminTcpConnectionCompactSubjectSchema,
]);

/** Wire schema accepting both the legacy point shape and the compact columnar projection. */
export const AdminNodeTcpConnectionsWireSchema =
	AdminTcpConnectionHistoryBaseSchema.extend({
		per_endpoint_series: z.array(
			z.union([
				AdminTcpConnectionEndpointSeriesSchema,
				AdminTcpConnectionCompactEndpointSeriesSchema,
			]),
		),
		truncated_buckets: z
			.union([z.array(z.string()), z.array(z.number().int().nonnegative())])
			.optional(),
		partial_buckets: z
			.union([
				z.array(AdminTcpConnectionPartialBucketSchema),
				z.array(AdminTcpConnectionCompactPartialBucketSchema),
			])
			.optional(),
		series_encoding: z.literal("compact").optional(),
		series_grid: z
			.object({ step_seconds: z.number().int().positive() })
			.optional(),
		total: AdminTcpConnectionHistorySeriesUnionSchema.optional(),
		classes: z.array(AdminTcpConnectionHistoryClassUnionSchema).optional(),
		subjects: z.array(AdminTcpConnectionHistorySubjectUnionSchema).optional(),
	});

type AdminNodeTcpConnectionsWire = z.infer<
	typeof AdminNodeTcpConnectionsWireSchema
>;
type CompactSeriesWire = z.infer<typeof AdminTcpConnectionCompactSeriesSchema>;

const COMPACT_ONE_MINUTE_SECONDS = 60;

function isNumberArray(
	value: string[] | number[] | undefined,
): value is number[] {
	return (
		Array.isArray(value) && (value.length === 0 || typeof value[0] === "number")
	);
}

function bucketIso(originMs: number, index: number, stepMs: number): string {
	return new Date(originMs + index * stepMs).toISOString();
}

function compactPoints(
	series: CompactSeriesWire,
	originMs: number,
	stepMs: number,
	truncated: ReadonlySet<number>,
	partial: ReadonlySet<number>,
): AdminTcpConnectionHistoryPoint[] {
	return series.at.map((index, position) => {
		const max = series.max[position] ?? 0;
		const expected = series.expected;
		const expectedValue =
			typeof expected === "number" ? expected : expected?.[position];
		return {
			bucket_start: bucketIso(originMs, index, stepMs),
			min: series.min?.[position] ?? max,
			avg: series.avg?.[position] ?? max,
			max,
			samples_expected: expectedValue ?? 1,
			samples_actual: series.actual?.[position] ?? 1,
			truncated: truncated.has(index),
			partial: partial.has(index),
		};
	});
}

function seriesPoints(
	series: { points: AdminTcpConnectionHistoryPoint[] } | CompactSeriesWire,
	originMs: number,
	stepMs: number,
	truncated: ReadonlySet<number>,
	partial: ReadonlySet<number>,
): AdminTcpConnectionHistoryPoint[] {
	return "points" in series
		? series.points
		: compactPoints(series, originMs, stepMs, truncated, partial);
}

function isCompactWire(wire: AdminNodeTcpConnectionsWire): boolean {
	return (
		wire.series_encoding === "compact" ||
		(wire.total !== undefined && "at" in wire.total) ||
		(wire.classes ?? []).some((item) => "at" in item) ||
		wire.per_endpoint_series.some((item) => "count" in item)
	);
}

/**
 * Decodes either wire shape into the legacy point model, so panels, window clipping and stories
 * keep one representation. Compact indices expand against the response grid; a legacy payload is
 * returned as parsed so a compact-unaware node keeps its exact fields.
 */
export function normalizeTcpConnectionsReport(
	wire: AdminNodeTcpConnectionsWire,
): AdminNodeTcpConnectionsResponse {
	if (!isCompactWire(wire)) {
		return wire as AdminNodeTcpConnectionsResponse;
	}
	const originMs = Date.parse(wire.window_start);
	if (!Number.isFinite(originMs)) {
		throw new Error(`invalid compact window_start: ${wire.window_start}`);
	}
	const stepSeconds =
		wire.series_grid?.step_seconds ??
		(wire.resolution === "daily"
			? 86_400
			: wire.resolution === "5m"
				? 300
				: COMPACT_ONE_MINUTE_SECONDS);
	const stepMs = stepSeconds * 1000;
	const truncatedIndices = isNumberArray(wire.truncated_buckets)
		? wire.truncated_buckets
		: [];
	const truncated = new Set(truncatedIndices);
	const partialIndices = (wire.partial_buckets ?? [])
		.filter(
			(
				item,
			): item is z.infer<typeof AdminTcpConnectionCompactPartialBucketSchema> =>
				"index" in item,
		)
		.map((item) => item.index);
	const partial = new Set(partialIndices);
	const total = wire.total
		? {
				approximate: wire.total.approximate,
				points: seriesPoints(wire.total, originMs, stepMs, truncated, partial),
			}
		: undefined;
	const classes = wire.classes?.map((item) => ({
		class: item.class,
		approximate: item.approximate,
		points: seriesPoints(item, originMs, stepMs, truncated, partial),
	}));
	const subjects = wire.subjects?.map((item) => ({
		class: item.class,
		subject: item.subject,
		approximate: item.approximate,
		points: seriesPoints(item, originMs, stepMs, truncated, partial),
	}));
	const perEndpointSeries = wire.per_endpoint_series.map((item) =>
		"series" in item
			? item
			: {
					endpoint_id: item.endpoint_id,
					endpoint_tag: item.endpoint_tag,
					port: item.port,
					series: item.count.map((count, offset) => ({
						minute: bucketIso(originMs, item.start + offset, stepMs),
						count,
					})),
				},
	);
	return {
		node: wire.node,
		window: wire.window,
		window_start: wire.window_start,
		window_end: wire.window_end,
		warnings: wire.warnings,
		endpoints: wire.endpoints,
		per_endpoint_series: perEndpointSeries,
		quality: wire.quality,
		reasons: wire.reasons,
		truncated: wire.truncated,
		truncated_buckets: isNumberArray(wire.truncated_buckets)
			? truncatedIndices.map((index) => bucketIso(originMs, index, stepMs))
			: wire.truncated_buckets,
		partial_buckets: (wire.partial_buckets ?? []).flatMap((item) =>
			"bucket_start" in item
				? [item]
				: [
						{
							bucket_start: bucketIso(originMs, item.index, stepMs),
							reason: item.reason,
						},
					],
		),
		deleted_subjects: wire.deleted_subjects,
		subjects_truncated: wire.subjects_truncated,
		subjects_omitted: wire.subjects_omitted,
		subjects_next_cursor: wire.subjects_next_cursor,
		resolution: wire.resolution,
		watermark: wire.watermark,
		gaps: wire.gaps,
		total,
		classes,
		subjects,
	};
}

/** Older nodes omit the full-site fields entirely; treat that as the legacy inbound view. */
export function hasFullSiteHistory(
	response: Pick<AdminNodeTcpConnectionsResponse, "total">,
): boolean {
	return (response.total?.points.length ?? 0) > 0;
}

export type AdminTcpConnectionUsageWindow = z.infer<
	typeof AdminTcpConnectionUsageWindowSchema
>;
export type AdminTcpConnectionHistoryWindow = AdminTcpConnectionUsageWindow;
export type AdminTcpConnectionUsageWarning = z.infer<
	typeof AdminTcpConnectionUsageWarningSchema
>;
export type AdminTcpConnectionEndpointOption = z.infer<
	typeof AdminTcpConnectionEndpointOptionSchema
>;
export type AdminTcpConnectionSeriesPoint = z.infer<
	typeof AdminTcpConnectionSeriesPointSchema
>;
export type AdminTcpConnectionEndpointSeries = z.infer<
	typeof AdminTcpConnectionEndpointSeriesSchema
>;
export type AdminTcpConnectionHistoryPoint = z.infer<
	typeof AdminTcpConnectionHistoryPointSchema
>;
export type AdminTcpConnectionHistorySeries = z.infer<
	typeof AdminTcpConnectionHistorySeriesSchema
>;
export type AdminTcpConnectionHistoryClass = z.infer<
	typeof AdminTcpConnectionHistoryClassSchema
>;
export type AdminTcpConnectionHistorySubject = z.infer<
	typeof AdminTcpConnectionHistorySubjectSchema
>;
export type AdminTcpConnectionDeletedSubject = z.infer<
	typeof AdminTcpConnectionDeletedSubjectSchema
>;
export type AdminNodeTcpConnectionsResponse = z.infer<
	typeof AdminNodeTcpConnectionsResponseSchema
>;

export async function fetchAdminNodeTcpConnections(
	adminToken: string,
	nodeId: string,
	window: AdminTcpConnectionHistoryWindow,
	signal?: AbortSignal,
): Promise<AdminNodeTcpConnectionsResponse> {
	return fetchJsonWithTimeout(
		`/api/admin/nodes/${encodeURIComponent(nodeId)}/tcp-connections?window=${window}&series=compact`,
		{
			method: "GET",
			headers: {
				Accept: "application/json",
				Authorization: `Bearer ${adminToken}`,
			},
			signal,
		},
		(value) =>
			normalizeTcpConnectionsReport(
				AdminNodeTcpConnectionsWireSchema.parse(value),
			),
		LARGE_READ_REQUEST_TIMEOUT_MS,
	);
}
