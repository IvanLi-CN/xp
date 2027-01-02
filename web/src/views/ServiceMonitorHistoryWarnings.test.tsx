import { describe, expect, it } from "vitest";

import type { AdminHistoryBuffersResponse } from "../api/adminHistoryBuffers";
import type { ServiceMonitorSummary } from "../api/adminServiceMonitors";
import { fixtureCatalog } from "../fixture-policy/catalog";
import {
	bufferWarning,
	historyDetail,
	isAttention,
	isHealthy,
	mergedHistoryQuality,
	monitorObserverContext,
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

	it("filters buffer notices to the monitor observer set", () => {
		const primary = fixtureCatalog.identifier.nodePrimary();
		const secondary = fixtureCatalog.identifier.nodeSecondary();
		const data: AdminHistoryBuffersResponse = {
			partial: true,
			unreachable_node_ids: [fixtureCatalog.identifier.nodeSecondary()],
			items: [
				{
					node_id: fixtureCatalog.identifier.nodePrimary(),
					buffers: [zeroBuffer],
				},
			],
		};
		expect(bufferWarning(data, [primary])).toBeNull();
		expect(bufferWarning(data, [secondary])?.description).toContain(secondary);
		expect(bufferWarning(data, [])?.description).toContain(secondary);
	});

	it("filters buffer pressure to the monitor observer set", () => {
		const primary = fixtureCatalog.identifier.nodePrimary();
		const secondary = fixtureCatalog.identifier.nodeSecondary();
		const pressured = { ...zeroBuffer, entries: 90 };
		const data: AdminHistoryBuffersResponse = {
			partial: false,
			unreachable_node_ids: [],
			items: [
				{
					node_id: fixtureCatalog.identifier.nodePrimary(),
					buffers: [pressured],
				},
				{
					node_id: fixtureCatalog.identifier.nodeSecondary(),
					buffers: [pressured],
				},
			],
		};
		const notice = bufferWarning(data, [
			fixtureCatalog.identifier.nodePrimary(),
		]);
		expect(notice?.title).toBe("History buffer pressure");
		expect(notice?.description).toContain(`${primary}/uptime`);
		expect(notice?.description).not.toContain(secondary);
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

	it("reports byte pressure independently of entry counts", () => {
		const data: AdminHistoryBuffersResponse = {
			partial: false,
			unreachable_node_ids: [],
			items: [
				{
					node_id: fixtureCatalog.identifier.nodePrimary(),
					buffers: [
						{
							...zeroBuffer,
							entries: 1,
							bytes: 800,
							capacity_bytes: 1_000,
						},
					],
				},
			],
		};
		expect(bufferWarning(data)?.title).toBe("History buffer pressure");
		expect(bufferWarning(data)?.description).toContain("/uptime.");
	});

	it("does not treat a full resource retention window as pressure", () => {
		const data: AdminHistoryBuffersResponse = {
			partial: false,
			unreachable_node_ids: [],
			items: [
				{
					node_id: fixtureCatalog.identifier.nodePrimary(),
					buffers: [
						{
							...zeroBuffer,
							store: "resource",
							entries: 1_440,
							capacity_entries: 1_440,
							bytes: 1_000,
							capacity_bytes: 64 * 1024 * 1024,
						},
					],
				},
			],
		};
		expect(bufferWarning(data)).toBeNull();
	});

	it("includes unreachable observers in partial quality messages", () => {
		expect(qualityMessage("partial", ["node-b"])).toContain(
			"Unreachable observers: node-b.",
		);
		expect(qualityMessage("local_only")).toContain("this node only");
		expect(
			qualityMessage("local_only", [], { hasOtherObservers: false }),
		).toBeNull();
		expect(
			qualityMessage("local_only", [], { localIsObserver: false }),
		).toContain("not an observer");
		expect(qualityMessage("complete")).toBeNull();
		expect(mergedHistoryQuality("partial", "local_only")).toBe("partial");
		expect(mergedHistoryQuality("complete", "local_only")).toBe("local_only");
		expect(mergedHistoryQuality("complete", "partial")).toBe("partial");
		expect(mergedHistoryQuality("complete", undefined)).toBe("complete");
	});

	it("classifies local observer membership and other observers", () => {
		const primary = fixtureCatalog.identifier.nodePrimary();
		expect(
			monitorObserverContext(primary, [
				{ node_id: fixtureCatalog.identifier.nodePrimary() },
			]),
		).toEqual({
			localIsObserver: true,
			hasOtherObservers: false,
		});
		expect(
			monitorObserverContext(primary, [
				{ node_id: fixtureCatalog.identifier.nodeSecondary() },
			]),
		).toEqual({
			localIsObserver: false,
			hasOtherObservers: true,
		});
		expect(
			monitorObserverContext(primary, [
				{ node_id: fixtureCatalog.identifier.nodePrimary() },
				{ node_id: fixtureCatalog.identifier.nodeSecondary() },
			]),
		).toEqual({ localIsObserver: true, hasOtherObservers: true });
		expect(monitorObserverContext(undefined, [])).toEqual({
			localIsObserver: true,
			hasOtherObservers: true,
		});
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

	it("keeps healthy up monitors in the up filter", () => {
		const monitor = {
			monitor_id: "monitor-1",
			status: "up",
			stale: false,
			partial: false,
			unreachable_node_ids: [],
			quality: "complete",
			recent_6h: {
				expected: 6,
				executed: 6,
				coverage_percent: 100,
				availability_percent: 100,
				latest_latency_ms: 10,
				latest_observed_at_unix_seconds: 1,
				slots: [],
			},
		} as unknown as ServiceMonitorSummary;
		expect(isAttention(monitor)).toBe(false);
		expect(isHealthy(monitor)).toBe(true);
	});
});
