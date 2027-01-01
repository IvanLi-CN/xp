import { z } from "zod";

import { fetchJsonWithTimeout } from "./request";

export const HistoryBufferStatusSchema = z.object({
	store: z.string(),
	entries: z.number().int().nonnegative(),
	bytes: z.number().int().nonnegative(),
	capacity_entries: z.number().int().nonnegative(),
	capacity_bytes: z.number().int().nonnegative(),
	dropped_oldest_total: z.number().int().nonnegative(),
	dropped_oldest_bytes_total: z.number().int().nonnegative(),
	last_drop_timestamp_seconds: z.number().int().nullable().optional(),
	retention_seconds: z.number().int().nonnegative(),
});

export type HistoryBufferStatus = z.infer<typeof HistoryBufferStatusSchema>;

export const LocalHistoryBuffersSchema = z.object({
	node_id: z.string(),
	buffers: z.array(HistoryBufferStatusSchema),
});

export type LocalHistoryBuffers = z.infer<typeof LocalHistoryBuffersSchema>;

export const AdminHistoryBuffersResponseSchema = z.object({
	partial: z.boolean(),
	unreachable_node_ids: z.array(z.string()),
	items: z.array(LocalHistoryBuffersSchema),
});

export type AdminHistoryBuffersResponse = z.infer<
	typeof AdminHistoryBuffersResponseSchema
>;

export async function fetchAdminHistoryBuffers(
	adminToken: string,
	signal?: AbortSignal,
): Promise<AdminHistoryBuffersResponse> {
	return fetchJsonWithTimeout(
		"/api/admin/history-buffers",
		{
			method: "GET",
			headers: {
				Accept: "application/json",
				Authorization: `Bearer ${adminToken}`,
			},
			signal,
		},
		(value) => AdminHistoryBuffersResponseSchema.parse(value),
	);
}
