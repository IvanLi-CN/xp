import { useState } from "react";

import type {
	NodeResourceHistoryMetric,
	ResourceRole,
	ResourceSnapshot,
	RuntimeResourceHistoryMetric,
} from "../api/adminResources";
import { Button } from "../components/Button";
import { ResourceSnapshotPanel } from "../components/ResourceSnapshotPanel";
import {
	measurement,
	supportedResourceSnapshot,
	xpProxyResourceSnapshot,
} from "../fixture-policy/resourceMonitoring";

type ScenarioId = "xp-proxy" | "xray" | "legacy" | "container";

type Scenario = {
	id: ScenarioId;
	title: string;
	description: string;
	snapshot: ResourceSnapshot;
};

const unsupportedRuntimeMetrics = {
	cpu_percent: measurement(undefined, "unsupported", "runtime_not_managed"),
	rss_bytes: measurement(undefined, "unsupported", "runtime_not_managed"),
	pss_bytes: measurement(undefined, "unsupported", "runtime_not_managed"),
	read_bytes_per_second: measurement(
		undefined,
		"unsupported",
		"runtime_not_managed",
	),
	write_bytes_per_second: measurement(
		undefined,
		"unsupported",
		"runtime_not_managed",
	),
	fd_count: measurement(undefined, "unsupported", "runtime_not_managed"),
	thread_count: measurement(undefined, "unsupported", "runtime_not_managed"),
};

/** The server-side legacy view: old consumers never receive the xp_proxy role. */
function legacyIngressView(snapshot: ResourceSnapshot): ResourceSnapshot {
	return {
		...snapshot,
		capability: "partial",
		runtimes: snapshot.runtimes.map((runtime) =>
			runtime.role === "xp_proxy"
				? {
						role: "xray",
						state: "not_managed",
						capability: "unsupported",
						metrics: unsupportedRuntimeMetrics,
					}
				: runtime,
		),
	};
}

const containerSnapshot: ResourceSnapshot = {
	...supportedResourceSnapshot,
	resource_domain: "cgroup",
	capability: "partial",
};

const scenarios: Scenario[] = [
	{
		id: "xp-proxy",
		title: "xp-proxy active",
		description:
			"The node runs xp-proxy. The ingress card is xp-proxy, the stopped xray " +
			"slot is gone, and the runtime history query uses role=xp_proxy.",
		snapshot: xpProxyResourceSnapshot,
	},
	{
		id: "xray",
		title: "xray active",
		description:
			"An xray node keeps the original four-role shape: xp, xray, " +
			"cloudflared, canary. No xp_proxy card is advertised.",
		snapshot: supportedResourceSnapshot,
	},
	{
		id: "legacy",
		title: "Legacy consumer",
		description:
			"A request without role_set=ingress-runtime-v1 receives the legacy " +
			"shape. An xp-proxy node is represented by xray not_managed so old " +
			"Web builds remain decodable.",
		snapshot: legacyIngressView(xpProxyResourceSnapshot),
	},
	{
		id: "container",
		title: "Container (cgroup)",
		description:
			"Official single-image containers stay Xray-only. The domain is " +
			"cgroup and the snapshot never advertises xp_proxy.",
		snapshot: containerSnapshot,
	},
];

const noteClassName =
	"rounded-xl border border-border/70 bg-muted/30 px-4 py-3 text-sm " +
	"leading-6 text-muted-foreground";

const HISTORY_START = Date.parse("2026-09-01T00:00:00Z");

function series(base: number, amplitude: number, step: number, count = 36) {
	return Array.from({ length: count }, (_, index) => ({
		observed_at: new Date(HISTORY_START + index * 60_000).toISOString(),
		value: Math.max(0, base + Math.sin(index / 3.2) * amplitude + index * step),
	}));
}

const domainHistory = {
	cpu_busy_percent: series(42, 7, 0.2),
	memory_available_bytes: series(7.3 * 1024 ** 3, 0.35 * 1024 ** 3, 0),
	"filesystem.root.used_percent": series(36, 1.4, 0.04),
	cpu_iowait_percent: series(1.2, 0.35, 0.01),
} satisfies Partial<
	Record<
		NodeResourceHistoryMetric,
		Array<{ observed_at: string; value?: number | null }>
	>
>;

const runtimeHistory = {
	cpu_percent: series(18, 4, 0.15),
	rss_bytes: series(96 * 1024 ** 2, 7 * 1024 ** 2, 0),
	pss_bytes: series(83 * 1024 ** 2, 6 * 1024 ** 2, 0),
	read_bytes_per_second: series(240 * 1024, 40 * 1024, 0),
	write_bytes_per_second: series(76 * 1024, 18 * 1024, 0),
	fd_count: series(188, 8, 0.2),
	thread_count: series(21, 2, 0.05),
} satisfies Partial<
	Record<
		RuntimeResourceHistoryMetric,
		Array<{ observed_at: string; value?: number | null }>
	>
>;

export function DemoResourceMonitoringPage() {
	const [scenarioId, setScenarioId] = useState<ScenarioId>("xp-proxy");
	const [selectedRuntimeRole, setSelectedRuntimeRole] =
		useState<ResourceRole | null>(null);
	const scenario =
		scenarios.find((candidate) => candidate.id === scenarioId) ?? scenarios[0];
	const selectedRuntime = scenario.snapshot.runtimes.find(
		(runtime) => runtime.role === selectedRuntimeRole,
	);
	const selectedRuntimeHistory =
		selectedRuntime?.state === "managed" &&
		selectedRuntime.capability !== "unsupported"
			? runtimeHistory
			: {};

	return (
		<div className="mx-auto max-w-6xl space-y-5 p-4 sm:p-6">
			<header className="space-y-2">
				<p className="text-xs font-semibold uppercase tracking-[0.18em] text-muted-foreground">
					Web Demo · Resource Monitoring
				</p>
				<h1 className="text-2xl font-semibold tracking-tight sm:text-3xl">
					Ingress runtime scenarios
				</h1>
				<p className="max-w-3xl text-sm leading-6 text-muted-foreground">
					These fixtures render the real Resources panel. Switch scenarios to
					compare the xp-proxy fix, the xray baseline, the legacy fallback, and
					the container-only Xray shape.
				</p>
			</header>

			<fieldset className="flex flex-wrap gap-2">
				<legend className="sr-only">Resource scenario</legend>
				{scenarios.map((candidate) => (
					<Button
						aria-pressed={candidate.id === scenario.id}
						key={candidate.id}
						onClick={() => {
							setScenarioId(candidate.id);
							setSelectedRuntimeRole(null);
						}}
						variant={candidate.id === scenario.id ? "primary" : "outline"}
					>
						{candidate.title}
					</Button>
				))}
			</fieldset>

			<div className={noteClassName}>
				<span className="font-semibold text-foreground">
					{scenario.title}:{" "}
				</span>
				{scenario.description}
			</div>

			<ResourceSnapshotPanel
				historyByMetric={domainHistory}
				isOnline
				onRuntimeDetailsChange={setSelectedRuntimeRole}
				runtimeHistoryByMetric={selectedRuntimeHistory}
				selectedRuntimeRole={selectedRuntimeRole}
				snapshot={scenario.snapshot}
			/>
		</div>
	);
}
