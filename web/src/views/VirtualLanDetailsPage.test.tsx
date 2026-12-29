import { QueryClientProvider } from "@tanstack/react-query";
import { render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { beforeEach, describe, expect, it, vi } from "vitest";

import { fetchAdminNodes } from "../api/adminNodes";
import { fetchAdminUsers } from "../api/adminUsers";
import {
	createAdminVirtualLanPeer,
	fetchAdminVirtualLan,
	fetchAdminVirtualLanCandidates,
	patchAdminVirtualLan,
	revokeAdminUserPeerKey,
} from "../api/adminVirtualLans";
import { useApiCapability } from "../api/useApiCompatibility";
import { ToastProvider } from "../components/Toast";
import { UiPrefsProvider } from "../components/UiPrefs";
import { fixtureCatalog } from "../fixture-policy/catalog";
import { createQueryClient } from "../queryClient";
import { VirtualLanDetailsPage } from "./VirtualLanDetailsPage";

vi.mock("@tanstack/react-router", async (importOriginal) => {
	const actual =
		await importOriginal<typeof import("@tanstack/react-router")>();
	return {
		...actual,
		useParams: () => ({ vlanId: "vlan-home" }),
		useNavigate: () => vi.fn(),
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

const KEY_GW = "AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE";
const KEY_CAND = "BAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQ";

function renderPage() {
	const queryClient = createQueryClient();
	return render(
		<QueryClientProvider client={queryClient}>
			<UiPrefsProvider>
				<ToastProvider>
					<VirtualLanDetailsPage />
				</ToastProvider>
			</UiPrefsProvider>
		</QueryClientProvider>,
	);
}

describe("<VirtualLanDetailsPage />", () => {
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
		vi.mocked(fetchAdminVirtualLan).mockResolvedValue({
			vlan: {
				vlan_id: "vlan-home",
				name: "Home Overlay",
				virtual_ipv4_cidr: "100.64.10.0/24",
				virtual_ipv6_cidr: "fd7a:115c:a1e0:10::/64",
				hub_node_id: fixtureCatalog.nodeId.fixture32(),
				payload_mtu: 1380,
			},
			peers: [
				{
					peer_id: "peer-gw",
					vlan_id: "vlan-home",
					user_id: fixtureCatalog.identifier.userPrimary(),
					name: "Home Gateway",
					public_key: KEY_GW,
					virtual_ipv4: "100.64.10.1",
					virtual_ipv6: "fd7a:115c:a1e0:10::1",
					exported_subnets: [
						{
							cidr: "192.168.31.0/24",
							label: "Home LAN",
							snat_mode: "masquerade",
						},
					],
				},
			],
		});
		vi.mocked(fetchAdminVirtualLanCandidates).mockResolvedValue({
			items: [
				{
					user_id: fixtureCatalog.identifier.userPrimary(),
					public_key: KEY_CAND,
					peer_name: "Mac Studio",
					version: "0.2.0",
					first_seen_at: fixtureCatalog.timestamp.baseline(),
					last_seen_at: fixtureCatalog.timestamp.recent(),
					observed_node_ids: [fixtureCatalog.nodeId.fixture32()],
				},
			],
			unreachable_nodes: [],
			partial: false,
		});
	});

	it("approves candidate with exported subnets and shows hub migration warning", async () => {
		const user = userEvent.setup();
		vi.mocked(createAdminVirtualLanPeer).mockResolvedValueOnce({
			peer_id: "peer-studio",
			vlan_id: "vlan-home",
			user_id: fixtureCatalog.identifier.userPrimary(),
			name: "Mac Studio",
			public_key: KEY_CAND,
			virtual_ipv4: "100.64.10.2",
			virtual_ipv6: "fd7a:115c:a1e0:10::2",
			exported_subnets: [
				{ cidr: "10.20.0.0/24", label: "Studio", snat_mode: "masquerade" },
			],
		});
		vi.mocked(patchAdminVirtualLan).mockResolvedValueOnce({
			vlan: {
				vlan_id: "vlan-home",
				name: "Home Overlay",
				virtual_ipv4_cidr: "100.64.10.0/24",
				virtual_ipv6_cidr: "fd7a:115c:a1e0:10::/64",
				hub_node_id: fixtureCatalog.nodeId.fixture32(),
				payload_mtu: 1380,
			},
			peers_missing_hub_membership: ["peer-gw"],
		});

		renderPage();

		expect(await screen.findByText("Home Gateway")).toBeInTheDocument();
		expect(screen.getByText(/192\.168\.31\.0\/24/)).toBeInTheDocument();

		await user.click(screen.getByRole("button", { name: "Approve & Enroll" }));
		expect(screen.getByLabelText("Ed25519 public key")).toHaveValue(KEY_CAND);

		await user.click(screen.getByRole("button", { name: "Add subnet" }));
		await user.type(screen.getByLabelText("Subnet CIDR"), "10.20.0.0/24");
		await user.type(screen.getByLabelText("Subnet label"), "Studio");
		await user.click(screen.getByRole("button", { name: "Enroll peer" }));

		await waitFor(() => {
			expect(createAdminVirtualLanPeer).toHaveBeenCalledWith(
				"admintoken",
				"vlan-home",
				expect.objectContaining({
					user_id: fixtureCatalog.identifier.userPrimary(),
					public_key: KEY_CAND,
					exported_subnets: [
						{ cidr: "10.20.0.0/24", label: "Studio", snat_mode: "masquerade" },
					],
				}),
			);
		});

		await user.click(screen.getByRole("button", { name: "Edit settings" }));
		await user.click(screen.getByRole("button", { name: "Save settings" }));

		const alert = await screen.findByRole("alert");
		expect(alert).toHaveTextContent("missing_hub_membership");
		expect(alert).toHaveTextContent("peer-gw");
	});

	it("revokes device key across all virtual lans after confirmation", async () => {
		const user = userEvent.setup();
		vi.mocked(revokeAdminUserPeerKey).mockResolvedValueOnce({
			user_id: fixtureCatalog.identifier.userPrimary(),
			public_key: KEY_GW,
			revoked_peer_ids: ["peer-gw"],
		});

		renderPage();
		await screen.findByText("Home Gateway");

		await user.click(screen.getByRole("button", { name: "Revoke key" }));
		expect(
			screen.getByText(
				/Revokes this device public key from every Virtual LAN/i,
			),
		).toBeInTheDocument();
		await user.click(screen.getByRole("button", { name: "Revoke key" }));

		await waitFor(() => {
			expect(revokeAdminUserPeerKey).toHaveBeenCalledWith(
				"admintoken",
				fixtureCatalog.identifier.userPrimary(),
				KEY_GW,
			);
		});
	});
});
