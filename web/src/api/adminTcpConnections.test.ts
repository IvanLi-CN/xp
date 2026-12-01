import { describe, expect, it } from "vitest";

import { fixtureCatalog } from "../fixture-policy/catalog";
import {
	AdminNodeTcpConnectionsResponseSchema,
	AdminNodeTcpConnectionsWireSchema,
	normalizeTcpConnectionsReport,
} from "./adminTcpConnections";

describe("admin TCP connection schemas", () => {
	it("accepts node TCP connection usage payload", () => {
		const parsed = AdminNodeTcpConnectionsResponseSchema.parse({
			node: {
				node_id: fixtureCatalog.identifier.nodePrimary(),
				node_name: fixtureCatalog.identifier.nodeNamePrimary(),
				api_base_url: fixtureCatalog.url.primaryApi(),
				access_host: fixtureCatalog.host.primary(),
				quota_limit_bytes: fixtureCatalog.quota.usedBytes(),
				quota_reset: fixtureCatalog.quota.reset(),
			},
			window: "24h",
			window_start: fixtureCatalog.timestamp.baseline(),
			window_end: fixtureCatalog.timestamp.recent(),
			warnings: [],
			endpoints: [
				{
					endpoint_id: fixtureCatalog.identifier.endpointPrimary(),
					endpoint_tag: fixtureCatalog.identifier.endpointTagPrimary(),
					port: fixtureCatalog.endpoint.port443(),
				},
			],
			per_endpoint_series: [
				{
					endpoint_id: fixtureCatalog.identifier.endpointPrimary(),
					endpoint_tag: fixtureCatalog.identifier.endpointTagPrimary(),
					port: fixtureCatalog.endpoint.port443(),
					series: [
						{
							minute: fixtureCatalog.timestamp.baseline(),
							count: 2,
						},
						{
							minute: fixtureCatalog.timestamp.recent(),
							count: 3,
						},
					],
				},
			],
		});

		expect(parsed.per_endpoint_series[0]?.series).toHaveLength(2);
		expect(parsed.endpoints[0]?.port).toBe(443);
	});
});

function wireNode() {
	return {
		node_id: fixtureCatalog.identifier.nodePrimary(),
		node_name: fixtureCatalog.identifier.nodeNamePrimary(),
		api_base_url: fixtureCatalog.url.primaryApi(),
		access_host: fixtureCatalog.host.primary(),
		quota_limit_bytes: fixtureCatalog.quota.usedBytes(),
		quota_reset: fixtureCatalog.quota.reset(),
	};
}

const windowStartMs = Date.parse(fixtureCatalog.timestamp.baseline());
const compactMinute = (stepSeconds: number, index: number) =>
	new Date(windowStartMs + stepSeconds * 1000 * index).toISOString();

describe("compact TCP connection decoding", () => {
	it("expands columnar series into the legacy point model", () => {
		const report = normalizeTcpConnectionsReport(
			AdminNodeTcpConnectionsWireSchema.parse({
				node: wireNode(),
				window: "7d",
				window_start: fixtureCatalog.timestamp.baseline(),
				window_end: fixtureCatalog.timestamp.recent(),
				warnings: [],
				endpoints: [],
				per_endpoint_series: [
					{
						endpoint_id: fixtureCatalog.identifier.endpointPrimary(),
						endpoint_tag: fixtureCatalog.identifier.endpointTagPrimary(),
						port: fixtureCatalog.endpoint.port443(),
						start: 0,
						count: [2, 3],
					},
				],
				series_encoding: "compact",
				series_grid: { step_seconds: 300 },
				truncated_buckets: [1],
				partial_buckets: [{ index: 2, reason: "partial_read" }],
				total: {
					approximate: false,
					at: [0, 1, 2],
					max: [9, 10, 11],
					min: [1, 2, 3],
					avg: [4.5, 5.5, 6.5],
					actual: [5, 4, 5],
					expected: [5, 4, 5],
				},
				classes: [
					{
						class: "inbound",
						approximate: false,
						at: [0, 2],
						max: [7, 8],
						min: [1, 2],
						avg: [3, 4],
						actual: [5, 5],
						expected: 5,
					},
				],
				subjects: [],
			}),
		);

		expect(report.total?.points).toEqual([
			{
				bucket_start: compactMinute(300, 0),
				min: 1,
				avg: 4.5,
				max: 9,
				samples_expected: 5,
				samples_actual: 5,
				truncated: false,
				partial: false,
			},
			{
				bucket_start: compactMinute(300, 1),
				min: 2,
				avg: 5.5,
				max: 10,
				samples_expected: 4,
				samples_actual: 4,
				truncated: true,
				partial: false,
			},
			{
				bucket_start: compactMinute(300, 2),
				min: 3,
				avg: 6.5,
				max: 11,
				samples_expected: 5,
				samples_actual: 5,
				truncated: false,
				partial: true,
			},
		]);
		expect(report.classes?.[0]?.points.map((point) => point.max)).toEqual([
			7, 8,
		]);
		const endpointSeries = report.per_endpoint_series[0]?.series ?? [];
		expect(endpointSeries.map((point) => point.count)).toEqual([2, 3]);
		expect(endpointSeries.map((point) => point.minute)).toEqual([
			compactMinute(300, 0),
			compactMinute(300, 1),
		]);
		expect(report.truncated_buckets).toEqual([compactMinute(300, 1)]);
		expect(report.partial_buckets).toEqual([
			{ bucket_start: compactMinute(300, 2), reason: "partial_read" },
		]);
	});

	it("derives the one-minute columns the compact shape omits", () => {
		const report = normalizeTcpConnectionsReport(
			AdminNodeTcpConnectionsWireSchema.parse({
				node: wireNode(),
				window: "24h",
				window_start: fixtureCatalog.timestamp.baseline(),
				window_end: fixtureCatalog.timestamp.recent(),
				warnings: [],
				endpoints: [],
				per_endpoint_series: [],
				series_encoding: "compact",
				series_grid: { step_seconds: 60 },
				total: {
					approximate: false,
					at: [0, 1],
					max: [9, 0],
				},
				classes: [],
				subjects: [],
			}),
		);

		expect(report.total?.points[0]).toMatchObject({
			min: 9,
			avg: 9,
			max: 9,
			samples_expected: 1,
			samples_actual: 1,
		});
	});

	it("detects the compact shape from its markers alone", () => {
		const report = normalizeTcpConnectionsReport(
			AdminNodeTcpConnectionsWireSchema.parse({
				node: wireNode(),
				window: "24h",
				window_start: fixtureCatalog.timestamp.baseline(),
				window_end: fixtureCatalog.timestamp.recent(),
				warnings: [],
				endpoints: [],
				per_endpoint_series: [],
				total: { approximate: false, at: [0], max: [4] },
				classes: [],
				subjects: [],
			}),
		);

		expect(report.total?.points).toEqual([
			{
				bucket_start: compactMinute(60, 0),
				min: 4,
				avg: 4,
				max: 4,
				samples_expected: 1,
				samples_actual: 1,
				truncated: false,
				partial: false,
			},
		]);
	});

	it("falls back to the resolved resolution without a grid", () => {
		const report = normalizeTcpConnectionsReport(
			AdminNodeTcpConnectionsWireSchema.parse({
				node: wireNode(),
				window: "7d",
				window_start: fixtureCatalog.timestamp.baseline(),
				window_end: fixtureCatalog.timestamp.recent(),
				warnings: [],
				endpoints: [],
				per_endpoint_series: [],
				resolution: "5m",
				series_encoding: "compact",
				total: { approximate: false, at: [0, 1], max: [1, 2] },
				classes: [],
				subjects: [],
			}),
		);

		expect(report.total?.points.map((point) => point.bucket_start)).toEqual([
			compactMinute(300, 0),
			compactMinute(300, 1),
		]);
	});

	it("places endpoint buckets after a non-zero grid start", () => {
		const report = normalizeTcpConnectionsReport(
			AdminNodeTcpConnectionsWireSchema.parse({
				node: wireNode(),
				window: "7d",
				window_start: fixtureCatalog.timestamp.baseline(),
				window_end: fixtureCatalog.timestamp.recent(),
				warnings: [],
				endpoints: [],
				per_endpoint_series: [
					{
						endpoint_id: fixtureCatalog.identifier.endpointPrimary(),
						endpoint_tag: fixtureCatalog.identifier.endpointTagPrimary(),
						port: fixtureCatalog.endpoint.port443(),
						start: 3,
						count: [5, 6],
					},
				],
				series_encoding: "compact",
				series_grid: { step_seconds: 300 },
				total: { approximate: false, at: [], max: [] },
				classes: [],
				subjects: [],
			}),
		);

		expect(
			report.per_endpoint_series[0]?.series.map((point) => point.minute),
		).toEqual([compactMinute(300, 3), compactMinute(300, 4)]);
	});

	it("treats empty bucket lists as empty sets", () => {
		const report = normalizeTcpConnectionsReport(
			AdminNodeTcpConnectionsWireSchema.parse({
				node: wireNode(),
				window: "24h",
				window_start: fixtureCatalog.timestamp.baseline(),
				window_end: fixtureCatalog.timestamp.recent(),
				warnings: [],
				endpoints: [],
				per_endpoint_series: [],
				series_encoding: "compact",
				truncated_buckets: [],
				partial_buckets: [],
				total: { approximate: false, at: [], max: [] },
				classes: [],
				subjects: [],
			}),
		);

		expect(report.truncated_buckets).toEqual([]);
		expect(report.partial_buckets).toEqual([]);
	});

	it("leaves legacy payloads untouched", () => {
		const legacy = AdminNodeTcpConnectionsResponseSchema.parse({
			node: wireNode(),
			window: "24h",
			window_start: fixtureCatalog.timestamp.baseline(),
			window_end: fixtureCatalog.timestamp.recent(),
			warnings: [],
			endpoints: [],
			per_endpoint_series: [
				{
					endpoint_id: fixtureCatalog.identifier.endpointPrimary(),
					endpoint_tag: fixtureCatalog.identifier.endpointTagPrimary(),
					port: fixtureCatalog.endpoint.port443(),
					series: [{ minute: fixtureCatalog.timestamp.baseline(), count: 2 }],
				},
			],
			total: {
				approximate: false,
				points: [
					{
						bucket_start: fixtureCatalog.timestamp.baseline(),
						min: 1,
						avg: 2,
						max: 3,
						samples_expected: 1,
						samples_actual: 1,
						truncated: false,
						partial: false,
					},
				],
			},
			classes: [],
			subjects: [],
		});

		expect(
			normalizeTcpConnectionsReport(
				AdminNodeTcpConnectionsWireSchema.parse(legacy),
			),
		).toEqual(legacy);
	});
});
