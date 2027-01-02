import type { AdminHistoryBuffersResponse } from "../api/adminHistoryBuffers";
import type { ServiceMonitorSummary } from "../api/adminServiceMonitors";

function percent(value: number | null): string {
	return value === null ? "-" : `${value.toFixed(2)}%`;
}

function qualityLabel(quality: ServiceMonitorSummary["quality"]): string {
	if (quality === "local_only") return "Local history";
	return quality === "complete" ? "Complete history" : "Partial history";
}

export function isAttention(monitor: ServiceMonitorSummary): boolean {
	return monitor.status !== "up" || monitor.stale || monitor.partial === true;
}

export function isHealthy(monitor: ServiceMonitorSummary): boolean {
	return monitor.status === "up" && !monitor.stale && monitor.partial !== true;
}

export function historyDetail(monitor: ServiceMonitorSummary): string {
	const rolling = monitor.recent_6h;
	const checks = `${rolling.executed}/${rolling.expected} local checks`;
	if (monitor.partial) {
		const unreachable = monitor.unreachable_node_ids?.length ?? 0;
		return `${checks} · ${qualityLabel(monitor.quality)} · ${unreachable} unreachable`;
	}
	if (monitor.quality !== "complete") {
		return `${checks} · ${qualityLabel(monitor.quality)}`;
	}
	if (rolling.coverage_percent !== null && rolling.coverage_percent < 100) {
		return `${checks} · ${percent(rolling.coverage_percent)} coverage`;
	}
	return checks;
}

export function qualityMessage(
	quality: "complete" | "partial" | "local_only",
	unreachableNodeIds: string[] = [],
	context: { localIsObserver?: boolean; hasOtherObservers?: boolean } = {},
): string | null {
	const localIsObserver = context.localIsObserver ?? true;
	const hasOtherObservers = context.hasOtherObservers ?? true;
	if (quality === "complete") return null;
	if (quality === "local_only") {
		if (!localIsObserver) {
			return "This node is not an observer for this monitor; history is stored only on observers.";
		}
		if (!hasOtherObservers) return null;
	}
	return quality === "partial"
		? [
				"History coverage is partial because some observers or slots are unavailable.",
				unreachableNodeIds.length > 0
					? `Unreachable observers: ${unreachableNodeIds.join(", ")}.`
					: "",
				"Coverage and availability only reflect received data.",
			]
				.filter(Boolean)
				.join(" ")
		: "Showing observations from this node only; other observers were not queried.";
}

export function mergedHistoryQuality(
	statusQuality: ServiceMonitorSummary["quality"] | undefined,
	historyQuality: ServiceMonitorSummary["quality"] | undefined,
): ServiceMonitorSummary["quality"] | undefined {
	if (statusQuality === "partial" || historyQuality === "partial") {
		return "partial";
	}
	return historyQuality ?? statusQuality;
}

type BufferNotice = {
	title: string;
	description: string;
};

export function monitorObserverContext(
	localNodeId: string | undefined,
	observers: Array<{ node_id: string }> | undefined,
): { localIsObserver: boolean; hasOtherObservers: boolean } {
	if (observers === undefined || localNodeId === undefined) {
		return { localIsObserver: true, hasOtherObservers: true };
	}
	const nodeIds = observers.map((observer) => observer.node_id);
	return {
		localIsObserver: nodeIds.includes(localNodeId),
		hasOtherObservers: !(nodeIds.length === 1 && nodeIds[0] === localNodeId),
	};
}

export function bufferWarning(
	data: AdminHistoryBuffersResponse | undefined,
	relevantNodeIds?: string[],
): BufferNotice | null {
	if (!data) return null;
	const relevant =
		relevantNodeIds && relevantNodeIds.length > 0
			? new Set(relevantNodeIds)
			: null;
	const items = relevant
		? data.items.filter((item) => relevant.has(item.node_id))
		: data.items;
	const unreachable = relevant
		? data.unreachable_node_ids.filter((nodeId) => relevant.has(nodeId))
		: data.unreachable_node_ids;
	const pressured = items.flatMap((item) =>
		item.buffers
			.filter((buffer) => {
				// Resource capacity equals its 24-hour retention window, so a full resource buffer is
				// normal steady state. Only its byte cap indicates real pressure.
				const entriesPressured =
					buffer.store !== "resource" &&
					(buffer.entries >= buffer.capacity_entries ||
						buffer.entries * 100 >= buffer.capacity_entries * 80);
				const bytesPressured =
					buffer.bytes >= buffer.capacity_bytes ||
					buffer.bytes * 100 >= buffer.capacity_bytes * 80;
				return entriesPressured || bytesPressured;
			})
			.map((buffer) => `${item.node_id}/${buffer.store}`),
	);
	const parts: string[] = [];
	if (pressured.length > 0) {
		parts.push(
			`Local history buffer pressure on ${pressured.join(", ")}.`,
			"Oldest entries are dropped first and capture continues.",
		);
	}
	if (data.partial && (!relevant || unreachable.length > 0)) {
		const unreachableLabel =
			unreachable.length > 0 ? unreachable.join(", ") : "unknown nodes";
		parts.push(
			`Buffer status is partial; unreachable nodes: ${unreachableLabel}.`,
		);
	}
	if (parts.length === 0) return null;
	return {
		title:
			pressured.length > 0
				? "History buffer pressure"
				: "History buffer status partial",
		description: parts.join(" "),
	};
}
