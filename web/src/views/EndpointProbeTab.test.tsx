import { render, screen } from "@testing-library/react";
import type { ComponentProps, ReactNode } from "react";
import { describe, expect, it, vi } from "vitest";
import { fixtureCatalog } from "../fixture-policy/catalog";

import type { AdminEndpointProbeHistoryResponse } from "../api/adminEndpointProbes";
import { UiPrefsProvider } from "../components/UiPrefs";
import { EndpointProbeTab } from "./EndpointProbeTab";

vi.mock("@tanstack/react-router", async (importOriginal) => {
	const actual =
		await importOriginal<typeof import("@tanstack/react-router")>();
	return {
		...actual,
		Link: ({
			children,
			to,
			params,
			...rest
		}: {
			children: ReactNode;
			to?: string;
			params?: Record<string, string>;
		}) => {
			let href = to ?? "#";
			if (params) {
				for (const [key, value] of Object.entries(params)) {
					href = href.replace(`$${key}`, value);
				}
			}
			return (
				<a href={href} {...rest}>
					{children}
				</a>
			);
		},
	};
});

const primaryNodeId = fixtureCatalog.nodeId.fixture32();
const secondaryNodeId = fixtureCatalog.nodeId.fixture36();

const slot = {
	hour: fixtureCatalog.timestamp.probeHour(),
	status: "up" as const,
	participating_nodes: 2,
	ok_count: 2,
	sample_count: 2,
	skipped_count: 0,
	tested_count: 2,
	latency_ms_p50: 111,
	latency_ms_p95: 123,
	by_node: [
		{
			node_id: fixtureCatalog.nodeId.fixture32(),
			ok: true,
			skipped: false,
			checked_at: fixtureCatalog.timestamp.t20260311T110500(),
			latency_ms: fixtureCatalog.number.value111(),
			config_hash: fixtureCatalog.identifier.probeConfigPrimary(),
		},
		{
			node_id: fixtureCatalog.nodeId.fixture36(),
			ok: true,
			skipped: false,
			checked_at: fixtureCatalog.timestamp.t20260311T110501(),
			latency_ms: fixtureCatalog.number.value123(),
			config_hash: fixtureCatalog.identifier.probeConfigPrimary(),
		},
	],
};

const history: AdminEndpointProbeHistoryResponse = {
	endpoint_id: fixtureCatalog.endpointId.fixture40(),
	participating_nodes: 2,
	expected_nodes: 2,
	slots: [slot],
};

const nodeNamesById = new Map([
	[primaryNodeId, fixtureCatalog.nodeName.fixture210()],
	[secondaryNodeId, fixtureCatalog.nodeName.fixture207()],
]);

function renderTab(
	overrides: Partial<ComponentProps<typeof EndpointProbeTab>> = {},
) {
	return render(
		<UiPrefsProvider>
			<EndpointProbeTab
				history={history}
				isLoading={false}
				error={null}
				onRetry={() => undefined}
				nodeNamesById={nodeNamesById}
				isCapabilityUnavailable={false}
				capabilityUnavailableReason={null}
				isReadOnly={false}
				isTesting={false}
				onTestNow={() => undefined}
				{...overrides}
			/>
		</UiPrefsProvider>,
	);
}

describe("<EndpointProbeTab />", () => {
	it("shows participant-based labels and reported counts", () => {
		renderTab();

		expect(screen.getByText(/Participating nodes:/i)).toBeInTheDocument();
		expect(screen.getAllByText("2/2").length).toBeGreaterThan(0);
		expect(screen.queryByText(/Expected nodes:/i)).toBeNull();
	});

	it("falls back to expected_nodes for legacy probe-history payloads", () => {
		renderTab({
			history: {
				endpoint_id: fixtureCatalog.endpointId.fixture40(),
				expected_nodes: 2,
				slots: [{ ...slot, participating_nodes: undefined }],
			},
		});

		expect(screen.getByText(/Participating nodes:/i)).toBeInTheDocument();
		expect(screen.getAllByText("2/2").length).toBeGreaterThan(0);
	});

	it("shows linked node names in display-name order", () => {
		renderTab();

		const links = screen.getAllByRole("link", {
			name: /Open node details:/i,
		});
		expect(links.map((link) => link.textContent)).toEqual([
			fixtureCatalog.nodeName.fixture207(),
			fixtureCatalog.nodeName.fixture210(),
		]);
		expect(links.map((link) => link.getAttribute("href"))).toEqual([
			`/nodes/${secondaryNodeId}`,
			`/nodes/${primaryNodeId}`,
		]);
	});

	it("keeps probe stats available when the node-name lookup is empty", () => {
		renderTab({ nodeNamesById: new Map() });

		expect(screen.getByText(primaryNodeId)).toBeInTheDocument();
		expect(screen.queryByText("Failed to load probe stats")).toBeNull();
	});

	it("keeps the hour summary and its samples in one card", () => {
		renderTab();

		expect(screen.queryByText("Probe config")).toBeNull();
		expect(screen.getByText("Config")).toBeInTheDocument();
		expect(
			screen.getAllByText(
				fixtureCatalog.identifier.probeConfigPrimary().slice(0, 8),
			).length,
		).toBeGreaterThan(0);
	});

	it("reports an unavailable probe capability instead of zeros", () => {
		renderTab({
			history: undefined,
			isCapabilityUnavailable: true,
			capabilityUnavailableReason: "admin.node-probes is unavailable",
		});

		expect(
			screen.getByText("Probe statistics unavailable"),
		).toBeInTheDocument();
		expect(screen.queryByText("Last 24 hours")).toBeNull();
	});

	it("offers a retry on failure", () => {
		const onRetry = vi.fn();
		renderTab({ history: undefined, error: new Error("boom"), onRetry });

		expect(screen.getByText("Failed to load probe stats")).toBeInTheDocument();
		screen.getByRole("button", { name: "Retry" }).click();
		expect(onRetry).toHaveBeenCalledTimes(1);
	});

	it("runs the cluster probe from this tab and honours read-only", () => {
		const onTestNow = vi.fn();
		const { unmount } = renderTab({ onTestNow });

		screen.getByRole("button", { name: "Test now" }).click();
		expect(onTestNow).toHaveBeenCalledTimes(1);
		unmount();

		renderTab({ onTestNow, isReadOnly: true });
		expect(screen.getByRole("button", { name: "Test now" })).toBeDisabled();
	});
});
