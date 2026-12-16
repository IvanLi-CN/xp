import { z } from "zod";

import { fetchJsonWithTimeout } from "./request";

export const AdminClientDeviceSchema = z.object({
	device_id: z.string(),
	version: z.string(),
	first_seen_at: z.string(),
	last_success_at: z.string(),
});

export type AdminClientDevice = z.infer<typeof AdminClientDeviceSchema>;

export const AdminClientDevicesResponseSchema = z.object({
	user_id: z.string(),
	devices: z.array(AdminClientDeviceSchema),
});

export type AdminClientDevicesResponse = z.infer<
	typeof AdminClientDevicesResponseSchema
>;

/**
 * The devices that pulled their projection from this node. The registry is per node and
 * in-process, so an empty list means "nothing pulled here since this node started", not
 * "this user has no router".
 */
export async function fetchAdminClientDevices(
	adminToken: string,
	userId: string,
	signal?: AbortSignal,
): Promise<AdminClientDevicesResponse> {
	return fetchJsonWithTimeout(
		`/api/admin/users/${encodeURIComponent(userId)}/devices`,
		{
			method: "GET",
			headers: {
				Accept: "application/json",
				Authorization: `Bearer ${adminToken}`,
			},
			signal,
		},
		(value) => AdminClientDevicesResponseSchema.parse(value),
	);
}
