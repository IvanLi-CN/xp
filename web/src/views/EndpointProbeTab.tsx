import { useEffect, useMemo, useState } from "react";

import type { AdminEndpointProbeHistoryResponse } from "../api/adminEndpointProbes";
import type { EndpointProbeStatus } from "../api/adminEndpoints";
import { Button } from "../components/Button";
import {
	NodeNameLink,
	compareNodeIdsByDisplayName,
} from "../components/NodeNameLink";
import { CapabilityUnavailableState, PageState } from "../components/PageState";
import { ResourceTable } from "../components/ResourceTable";
import { badgeClass } from "../components/ui-helpers";
import { formatBackendError } from "../utils/backendErrorMessage";

function statusClass(status: EndpointProbeStatus): string {
	switch (status) {
		case "up":
			return "bg-success";
		case "degraded":
			return "bg-warning";
		case "down":
			return "bg-destructive";
		default:
			return "bg-border";
	}
}

function statusLabel(status: EndpointProbeStatus): string {
	switch (status) {
		case "up":
			return "Up";
		case "degraded":
			return "Degraded";
		case "down":
			return "Down";
		default:
			return "Missing";
	}
}

function sampleBadgeClass(sample: { ok: boolean; skipped?: boolean | null }) {
	if (sample.skipped === true) return badgeClass("neutral", "sm");
	return sample.ok ? badgeClass("success", "sm") : badgeClass("error", "sm");
}

export function EndpointProbeTab(props: {
	history: AdminEndpointProbeHistoryResponse | undefined;
	isLoading: boolean;
	error: unknown;
	onRetry: () => void;
	nodeNamesById: Map<string, string>;
	isCapabilityUnavailable: boolean;
	capabilityUnavailableReason?: string | null;
	isReadOnly: boolean;
	isTesting: boolean;
	onTestNow: () => void;
}) {
	const {
		history,
		isLoading,
		error,
		onRetry,
		nodeNamesById,
		isCapabilityUnavailable,
		capabilityUnavailableReason,
		isReadOnly,
		isTesting,
		onTestNow,
	} = props;

	const slots = history?.slots ?? [];
	const latestParticipatingNodes =
		history?.participating_nodes ?? history?.expected_nodes ?? 0;

	const defaultSelectedHour = useMemo(() => {
		const withData = [...slots].reverse().find((slot) => slot.sample_count > 0);
		return withData?.hour ?? slots[slots.length - 1]?.hour ?? null;
	}, [slots]);

	const [selectedHour, setSelectedHour] = useState<string | null>(null);

	useEffect(() => {
		if (!selectedHour && defaultSelectedHour) {
			setSelectedHour(defaultSelectedHour);
		}
	}, [defaultSelectedHour, selectedHour]);

	const selected = useMemo(() => {
		if (!selectedHour) return null;
		return slots.find((slot) => slot.hour === selectedHour) ?? null;
	}, [slots, selectedHour]);
	const selectedParticipatingNodes =
		selected?.participating_nodes ?? latestParticipatingNodes;
	const selectedSamples = useMemo(
		() =>
			selected
				? [...selected.by_node].sort((first, second) =>
						compareNodeIdsByDisplayName(
							first.node_id,
							second.node_id,
							nodeNamesById,
						),
					)
				: [],
		[selected, nodeNamesById],
	);

	if (isCapabilityUnavailable) {
		return (
			<CapabilityUnavailableState
				title="Probe statistics unavailable"
				reason={capabilityUnavailableReason}
			/>
		);
	}

	if (isLoading) {
		return (
			<PageState
				variant="loading"
				title="Loading probe stats"
				description="Fetching probe history from the xp API."
			/>
		);
	}

	if (error) {
		return (
			<PageState
				variant="error"
				title="Failed to load probe stats"
				description={formatBackendError(error)}
				error={error}
				action={
					<Button variant="secondary" onClick={onRetry}>
						Retry
					</Button>
				}
			/>
		);
	}

	return (
		<div className="space-y-6">
			<div className="xp-card">
				<div className="xp-card-body space-y-3">
					<h2 className="xp-card-title">Cluster probe</h2>
					<div className="flex flex-col gap-3 md:flex-row md:items-center md:justify-between">
						<p className="text-sm text-muted-foreground">
							Run a cluster-wide probe for all endpoints. Results are stored
							hourly and shown in the endpoint list.
						</p>
						<Button
							variant="secondary"
							loading={isTesting}
							disabled={isReadOnly}
							onClick={onTestNow}
						>
							Test now
						</Button>
					</div>
				</div>
			</div>

			<div className="xp-card">
				<div className="xp-card-body space-y-4">
					<h2 className="xp-card-title">Last 24 hours</h2>
					<p className="text-sm text-muted-foreground">
						Each bar represents one hour bucket (UTC). Click a bar to inspect
						per-node results.
					</p>

					<div className="flex flex-wrap items-end gap-1">
						{slots.map((slot) => {
							const isSelected = slot.hour === selectedHour;
							const skippedCount =
								slot.skipped_count ??
								slot.by_node.filter((sample) => sample.skipped === true).length;
							const testedCount =
								slot.tested_count ??
								Math.max(0, slot.sample_count - skippedCount);
							const participatingNodes =
								slot.participating_nodes ?? latestParticipatingNodes;
							const reportedLabel = participatingNodes
								? `${slot.sample_count}/${participatingNodes}`
								: String(slot.sample_count);
							const probeSlotTitle = [
								`${slot.hour} • ${statusLabel(slot.status)}`,
								`OK (tested): ${slot.ok_count}/${testedCount}`,
								`Skipped: ${skippedCount}`,
								`Reported: ${reportedLabel}`,
							].join(" • ");
							return (
								<button
									key={slot.hour}
									type="button"
									title={probeSlotTitle}
									onClick={() => setSelectedHour(slot.hour)}
									className={[
										"h-6 w-2 rounded-sm transition-shadow",
										statusClass(slot.status),
										slot.status === "missing" ? "opacity-50" : "",
										isSelected
											? "ring-2 ring-primary ring-offset-2 ring-offset-background"
											: "",
									]
										.filter(Boolean)
										.join(" ")}
								/>
							);
						})}
					</div>
				</div>
			</div>

			<div className="grid gap-6 lg:grid-cols-2">
				<div className="xp-card">
					<div className="xp-card-body space-y-2">
						<h2 className="xp-card-title">Selected hour</h2>
						{selected ? (
							(() => {
								const skippedCount =
									selected.skipped_count ??
									selected.by_node.filter((sample) => sample.skipped === true)
										.length;
								const testedCount =
									selected.tested_count ??
									Math.max(0, selected.sample_count - skippedCount);
								return (
									<div className="space-y-1 text-sm">
										<p>
											Hour: <span className="font-mono">{selected.hour}</span>
										</p>
										<p>
											Status:{" "}
											<span className="font-mono">
												{statusLabel(selected.status)}
											</span>
										</p>
										<p>
											OK (tested):{" "}
											<span className="font-mono">
												{selected.ok_count}/{testedCount}
											</span>
										</p>
										<p>
											Skipped: <span className="font-mono">{skippedCount}</span>
										</p>
										<p>
											Reported:{" "}
											<span className="font-mono">
												{selectedParticipatingNodes
													? `${selected.sample_count}/${selectedParticipatingNodes}`
													: String(selected.sample_count)}
											</span>
										</p>
										<p>
											Latency (p50):{" "}
											<span className="font-mono">
												{selected.latency_ms_p50 ?? "-"} ms
											</span>
										</p>
										<p>
											Latency (p95):{" "}
											<span className="font-mono">
												{selected.latency_ms_p95 ?? "-"} ms
											</span>
										</p>
									</div>
								);
							})()
						) : (
							<p className="text-sm text-muted-foreground">No slot selected.</p>
						)}
					</div>
				</div>

				<div className="xp-card">
					<div className="xp-card-body space-y-2">
						<h2 className="xp-card-title">Probe config</h2>
						<p className="text-sm text-muted-foreground">
							Probe config hash is recorded per node sample.
						</p>
						<p className="text-sm">
							Participating nodes:{" "}
							<span className="font-mono">{selectedParticipatingNodes}</span>
						</p>
					</div>
				</div>
			</div>

			<div className="xp-card">
				<div className="xp-card-body space-y-4">
					<h2 className="xp-card-title">Per-node results</h2>
					{selected ? (
						selectedSamples.length === 0 ? (
							<p className="text-sm text-muted-foreground">
								No samples for this hour.
							</p>
						) : (
							<ResourceTable
								ariaLabel="Endpoint probe node results"
								headers={[
									{ key: "node", label: "Node" },
									{ key: "ok", label: "OK" },
									{ key: "latency", label: "Latency (ms)" },
									{ key: "checkedAt", label: "Checked at" },
									{ key: "error", label: "Error" },
								]}
							>
								{selectedSamples.map((sample) => (
									<tr key={sample.node_id}>
										<td>
											<NodeNameLink
												nodeId={sample.node_id}
												nodeName={nodeNamesById.get(sample.node_id)}
											/>
										</td>
										<td>
											<span className={sampleBadgeClass(sample)}>
												{sample.skipped === true
													? "SKIP"
													: sample.ok
														? "OK"
														: "FAIL"}
											</span>
										</td>
										<td className="font-mono text-xs">
											{sample.latency_ms ?? "-"}
										</td>
										<td className="font-mono text-xs">{sample.checked_at}</td>
										<td className="font-mono text-xs">{sample.error ?? "-"}</td>
									</tr>
								))}
							</ResourceTable>
						)
					) : (
						<p className="text-sm text-muted-foreground">
							Select an hour slot to view results.
						</p>
					)}
				</div>
			</div>
		</div>
	);
}
