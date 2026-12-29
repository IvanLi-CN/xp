import type { Route } from "@playwright/test";

export function handleSubGet(
	route: Route,
	path: string,
	url: URL,
	raw: string,
	clash: string,
): void {
	if (path.endsWith("/xp-client")) {
		void route.fulfill({
			status: 200,
			contentType: "application/json",
			body: JSON.stringify({
				schema_version: 1,
				generation: "e2e",
				endpoints: [],
				policy: { interval_secs: 86400, names: {} },
				quota: { read_only: true, usage_included: false, limits: [] },
			}),
		});
		return;
	}
	const format = url.searchParams.get("format");
	const body = format === "clash" || format === "mihomo" ? clash : raw;
	void route.fulfill({ status: 200, contentType: "text/plain", body });
}
