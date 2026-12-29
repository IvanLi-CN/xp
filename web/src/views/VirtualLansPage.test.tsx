import { QueryClientProvider } from "@tanstack/react-query";
import { render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { beforeEach, describe, expect, it, vi } from "vitest";

import { fetchAdminNodes } from "../api/adminNodes";
import { fetchAdminUsers } from "../api/adminUsers";
import {
	createAdminVirtualLan,
	fetchAdminVirtualLanCandidates,
	fetchAdminVirtualLans,
} from "../api/adminVirtualLans";
import { BackendApiError } from "../api/backendError";
import { useApiCapability } from "../api/useApiCompatibility";
import { ToastProvider } from "../components/Toast";
import { UiPrefsProvider } from "../components/UiPrefs";
import { fixtureCatalog } from "../fixture-policy/catalog";
import { createQueryClient } from "../queryClient";
import { VirtualLansPage } from "./VirtualLansPage";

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
			children: React.ReactNode;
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

vi.mock("../api/adminVirtualLans");
vi.mock("../api/adminNodes");
vi.mock("../api/adminUsers");
vi.mock("../api/useApiCompatibility", () => ({
	useApiCapability: vi.fn(),
}));
vi.mock("../components/Icon", () => ({
	Icon: ({ ariaLabel }: { ariaLabel?: string }) => (
		<span aria-hidden={ariaLabel ? undefined : "true"} aria-label={ariaLabel} />
	),
}));
vi.mock("../components/auth", async (importOriginal) => {
	const actual = await importOriginal<typeof import("../components/auth")>();
	return { ...actual, readAdminToken: () => "admintoken" };
});

function renderPage() {
	const queryClient = createQueryClient();
	return render(
		<QueryClientProvider client={queryClient}>
			<UiPrefsProvider>
				<ToastProvider>
					<VirtualLansPage />
				</ToastProvider>
			</UiPrefsProvider>
		</QueryClientProvider>,
	);
}

const SAMPLE_KEY = "BAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQ";

describe("<VirtualLansPage />", () => {
	beforeEach(() => {
		vi.resetAllMocks();
		vi.mocked(useApiCapability).mockReturnValue({
			available: true,
			unavailable: false,
			pending: false,
			reason: null,
		});
		vi.mocked(fetchAdminNodes).mockResolvedValue({
			items: [
				{
					node_id: fixtureCatalog.nodeId.fixture32(),
					node_name: fixtureCatalog.nodeName.fixture33(),
					api_base_url: fixtureCatalog.service.fixture178(),
					access_host: fixtureCatalog.host.fixture179(),
					quota_limit_bytes: fixtureCatalog.quota.usedBytes(),
					quota_reset: fixtureCatalog.quota.resetNode(),
				},
			],
		});
		vi.mocked(fetchAdminUsers).mockResolvedValue({
			items: [
				{
					user_id: fixtureCatalog.identifier.userPrimary(),
					display_name: "Alice",
					subscription_token: fixtureCatalog.identifier.tokenPrimary(),
					credential_epoch: 0,
					priority_tier: "p1",
					quota_reset: fixtureCatalog.quota.reset(),
				},
			],
		});
		vi.mocked(fetchAdminVirtualLans).mockResolvedValue({
			items: [
				{
					vlan_id: "vlan-home",
					name: "Home Overlay",
					virtual_ipv4_cidr: "100.64.10.0/24",
					virtual_ipv6_cidr: "fd7a:115c:a1e0:10::/64",
					hub_node_id: fixtureCatalog.nodeId.fixture32(),
					payload_mtu: 1380,
					peer_count: 2,
				},
			],
		});
		vi.mocked(fetchAdminVirtualLanCandidates).mockResolvedValue({
			items: [
				{
					user_id: fixtureCatalog.identifier.userPrimary(),
					public_key: SAMPLE_KEY,
					peer_name: "Mac Studio",
					version: "0.2.0",
					first_seen_at: fixtureCatalog.timestamp.baseline(),
					last_seen_at: fixtureCatalog.timestamp.recent(),
					observed_node_ids: [fixtureCatalog.nodeId.fixture32()],
				},
			],
			unreachable_nodes: [fixtureCatalog.nodeId.fixture36()],
			partial: true,
		});
	});

	it("renders capability unavailable state when admin.virtual-lan-v1 is missing", () => {
		vi.mocked(useApiCapability).mockReturnValue({
			available: false,
			unavailable: true,
			pending: false,
			reason:
				"API capability is unavailable for this server: admin.virtual-lan-v1",
		});

		renderPage();
		expect(screen.getByText("Virtual LANs unavailable")).toBeInTheDocument();
		expect(fetchAdminVirtualLans).not.toHaveBeenCalled();
	});

	it("renders networks, partial candidate warning, and create hub error", async () => {
		const user = userEvent.setup();
		vi.mocked(createAdminVirtualLan).mockRejectedValueOnce(
			new BackendApiError({
				status: 409,
				code: "hub_node_not_eligible",
				message: "hub lacks vlan-hub-v1",
			}),
		);

		renderPage();

		expect(await screen.findByText("Home Overlay")).toBeInTheDocument();
		expect(screen.getByText("Mac Studio")).toBeInTheDocument();
		expect(screen.getByText(/Partial candidate view/i)).toBeInTheDocument();

		await user.click(screen.getByRole("button", { name: "New Virtual LAN" }));
		await user.type(screen.getByLabelText("VLAN ID"), "vlan-lab");
		await user.type(screen.getByLabelText("Name"), "Lab Overlay");
		await user.click(
			screen.getByRole("button", { name: "Create Virtual LAN" }),
		);

		await waitFor(() => {
			expect(screen.getByRole("alert")).toHaveTextContent(
				"409 hub_node_not_eligible",
			);
		});
	});
});
