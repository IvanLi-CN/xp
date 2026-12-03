import { Alert } from "@/components/ui/alert";
import { Link } from "@tanstack/react-router";
import { useEffect, useLayoutEffect, useMemo, useRef, useState } from "react";

import type { AdminNodeRuntimeListItem } from "../api/adminNodeRuntime";
import { buildNodePageHref } from "../utils/navigation";
import { Button } from "./Button";
import { Icon } from "./Icon";
import { ResourceTable } from "./ResourceTable";
import { badgeClass } from "./ui-helpers";

const BADGE_GAP_PX = 4;
export const LIST_LAYOUT_BREAKPOINT_PX = 768;

type ProblematicComponent = { component: string; status: string };

export type NodeInventoryListProps = {
	items: AdminNodeRuntimeListItem[];
	partial: boolean;
	unreachableNodes: string[];
	isRefreshing?: boolean;
	onRefresh?: () => void;
};

function componentBadgeClass(status: string): string {
	switch (status) {
		case "up":
			return badgeClass("success", "sm");
		case "down":
			return badgeClass("error", "sm");
		case "degraded":
			return badgeClass("warning", "sm");
		case "unknown":
			return badgeClass("warning", "sm");
		case "disabled":
			return badgeClass("ghost", "sm");
		default:
			return badgeClass("outline", "sm");
	}
}

function historySlotClass(status: string): string {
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

function runtimeBadges(node: AdminNodeRuntimeListItem): ProblematicComponent[] {
	const ingress = node.ingress_runtime;
	const failingComponents = node.components
		.filter(
			(component) =>
				component.status === "down" || component.status === "unknown",
		)
		.map((component) => ({
			component: component.component,
			status: component.status,
		}));
	if (ingress && ingress.runtime !== "xray") {
		return [
			{ component: ingress.runtime, status: ingress.status },
			...failingComponents.filter((item) => item.component !== "xray"),
		];
	}
	return failingComponents;
}

function overflowBadgeClass(problematic: ProblematicComponent[]): string {
	return problematic.some((item) => item.status === "down")
		? badgeClass("error", "sm")
		: badgeClass("warning", "sm");
}

function ProblematicComponentsField({
	problematic,
}: {
	problematic: ProblematicComponent[];
}) {
	const containerRef = useRef<HTMLDivElement | null>(null);
	const componentBadgeRefs = useRef<Array<HTMLSpanElement | null>>([]);
	const plusBadgeRefs = useRef<Record<number, HTMLSpanElement | null>>({});
	const problematicSignature = problematic
		.map((item) => `${item.component}:${item.status}`)
		.join("|");
	const stableProblematicRef = useRef(problematic);
	const [visibleCount, setVisibleCount] = useState(problematic.length);

	useEffect(() => {
		stableProblematicRef.current = problematic;
		setVisibleCount(problematic.length);
	}, [problematic, problematic.length]);

	useLayoutEffect(() => {
		void problematicSignature;
		void problematic.length;

		const stableProblematic = stableProblematicRef.current;
		if (stableProblematic.length <= 1) return;

		let frame = 0;
		let observer: ResizeObserver | null = null;
		const measure = () => {
			const container = containerRef.current;
			if (!container) return;

			const availableWidth = Math.floor(container.clientWidth);
			if (availableWidth <= 0) return;

			const componentWidths = stableProblematic.map((_, index) =>
				Math.ceil(
					componentBadgeRefs.current[index]?.getBoundingClientRect().width ?? 0,
				),
			);
			if (componentWidths.some((width) => width <= 0)) {
				frame = window.requestAnimationFrame(measure);
				return;
			}

			const prefixWidths = new Array(stableProblematic.length + 1).fill(0);
			for (let i = 0; i < stableProblematic.length; i += 1) {
				prefixWidths[i + 1] = prefixWidths[i] + componentWidths[i];
			}

			const allVisibleWidth =
				prefixWidths[stableProblematic.length] +
				BADGE_GAP_PX * Math.max(0, stableProblematic.length - 1);

			let bestVisibleCount = 0;
			if (allVisibleWidth <= availableWidth) {
				bestVisibleCount = stableProblematic.length;
			} else {
				for (let shown = 0; shown <= stableProblematic.length; shown += 1) {
					const remaining = stableProblematic.length - shown;
					const shownWidth =
						prefixWidths[shown] + BADGE_GAP_PX * Math.max(0, shown - 1);

					if (remaining === 0) {
						if (shownWidth <= availableWidth) {
							bestVisibleCount = shown;
						}
						continue;
					}

					const plusWidth = Math.ceil(
						plusBadgeRefs.current[remaining]?.getBoundingClientRect().width ??
							0,
					);
					if (plusWidth <= 0) continue;

					const combinedWidth =
						shownWidth + (shown > 0 ? BADGE_GAP_PX : 0) + plusWidth;
					if (combinedWidth <= availableWidth) {
						bestVisibleCount = shown;
					}
				}
			}

			setVisibleCount((prev) =>
				prev === bestVisibleCount ? prev : bestVisibleCount,
			);
		};

		measure();
		if (typeof ResizeObserver === "function") {
			observer = new ResizeObserver(() => measure());
			if (containerRef.current) observer.observe(containerRef.current);
		}

		return () => {
			if (frame) window.cancelAnimationFrame(frame);
			observer?.disconnect();
		};
	}, [problematicSignature, problematic.length]);

	const stableProblematic = stableProblematicRef.current;

	if (stableProblematic.length === 0) {
		return (
			<span
				className={badgeClass("success", "sm")}
				title="All monitored components are healthy."
			>
				normal
			</span>
		);
	}

	const shownCount = Math.max(
		0,
		Math.min(visibleCount, stableProblematic.length),
	);
	const shown = stableProblematic.slice(0, shownCount);
	const remaining = stableProblematic.slice(shownCount);
	const remainingTitle = remaining
		.map((item) => `${item.component}:${item.status}`)
		.join(", ");

	return (
		<div ref={containerRef} className="max-w-full overflow-hidden">
			<div className="inline-flex items-center gap-1 whitespace-nowrap">
				{shown.map((item, index) => (
					<span
						key={`${item.component}-${item.status}-${index}`}
						className={componentBadgeClass(item.status)}
						title={`${item.component}:${item.status}`}
					>
						{item.component}:{item.status}
					</span>
				))}
				{remaining.length > 0 ? (
					<span
						className={overflowBadgeClass(remaining)}
						title={remainingTitle}
					>
						+{remaining.length}
					</span>
				) : null}
			</div>
			<div
				aria-hidden="true"
				className="pointer-events-none fixed left-[-9999px] top-0 invisible whitespace-nowrap"
			>
				{stableProblematic.map((item, index) => (
					<span
						key={`measure-${item.component}-${index}`}
						ref={(el) => {
							componentBadgeRefs.current[index] = el;
						}}
						className={componentBadgeClass(item.status)}
					>
						{item.component}:{item.status}
					</span>
				))}
				{Array.from({ length: stableProblematic.length }, (_, i) => {
					const count = i + 1;
					return (
						<span
							key={`measure-plus-${count}`}
							ref={(el) => {
								plusBadgeRefs.current[count] = el;
							}}
							className={badgeClass("ghost", "sm")}
						>
							+{count}
						</span>
					);
				})}
			</div>
		</div>
	);
}

function NodeDetailsAction({
	nodeId,
}: {
	nodeId: string;
}) {
	return (
		<Button asChild variant="secondary" size="sm">
			<Link to="/nodes/$nodeId" params={{ nodeId }}>
				Details
			</Link>
		</Button>
	);
}

function NodeOpenOnNodeAction({
	apiBaseUrl,
}: {
	apiBaseUrl: string;
}) {
	const resolved = buildNodePageHref(apiBaseUrl);
	const label = "Open on node";

	if (resolved.disabled) {
		return (
			<Button
				variant="ghost"
				size="sm"
				disabled
				title={resolved.reason}
				aria-label={resolved.reason}
				iconLeft={<Icon name="tabler:external-link" size={14} />}
			>
				{label}
			</Button>
		);
	}

	return (
		<Button asChild variant="ghost" size="sm">
			<a href={resolved.href} title="Open on node" aria-label="Open on node">
				<Icon name="tabler:external-link" size={14} />
				{label}
			</a>
		</Button>
	);
}

function NodeRowActions({
	nodeId,
	apiBaseUrl,
}: {
	nodeId: string;
	apiBaseUrl: string;
}) {
	return (
		<div className="flex flex-wrap items-center justify-end gap-2">
			<NodeDetailsAction nodeId={nodeId} />
			<NodeOpenOnNodeAction apiBaseUrl={apiBaseUrl} />
		</div>
	);
}

function renderHistorySlots(node: AdminNodeRuntimeListItem) {
	return (
		<div
			className="grid h-4 w-full grid-flow-col auto-cols-fr overflow-hidden rounded-sm"
			title="Last 7 days status (30-minute slots)."
		>
			{node.recent_slots.map((slot) => (
				<div
					key={slot.slot_start}
					className={`h-4 ${historySlotClass(slot.status)}`}
					title={`${slot.slot_start} • ${slot.status}`}
				/>
			))}
		</div>
	);
}

export function sortNodeInventoryItems(
	items: AdminNodeRuntimeListItem[],
): AdminNodeRuntimeListItem[] {
	return [...items];
}

export function NodeInventoryList({
	items,
	partial,
	unreachableNodes,
	isRefreshing = false,
	onRefresh,
}: NodeInventoryListProps) {
	const sortedItems = useMemo(() => sortNodeInventoryItems(items), [items]);
	const layoutRef = useRef<HTMLDivElement | null>(null);
	const [useListLayout, setUseListLayout] = useState(false);

	useLayoutEffect(() => {
		const resolveLayout = () => {
			const containerWidth = Math.floor(layoutRef.current?.clientWidth ?? 0);
			const availableWidth =
				containerWidth > 0
					? containerWidth
					: typeof window === "undefined"
						? LIST_LAYOUT_BREAKPOINT_PX
						: window.innerWidth;

			const nextUseListLayout = availableWidth < LIST_LAYOUT_BREAKPOINT_PX;
			setUseListLayout((prev) =>
				prev === nextUseListLayout ? prev : nextUseListLayout,
			);
		};

		resolveLayout();
		if (typeof window === "undefined") return;

		window.addEventListener("resize", resolveLayout);
		let observer: ResizeObserver | null = null;
		if (typeof ResizeObserver === "function" && layoutRef.current) {
			observer = new ResizeObserver(() => resolveLayout());
			observer.observe(layoutRef.current);
		}

		return () => {
			window.removeEventListener("resize", resolveLayout);
			observer?.disconnect();
		};
	}, []);

	return (
		<div className="space-y-3">
			{partial ? (
				<Alert tone="warning">
					<span className="text-sm">
						Partial result: unreachable node(s):{" "}
						<span className="font-mono">
							{unreachableNodes.join(", ") || "-"}
						</span>
					</span>
				</Alert>
			) : null}
			<div className="flex items-center justify-between gap-3">
				<p className="text-sm text-muted-foreground">
					{sortedItems.length} node{sortedItems.length === 1 ? "" : "s"} total
				</p>
				{onRefresh ? (
					<Button
						variant="secondary"
						loading={isRefreshing}
						onClick={onRefresh}
					>
						Refresh
					</Button>
				) : null}
			</div>
			<div ref={layoutRef}>
				{useListLayout ? (
					<div className="overflow-hidden rounded-2xl border border-border/70 bg-card shadow-sm">
						<div className="divide-y divide-border/60">
							{sortedItems.map((node) => {
								const nodeLabel = node.node_name || "(unnamed)";
								return (
									<div key={node.node_id} className="space-y-3 px-4 py-3">
										<div className="flex min-w-0 items-start justify-between gap-3">
											<div className="min-w-0 space-y-1">
												<p className="truncate text-sm" title={nodeLabel}>
													{nodeLabel}
												</p>
												<p
													className="break-all font-mono text-xs text-muted-foreground"
													title={node.node_id}
												>
													{node.node_id}
												</p>
											</div>
											<NodeRowActions
												nodeId={node.node_id}
												apiBaseUrl={node.api_base_url}
											/>
										</div>
										<div className="space-y-1">
											<p className="text-xs uppercase text-muted-foreground">
												API base URL
											</p>
											<p className="break-all font-mono text-xs">
												{node.api_base_url}
											</p>
										</div>
										<div className="space-y-1">
											<p className="text-xs uppercase text-muted-foreground">
												Access host
											</p>
											<p className="break-all font-mono text-xs">
												{node.access_host}
											</p>
										</div>
										<div className="space-y-1">
											<p className="text-xs uppercase text-muted-foreground">
												Components
											</p>
											<ProblematicComponentsField
												problematic={runtimeBadges(node)}
											/>
										</div>
										<div className="space-y-1">
											<p className="text-xs uppercase text-muted-foreground">
												7d (30m)
											</p>
											{renderHistorySlots(node)}
										</div>
									</div>
								);
							})}
						</div>
					</div>
				) : (
					<ResourceTable
						headers={[
							{ key: "node", label: "Node" },
							{ key: "endpoint", label: "Endpoint" },
							{ key: "runtime", label: "Runtime" },
							{
								key: "actions",
								label: "Actions",
								align: "right",
								className: "w-[1%] whitespace-nowrap",
							},
						]}
					>
						{sortedItems.map((node) => {
							const nodeLabel = node.node_name || "(unnamed)";

							return (
								<tr key={node.node_id}>
									<td>
										<div className="min-w-0 space-y-1">
											<div className="flex min-w-0 items-center gap-2">
												<span
													className="block min-w-0 truncate"
													title={nodeLabel}
												>
													{nodeLabel}
												</span>
											</div>
											<p
												className="break-all font-mono text-xs text-muted-foreground"
												title={node.node_id}
											>
												{node.node_id}
											</p>
										</div>
									</td>
									<td>
										<div className="space-y-3">
											<p className="break-all font-mono whitespace-normal">
												{node.api_base_url}
											</p>
											<p className="break-all font-mono whitespace-normal text-muted-foreground">
												{node.access_host}
											</p>
										</div>
									</td>
									<td>
										<div className="space-y-3">
											<div className="max-w-full truncate whitespace-nowrap">
												<ProblematicComponentsField
													problematic={runtimeBadges(node)}
												/>
											</div>
											{renderHistorySlots(node)}
										</div>
									</td>
									<td className="align-top">
										<NodeRowActions
											nodeId={node.node_id}
											apiBaseUrl={node.api_base_url}
										/>
									</td>
								</tr>
							);
						})}
					</ResourceTable>
				)}
			</div>
		</div>
	);
}
