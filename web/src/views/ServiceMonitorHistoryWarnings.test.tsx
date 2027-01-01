import { describe, expect, it } from "vitest";

import type { AdminHistoryBuffersResponse } from "../api/adminHistoryBuffers";
import type { ServiceMonitorSummary } from "../api/adminServiceMonitors";
import { fixtureCatalog } from "../fixture-policy/catalog";
import {
	bufferWarning,
	historyDetail,
	isAttention,
	isHealthy,
	qualityMessage,
} from "./serviceMonitorWarnings";

const zeroBuffer = {
	store: "uptime",
	entries: 1,
	bytes: 10,
	capacity_entries: 100,
	capacity_bytes: 1_000,
	dropped_oldest_total: 0,
	dropped_oldest_bytes_total: 0,
	last_drop_timestamp_seconds: null,
	retention_seconds: 86_400,
};

describe("service monitor history warnings", () => {
	it("reports partial buffer status with unreachable nodes", () => {
		const data: AdminHistoryBuffersResponse = {
			partial: true,
			unreachable_node_ids: ["node-b", "node-c"],
			items: [
				{
					node_id: fixtureCatalog.identifier.nodePrimary(),
					buffers: [zeroBuffer],
				},
			],
		};
		expect(bufferWarning(data)).toEqual({
			title: "History buffer status partial",
			description:
				"Buffer status is partial; unreachable nodes: node-b, node-c.",
		});
	});

	it("falls back to unknown nodes when partial status has no node ids", () => {
		const data: AdminHistoryBuffersResponse = {
			partial: true,
			unreachable_node_ids: [],
			items: [],
		};
		expect(bufferWarning(data)).toEqual({
			title: "History buffer status partial",
			description:
				"Buffer status is partial; unreachable nodes: unknown nodes.",
		});
	});

	it("does not treat historical drops as current pressure", () => {
		const data: AdminHistoryBuffersResponse = {
			partial: false,
			unreachable_node_ids: [],
			items: [
				{
					node_id: fixtureCatalog.identifier.nodePrimary(),
					buffers: [{ ...zeroBuffer, dropped_oldest_total: 25 }],
				},
			],
		};
		expect(bufferWarning(data)).toBeNull();
	});

	it("reports current occupancy pressure at the warning threshold", () => {
		const data: AdminHistoryBuffersResponse = {
			partial: false,
			unreachable_node_ids: [],
			items: [
				{
					node_id: fixtureCatalog.identifier.nodePrimary(),
					buffers: [{ ...zeroBuffer, entries: 80, capacity_entries: 100 }],
				},
			],
		};
		expect(bufferWarning(data)?.title).toBe("History buffer pressure");
		expect(bufferWarning(data)?.description).toContain(
			`Local history buffer pressure on ${fixtureCatalog.identifier.nodePrimary()}/uptime.`,
		);
		expect(bufferWarning(undefined)).toBeNull();
	});

	it("includes unreachable observers in partial quality messages", () => {
		expect(qualityMessage("partial", ["node-b"])).toContain(
			"Unreachable observers: node-b.",
		);
		expect(qualityMessage("local_only")).toContain("this node only");
		expect(qualityMessage("complete")).toBeNull();
	});

	it("marks partial monitors for attention and shows unreachable counts", () => {
		const monitor = {
			monitor_id: "monitor-1",
			status: "up",
			stale: false,
			partial: true,
			unreachable_node_ids: ["node-b", "node-c"],
			quality: "partial",
			recent_6h: {
				expected: 6,
				executed: 4,
				coverage_percent: 66.67,
				availability_percent: 100,
				latest_latency_ms: 10,
				latest_observed_at_unix_seconds: 1,
				slots: [],
			},
		} as unknown as ServiceMonitorSummary;
		expect(isAttention(monitor)).toBe(true);
		expect(isHealthy(monitor)).toBe(false);
		expect(historyDetail(monitor)).toBe(
			"4/6 local checks · Partial history · 2 unreachable",
		);
	});
});
