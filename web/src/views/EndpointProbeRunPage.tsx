import { useQuery } from "@tanstack/react-query";
import { Link, useNavigate, useParams } from "@tanstack/react-router";
import { useEffect, useMemo, useState } from "react";

import { buttonVariants } from "@/components/ui/button";

import {
	type AdminEndpointProbeRunNodeStatus,
	AdminEndpointProbeRunSseEndpointSampleSchema,
	AdminEndpointProbeRunSseHelloSchema,
	AdminEndpointProbeRunSseLaggedSchema,
	AdminEndpointProbeRunSseNodeErrorSchema,
	AdminEndpointProbeRunSseNodeProgressSchema,
	AdminEndpointProbeRunSseNotFoundSchema,
	type AdminEndpointProbeRunStatusResponse,
	type EndpointProbeAppendSample,
	fetchAdminEndpointProbeRunStatus,
} from "../api/adminEndpointProbes";
import {
	type EndpointProbeStatus,
	fetchAdminEndpoints,
} from "../api/adminEndpoints";
import { fetchAdminNodes } from "../api/adminNodes";
import { isBackendApiError } from "../api/backendError";
import { startSseStream } from "../api/sse";
import { useApiCapability } from "../api/useApiCompatibility";
import { Button } from "../components/Button";
import {
	NodeNameLink,
	compareNodeIdsByDisplayName,
} from "../components/NodeNameLink";
import { PageHeader } from "../components/PageHeader";
import { CapabilityUnavailableState, PageState } from "../components/PageState";
import { ResourceTable } from "../components/ResourceTable";
import { useToast } from "../components/Toast";
import { readAdminToken } from "../components/auth";
import { badgeClass } from "../components/ui-helpers";
import { useAppRuntime } from "../offline/appRuntime";
import { computeEndpointProbeStatus } from "../utils/endpointProbeStatus";

function formatErrorMessage(error: unknown): string {
	if (isBackendApiError(error)) {
		const code = error.code ? ` ${error.code}` : "";
		return `${error.status}${code}: ${error.message}`;
	}
	if (error instanceof Error) return error.message;
	return String(error);
}

function statusBadgeClass(status: AdminEndpointProbeRunNodeStatus): string {
	switch (status) {
		case "running":
			return badgeClass("info", "sm");
		case "finished":
			return badgeClass("success", "sm");
		case "failed":
			return badgeClass("error", "sm");
		case "busy":
			return badgeClass("warning", "sm");
		case "not_found":
			return badgeClass("outline", "sm");
		case "unknown":
			return badgeClass("neutral", "sm");
	}
}

function statusLabel(status: AdminEndpointProbeRunNodeStatus): string {
	switch (status) {
		case "running":
			return "Running";
		case "finished":
			return "Finished";
		case "failed":
			return "Failed";
		case "busy":
			return "Busy";
		case "not_found":
			return "Not found";
		case "unknown":
			return "Unknown";
	}
}

function endpointStatusBadgeClass(status: EndpointProbeStatus): string {
	switch (status) {
		case "up":
			return badgeClass("success", "sm");
		case "degraded":
			return badgeClass("warning", "sm");
		case "down":
			return badgeClass("error", "sm");
		case "missing":
			return badgeClass("neutral", "sm");
	}
}

function endpointStatusLabel(status: EndpointProbeStatus): string {
	switch (status) {
		case "up":
			return "Up";
		case "degraded":
			return "Degraded";
		case "down":
			return "Down";
		case "missing":
			return "Missing";
	}
}

type NodeRunner = AdminEndpointProbeRunStatusResponse["nodes"][number];

type HasUpdatedAt = { updated_at: string };

function pickNewestByUpdatedAt<T extends HasUpdatedAt>(
	a: T | undefined,
	b: T | undefined,
): T | undefined {
	if (!a) return b;
	if (!b) return a;

	const aTs = Date.parse(a.updated_at);
	const bTs = Date.parse(b.updated_at);
	if (Number.isNaN(aTs) || Number.isNaN(bTs)) {
		return a.updated_at >= b.updated_at ? a : b;
	}
	return aTs >= bTs ? a : b;
}

export function countParticipatingRunNodes(
	nodes: NodeRunner[],
	endpointSamplesById: Record<
		string,
		Record<string, EndpointProbeAppendSample>
	>,
): number {
	const participantIds = new Set(
		nodes.filter((node) => node.progress).map((node) => node.node_id),
	);
	for (const samplesByNode of Object.values(endpointSamplesById)) {
		for (const nodeId of Object.keys(samplesByNode)) {
			participantIds.add(nodeId);
		}
	}
	return participantIds.size;
}

function percentile(values: number[], p: number): number | null {
	if (values.length === 0) return null;
	const sorted = [...values].sort((a, b) => a - b);
	const idx = Math.round((sorted.length - 1) * Math.max(0, Math.min(1, p)));
	return sorted[idx] ?? null;
}

export function EndpointProbeRunPage() {
	const { runId } = useParams({ from: "/app/endpoints/probe/runs/$runId" });
	const navigate = useNavigate();
	const adminToken = readAdminToken();
	const appRuntime = useAppRuntime();
	const endpointsCapability = useApiCapability("admin.endpoints");
	const probesCapability = useApiCapability("admin.node-probes");
	const { pushToast } = useToast();

	const [sseConnected, setSseConnected] = useState(false);
	const [nodeRunnersById, setNodeRunnersById] = useState<
		Record<string, NodeRunner>
	>({});
	const [endpointSamplesById, setEndpointSamplesById] = useState<
		Record<string, Record<string, EndpointProbeAppendSample>>
	>({});
	const [liveHour, setLiveHour] = useState<string | null>(null);
	const [liveConfigHash, setLiveConfigHash] = useState<string | null>(null);
	const [autoRefreshedResults, setAutoRefreshedResults] = useState(false);

	const statusQuery = useQuery({
		queryKey: ["adminEndpointProbeRunStatus", adminToken, runId],
		enabled: adminToken.length > 0 && probesCapability.available,
		queryFn: ({ signal }) =>
			fetchAdminEndpointProbeRunStatus(adminToken, runId, signal),
	});

	const endpointsQuery = useQuery({
		queryKey: ["adminEndpoints", adminToken],
		enabled: adminToken.length > 0 && endpointsCapability.available,
		queryFn: ({ signal }) => fetchAdminEndpoints(adminToken, signal),
	});

	const nodesQuery = useQuery({
		queryKey: ["adminNodes", adminToken],
		enabled: adminToken.length > 0 && probesCapability.available,
		queryFn: ({ signal }) => fetchAdminNodes(adminToken, signal),
	});

	const nodeNamesById = useMemo(
		() =>
			new Map(
				(nodesQuery.data?.items ?? []).map((node) => [
					node.node_id,
					node.node_name,
				]),
			),
		[nodesQuery.data],
	);

	useEffect(() => {
		const data = statusQuery.data;
		if (!data) return;

		setNodeRunnersById((prev) => {
			const next: Record<string, NodeRunner> = {};
			for (const node of data.nodes) {
				const existing = prev[node.node_id];
				next[node.node_id] = {
					...node,
					progress: pickNewestByUpdatedAt(existing?.progress, node.progress),
					current: pickNewestByUpdatedAt(existing?.current, node.current),
				};
			}
			return next;
		});
	}, [statusQuery.data]);

	useEffect(() => {
		setSseConnected(false);
		setEndpointSamplesById({});
		setLiveHour(null);
		setLiveConfigHash(null);
		setAutoRefreshedResults(false);

		if (
			adminToken.length === 0 ||
			!probesCapability.available ||
			!appRuntime.isOnline
		)
			return;

		const handle = startSseStream({
			url: `/api/admin/endpoints/probe/runs/${encodeURIComponent(runId)}/events`,
			headers: {
				Authorization: `Bearer ${adminToken}`,
			},
			onMessage: ({ event, data }) => {
				let json: unknown;
				try {
					json = JSON.parse(data);
				} catch {
					return;
				}

				if (event === "hello") {
					const parsed = AdminEndpointProbeRunSseHelloSchema.safeParse(json);
					if (parsed.success) setSseConnected(true);
					return;
				}

				if (event === "progress") {
					const parsed =
						AdminEndpointProbeRunSseNodeProgressSchema.safeParse(json);
					if (!parsed.success) return;

					const { node_id, progress } = parsed.data;
					setLiveHour(progress.hour);
					setLiveConfigHash(progress.config_hash);
					setNodeRunnersById((prev) => {
						const existing = prev[node_id];
						const status: AdminEndpointProbeRunNodeStatus =
							progress.status === "running"
								? "running"
								: progress.status === "finished"
									? "finished"
									: "failed";
						const nextNode: NodeRunner = {
							node_id,
							status,
							progress,
							current: existing?.current,
							error: progress.error ?? existing?.error,
						};
						return { ...prev, [node_id]: nextNode };
					});
					return;
				}

				if (event === "sample") {
					const parsed =
						AdminEndpointProbeRunSseEndpointSampleSchema.safeParse(json);
					if (!parsed.success) return;

					const { node_id, sample } = parsed.data;
					setEndpointSamplesById((prev) => {
						const endpointId = sample.endpoint_id;
						const byNode = prev[endpointId] ?? {};
						return {
							...prev,
							[endpointId]: {
								...byNode,
								[node_id]: sample,
							},
						};
					});
					return;
				}

				if (event === "node_error") {
					const parsed =
						AdminEndpointProbeRunSseNodeErrorSchema.safeParse(json);
					if (!parsed.success) return;
					pushToast({
						variant: "error",
						message: `SSE node error (${parsed.data.node_id}): ${parsed.data.error}`,
					});
					return;
				}

				if (event === "lagged") {
					const parsed = AdminEndpointProbeRunSseLaggedSchema.safeParse(json);
					if (!parsed.success) return;
					pushToast({
						variant: "info",
						message: `SSE lagged (${parsed.data.node_id}): missed ${parsed.data.missed} events`,
					});
					return;
				}

				if (event === "not_found") {
					const parsed = AdminEndpointProbeRunSseNotFoundSchema.safeParse(json);
					if (!parsed.success) return;
					setNodeRunnersById((prev) => {
						const existing = prev[parsed.data.node_id];
						const nextNode: NodeRunner = {
							node_id: parsed.data.node_id,
							status: "not_found",
							progress: existing?.progress,
							current: existing?.current,
							error: existing?.error,
						};
						return { ...prev, [parsed.data.node_id]: nextNode };
					});
				}
			},
			onOpen: () => {
				setSseConnected(true);
			},
			onError: (err) => {
				pushToast({
					variant: "error",
					message: `SSE connection failed: ${formatErrorMessage(err)}`,
				});
			},
			onClose: () => {
				setSseConnected(false);
			},
		});

		return () => handle.close();
	}, [
		adminToken,
		appRuntime.isOnline,
		probesCapability.available,
		pushToast,
		runId,
	]);

	const nodesForUi = useMemo(() => {
		const data = statusQuery.data;
		if (!data) return [];

		const liveNodes = Object.values(nodeRunnersById);
		if (liveNodes.length > 0) {
			return liveNodes
				.slice()
				.sort((a, b) =>
					compareNodeIdsByDisplayName(a.node_id, b.node_id, nodeNamesById),
				);
		}

		return data.nodes
			.slice()
			.sort((a, b) =>
				compareNodeIdsByDisplayName(a.node_id, b.node_id, nodeNamesById),
			);
	}, [nodeNamesById, nodeRunnersById, statusQuery.data]);

	const overallStatus = useMemo(() => {
		const data = statusQuery.data;
		if (!data) return "unknown";

		const anyRunning = nodesForUi.some((n) => n.status === "running");
		const anyFailed = nodesForUi.some((n) => n.status === "failed");
		const anyFinished = nodesForUi.some((n) => n.status === "finished");
		const anyUnknown = nodesForUi.some((n) => n.status === "unknown");

		if (anyRunning) return "running";
		if (anyFailed) return "failed";
		if (anyFinished) return "finished";
		if (anyUnknown) return "unknown";
		return data.status;
	}, [nodesForUi, statusQuery.data]);

	useEffect(() => {
		if (autoRefreshedResults) return;
		if (overallStatus !== "finished" && overallStatus !== "failed") return;

		setAutoRefreshedResults(true);
		statusQuery.refetch();
		endpointsQuery.refetch();
	}, [autoRefreshedResults, overallStatus, endpointsQuery, statusQuery]);

	if (endpointsCapability.unavailable || probesCapability.unavailable) {
		return (
			<CapabilityUnavailableState
				title="Probe run unavailable"
				reason={probesCapability.reason ?? endpointsCapability.reason}
			/>
		);
	}

	if (adminToken.length === 0) {
		return (
			<PageState
				variant="empty"
				title="Admin token required"
				description="Set an admin token to view probe progress."
				action={
					<Link className={buttonVariants()} to="/login">
						Go to login
					</Link>
				}
			/>
		);
	}

	const actions = (
		<>
			<Button
				variant="ghost"
				onClick={() => navigate({ to: "/endpoints" })}
				disabled={statusQuery.isLoading}
			>
				Back
			</Button>
			<Button
				variant="secondary"
				loading={statusQuery.isFetching || endpointsQuery.isFetching}
				onClick={() => {
					statusQuery.refetch();
					endpointsQuery.refetch();
				}}
			>
				Refresh
			</Button>
		</>
	);

	if (statusQuery.isLoading) {
		return (
			<div className="space-y-6">
				<PageHeader
					title="Endpoint probe run"
					description={`Run ID: ${runId}`}
					actions={<div className="flex flex-wrap gap-2">{actions}</div>}
				/>
				<PageState
					variant="loading"
					title="Loading probe status"
					description="Fetching run progress from the xp API."
				/>
			</div>
		);
	}

	if (statusQuery.isError) {
		return (
			<div className="space-y-6">
				<PageHeader
					title="Endpoint probe run"
					description={`Run ID: ${runId}`}
					actions={<div className="flex flex-wrap gap-2">{actions}</div>}
				/>
				<PageState
					variant="error"
					title="Failed to load probe status"
					description={formatErrorMessage(statusQuery.error)}
					error={statusQuery.error}
					action={
						<Button variant="secondary" onClick={() => statusQuery.refetch()}>
							Retry
						</Button>
					}
				/>
			</div>
		);
	}

	const data = statusQuery.data;
	if (!data) {
		return (
			<div className="space-y-6">
				<PageHeader
					title="Endpoint probe run"
					description={`Run ID: ${runId}`}
					actions={<div className="flex flex-wrap gap-2">{actions}</div>}
				/>
				<PageState
					variant="loading"
					title="Loading probe status"
					description="Waiting for the xp API response."
				/>
			</div>
		);
	}
	const hour = liveHour ?? data.hour ?? "-";
	const configHash = liveConfigHash ?? data.config_hash ?? "";
	const configHashShort = configHash ? `${configHash.slice(0, 12)}…` : "-";

	const overallBadgeClass =
		overallStatus === "running"
			? badgeClass("info", "sm")
			: overallStatus === "finished"
				? badgeClass("success", "sm")
				: overallStatus === "failed"
					? badgeClass("error", "sm")
					: overallStatus === "unknown"
						? badgeClass("neutral", "sm")
						: badgeClass("outline", "sm");

	const overallLabel =
		overallStatus === "running"
			? "Running"
			: overallStatus === "finished"
				? "Finished"
				: overallStatus === "failed"
					? "Failed"
					: overallStatus === "unknown"
						? "Unknown"
						: "Not found";

	const participatingNodes = countParticipatingRunNodes(
		nodesForUi,
		endpointSamplesById,
	);
	const runHourKey = liveHour ?? data.hour ?? null;

	const resultsContent = (() => {
		if (endpointsQuery.isLoading) {
			return (
				<div className="text-sm text-muted-foreground">
					Loading endpoint results (status/latency)...
				</div>
			);
		}

		if (endpointsQuery.isError) {
			return (
				<div className="text-sm text-destructive">
					Failed to load endpoint results:{" "}
					{formatErrorMessage(endpointsQuery.error)}
				</div>
			);
		}

		const endpoints = endpointsQuery.data?.items ?? [];
		if (endpoints.length === 0) {
			return (
				<div className="text-sm text-muted-foreground">
					No endpoints found for this cluster.
				</div>
			);
		}

		return (
			<ResourceTable
				ariaLabel="Endpoint probe results"
				headers={[
					{ key: "endpoint", label: "Endpoint" },
					{ key: "result", label: "Result" },
				]}
			>
				{endpoints.map((endpoint) => {
					const samplesByNode = endpointSamplesById[endpoint.endpoint_id] ?? {};
					const samples = Object.values(samplesByNode);

					const skippedCount = samples.filter((s) => s.skipped === true).length;
					const okSamples = samples.filter((s) => s.ok && s.skipped !== true);
					const okCount = okSamples.length;
					const sampleCount = samples.length;
					const latencies = okSamples
						.map((s) => s.latency_ms)
						.filter((v): v is number => typeof v === "number");
					const latencyP50 = percentile(latencies, 0.5);
					const checkedAtFromSse =
						samples
							.map((s) => s.checked_at)
							.sort()
							.pop() ?? null;

					const slot =
						runHourKey && endpoint.probe?.slots
							? (endpoint.probe.slots.find((s) => s.hour === runHourKey) ??
								null)
							: null;

					const hourStatus: EndpointProbeStatus =
						sampleCount > 0
							? computeEndpointProbeStatus({
									participatingNodes,
									sampleCount,
									okCount,
									skippedCount,
								})
							: (slot?.status ?? "missing");
					const latencyMs = latencyP50 ?? slot?.latency_ms_p50 ?? null;
					const checkedAt = checkedAtFromSse ?? slot?.checked_at ?? null;

					const resultTooltip = checkedAt
						? `Checked at: ${checkedAt}`
						: undefined;
					return (
						<tr key={endpoint.endpoint_id}>
							<td className="space-y-1">
								<Link
									className="xp-link font-mono text-xs"
									to="/endpoints/$endpointId"
									params={{ endpointId: endpoint.endpoint_id }}
								>
									{endpoint.tag}
								</Link>
								<div className="font-mono text-xs opacity-70">
									{endpoint.endpoint_id}
								</div>
								<Link
									className="text-xs text-muted-foreground underline-offset-4 transition-colors hover:text-primary hover:underline"
									to="/endpoints/$endpointId"
									params={{ endpointId: endpoint.endpoint_id }}
									search={{ tab: "probe" }}
								>
									View stats
								</Link>
							</td>
							<td title={resultTooltip}>
								<div className="flex flex-wrap items-center gap-2">
									<span className={endpointStatusBadgeClass(hourStatus)}>
										{endpointStatusLabel(hourStatus)}
									</span>
									<span className="font-mono text-xs">
										{latencyMs ?? "-"}{" "}
										{typeof latencyMs === "number" ? (
											<span className="opacity-70">ms</span>
										) : null}
									</span>
								</div>
							</td>
						</tr>
					);
				})}
			</ResourceTable>
		);
	})();

	const nodeRunnersContent = (
		<ResourceTable
			ariaLabel="Endpoint probe node runners"
			headers={[
				{ key: "node", label: "Node" },
				{ key: "status", label: "Status" },
				{ key: "progress", label: "Progress" },
				{ key: "updated", label: "Updated" },
				{ key: "error", label: "Error" },
			]}
		>
			{nodesForUi.map((node) => {
				const progress = node.progress;
				const done = progress?.endpoints_done ?? 0;
				const total = progress?.endpoints_total ?? 0;

				const progressLabel = progress
					? `${done}/${total}`
					: node.status === "busy" && node.current
						? `busy: ${node.current.run_id}`
						: "-";

				const progressMax = total > 0 ? total : 1;
				const error =
					node.error ??
					node.progress?.error ??
					(node.status === "failed" ? "-" : "");

				return (
					<tr key={node.node_id}>
						<td>
							<NodeNameLink
								nodeId={node.node_id}
								nodeName={nodeNamesById.get(node.node_id)}
							/>
						</td>
						<td>
							<span className={statusBadgeClass(node.status)}>
								{statusLabel(node.status)}
							</span>
						</td>
						<td className="min-w-48">
							<div className="space-y-1">
								<div className="font-mono text-xs text-muted-foreground">
									{progressLabel}
								</div>
								<div className="h-2 overflow-hidden rounded-full bg-muted">
									<div
										className="h-full w-full origin-left rounded-full bg-primary transition-transform"
										style={{
											transform: `scaleX(${Math.max(0, Math.min(1, done / progressMax))})`,
										}}
									/>
								</div>
							</div>
						</td>
						<td className="font-mono text-xs opacity-70">
							{progress?.updated_at ?? "-"}
						</td>
						<td className="font-mono text-xs text-destructive">
							{error || "-"}
						</td>
					</tr>
				);
			})}
		</ResourceTable>
	);

	return (
		<div className="space-y-6">
			<PageHeader
				title="Endpoint probe run"
				description="Cluster-wide endpoint test progress."
				meta={
					<div className="flex flex-wrap items-center gap-2">
						<span className={overallBadgeClass}>{overallLabel}</span>
						{sseConnected ? (
							<span className={badgeClass("ghost", "sm")}>live</span>
						) : null}
						<span className={badgeClass("ghost", "sm", "font-mono")}>
							{hour}
						</span>
						<span className={badgeClass("ghost", "sm", "font-mono")}>
							cfg {configHashShort}
						</span>
					</div>
				}
				actions={<div className="flex flex-wrap gap-2">{actions}</div>}
			/>

			<div className="rounded-2xl border border-border/70 bg-card p-4 shadow-sm">
				<div className="grid gap-3 md:grid-cols-2">
					<div>
						<div className="text-sm text-muted-foreground">Run ID</div>
						<div className="font-mono text-xs break-all">{data.run_id}</div>
					</div>
					<div>
						<div className="text-sm text-muted-foreground">Note</div>
						<div className="text-sm text-muted-foreground">
							This page updates live via SSE while the run is running.
						</div>
					</div>
				</div>
			</div>

			<div className="xp-card">
				<div className="xp-card-body space-y-4">
					<h2 className="xp-card-title">Endpoints (live)</h2>
					<p className="text-sm text-muted-foreground">
						This run tests endpoints. Status/latency is aggregated from node
						samples as they are reported.
					</p>
					{resultsContent}
				</div>
			</div>

			<details className="group overflow-hidden rounded-2xl border border-border/70 bg-card shadow-sm">
				<summary className="cursor-pointer list-none px-6 py-4 text-sm font-medium [&::-webkit-details-marker]:hidden">
					Node runners (progress)
				</summary>
				<div className="px-6 pb-6 pt-0">{nodeRunnersContent}</div>
			</details>
		</div>
	);
}
