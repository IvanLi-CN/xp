import type { Meta, StoryObj } from "@storybook/react";

import type { IngressRuntimeSnapshot } from "../api/adminNodeRuntime";
import { fixtureCatalog } from "../fixture-policy/catalog";
import { IngressRuntimeCard } from "./IngressRuntimeCard";

const healthy: IngressRuntimeSnapshot = {
	runtime: "xp-proxy",
	status: "up",
	last_ok_at: fixtureCatalog.timestamp.t20260303T120000(),
	consecutive_failures: 0,
	generation: 12,
	generation_state: "active",
};

const failed: IngressRuntimeSnapshot = {
	runtime: "xp-proxy",
	status: "down",
	last_ok_at: fixtureCatalog.timestamp.baseline(),
	last_fail_at: fixtureCatalog.timestamp.t20260303T120000(),
	down_since: fixtureCatalog.timestamp.recent(),
	consecutive_failures: 5,
	generation: 12,
	generation_state: "failed",
	last_error: "control socket did not answer",
};

const meta: Meta<typeof IngressRuntimeCard> = {
	title: "Components/IngressRuntimeCard",
	component: IngressRuntimeCard,
	tags: ["autodocs", "coverage-ui"],
	parameters: { layout: "padded" },
};

export default meta;

type Story = StoryObj<typeof IngressRuntimeCard>;

export const Healthy: Story = {
	args: { snapshot: healthy },
};

export const Failed: Story = {
	args: { snapshot: failed },
};
