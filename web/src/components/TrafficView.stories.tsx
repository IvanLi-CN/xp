import type { Meta, StoryObj } from "@storybook/react";
import { expect, within } from "@storybook/test";
import { fixtureCatalog } from "../fixture-policy/catalog";

import type {
	TrafficReport,
	TrafficSeriesPoint,
	TrafficWindow,
} from "../api/adminTraffic";
import { TrafficView } from "./TrafficView";

function makePoint(currentDay: boolean, gap = false): TrafficSeriesPoint {
	if (gap) {
		return {
			start_at: fixtureCatalog.timestamp.baseline(),
			end_at: fixtureCatalog.timestamp.recent(),
			uplink_bytes: null,
			downlink_bytes: null,
			total_bytes: null,
			complete: false,
			is_current_day: currentDay,
		};
	}

	return {
		start_at: fixtureCatalog.timestamp.baseline(),
		end_at: fixtureCatalog.timestamp.recent(),
		uplink_bytes: fixtureCatalog.number.value3(),
		downlink_bytes: fixtureCatalog.number.value4(),
		total_bytes: fixtureCatalog.number.value7(),
		complete: true,
		is_current_day: currentDay,
	};
}

function makeReport(window: TrafficWindow, gap = false): TrafficReport {
	const count = window === "24h" ? 288 : 31;
	const summary =
		window === "24h"
			? {
					uplink_bytes: fixtureCatalog.number.value864(),
					downlink_bytes: fixtureCatalog.number.value1152(),
					total_bytes: fixtureCatalog.number.value2016(),
				}
			: {
					uplink_bytes: fixtureCatalog.number.value93(),
					downlink_bytes: fixtureCatalog.number.value124(),
					total_bytes: fixtureCatalog.number.value217(),
				};
	const current = Array.from({ length: count }, (_, index) =>
		makePoint(
			window === "31d" && index === count - 1,
			gap && index > 112 && index < 124,
		),
	);
	const reference = current.map(() => makePoint(false));
	return {
		window,
		window_start_at: fixtureCatalog.timestamp.baseline(),
		window_end_at: fixtureCatalog.timestamp.recent(),
		timezone: "UTC",
		summary: {
			mode: "cycle",
			cycle_start_at: fixtureCatalog.timestamp.earlier(),
			cycle_end_at: fixtureCatalog.timestamp.later(),
			...summary,
			complete: !gap,
			tracking_since: fixtureCatalog.timestamp.baseline(),
		},
		current,
		reference,
		partial: gap,
		last_sample_at: fixtureCatalog.timestamp.t20260728T120000(),
		warnings: gap ? ["sampling gap in current window"] : [],
	};
}

const meta = {
	title: "Components/TrafficView",
	component: TrafficView,
	tags: ["autodocs", "coverage-ui"],
	args: {
		window: "24h" as const,
		report: makeReport("24h"),
		onWindowChange: () => {},
	},
} satisfies Meta<typeof TrafficView>;

export default meta;

type Story = StoryObj<typeof meta>;

export const Last24Hours: Story = {};

export const Last31Days: Story = {
	args: { window: "31d", report: makeReport("31d") },
};

export const SamplingGap: Story = {
	args: { report: makeReport("24h", true) },
};

export const ScopeLowerBound: Story = {
	decorators: [
		(Story) => (
			<div
				data-visual-evidence-surface
				className="min-h-screen bg-background p-6"
			>
				<div data-visual-evidence-target>
					<Story />
				</div>
			</div>
		),
	],
	args: {
		report: (() => {
			const report = makeReport("24h");
			return {
				...report,
				summary: { ...report.summary, complete: false },
				// Mix counted buckets, lower-bound buckets and one true gap, as a real
				// node with an uncounted endpoint produces.
				current: report.current.map((point, index) =>
					index === 5
						? {
								...point,
								uplink_bytes: null,
								downlink_bytes: null,
								total_bytes: null,
								complete: false,
							}
						: index % 3 === 0
							? point
							: { ...point, complete: false },
				),
				reference: report.reference?.map((point, index) =>
					index % 3 === 0 ? point : { ...point, complete: false },
				),
				partial: true,
				warnings: [
					"endpoint ss-1 is outside the xp-proxy traffic scope; 1 membership is not counted",
				],
			};
		})(),
	},
	play: async ({ canvasElement }) => {
		await expect(
			within(canvasElement).getByText(
				/incomplete scopes report lower-bound totals/,
			),
		).toBeVisible();
		await expect(
			within(canvasElement).getByText(/outside the xp-proxy traffic scope/),
		).toBeVisible();
	},
};

export const LoadingLatest: Story = {
	args: { isWindowPending: true },
};

export const TooltipPreview: Story = {
	args: { tooltipPreviewIndex: 144 },
	play: async ({ canvasElement }) => {
		await expect(
			within(canvasElement).getByTestId("traffic-tooltip-preview"),
		).toBeVisible();
	},
};

export const SamplingUnsupported: Story = {
	args: {
		report: {
			...makeReport("24h"),
			sampling: {
				state: "unsupported",
				source: "xp_proxy",
				detail:
					"installed xp-proxy does not report per-membership traffic counters",
			},
			current: makeReport("24h").current.map((point) => ({
				...point,
				uplink_bytes: null,
				downlink_bytes: null,
				total_bytes: null,
				complete: false,
			})),
			reference: [],
			partial: true,
		},
	},
	play: async ({ canvasElement }) => {
		await expect(
			within(canvasElement).getByText("Traffic sampling is unsupported here"),
		).toBeVisible();
	},
};

export const SamplingUnavailable: Story = {
	args: {
		report: {
			...makeReport("24h"),
			sampling: {
				state: "unavailable",
				source: "xray",
				detail: "xray stats are unreachable: connection refused",
			},
			current: makeReport("24h").current.map((point) => ({
				...point,
				uplink_bytes: null,
				downlink_bytes: null,
				total_bytes: null,
				complete: false,
			})),
			reference: [],
			partial: true,
		},
	},
	play: async ({ canvasElement }) => {
		await expect(
			within(canvasElement).getByText("Traffic sampling is unavailable"),
		).toBeVisible();
	},
};

export const Empty: Story = {
	args: {
		report: {
			...makeReport("24h"),
			current: makeReport("24h").current.map((point) => ({
				...point,
				uplink_bytes: null,
				downlink_bytes: null,
				total_bytes: null,
				complete: false,
			})),
			partial: true,
		},
	},
};
