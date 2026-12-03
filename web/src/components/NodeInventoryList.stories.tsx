import type { Meta, StoryObj } from "@storybook/react";
import { expect, fn, within } from "@storybook/test";
import { fixtureCatalog } from "../fixture-policy/catalog";

import type { AdminNodeRuntimeListItem } from "../api/adminNodeRuntime";
import {
	LIST_LAYOUT_BREAKPOINT_PX,
	NodeInventoryList,
} from "./NodeInventoryList";

type RecentSlotStatus = "up" | "degraded" | "down" | "unknown";

type RecentSlotStatuses = readonly [
	RecentSlotStatus,
	RecentSlotStatus,
	RecentSlotStatus,
	RecentSlotStatus,
	RecentSlotStatus,
	RecentSlotStatus,
	RecentSlotStatus,
	RecentSlotStatus,
	RecentSlotStatus,
	RecentSlotStatus,
	RecentSlotStatus,
	RecentSlotStatus,
];

function buildRecentSlots(statuses: RecentSlotStatuses) {
	const [
		slot0,
		slot1,
		slot2,
		slot3,
		slot4,
		slot5,
		slot6,
		slot7,
		slot8,
		slot9,
		slot10,
		slot11,
	] = statuses;

	return [
		{
			slot_start: fixtureCatalog.timestamp.t20240101T000400(),
			status: slot0,
		},
		{
			slot_start: fixtureCatalog.timestamp.t20240101T000500(),
			status: slot1,
		},
		{
			slot_start: fixtureCatalog.timestamp.t20240101T000600(),
			status: slot2,
		},
		{
			slot_start: fixtureCatalog.timestamp.t20240101T000700(),
			status: slot3,
		},
		{
			slot_start: fixtureCatalog.timestamp.t20240101T000800(),
			status: slot4,
		},
		{
			slot_start: fixtureCatalog.timestamp.t20240101T000900(),
			status: slot5,
		},
		{
			slot_start: fixtureCatalog.timestamp.t20240101T001000(),
			status: slot6,
		},
		{
			slot_start: fixtureCatalog.timestamp.t20240101T001100(),
			status: slot7,
		},
		{
			slot_start: fixtureCatalog.timestamp.t20240101T001200(),
			status: slot8,
		},
		{
			slot_start: fixtureCatalog.timestamp.t20240101T001300(),
			status: slot9,
		},
		{
			slot_start: fixtureCatalog.timestamp.t20240101T001400(),
			status: slot10,
		},
		{
			slot_start: fixtureCatalog.timestamp.t20240101T001500(),
			status: slot11,
		},
	];
}

const sampleNodes: AdminNodeRuntimeListItem[] = [
	{
		node_id: fixtureCatalog.nodeId.fixture229(),
		node_name: fixtureCatalog.nodeName.fixture280(),
		api_base_url: fixtureCatalog.service.fixture281(),
		access_host: fixtureCatalog.host.fixture282(),
		summary: {
			status: "up",
			updated_at: fixtureCatalog.timestamp.t20260303T120000(),
		},
		components: [
			{
				component: "xp",
				status: "up",
				consecutive_failures: 0,
				recoveries_observed: 4,
				restart_attempts: 0,
			},
			{
				component: "xray",
				status: "up",
				consecutive_failures: 0,
				recoveries_observed: 4,
				restart_attempts: 0,
			},
		],
		recent_slots: buildRecentSlots([
			"up",
			"up",
			"degraded",
			"up",
			"up",
			"up",
			"up",
			"up",
			"up",
			"up",
			"up",
			"up",
		]),
	},
	{
		node_id: fixtureCatalog.nodeId.fixture233(),
		node_name: fixtureCatalog.host.fixture99(),
		api_base_url: fixtureCatalog.service.fixture235(),
		access_host: fixtureCatalog.host.fixture284(),
		summary: {
			status: "degraded",
			updated_at: fixtureCatalog.timestamp.t20260303T120000(),
		},
		components: [
			{
				component: "xp",
				status: "down",
				consecutive_failures: 2,
				recoveries_observed: 0,
				restart_attempts: 2,
			},
			{
				component: "xray",
				status: "unknown",
				consecutive_failures: 1,
				recoveries_observed: 0,
				restart_attempts: 1,
			},
			{
				component: "cloudflared",
				status: "down",
				consecutive_failures: 3,
				recoveries_observed: 0,
				restart_attempts: 2,
			},
		],
		recent_slots: buildRecentSlots([
			"up",
			"up",
			"down",
			"up",
			"unknown",
			"up",
			"degraded",
			"up",
			"up",
			"down",
			"up",
			"up",
		]),
	},
];

const nativeIngressNode: AdminNodeRuntimeListItem = {
	node_id: fixtureCatalog.nodeId.fixture229(),
	node_name: fixtureCatalog.nodeName.fixture280(),
	api_base_url: fixtureCatalog.service.fixture281(),
	access_host: fixtureCatalog.host.fixture282(),
	summary: {
		status: "up",
		updated_at: fixtureCatalog.timestamp.t20260303T120000(),
	},
	components: [
		{
			component: "xp",
			status: "up",
			consecutive_failures: 0,
			recoveries_observed: 4,
			restart_attempts: 0,
		},
		{
			component: "xray",
			status: "down",
			consecutive_failures: 5,
			recoveries_observed: 0,
			restart_attempts: 0,
		},
	],
	ingress_runtime: {
		runtime: "xp-proxy",
		status: "up",
		consecutive_failures: 0,
		generation: 12,
		generation_state: "active",
	},
	recent_slots: buildRecentSlots([
		"up",
		"up",
		"up",
		"up",
		"up",
		"up",
		"up",
		"up",
		"up",
		"up",
		"up",
		"up",
	]),
};

const meta: Meta<typeof NodeInventoryList> = {
	title: "Components/NodeInventoryList",
	component: NodeInventoryList,
	tags: ["autodocs", "coverage-ui"],
	parameters: {
		layout: "padded",
	},
	args: {
		items: sampleNodes,
		partial: false,
		unreachableNodes: [],
		isRefreshing: false,
		onRefresh: fn(),
	},
};

export default meta;

type Story = StoryObj<typeof NodeInventoryList>;

export const Default: Story = {};

export const PartialResult: Story = {
	args: {
		partial: true,
		unreachableNodes: ["01J0000000000000000000000ff"],
	},
};

export const DesktopTable: Story = {
	play: async ({ canvasElement }) => {
		const canvas = within(canvasElement);
		await expect(
			canvas.getByRole("columnheader", { name: "Actions" }),
		).toBeInTheDocument();
		await expect(canvas.getAllByRole("link", { name: "Details" })).toHaveLength(
			2,
		);
		await expect(
			canvas.getAllByRole("link", { name: "Open on node" }),
		).toHaveLength(2);
	},
};

export const NativeIngress: Story = {
	decorators: [
		(Story) => (
			<div
				className="w-[960px] max-w-full bg-background p-6 text-foreground"
				data-visual-evidence-surface
			>
				<div data-visual-evidence-target>
					<Story />
				</div>
			</div>
		),
	],
	args: {
		items: [nativeIngressNode],
	},
	play: async ({ canvasElement }) => {
		const canvas = within(canvasElement);
		await expect(canvas.getByTitle("xp-proxy:up")).toBeInTheDocument();
		await expect(canvas.queryByTitle("xray:down")).toBeNull();
	},
};

export const MobileCards: Story = {
	decorators: [
		(Story) => (
			<div
				className="max-w-full"
				style={{ width: `${LIST_LAYOUT_BREAKPOINT_PX - 1}px` }}
			>
				<Story />
			</div>
		),
	],
	play: async ({ canvasElement }) => {
		const canvas = within(canvasElement);
		await expect(canvas.queryByRole("table")).toBeNull();
		await expect(canvas.getAllByRole("link", { name: "Details" })).toHaveLength(
			2,
		);
		await expect(
			canvas.getAllByRole("link", { name: "Open on node" }),
		).toHaveLength(2);
	},
};
