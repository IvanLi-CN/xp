import { afterEach, describe, expect, it, vi } from "vitest";

import { fixtureCatalog } from "../fixture-policy/catalog";
import {
	DEFAULT_SUBSCRIPTION_FORMAT,
	SUBSCRIPTION_FORMAT_OPTIONS,
	buildSubscriptionUrl,
	fetchSubscription,
	parseSubscriptionFormat,
} from "./subscription";

describe("subscription format contract", () => {
	it("keeps UI-selectable formats aligned with the backend contract", () => {
		expect(DEFAULT_SUBSCRIPTION_FORMAT).toBe("raw");
		expect(SUBSCRIPTION_FORMAT_OPTIONS).toEqual([
			{ value: "raw", label: "Raw" },
			{ value: "clash", label: "Clash" },
			{ value: "mihomo", label: "Mihomo" },
			{ value: "xp-client", label: "XP Client" },
		]);
		expect(
			SUBSCRIPTION_FORMAT_OPTIONS.some((option) =>
				/default|legacy/i.test(`${option.value} ${option.label}`),
			),
		).toBe(false);
	});

	it("builds external URLs from the active backend origin", () => {
		expect(
			buildSubscriptionUrl({
				origin: "https://node.example",
				subscriptionToken: fixtureCatalog.token.fixture254(),
				format: "mihomo",
				externalResources: "mirror",
			}),
		).toBe(
			"https://node.example/api/sub/fixture-token-254?format=mihomo&external_resources=mirror",
		);
		expect(
			buildSubscriptionUrl({
				origin: "https://node.example",
				subscriptionToken: fixtureCatalog.token.fixture254(),
				format: "xp-client",
			}),
		).toBe("https://node.example/api/sub/fixture-token-254/xp-client");
	});

	it("keeps server-side URLs relative when no origin is available", () => {
		expect(
			buildSubscriptionUrl({
				subscriptionToken: fixtureCatalog.token.fixture257(),
				format: "raw",
			}),
		).toBe("/api/sub/fixture-token-257?format=raw");
		expect(
			buildSubscriptionUrl({
				subscriptionToken: fixtureCatalog.token.fixture257(),
				format: "xp-client",
			}),
		).toBe("/api/sub/fixture-token-257/xp-client");
	});

	it("parses known subscription formats and defaults invalid values", () => {
		expect(parseSubscriptionFormat("raw")).toBe("raw");
		expect(parseSubscriptionFormat("clash")).toBe("clash");
		expect(parseSubscriptionFormat("mihomo")).toBe("mihomo");
		expect(parseSubscriptionFormat("xp-client")).toBe("xp-client");
		expect(parseSubscriptionFormat("unknown")).toBe(
			DEFAULT_SUBSCRIPTION_FORMAT,
		);
		expect(parseSubscriptionFormat(null)).toBe(DEFAULT_SUBSCRIPTION_FORMAT);
	});
});

describe("fetchSubscription xp-client", () => {
	afterEach(() => {
		vi.unstubAllGlobals();
	});

	it("requests the token path and pretty-prints the JSON projection", async () => {
		const fetchMock = vi
			.fn()
			.mockResolvedValue(
				new Response('{"schema_version":1,"endpoints":[]}', { status: 200 }),
			);
		vi.stubGlobal("fetch", fetchMock);
		const text = await fetchSubscription(
			fixtureCatalog.token.fixture254(),
			"xp-client",
		);
		expect(fetchMock.mock.calls[0]?.[0]).toBe(
			"/api/sub/fixture-token-254/xp-client",
		);
		expect(text).toBe(
			JSON.stringify({ schema_version: 1, endpoints: [] }, null, 2),
		);
	});

	it("returns a non-JSON body unchanged and surfaces HTTP errors", async () => {
		vi.stubGlobal(
			"fetch",
			vi.fn().mockResolvedValueOnce(new Response("not json", { status: 200 })),
		);
		expect(
			await fetchSubscription(fixtureCatalog.token.fixture254(), "xp-client"),
		).toBe("not json");
		vi.stubGlobal(
			"fetch",
			vi.fn().mockResolvedValueOnce(new Response("nope", { status: 404 })),
		);
		await expect(
			fetchSubscription(fixtureCatalog.token.fixture254(), "xp-client"),
		).rejects.toBeTruthy();
	});
});
