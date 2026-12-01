import { Alert } from "@/components/ui/alert";
import type { EChartsOption } from "echarts";
import ReactEChartsCore from "echarts-for-react/lib/core";
import { LineChart } from "echarts/charts";
import { GridComponent, TooltipComponent } from "echarts/components";
import * as echarts from "echarts/core";
import { SVGRenderer } from "echarts/renderers";
import { useEffect, useMemo, useRef, useState } from "react";

import { cn } from "@/lib/utils";

import {
	type AdminNodeTcpConnectionsResponse,
	type AdminTcpConnectionEndpointOption,
	type AdminTcpConnectionUsageWindow,
	hasFullSiteHistory,
} from "../api/adminTcpConnections";
import { Button } from "./Button";
import { ChartLoadingOverlay } from "./ChartLoadingOverlay";
import { PageState } from "./PageState";
import { TcpConnectionHistoryChart } from "./TcpConnectionHistoryChart";
import {
	type EChartsTooltipPalette,
	STATIC_LINE_SERIES_EMPHASIS,
	createThemedTooltipSurface,
	escapeEChartsHtml,
	useEChartsThemePalette,
} from "./echarts-theme";
import { Badge } from "./ui/badge";
import { Checkbox } from "./ui/checkbox";

echarts.use([GridComponent, TooltipComponent, LineChart, SVGRenderer]);

const SVG_RENDERER = { renderer: "svg" } as const;
const CHART_HEIGHT = 280;

type TcpConnectionUsageViewProps = {
	window: AdminTcpConnectionUsageWindow;
	onWindowChange: (window: AdminTcpConnectionUsageWindow) => void;
	report: Pick<
		AdminNodeTcpConnectionsResponse,
		| "window_start"
		| "window_end"
		| "warnings"
		| "endpoints"
		| "per_endpoint_series"
	> &
		Partial<AdminNodeTcpConnectionsResponse>;
	isFetching?: boolean;
	isWindowPending?: boolean;
	showTitle?: boolean;
	tooltipPreviewMinute?: string | null;
};

type MinuteConnectionBreakdown = {
	minute: string;
	minuteMs: number;
	totalCount: number;
	endpointCounts: Record<string, number>;
};

type TooltipAxisParam = {
	axisValue?: number | string;
	marker?: string;
};

type EChartsReactRef = InstanceType<typeof ReactEChartsCore>;
type TooltipPreviewData = {
	minuteMs: number;
	totalCount: number;
	endpointRows: Array<{
		endpointId: string;
		label: string;
		count: number;
	}>;
};

function formatDateTime(value: string): string {
	const dt = new Date(value);
	if (Number.isNaN(dt.getTime())) return value;
	return dt.toLocaleString();
}

function formatTooltipDateTime(valueMs: number): string {
	const dt = new Date(valueMs);
	if (Number.isNaN(dt.getTime())) return "";
	return new Intl.DateTimeFormat("sv-SE", {
		year: "numeric",
		month: "2-digit",
		day: "2-digit",
		hour: "2-digit",
		minute: "2-digit",
		second: "2-digit",
		hour12: false,
	})
		.format(dt)
		.replace(",", "");
}

function formatConnectionCount(count: number): string {
	return `${count} connection${count === 1 ? "" : "s"}`;
}

function coerceTooltipMinuteMs(
	axisValue: number | string | undefined,
): number | null {
	if (typeof axisValue === "number" && Number.isFinite(axisValue)) {
		return axisValue;
	}
	if (typeof axisValue === "string") {
		const parsed = Number(axisValue);
		if (Number.isFinite(parsed)) return parsed;
		const dateMs = new Date(axisValue).getTime();
		if (!Number.isNaN(dateMs)) return dateMs;
	}
	return null;
}

function formatAxisTime(
	value: number,
	window: AdminTcpConnectionUsageWindow,
): string {
	const dt = new Date(value);
	if (Number.isNaN(dt.getTime())) return "";
	if (window === "24h") {
		return dt.toLocaleTimeString([], {
			hour: "2-digit",
			minute: "2-digit",
		});
	}
	return dt.toLocaleString([], {
		month: "short",
		day: "numeric",
	});
}

function shouldCompactTimeAxis(): boolean {
	if (typeof window === "undefined") return false;
	return window.innerWidth < 480;
}

function endpointLabel(endpoint: AdminTcpConnectionEndpointOption): string {
	return `${endpoint.endpoint_tag} :${endpoint.port}`;
}

function computeDefaultSelection(
	endpoints: AdminTcpConnectionEndpointOption[],
): string[] {
	return endpoints.map((endpoint) => endpoint.endpoint_id);
}

export function buildMinuteConnectionBreakdowns(
	selectedSeries: AdminNodeTcpConnectionsResponse["per_endpoint_series"],
): MinuteConnectionBreakdown[] {
	const byMinute = new Map<number, MinuteConnectionBreakdown>();
	for (const endpointSeries of selectedSeries) {
		for (const point of endpointSeries.series) {
			const minuteMs = new Date(point.minute).getTime();
			if (Number.isNaN(minuteMs)) continue;
			const current = byMinute.get(minuteMs);
			if (current) {
				current.totalCount += point.count;
				current.endpointCounts[endpointSeries.endpoint_id] =
					(current.endpointCounts[endpointSeries.endpoint_id] ?? 0) +
					point.count;
				continue;
			}
			byMinute.set(minuteMs, {
				minute: point.minute,
				minuteMs,
				totalCount: point.count,
				endpointCounts: {
					[endpointSeries.endpoint_id]: point.count,
				},
			});
		}
	}
	return Array.from(byMinute.values()).sort(
		(left, right) => left.minuteMs - right.minuteMs,
	);
}

export function buildTcpConnectionTooltipHtml({
	minuteMs,
	totalCount,
	selectedEndpoints,
	endpointCounts,
	palette,
	totalMarker,
}: {
	minuteMs: number;
	totalCount: number;
	selectedEndpoints: AdminNodeTcpConnectionsResponse["endpoints"];
	endpointCounts: Record<string, number>;
	palette: Pick<EChartsTooltipPalette, "border" | "foreground" | "muted">;
	totalMarker: string;
}): string {
	const endpointRows = selectedEndpoints
		.map((endpoint) => {
			const count = endpointCounts[endpoint.endpoint_id] ?? 0;
			return `
				<div style="display:flex;align-items:center;justify-content:space-between;gap:16px;margin-top:6px;">
					<span style="min-width:0;overflow-wrap:anywhere;font-size:12px;color:${palette.muted};">${escapeEChartsHtml(endpointLabel(endpoint))}</span>
					<span style="font-size:12px;color:${palette.foreground};font-weight:600;white-space:nowrap;">
						${escapeEChartsHtml(formatConnectionCount(count))}
					</span>
				</div>
			`;
		})
		.join("");

	return `
		<div style="width:min(260px,100%);max-width:100%;">
			<div style="font-size:14px;color:${palette.muted};font-weight:400;line-height:1.2;">
				${escapeEChartsHtml(formatTooltipDateTime(minuteMs))}
			</div>
			<div style="display:flex;align-items:center;justify-content:space-between;gap:16px;margin-top:10px;">
					<span style="display:flex;align-items:center;gap:6px;font-size:12px;color:${palette.muted};">
					${totalMarker}
					<span>Total</span>
				</span>
				<span style="font-size:14px;color:${palette.foreground};font-weight:800;white-space:nowrap;">
					${escapeEChartsHtml(formatConnectionCount(totalCount))}
				</span>
			</div>
			<div style="margin-top:8px;padding-top:8px;border-top:1px solid ${palette.border};">
				${endpointRows}
			</div>
		</div>
	`;
}

function shouldRenderECharts(): boolean {
	if (typeof navigator === "undefined") return true;
	return !navigator.userAgent.toLowerCase().includes("jsdom");
}

function safeTimestamp(value: string | null | undefined): number | null {
	if (!value) return null;
	const timestamp = new Date(value).getTime();
	return Number.isNaN(timestamp) ? null : timestamp;
}

function markerSwatch(color: string): string {
	return `<span style="display:inline-block;margin-right:0;border-radius:50%;width:10px;height:10px;background-color:${color};"></span>`;
}

function TooltipPreviewCard({
	data,
	palette,
	markerColor,
}: {
	data: TooltipPreviewData;
	palette: EChartsTooltipPalette;
	markerColor: string;
}) {
	return (
		<div
			className="pointer-events-none absolute right-6 top-6 z-10 max-w-[min(20rem,calc(100%-3rem))] rounded-2xl border p-3 shadow-lg"
			style={{
				backgroundColor: palette.background,
				borderColor: palette.border,
				boxShadow: `0 10px 18px 0 ${palette.shadow}`,
			}}
		>
			<div
				className="text-sm"
				style={{ color: palette.muted, lineHeight: 1.2 }}
			>
				{formatTooltipDateTime(data.minuteMs)}
			</div>
			<div className="mt-2.5 flex items-center justify-between gap-4">
				<span
					className="flex items-center gap-1.5 text-xs"
					style={{ color: palette.muted }}
				>
					<span
						className="inline-block h-2.5 w-2.5 rounded-full"
						style={{ backgroundColor: markerColor }}
					/>
					<span>Total</span>
				</span>
				<span
					className="whitespace-nowrap text-sm font-extrabold"
					style={{ color: palette.foreground }}
				>
					{formatConnectionCount(data.totalCount)}
				</span>
			</div>
			<div
				className="mt-2 border-t pt-2"
				style={{ borderColor: palette.border }}
			>
				{data.endpointRows.map((row) => (
					<div
						key={row.endpointId}
						className="mt-1.5 flex items-center justify-between gap-4"
					>
						<span className="text-xs" style={{ color: palette.muted }}>
							{row.label}
						</span>
						<span
							className="whitespace-nowrap text-xs font-semibold"
							style={{ color: palette.foreground }}
						>
							{formatConnectionCount(row.count)}
						</span>
					</div>
				))}
			</div>
		</div>
	);
}

function ChartSurface({
	ariaLabel,
	option,
	chartRef,
}: {
	ariaLabel: string;
	option: EChartsOption;
	chartRef?: React.RefObject<EChartsReactRef | null>;
}) {
	if (!shouldRenderECharts()) {
		return (
			<div
				role="img"
				aria-label={ariaLabel}
				className="w-full rounded-xl border border-border/70 bg-card/80"
				style={{ height: CHART_HEIGHT }}
			/>
		);
	}

	return (
		<ReactEChartsCore
			echarts={echarts}
			option={option}
			notMerge
			lazyUpdate
			autoResize
			ref={chartRef}
			opts={SVG_RENDERER}
			style={{ height: CHART_HEIGHT, width: "100%" }}
		/>
	);
}

export function TcpConnectionUsageView({
	window,
	onWindowChange,
	report,
	isFetching = false,
	isWindowPending = false,
	showTitle = true,
	tooltipPreviewMinute = null,
}: TcpConnectionUsageViewProps) {
	const palette = useEChartsThemePalette();
	const endpointIds = useMemo(
		() => report.endpoints.map((endpoint) => endpoint.endpoint_id),
		[report.endpoints],
	);
	const [selectedEndpointIds, setSelectedEndpointIds] = useState<string[]>(
		computeDefaultSelection(report.endpoints),
	);

	useEffect(() => {
		setSelectedEndpointIds((current) => {
			if (
				current.length > 0 &&
				current.every((endpointId) => endpointIds.includes(endpointId))
			) {
				return current;
			}
			return computeDefaultSelection(report.endpoints);
		});
	}, [endpointIds, report.endpoints]);

	const selectedSet = useMemo(
		() => new Set(selectedEndpointIds),
		[selectedEndpointIds],
	);

	const selectedEndpoints = useMemo(
		() =>
			report.endpoints.filter((endpoint) =>
				selectedSet.has(endpoint.endpoint_id),
			),
		[report.endpoints, selectedSet],
	);
	const allSelected = selectedEndpointIds.length === endpointIds.length;
	const selectedSeries = useMemo(
		() =>
			report.per_endpoint_series.filter((series) =>
				selectedSet.has(series.endpoint_id),
			),
		[report.per_endpoint_series, selectedSet],
	);
	const minuteBreakdowns = useMemo(
		() => buildMinuteConnectionBreakdowns(selectedSeries),
		[selectedSeries],
	);
	const minuteBreakdownByMs = useMemo(
		() =>
			new Map(
				minuteBreakdowns.map((breakdown) => [breakdown.minuteMs, breakdown]),
			),
		[minuteBreakdowns],
	);
	const chartRef = useRef<EChartsReactRef | null>(null);

	const aggregatedSeries = useMemo(() => {
		return minuteBreakdowns.map((breakdown) => ({
			minute: breakdown.minute,
			count: breakdown.totalCount,
		}));
	}, [minuteBreakdowns]);

	const unsupportedWarning = report.warnings.find(
		(warning) => warning.code === "unsupported_platform",
	);
	const nonUnsupportedWarnings = report.warnings.filter(
		(warning) => warning.code !== "unsupported_platform",
	);
	const hasEndpoints = report.endpoints.length > 0;
	const hasSelection = selectedEndpointIds.length > 0;
	const currentCount = aggregatedSeries.at(-1)?.count ?? 0;
	const peakCount = aggregatedSeries.reduce(
		(maximum, point) => Math.max(maximum, point.count),
		0,
	);
	const chartLineColor = palette.primary;
	const tooltipPalette = palette.tooltip;
	const compactTimeAxis = shouldCompactTimeAxis();
	const bucketUnit =
		report.resolution === "daily"
			? "day"
			: report.resolution === "5m"
				? "5 minutes"
				: "minute";
	const latestLabel = bucketUnit === "minute" ? "current" : "latest";
	const chartAriaLabel = hasSelection
		? `TCP connections per ${bucketUnit} chart, ${latestLabel} ${currentCount} ` +
			`connections, peak ${peakCount}, ${selectedEndpoints.length} endpoints selected`
		: `TCP connections per ${bucketUnit} chart`;

	function selectAllEndpoints() {
		setSelectedEndpointIds(computeDefaultSelection(report.endpoints));
	}

	function toggleEndpoint(endpointId: string, next: boolean) {
		setSelectedEndpointIds((current) => {
			if (next) {
				return current.includes(endpointId)
					? current
					: [...current, endpointId];
			}
			return current.filter((value) => value !== endpointId);
		});
	}

	function selectOnlyEndpoint(endpointId: string) {
		setSelectedEndpointIds([endpointId]);
	}

	const chartPoints = useMemo(
		() =>
			aggregatedSeries.map((point) => ({
				minuteMs: safeTimestamp(point.minute) ?? 0,
				count: point.count,
			})),
		[aggregatedSeries],
	);
	const previewMinuteMs = safeTimestamp(tooltipPreviewMinute);
	const previewBreakdown = useMemo(
		() =>
			previewMinuteMs === null
				? null
				: (minuteBreakdownByMs.get(previewMinuteMs) ?? null),
		[minuteBreakdownByMs, previewMinuteMs],
	);
	const previewTooltipData = useMemo<TooltipPreviewData | null>(() => {
		if (!previewBreakdown) return null;
		return {
			minuteMs: previewBreakdown.minuteMs,
			totalCount: previewBreakdown.totalCount,
			endpointRows: selectedEndpoints.map((endpoint) => ({
				endpointId: endpoint.endpoint_id,
				label: endpointLabel(endpoint),
				count: previewBreakdown.endpointCounts[endpoint.endpoint_id] ?? 0,
			})),
		};
	}, [previewBreakdown, selectedEndpoints]);

	const chartOption = useMemo<EChartsOption>(() => {
		const points = chartPoints.map((point) => [point.minuteMs, point.count]);
		const maxCount = Math.max(
			1,
			aggregatedSeries.reduce(
				(maximum, point) => Math.max(maximum, point.count),
				0,
			),
		);
		return {
			animationDuration: 220,
			grid: {
				top: 24,
				right: 18,
				bottom: 36,
				left: 42,
			},
			tooltip: {
				...createThemedTooltipSurface(palette),
				trigger: "axis",
				confine: true,
				formatter: (params: unknown) => {
					const axisParams = Array.isArray(params) ? params : [params];
					const firstParam = axisParams[0] as TooltipAxisParam | undefined;
					const minuteMs = coerceTooltipMinuteMs(firstParam?.axisValue);
					if (minuteMs === null) return "";
					const breakdown = minuteBreakdownByMs.get(minuteMs);
					if (!breakdown) {
						return escapeEChartsHtml(formatTooltipDateTime(minuteMs));
					}
					return buildTcpConnectionTooltipHtml({
						minuteMs,
						totalCount: breakdown.totalCount,
						selectedEndpoints,
						endpointCounts: breakdown.endpointCounts,
						palette: tooltipPalette,
						totalMarker: firstParam?.marker ?? markerSwatch(chartLineColor),
					});
				},
			},
			xAxis: {
				type: "time",
				min: safeTimestamp(report.window_start) ?? undefined,
				max: safeTimestamp(report.window_end) ?? undefined,
				axisLabel: {
					color: palette.axis,
					formatter: (value: number) => formatAxisTime(value, window),
					hideOverlap: true,
					margin: compactTimeAxis ? 14 : 8,
				},
				axisLine: {
					lineStyle: { color: palette.grid },
				},
				axisTick: { show: false },
				splitLine: { show: false },
				splitNumber: compactTimeAxis ? 4 : window === "24h" ? 6 : 7,
			},
			yAxis: {
				type: "value",
				axisLabel: {
					color: palette.axis,
				},
				axisLine: { show: false },
				axisTick: { show: false },
				minInterval: 1,
				max: maxCount,
				splitLine: {
					lineStyle: {
						color: palette.grid,
					},
				},
				splitNumber: 4,
			},
			series: [
				{
					type: "line",
					connectNulls: false,
					step: "end",
					smooth: false,
					showSymbol: false,
					emphasis: STATIC_LINE_SERIES_EMPHASIS,
					data: points,
					lineStyle: {
						width: 2,
						color: chartLineColor,
						join: "round",
					},
					areaStyle: {
						color: chartLineColor,
						opacity: 0.18,
					},
				},
			],
		};
	}, [
		aggregatedSeries,
		chartLineColor,
		chartPoints,
		compactTimeAxis,
		minuteBreakdownByMs,
		palette,
		report.window_end,
		report.window_start,
		selectedEndpoints,
		tooltipPalette,
		window,
	]);

	if (unsupportedWarning) {
		return (
			<div className="space-y-4">
				<Alert tone="warning" className={"py-2"}>
					<span>{unsupportedWarning.message}</span>
				</Alert>
				{nonUnsupportedWarnings.map((warning) => (
					<Alert key={warning.code} tone="info" className={"py-2"}>
						<span>{warning.message}</span>
					</Alert>
				))}
				<PageState
					variant="empty"
					title="TCP connection count is unavailable"
					description="This node cannot expose Linux socket-level TCP connection counts on the current platform."
				/>
			</div>
		);
	}

	if (!hasEndpoints) {
		return (
			<PageState
				variant="empty"
				title="No business endpoints"
				description="This node has no business inbound endpoints to sample for TCP connection counts."
			/>
		);
	}

	return (
		<div className="space-y-4">
			<div className="flex flex-wrap items-start justify-between gap-3">
				<div>
					{showTitle ? (
						<h2 className="xp-card-title">TCP connection count</h2>
					) : null}
					<p className="text-sm text-muted-foreground">
						All established TCP sockets on this node, split into inbound,
						control plane, runtime, and other outbound.
					</p>
					<p className="text-sm text-muted-foreground">
						Window: {formatDateTime(report.window_start)} {"->"}{" "}
						{formatDateTime(report.window_end)}
					</p>
				</div>
				<div className="flex flex-wrap items-center gap-2">
					{(["24h", "7d", "30d", "90d"] as const).map((option) => (
						<Button
							key={option}
							type="button"
							variant={window === option ? "secondary" : "ghost"}
							size="sm"
							onClick={() => onWindowChange(option)}
						>
							{option}
						</Button>
					))}
				</div>
			</div>

			{nonUnsupportedWarnings.map((warning) => (
				<Alert key={warning.code} tone="info" className={"py-2"}>
					<span>{warning.message}</span>
				</Alert>
			))}

			{hasFullSiteHistory(report) ? (
				<div className="space-y-3 border-t border-border/70 pt-4">
					<div className="space-y-1">
						<p className="text-lg font-semibold">All connections</p>
						<p className="text-sm text-muted-foreground">
							Total established TCP sockets by class. Endpoint selection below
							only narrows the inbound breakdown.
						</p>
					</div>
					<TcpConnectionHistoryChart report={report} window={window} />
				</div>
			) : null}

			<div className="space-y-4 border-t border-border/70 pt-4">
				<div className="flex flex-wrap items-start justify-between gap-3">
					<div className="space-y-1">
						<p className="text-lg font-semibold">
							Connections per {bucketUnit}
						</p>
						<p className="text-sm text-muted-foreground">
							Combined across selected endpoints. Shared sessions are not
							deduplicated.
						</p>
					</div>
					<div className="flex flex-wrap items-center gap-2">
						<Badge variant="ghost" size="sm" className="font-normal">
							<span className="font-semibold text-foreground">
								{selectedEndpoints.length}
							</span>
							visible
						</Badge>
						<Badge variant="ghost" size="sm" className="font-normal">
							<span className="font-semibold text-foreground">
								{currentCount}
							</span>
							{latestLabel}
						</Badge>
						<Badge variant="ghost" size="sm" className="font-normal">
							<span className="font-semibold text-foreground">{peakCount}</span>
							peak
						</Badge>
						{isFetching ? (
							<Badge variant="outline" size="sm" className="font-normal">
								Refreshing
							</Badge>
						) : null}
					</div>
				</div>

				<div>
					{!hasSelection ? (
						<PageState
							variant="empty"
							title="No endpoints selected"
							description="Select at least one endpoint to inspect the combined TCP connection history."
							action={
								<Button
									variant="secondary"
									size="sm"
									onClick={selectAllEndpoints}
								>
									Select all endpoints
								</Button>
							}
						/>
					) : aggregatedSeries.length === 0 && !isWindowPending ? (
						<PageState
							variant="empty"
							title="No TCP connection history yet"
							description="This window has no sampled TCP connection data for the selected endpoints."
						/>
					) : (
						<div className="relative">
							<ChartSurface
								ariaLabel={chartAriaLabel}
								option={chartOption}
								chartRef={chartRef}
							/>
							{isWindowPending ? <ChartLoadingOverlay /> : null}
							{previewTooltipData ? (
								<TooltipPreviewCard
									data={previewTooltipData}
									palette={tooltipPalette}
									markerColor={chartLineColor}
								/>
							) : null}
						</div>
					)}
				</div>

				<div className="border-t border-border/70 pt-4">
					<div className="flex flex-wrap items-center gap-3">
						{report.endpoints.map((endpoint) => {
							const checked = selectedSet.has(endpoint.endpoint_id);
							const canSelectOnly =
								hasSelection &&
								(selectedEndpointIds.length > 1 ||
									selectedEndpointIds[0] !== endpoint.endpoint_id);
							return (
								<div
									key={endpoint.endpoint_id}
									className={cn(
										"inline-flex w-full items-center gap-2 rounded-xl border border-border/70 bg-muted/25 px-2.5 py-2 text-sm sm:w-auto sm:px-3",
										checked ? "ring-1 ring-primary/40" : "",
									)}
								>
									<Checkbox
										id={`tcp-endpoint-${endpoint.endpoint_id}`}
										checked={checked}
										onCheckedChange={(next) =>
											toggleEndpoint(endpoint.endpoint_id, Boolean(next))
										}
									/>
									<label
										htmlFor={`tcp-endpoint-${endpoint.endpoint_id}`}
										className="min-w-0 flex-1 cursor-pointer pr-1"
									>
										{endpointLabel(endpoint)}
									</label>
									{canSelectOnly ? (
										<Button
											variant="ghost"
											size="sm"
											className="min-h-11 rounded-lg px-3 text-xs text-muted-foreground hover:text-foreground sm:min-h-8"
											onClick={() => selectOnlyEndpoint(endpoint.endpoint_id)}
										>
											Only
										</Button>
									) : null}
								</div>
							);
						})}
						{hasSelection && !allSelected ? (
							<Button
								variant="ghost"
								size="sm"
								className="min-h-11 rounded-lg px-3 text-xs text-muted-foreground hover:text-foreground sm:min-h-8"
								onClick={selectAllEndpoints}
							>
								Reset all
							</Button>
						) : null}
					</div>
				</div>
			</div>
		</div>
	);
}
