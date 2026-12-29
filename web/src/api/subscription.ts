import { throwIfNotOk } from "./backendError";

export type SubscriptionFormat = "raw" | "clash" | "mihomo" | "xp-client";

export type SubscriptionFormatOption = {
	value: SubscriptionFormat;
	label: string;
};

export const SUBSCRIPTION_FORMAT_OPTIONS = [
	{ value: "raw", label: "Raw" },
	{ value: "clash", label: "Clash" },
	{ value: "mihomo", label: "Mihomo" },
	{ value: "xp-client", label: "XP Client" },
] as const satisfies readonly SubscriptionFormatOption[];

export const DEFAULT_SUBSCRIPTION_FORMAT: SubscriptionFormat = "raw";

export function parseSubscriptionFormat(
	value: string | null,
): SubscriptionFormat {
	return value === "raw" ||
		value === "clash" ||
		value === "mihomo" ||
		value === "xp-client"
		? value
		: DEFAULT_SUBSCRIPTION_FORMAT;
}

export type SubscriptionUrlOptions = {
	origin?: string;
	subscriptionToken: string;
	format?: SubscriptionFormat;
	externalResources?: "mirror";
};

export function buildSubscriptionUrl({
	origin,
	subscriptionToken,
	format = DEFAULT_SUBSCRIPTION_FORMAT,
	externalResources,
}: SubscriptionUrlOptions): string {
	if (!subscriptionToken) return "";

	const basePath = `/api/sub/${encodeURIComponent(subscriptionToken)}`;
	if (format === "xp-client") {
		const path = `${basePath}/xp-client`;
		return origin ? new URL(path, origin).toString() : path;
	}

	const params = new URLSearchParams({ format });
	if (format === "mihomo" && externalResources) {
		params.set("external_resources", externalResources);
	}
	const relativeUrl = `${basePath}?${params.toString()}`;
	return origin ? new URL(relativeUrl, origin).toString() : relativeUrl;
}

export async function fetchSubscription(
	subscriptionToken: string,
	format?: SubscriptionFormat,
	externalResources?: "mirror",
	signal?: AbortSignal,
): Promise<string> {
	const basePath = `/api/sub/${encodeURIComponent(subscriptionToken)}`;
	if (format === "xp-client") {
		const url = `${basePath}/xp-client`;
		const res = await fetch(url, {
			method: "GET",
			headers: {
				Accept: "application/json, text/plain",
			},
			cache: "no-store",
			signal,
		});
		await throwIfNotOk(res);
		const text = await res.text();
		try {
			return JSON.stringify(JSON.parse(text), null, 2);
		} catch {
			return text;
		}
	}

	const params = new URLSearchParams();
	let url = basePath;
	if (format) {
		params.set("format", format);
	}
	if (externalResources) {
		params.set("external_resources", externalResources);
	}
	const query = params.toString();
	if (query) {
		url = `${url}?${query}`;
	}

	const res = await fetch(url, {
		method: "GET",
		headers: {
			Accept: "text/plain",
		},
		cache: "no-store",
		signal,
	});

	await throwIfNotOk(res);

	return res.text();
}
