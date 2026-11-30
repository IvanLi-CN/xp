import { render, screen } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";
import { fixtureCatalog } from "../fixture-policy/catalog";

import type { TrafficReport } from "../api/adminTraffic";
import { TrafficView, buildTrafficTooltipHtml } from "./TrafficView";

const tooltipPalette = {
	background: "var(--popover)",
	border: "var(--border)",
	foreground: "var(--popover-foreground)",
	muted: "var(--muted-foreground)",
	shadow: "var(--xp-overlay)",
	shadowBlur: 18,
	shadowOffsetX: 0,
	shadowOffsetY: 10,
};

const report: TrafficReport = {
	window: "24h",
	window_start_at: fixtureCatalog.timestamp.baseline(),
	window_end_at: fixtureCatalog.timestamp.recent(),
	timezone: "UTC",
	summary: {
		mode: "cycle",
		uplink_bytes: fixtureCatalog.number.value1(),
		downlink_bytes: fixtureCatalog.number.value1(),
		total_bytes: fixtureCatalog.number.value1(),
		complete: true,
	},
	current: [
		{
			start_at: fixtureCatalog.timestamp.baseline(),
			end_at: fixtureCatalog.timestamp.t20260729T185500(),
			uplink_bytes: fixtureCatalog.number.value3(),
			downlink_bytes: fixtureCatalog.number.value4(),
			total_bytes: fixtureCatalog.number.value7(),
			complete: true,
			is_current_day: false,
		},
	],
	reference: [
		{
			start_at: fixtureCatalog.timestamp.earlier(),
			end_at: fixtureCatalog.timestamp.baseline(),
			uplink_bytes: fixtureCatalog.number.value3(),
			downlink_bytes: null,
			total_bytes: null,
			complete: false,
			is_current_day: false,
		},
	],
	partial: false,
	last_sample_at: fixtureCatalog.timestamp.t20260729T185500(),
	warnings: [],
};

describe("buildTrafficTooltipHtml", () => {
	it("shows a nonblocking loading status over the chart", () => {
		render(
			<TrafficView
				report={report}
				window="24h"
				onWindowChange={vi.fn()}
				isWindowPending
			/>,
		);

		expect(
			screen.getByRole("status", { name: "Loading latest data" }),
		).toHaveClass("pointer-events-none");
	});

	it("renders current and reference byte totals with themed foregrounds", () => {
		const tooltip = buildTrafficTooltipHtml(report, "24h", tooltipPalette, 0);

		expect(tooltip).toContain("2024-01-01 00:00:00 UTC");
		expect(tooltip).toContain("Current");
		expect(tooltip).toContain("Previous 24h");
		expect(tooltip).toContain("up 0 MiB");
		expect(tooltip).toContain("down 0 MiB");
		expect(tooltip).toContain("total 0 MiB");
		expect(tooltip).toContain("down -");
		expect(tooltip).toContain("color:var(--popover-foreground)");
		expect(tooltip).toContain("color:var(--muted-foreground)");
		expect(tooltip).toContain("width:min(240px,100%);max-width:100%");
		expect(tooltip).not.toContain("min-width");
	});
});

describe("empty states", () => {
	const emptyPoints = (value: number) =>
		Array.from({ length: 2 }, (_, index) => ({
			start_at: fixtureCatalog.timestamp.baseline(),
			end_at: fixtureCatalog.timestamp.t20260729T185500(),
			uplink_bytes: null,
			downlink_bytes: null,
			total_bytes: null,
			complete: false,
			is_current_day: index === 1 && value === 1,
		}));

	const degraded = (sampling: TrafficReport["sampling"]): TrafficReport => ({
		...report,
		sampling,
		partial: true,
		current: emptyPoints(0),
		reference: emptyPoints(1),
	});

	it("explains an unsupported runtime instead of claiming there is no traffic", () => {
		render(
			<TrafficView
				report={degraded({
					state: "unsupported",
					source: "xp_proxy",
					detail: "installed xp-proxy does not report counters",
				})}
				window="24h"
				onWindowChange={vi.fn()}
			/>,
		);

		expect(
			screen.getByText("Traffic sampling is unsupported here"),
		).toBeInTheDocument();
		expect(
			screen.getByText("installed xp-proxy does not report counters"),
		).toBeInTheDocument();
		expect(screen.queryByText("No traffic samples yet")).toBeNull();
	});

	it("distinguishes a temporarily unreadable source", () => {
		render(
			<TrafficView
				report={degraded({
					state: "unavailable",
					source: "xray",
					detail: "xray stats are unreachable",
				})}
				window="24h"
				onWindowChange={vi.fn()}
			/>,
		);

		expect(
			screen.getByText("Traffic sampling is unavailable"),
		).toBeInTheDocument();
		expect(screen.queryByText("No traffic samples yet")).toBeNull();
	});

	it("explains partial lower-bound totals without hiding the warning", () => {
		const lowerBound: TrafficReport = {
			...report,
			partial: true,
			summary: {
				...report.summary,
				uplink_bytes: 1024 * 1024,
				downlink_bytes: 1024 * 1024,
				total_bytes: 2 * 1024 * 1024,
				complete: false,
			},
			current: report.current.map((point, index) =>
				index === 0
					? {
							...point,
							uplink_bytes: 3 * 1024 * 1024,
							downlink_bytes: 0,
							total_bytes: 3 * 1024 * 1024,
							complete: false,
						}
					: { ...point, complete: false },
			),
			reference: report.reference?.map((point) => ({
				...point,
				complete: false,
			})),
			warnings: [
				"endpoint ss-1 is outside the xp-proxy traffic scope; 1 membership is not counted",
				"endpoint ss-2 is outside the xp-proxy traffic scope; 1 membership is not counted",
				"endpoint ss-3 is outside the xp-proxy traffic scope; 1 membership is not counted",
			],
		};

		render(
			<TrafficView report={lowerBound} window="24h" onWindowChange={vi.fn()} />,
		);

		expect(
			screen.getByText(/incomplete scopes report lower-bound totals/),
		).toBeInTheDocument();
		expect(
			screen.getByText(/outside the xp-proxy traffic scope/),
		).toBeInTheDocument();
		// Values stay visible on an incomplete point; only the banner marks the lower bound.
		expect(screen.getAllByText("2 MiB").length).toBeGreaterThan(0);
		// The chart series still carries the lower-bound value, not just the summary card.
		expect(
			buildTrafficTooltipHtml(lowerBound, "24h", tooltipPalette, 0),
		).toContain("total 3 MiB");
		// The third warning is summarized rather than silently dropped, and the full
		// list stays reachable through the element title.
		expect(screen.getByText(/\+1 more/)).toBeInTheDocument();
		expect(
			screen.getByText(/outside the xp-proxy traffic scope/),
		).toHaveAttribute("title", expect.stringContaining("ss-3"));
	});

	it("keeps the plain empty state for an active source without data", () => {
		render(
			<TrafficView
				report={degraded({ state: "active", source: "xray" })}
				window="24h"
				onWindowChange={vi.fn()}
			/>,
		);

		expect(screen.getByText("No traffic samples yet")).toBeInTheDocument();
	});
});
