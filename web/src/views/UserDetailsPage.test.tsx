import { QueryClientProvider } from "@tanstack/react-query";
import {
	cleanup,
	fireEvent,
	render,
	screen,
	waitFor,
	within,
} from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { fixtureCatalog } from "../fixture-policy/catalog";

import { fetchAdminClientDevices } from "../api/adminClientDevices";
import { fetchAdminEndpoints } from "../api/adminEndpoints";
import {
	type AdminUserIpUsageResponse,
	fetchAdminUserIpUsage,
} from "../api/adminIpUsage";
import { fetchAdminNodes } from "../api/adminNodes";
import {
	fetchAdminUserAccess,
	putAdminUserAccess,
} from "../api/adminUserAccess";
import { fetchAdminUserNodeQuotaStatus } from "../api/adminUserNodeQuotaStatus";
import {
	fetchAdminUserNodeQuotas,
	putAdminUserNodeQuota,
} from "../api/adminUserNodeQuotas";
import {
	deleteAdminUser,
	fetchAdminUser,
	fetchAdminUserMihomoProfile,
	patchAdminUser,
	putAdminUserMihomoProfile,
	resetAdminUserCredentials,
	resetAdminUserToken,
} from "../api/adminUsers";
import { BackendApiError } from "../api/backendError";
import { fetchSubscription } from "../api/subscription";
import { ToastProvider } from "../components/Toast";
import { UiPrefsProvider } from "../components/UiPrefs";
import { createQueryClient } from "../queryClient";
import { UserDetailsPage } from "./UserDetailsPage";

vi.mock("@tanstack/react-router", async (importOriginal) => {
	const actual =
		await importOriginal<typeof import("@tanstack/react-router")>();
	const { userDetailsRouterMock } = await import(
		"../testFixtures/userDetailsRouter"
	);
	return {
		...actual,
		...userDetailsRouterMock(mockUserId),
	};
});

vi.mock("../api/adminUsers");
vi.mock("../api/adminNodes");
vi.mock("../api/adminEndpoints");
vi.mock("../api/adminIpUsage");
vi.mock("../api/adminUserAccess");
vi.mock("../api/adminUserNodeQuotas");
vi.mock("../api/adminUserNodeQuotaStatus");
vi.mock("../api/adminClientDevices");
vi.mock("../api/adminIpUsage");
vi.mock("../api/subscription", async (importOriginal) => {
	const actual = await importOriginal<typeof import("../api/subscription")>();
	return {
		...actual,
		fetchSubscription: vi.fn(),
	};
});

const { mockReadAdminToken, mockUserId } = vi.hoisted(() => ({
	mockReadAdminToken: vi.fn(() => "admintoken"),
	mockUserId: vi.fn(),
}));

vi.mock("../components/auth", async (importOriginal) => {
	const actual = await importOriginal<typeof import("../components/auth")>();
	return {
		...actual,
		readAdminToken: mockReadAdminToken,
	};
});

vi.mock("../backend/PrimaryBackendProvider", () => ({
	usePrimaryBackend: () => ({ primaryOrigin: "https://primary.example" }),
}));

function renderPage(queryClient = createQueryClient()) {
	const view = render(
		<QueryClientProvider client={queryClient}>
			<UiPrefsProvider>
				<ToastProvider>
					<UserDetailsPage />
				</ToastProvider>
			</UiPrefsProvider>
		</QueryClientProvider>,
	);
	return { ...view, queryClient };
}

function setupMocks(args?: {
	access?: Array<{
		user_id: string;
		endpoint_id: string;
		node_id: string;
	}>;
	ipUsage?: AdminUserIpUsageResponse;
	userIpUsage?: AdminUserIpUsageResponse;
	mihomoProfile?: {
		mixin_yaml: string;
		extra_proxies_yaml: string;
		extra_proxy_providers_yaml: string;
	};
}) {
	vi.mocked(fetchAdminUser).mockResolvedValue({
		user_id: fixtureCatalog.identifier.userPrimary(),
		display_name: "Ivan",
		subscription_token: fixtureCatalog.token.fixture254(),
		credential_epoch: 0,
		priority_tier: "p2",
		quota_reset: fixtureCatalog.quota.reset(),
	});

	vi.mocked(fetchAdminNodes).mockResolvedValue({
		items: [
			{
				node_id: fixtureCatalog.nodeId.fixture134(),
				node_name: fixtureCatalog.nodeName.fixture135(),
				api_base_url: fixtureCatalog.service.fixture136(),
				access_host: fixtureCatalog.host.fixture137(),
				quota_limit_bytes: fixtureCatalog.quota.usedBytes(),
				quota_reset: fixtureCatalog.quota.resetNode(),
			},
		],
	});

	vi.mocked(fetchAdminEndpoints).mockResolvedValue({
		items: [
			{
				endpoint_id: fixtureCatalog.endpointId.fixture138(),
				node_id: fixtureCatalog.nodeId.fixture134(),
				tag: fixtureCatalog.endpointTag.fixture139(),
				kind: fixtureCatalog.endpoint.vlessKind(),
				port: fixtureCatalog.endpoint.port443(),
				meta: {},
			},
			{
				endpoint_id: fixtureCatalog.endpointId.fixture140(),
				node_id: fixtureCatalog.nodeId.fixture134(),
				tag: fixtureCatalog.endpointTag.fixture141(),
				kind: fixtureCatalog.endpoint.ssKind(),
				port: fixtureCatalog.endpoint.port8443(),
				meta: {},
			},
			{
				endpoint_id: fixtureCatalog.endpointId.fixture255(),
				node_id: fixtureCatalog.nodeId.fixture134(),
				tag: fixtureCatalog.endpointTag.fixture256(),
				kind: fixtureCatalog.endpoint.ssKind(),
				port: fixtureCatalog.endpoint.port9443(),
				meta: {},
			},
		],
	});

	vi.mocked(fetchAdminUserAccess).mockResolvedValue({
		items: args?.access ?? [],
		auto_assign_endpoint_kinds: [],
	});

	vi.mocked(fetchAdminUserNodeQuotas).mockResolvedValue({
		items: [
			{
				user_id: fixtureCatalog.identifier.userPrimary(),
				node_id: fixtureCatalog.nodeId.fixture134(),
				quota_limit_bytes: fixtureCatalog.quota.usedBytes(),
				quota_reset_source: "user",
			},
		],
	});

	vi.mocked(fetchAdminUserNodeQuotaStatus).mockResolvedValue({
		partial: false,
		unreachable_nodes: [],
		items: [
			{
				user_id: fixtureCatalog.identifier.userPrimary(),
				node_id: fixtureCatalog.nodeId.fixture134(),
				quota_limit_bytes: fixtureCatalog.quota.limitBytes(),
				used_bytes: 0,
				remaining_bytes: 1024,
				cycle_end_at: null,
				quota_reset_source: "user",
			},
		],
	});

	vi.mocked(fetchAdminClientDevices).mockResolvedValue({
		user_id: fixtureCatalog.identifier.userPrimary(),
		devices: [
			{
				device_id: "device-fixture-a",
				version: "0.1.0",
				first_seen_at: fixtureCatalog.timestamp.recent(),
				last_success_at: fixtureCatalog.timestamp.later(),
			},
		],
	});

	vi.mocked(fetchAdminUserIpUsage).mockImplementation(
		async (_token, _userId, window) =>
			args?.ipUsage ??
			args?.userIpUsage ?? {
				user: {
					user_id: fixtureCatalog.identifier.userPrimary(),
					display_name: "Ivan",
				},
				window,
				partial: false,
				unreachable_nodes: [],
				warnings: [],
				groups: [
					{
						node: {
							node_id: fixtureCatalog.nodeId.fixture134(),
							node_name: fixtureCatalog.nodeName.fixture135(),
							api_base_url: fixtureCatalog.service.fixture136(),
							access_host: fixtureCatalog.host.fixture137(),
							quota_limit_bytes: fixtureCatalog.quota.usedBytes(),
							quota_reset: fixtureCatalog.quota.resetNode(),
						},
						geo_source: "country_is",
						window_start: fixtureCatalog.timestamp.t20260308T000000(),
						window_end: fixtureCatalog.timestamp.t20260308T000200(),
						warnings: [],
						unique_ip_series: [
							{
								minute: fixtureCatalog.timestamp.t20260308T000000(),
								count: 1,
							},
							{
								minute: fixtureCatalog.timestamp.t20260308T000100(),
								count: 2,
							},
						],
						timeline: [
							{
								lane_key: "edge-tokyo|203.0.113.7",
								endpoint_id: fixtureCatalog.endpointId.fixture40(),
								endpoint_tag: fixtureCatalog.endpointTag.fixture41(),
								ip: fixtureCatalog.address.documentation192_0_2_30(),
								minutes: 2,
								segments: [
									{
										start_minute: fixtureCatalog.timestamp.t20260308T000000(),
										end_minute: fixtureCatalog.timestamp.t20260308T000100(),
									},
								],
							},
						],
						ips: [
							{
								ip: fixtureCatalog.address.documentation192_0_2_30(),
								minutes: 2,
								endpoint_tags: [fixtureCatalog.endpointTag.fixture41()],
								region: "Japan / Tokyo",
								operator: "ExampleNet",
								last_seen_at: fixtureCatalog.timestamp.t20260308T000100(),
							},
						],
					},
				],
			},
	);

	vi.mocked(putAdminUserAccess).mockResolvedValue({
		created: 0,
		deleted: 0,
		items: [],
		auto_assign_endpoint_kinds: [],
	});
	vi.mocked(putAdminUserNodeQuota).mockResolvedValue({
		user_id: fixtureCatalog.identifier.userPrimary(),
		node_id: fixtureCatalog.nodeId.fixture134(),
		quota_limit_bytes: fixtureCatalog.quota.usedBytes(),
		quota_reset_source: "user",
	});
	vi.mocked(patchAdminUser).mockResolvedValue({
		user_id: fixtureCatalog.identifier.userPrimary(),
		display_name: "Ivan",
		subscription_token: fixtureCatalog.token.fixture254(),
		credential_epoch: 0,
		priority_tier: "p2",
		quota_reset: fixtureCatalog.quota.reset(),
	});
	vi.mocked(deleteAdminUser).mockResolvedValue(undefined);
	vi.mocked(fetchAdminUserMihomoProfile).mockResolvedValue(
		args?.mihomoProfile ?? {
			mixin_yaml: "",
			extra_proxies_yaml: "",
			extra_proxy_providers_yaml: "",
		},
	);
	vi.mocked(putAdminUserMihomoProfile).mockResolvedValue({
		mixin_yaml: "",
		extra_proxies_yaml: "",
		extra_proxy_providers_yaml: "",
	});
	vi.mocked(resetAdminUserToken).mockResolvedValue({
		subscription_token: fixtureCatalog.token.fixture257(),
	});
	vi.mocked(resetAdminUserCredentials).mockResolvedValue({
		user_id: fixtureCatalog.identifier.userPrimary(),
		credential_epoch: 1,
	});
	vi.mocked(fetchSubscription).mockResolvedValue(
		"vless://example-host?encryption=none",
	);
}

describe("<UserDetailsPage />", () => {
	beforeEach(() => {
		vi.resetAllMocks();
		mockReadAdminToken.mockReturnValue("admintoken");
		mockUserId.mockReturnValue(fixtureCatalog.identifier.userPrimary());
	});

	afterEach(() => {
		cleanup();
	});

	it("initializes access matrix from existing user access", async () => {
		setupMocks({
			access: [
				{
					user_id: fixtureCatalog.identifier.userPrimary(),
					endpoint_id: fixtureCatalog.endpointId.fixture138(),
					node_id: fixtureCatalog.nodeId.fixture134(),
				},
			],
		});
		renderPage();

		await waitFor(() => {
			expect(fetchAdminUserAccess).toHaveBeenCalled();
		});

		const accessTab = await screenByRole("button", "Access");
		fireEvent.click(accessTab);

		const checkbox = await screenByLabel(
			`Toggle ${fixtureCatalog.nodeName.fixture135()} VLESS`,
		);
		expect(checkbox).toBeChecked();
	});

	it("shows per-node remaining quota without node id text in access matrix", async () => {
		setupMocks();
		renderPage();

		const accessTab = await screenByRole("button", "Access");
		fireEvent.click(accessTab);

		expect(await screenByText("Remaining: 0 MiB")).toBeTruthy();
		const accessPanel = await screen.findByRole("tabpanel", { name: "Access" });
		expect(
			within(accessPanel).queryByText(fixtureCatalog.nodeId.fixture134()),
		).toBeNull();
	});

	it("applies selected endpoints via putAdminUserAccess", async () => {
		setupMocks();
		renderPage();

		fireEvent.click(await screenByRole("button", "Access"));
		fireEvent.click(
			await screenByLabel(
				`Toggle ${fixtureCatalog.nodeName.fixture135()} VLESS`,
			),
		);
		fireEvent.click(await screenByRole("button", "Apply access"));

		await waitFor(() => {
			expect(putAdminUserAccess).toHaveBeenCalledWith(
				"admintoken",
				fixtureCatalog.identifier.userPrimary(),
				{
					items: [
						{
							endpoint_id: fixtureCatalog.endpointId.fixture138(),
						},
					],
				},
			);
		});
	});

	it("explains protocol all-select auto assignment before apply", async () => {
		setupMocks();
		renderPage();

		fireEvent.click(await screenByRole("button", "Access"));
		fireEvent.click(await screenByLabel("Toggle VLESS"));

		expect(
			await screenByText(
				"After Apply access, new VLESS endpoints will be assigned to this user automatically.",
			),
		).toBeTruthy();
	});

	it("explains node all-select scope before apply", async () => {
		setupMocks();
		renderPage();

		fireEvent.click(await screenByRole("button", "Access"));
		fireEvent.click(
			await screenByLabel(`Toggle row ${fixtureCatalog.nodeName.fixture135()}`),
		);

		expect(
			await screenByText(
				`Node all-select covers current endpoints on ${fixtureCatalog.nodeName.fixture135()} only. Future endpoints still follow protocol all-select defaults.`,
			),
		).toBeTruthy();
	});

	it("submits empty items when all access is cleared", async () => {
		setupMocks({
			access: [
				{
					user_id: fixtureCatalog.identifier.userPrimary(),
					endpoint_id: fixtureCatalog.endpointId.fixture138(),
					node_id: fixtureCatalog.nodeId.fixture134(),
				},
			],
		});
		renderPage();

		fireEvent.click(await screenByRole("button", "Access"));
		fireEvent.click(
			await screenByLabel(
				`Toggle ${fixtureCatalog.nodeName.fixture135()} VLESS`,
			),
		);
		fireEvent.click(await screenByRole("button", "Apply access"));

		await waitFor(() => {
			expect(putAdminUserAccess).toHaveBeenCalledWith(
				"admintoken",
				fixtureCatalog.identifier.userPrimary(),
				{ items: [] },
			);
		});
	});

	it("shows single endpoint metadata when unchecked", async () => {
		setupMocks();
		renderPage();

		fireEvent.click(await screenByRole("button", "Access"));

		expect(await screenByText("port 443")).toBeTruthy();
		expect(await queryByText("port ?")).toBeNull();
	});

	it("supports multi-select endpoint leaves in access tree", async () => {
		setupMocks();
		renderPage();

		fireEvent.click(await screenByRole("button", "Access"));
		fireEvent.click(
			await screenByLabel(
				`Select endpoint ${fixtureCatalog.endpointTag.fixture141()} for ${fixtureCatalog.nodeId.fixture134()} ss2022_2022_blake3_aes_128_gcm`,
			),
		);
		fireEvent.click(
			await screenByLabel(
				`Select endpoint ${fixtureCatalog.endpointTag.fixture256()} for ${fixtureCatalog.nodeId.fixture134()} ss2022_2022_blake3_aes_128_gcm`,
			),
		);
		fireEvent.click(await screenByRole("button", "Apply access"));

		await waitFor(() => {
			expect(putAdminUserAccess).toHaveBeenCalledWith(
				"admintoken",
				fixtureCatalog.identifier.userPrimary(),
				{
					items: expect.arrayContaining([
						{ endpoint_id: fixtureCatalog.endpointId.fixture140() },
						{ endpoint_id: fixtureCatalog.endpointId.fixture255() },
					]),
				},
			);
		});
	});

	it("shows partial state in row and column toggles for tree leaf selection", async () => {
		setupMocks();
		renderPage();

		fireEvent.click(await screenByRole("button", "Access"));
		fireEvent.click(
			await screenByLabel(
				`Select endpoint ${fixtureCatalog.endpointTag.fixture141()} for ${fixtureCatalog.nodeId.fixture134()} ss2022_2022_blake3_aes_128_gcm`,
			),
		);

		const allToggle = await screenByLabel("Toggle all");
		const rowToggle = await screenByLabel(
			`Toggle row ${fixtureCatalog.nodeName.fixture135()}`,
		);
		const columnToggle = await screenByLabel("Toggle SS2022");

		expect(allToggle).not.toBeChecked();
		expect(allToggle).toHaveAttribute("aria-checked", "mixed");
		expect(rowToggle).not.toBeChecked();
		expect(rowToggle).toHaveAttribute("aria-checked", "mixed");
		expect(columnToggle).not.toBeChecked();
		expect(columnToggle).toHaveAttribute("aria-checked", "mixed");
	});

	it("does not render legacy outer checkbox for multi-endpoint cell", async () => {
		setupMocks();
		renderPage();

		fireEvent.click(await screenByRole("button", "Access"));

		expect(
			await queryByLabel(
				`Toggle ${fixtureCatalog.nodeName.fixture135()} SS2022`,
			),
		).toBeNull();
		expect(
			await screenByLabel(
				`Toggle all endpoints for ${fixtureCatalog.nodeId.fixture134()} ss2022_2022_blake3_aes_128_gcm`,
			),
		).toBeTruthy();
	});

	it("checks all endpoint leaves when tree parent is enabled", async () => {
		setupMocks();
		renderPage();

		fireEvent.click(await screenByRole("button", "Access"));
		fireEvent.click(
			await screenByLabel(
				`Toggle all endpoints for ${fixtureCatalog.nodeId.fixture134()} ss2022_2022_blake3_aes_128_gcm`,
			),
		);

		expect(
			await screenByLabel(
				`Select endpoint ${fixtureCatalog.endpointTag.fixture141()} for ${fixtureCatalog.nodeId.fixture134()} ss2022_2022_blake3_aes_128_gcm`,
			),
		).toBeChecked();
		expect(
			await screenByLabel(
				`Select endpoint ${fixtureCatalog.endpointTag.fixture256()} for ${fixtureCatalog.nodeId.fixture134()} ss2022_2022_blake3_aes_128_gcm`,
			),
		).toBeChecked();

		fireEvent.click(await screenByRole("button", "Apply access"));

		await waitFor(() => {
			expect(putAdminUserAccess).toHaveBeenCalledWith(
				"admintoken",
				fixtureCatalog.identifier.userPrimary(),
				{
					items: expect.arrayContaining([
						{ endpoint_id: fixtureCatalog.endpointId.fixture140() },
						{ endpoint_id: fixtureCatalog.endpointId.fixture255() },
					]),
				},
			);
		});
	});

	it("uses fixed table layout with in-flow tree panel", async () => {
		setupMocks();
		renderPage();

		fireEvent.click(await screenByRole("button", "Access"));

		const table = document.body.querySelector("table");
		expect(table?.className).toContain("table-fixed");
		const cols = Array.from(table?.querySelectorAll("col") ?? []);
		// Toggle + node + one per supported protocol (VLESS, SS2022, Hysteria2).
		expect(cols).toHaveLength(5);
		expect(cols[0]?.getAttribute("style") ?? "").toContain("2.5rem");
		expect(cols[1]?.getAttribute("style") ?? "").toContain("14rem");
		expect(cols[2]?.getAttribute("style") ?? "").toContain("16.5rem");

		const tree = await screenByRole(
			"tree",
			`Endpoint options for ${fixtureCatalog.nodeId.fixture134()} ss2022_2022_blake3_aes_128_gcm`,
		);
		expect((tree.parentElement as HTMLElement | null)?.className).not.toContain(
			"absolute",
		);
	});

	it("keeps tree all-select usable while collapsed", async () => {
		setupMocks();
		renderPage();

		fireEvent.click(await screenByRole("button", "Access"));
		fireEvent.click(
			await screenByLabel(
				`Toggle endpoint tree for ${fixtureCatalog.nodeId.fixture134()} ss2022_2022_blake3_aes_128_gcm`,
			),
		);
		fireEvent.click(
			await screenByLabel(
				`Toggle all endpoints for ${fixtureCatalog.nodeId.fixture134()} ss2022_2022_blake3_aes_128_gcm`,
			),
		);
		fireEvent.click(
			await screenByLabel(
				`Toggle endpoint tree for ${fixtureCatalog.nodeId.fixture134()} ss2022_2022_blake3_aes_128_gcm`,
			),
		);

		expect(
			await screenByLabel(
				`Select endpoint ${fixtureCatalog.endpointTag.fixture141()} for ${fixtureCatalog.nodeId.fixture134()} ss2022_2022_blake3_aes_128_gcm`,
			),
		).toBeChecked();
		expect(
			await screenByLabel(
				`Select endpoint ${fixtureCatalog.endpointTag.fixture256()} for ${fixtureCatalog.nodeId.fixture134()} ss2022_2022_blake3_aes_128_gcm`,
			),
		).toBeChecked();
	});

	it("saves edited user profile", async () => {
		setupMocks();
		renderPage();
		const input = await screenByLabel("Display name");
		fireEvent.change(input, { target: { value: "Ivan Updated" } });
		fireEvent.click(await screenByRole("button", "Save user"));

		await waitFor(() => {
			expect(patchAdminUser).toHaveBeenCalled();
		});
		expect(putAdminUserMihomoProfile).not.toHaveBeenCalled();
	});
	it("loads subscription preview from user tab", async () => {
		setupMocks();
		renderPage();
		fireEvent.click(await screenByRole("button", "Fetch"));

		await waitFor(() => {
			expect(fetchSubscription).toHaveBeenCalledWith(
				fixtureCatalog.token.fixture254(),
				"raw",
			);
		});
		expect(await screenByText("Subscription preview")).toBeTruthy();
	});
	it("passes the temporary mirror mode only for mihomo subscriptions", async () => {
		setupMocks();
		renderPage();
		const group = (await screen.findByTestId(
			"subscription-format",
		)) as HTMLElement;
		const inputs = group.querySelectorAll("input");
		const mihomoInput = inputs[2];
		if (!(mihomoInput instanceof HTMLElement)) {
			throw new Error("Missing mihomo subscription format input");
		}
		fireEvent.click(mihomoInput);
		fireEvent.click(
			await screenByRole("checkbox", "Use XP mirror for external resources"),
		);
		fireEvent.click(await screenByRole("button", "Fetch"));

		await waitFor(() => {
			expect(fetchSubscription).toHaveBeenCalledWith(
				fixtureCatalog.token.fixture254(),
				"mihomo",
				"mirror",
			);
		});
		fireEvent.click(await screenByRole("button", "Close"));
		const formatGroup = await screen.findByTestId("subscription-format");
		for (const format of ["Raw", "Clash"] as const) {
			fireEvent.click(within(formatGroup).getByLabelText(format));
			fireEvent.click(await screenByRole("button", "Fetch"));
			await waitFor(() => {
				expect(vi.mocked(fetchSubscription).mock.calls.at(-1)).toEqual([
					fixtureCatalog.token.fixture254(),
					format.toLowerCase(),
				]);
			});
			fireEvent.click(await screenByRole("button", "Close"));
		}
	});
	it("copies the selected mirror URL", async () => {
		const writeText = vi.fn().mockResolvedValue(undefined);
		Object.defineProperty(navigator, "clipboard", { value: { writeText } });
		setupMocks();
		renderPage();
		fireEvent.click(await screenByRole("button", "Copy subscription URL"));
		expect(writeText.mock.calls[0]?.[0]).toContain(
			"https://primary.example/api/sub/",
		);
		expect(writeText).toHaveBeenCalledWith(
			expect.not.stringContaining("external_resources=mirror"),
		);
		writeText.mockClear();
		fireEvent.click(
			within(await screen.findByTestId("subscription-format")).getByLabelText(
				"Mihomo",
			),
		);
		fireEvent.click(
			await screenByLabel("Use XP mirror for external resources"),
		);
		fireEvent.click(await screenByRole("button", "Copy subscription URL"));
		expect(writeText).toHaveBeenCalledWith(
			expect.stringContaining("external_resources=mirror"),
		);
		for (const format of ["Raw", "Clash"] as const) {
			fireEvent.click(
				within(await screen.findByTestId("subscription-format")).getByLabelText(
					format,
				),
			);
			fireEvent.click(await screenByRole("button", "Copy subscription URL"));
			expect(writeText).toHaveBeenLastCalledWith(
				expect.not.stringContaining("external_resources=mirror"),
			);
		}
	});
	it("saves mihomo profile from user tab", async () => {
		setupMocks();
		renderPage();

		fireEvent.change(await screenByLabel("mixin_yaml"), {
			target: { value: "port: 0\nproxy-groups: []\n" },
		});
		fireEvent.click(await screenByRole("button", "Save configuration"));

		await waitFor(() => {
			expect(putAdminUserMihomoProfile).toHaveBeenCalledWith(
				"admintoken",
				fixtureCatalog.identifier.userPrimary(),
				{
					mixin_yaml: "port: 0\nproxy-groups: []\n",
					extra_proxies_yaml: "",
					extra_proxy_providers_yaml: "",
				},
			);
		});
		expect(patchAdminUser).not.toHaveBeenCalled();
	});
	it("migrates a legacy mixed profile after the raw save is rejected", async () => {
		setupMocks({
			mihomoProfile: {
				mixin_yaml: `port: 0
proxy-providers:
  providerA:
    type: http
    path: ./provider-a-from-mixin.yaml
    url: https://example.com/sub-a-from-mixin
rules: []
`,
				extra_proxies_yaml: "",
				extra_proxy_providers_yaml: `providerA:
  type: http
  path: ./provider-a-from-extra.yaml
  url: https://example.com/sub-a-from-extra
`,
			},
		});
		renderPage();

		await waitFor(() => {
			expect(fetchAdminUserMihomoProfile).toHaveBeenCalled();
		});
		const mixinEditor = await screenByLabel("mixin_yaml");
		fireEvent.change(mixinEditor, {
			target: { value: `${(mixinEditor as HTMLTextAreaElement).value}\n` },
		});
		vi.mocked(putAdminUserMihomoProfile)
			.mockRejectedValueOnce(
				new BackendApiError({
					status: 400,
					code: "invalid_request",
					message:
						"mixin_yaml.proxy-providers cannot be combined with extra_proxy_providers_yaml",
				}),
			)
			.mockResolvedValueOnce({
				mixin_yaml: "port: 0\nrules: []\n",
				extra_proxies_yaml: "",
				extra_proxy_providers_yaml: `providerA:
  type: http
  path: ./provider-a-from-extra.yaml
  url: https://example.com/sub-a-from-extra
`,
			});
		fireEvent.click(await screenByRole("button", "Save configuration"));

		await waitFor(() => {
			expect(putAdminUserMihomoProfile).toHaveBeenNthCalledWith(
				1,
				"admintoken",
				fixtureCatalog.identifier.userPrimary(),
				{
					mixin_yaml: `port: 0
proxy-providers:
  providerA:
    type: http
    path: ./provider-a-from-mixin.yaml
    url: https://example.com/sub-a-from-mixin
rules: []

`,
					extra_proxies_yaml: "",
					extra_proxy_providers_yaml: `providerA:
  type: http
  path: ./provider-a-from-extra.yaml
  url: https://example.com/sub-a-from-extra
`,
				},
			);
			expect(putAdminUserMihomoProfile).toHaveBeenNthCalledWith(
				2,
				"admintoken",
				fixtureCatalog.identifier.userPrimary(),
				{
					mixin_yaml: "port: 0\nrules: []\n",
					extra_proxies_yaml: "",
					extra_proxy_providers_yaml: `providerA:
  type: http
  path: ./provider-a-from-extra.yaml
  url: https://example.com/sub-a-from-extra
`,
				},
			);
		});
	});
	it("shows node quota loading error instead of defaulting to zero", async () => {
		setupMocks();
		vi.mocked(fetchAdminUserNodeQuotas).mockRejectedValueOnce(
			new Error("node quotas unavailable"),
		);
		renderPage();

		expect(await screenByText("Failed to load node quotas")).toBeTruthy();
		expect(await screenByText("node quotas unavailable")).toBeTruthy();
	});
	it("shows access data error with retry action", async () => {
		setupMocks();
		vi.mocked(fetchAdminEndpoints).mockRejectedValue(
			new Error("endpoint load failed"),
		);
		renderPage();

		fireEvent.click(await screenByRole("button", "Access"));
		expect(await screenByText("Failed to load access matrix")).toBeTruthy();
		const retryButton = await screenByRole("button", "Retry access data");
		fireEvent.click(retryButton);

		await waitFor(() => {
			expect(fetchAdminEndpoints).toHaveBeenCalledTimes(2);
		});
	});
	it("shows partial quota status warning with unreachable nodes", async () => {
		setupMocks();
		vi.mocked(fetchAdminUserNodeQuotaStatus).mockResolvedValueOnce({
			partial: true,
			unreachable_nodes: [fixtureCatalog.nodeId.fixture258()],
			items: [
				{
					user_id: fixtureCatalog.identifier.userPrimary(),
					node_id: fixtureCatalog.nodeId.fixture134(),
					quota_limit_bytes: fixtureCatalog.quota.limitBytes(),
					used_bytes: 0,
					remaining_bytes: 1024,
					cycle_end_at: null,
					quota_reset_source: "user",
				},
			],
		});
		renderPage();

		fireEvent.click(await screenByRole("button", "Quota status"));
		expect(await screenByText("Quota status is partial.")).toBeTruthy();
		expect(
			await screenByText(
				`Unreachable nodes: ${fixtureCatalog.nodeId.fixture258()}`,
			),
		).toBeTruthy();
	});
	it("lists the client devices that pulled from this node", async () => {
		setupMocks();
		renderPage();

		fireEvent.click(await screenByRole("button", "Devices"));
		expect(await screenByText("device-fixture-a")).toBeTruthy();
		expect(await screenByText("Version 0.1.0")).toBeTruthy();
	});
	it("reports an empty device list as empty rather than as a failure", async () => {
		setupMocks();
		vi.mocked(fetchAdminClientDevices).mockResolvedValueOnce({
			user_id: fixtureCatalog.identifier.userPrimary(),
			devices: [],
		});
		renderPage();

		fireEvent.click(await screenByRole("button", "Devices"));
		expect(await screenByText("No client devices yet")).toBeTruthy();
	});
	it("renders usage details groups and refetches when the window changes", async () => {
		setupMocks({
			ipUsage: {
				user: {
					user_id: fixtureCatalog.identifier.userPrimary(),
					display_name: "Ivan",
				},
				window: "24h",
				partial: false,
				unreachable_nodes: [],
				warnings: [],
				groups: [
					{
						node: {
							node_id: fixtureCatalog.nodeId.fixture134(),
							node_name: fixtureCatalog.nodeName.fixture135(),
							api_base_url: fixtureCatalog.service.fixture136(),
							access_host: fixtureCatalog.host.fixture137(),
							quota_limit_bytes: fixtureCatalog.quota.usedBytes(),
							quota_reset: fixtureCatalog.quota.resetNode(),
						},
						geo_source: "country_is",
						window_start: fixtureCatalog.timestamp.t20260308T000000(),
						window_end: fixtureCatalog.timestamp.t20260308T000200(),
						warnings: [],
						unique_ip_series: [
							{
								minute: fixtureCatalog.timestamp.t20260308T000000(),
								count: 1,
							},
						],
						timeline: [],
						ips: [
							{
								ip: fixtureCatalog.address.documentation192_0_2_30(),
								minutes: 1,
								endpoint_tags: [fixtureCatalog.endpointTag.fixture41()],
								region: "Japan / Tokyo",
								operator: "ExampleNet",
								last_seen_at: fixtureCatalog.timestamp.t20260308T000000(),
							},
						],
					},
					{
						node: {
							node_id: fixtureCatalog.nodeId.fixture258(),
							node_name: fixtureCatalog.nodeName.fixture259(),
							api_base_url: fixtureCatalog.service.fixture260(),
							access_host: fixtureCatalog.host.fixture244(),
							quota_limit_bytes: fixtureCatalog.quota.usedBytes(),
							quota_reset: fixtureCatalog.quota.resetNode(),
						},
						geo_source: "country_is",
						window_start: fixtureCatalog.timestamp.t20260308T000000(),
						window_end: fixtureCatalog.timestamp.t20260308T000200(),
						warnings: [],
						unique_ip_series: [
							{
								minute: fixtureCatalog.timestamp.t20260308T000000(),
								count: 1,
							},
						],
						timeline: [],
						ips: [
							{
								ip: fixtureCatalog.address.documentation192_0_2_143(),
								minutes: 1,
								endpoint_tags: ["edge-osaka"],
								region: "Japan / Osaka",
								operator: "CarrierNet",
								last_seen_at: fixtureCatalog.timestamp.t20260308T000000(),
							},
						],
					},
				],
			},
		});
		renderPage();

		fireEvent.click(await screenByRole("button", "Usage details"));

		await waitFor(() => {
			expect(fetchAdminUserIpUsage).toHaveBeenCalledWith(
				"admintoken",
				fixtureCatalog.identifier.userPrimary(),
				"24h",
				expect.any(AbortSignal),
			);
		});
		await waitFor(() => {
			expect(
				screen.getByText(
					`Usage details · ${fixtureCatalog.nodeName.fixture135()}`,
				),
			).toBeInTheDocument();
		});
		expect(
			screen.getByRole("tab", { name: fixtureCatalog.nodeName.fixture135() }),
		).toHaveAttribute("aria-selected", "true");
		expect(
			screen.queryByText(
				`Usage details · ${fixtureCatalog.nodeName.fixture259()}`,
			),
		).not.toBeInTheDocument();

		fireEvent.click(
			screen.getByRole("tab", { name: fixtureCatalog.nodeName.fixture259() }),
		);
		await waitFor(() => {
			expect(
				screen.getByText(
					`Usage details · ${fixtureCatalog.nodeName.fixture259()}`,
				),
			).toBeInTheDocument();
		});
		expect(
			screen.getByRole("tab", { name: fixtureCatalog.nodeName.fixture259() }),
		).toHaveAttribute("aria-selected", "true");
		expect(
			screen.getByText("Geo enrichment uses the free country.is hosted API."),
		).toBeInTheDocument();
		const windowButtons = screen.getAllByRole("button", { name: "7d" });
		fireEvent.click(windowButtons[0]);
		await waitFor(() => {
			expect(fetchAdminUserIpUsage).toHaveBeenCalledWith(
				"admintoken",
				fixtureCatalog.identifier.userPrimary(),
				"7d",
				expect.any(AbortSignal),
			);
		});
		await waitFor(() => {
			expect(
				screen.getByText(
					`Usage details · ${fixtureCatalog.nodeName.fixture259()}`,
				),
			).toBeInTheDocument();
		});
		expect(
			screen.queryByText(
				`Usage details · ${fixtureCatalog.nodeName.fixture135()}`,
			),
		).not.toBeInTheDocument();
		expect(
			screen.getByRole("tab", { name: fixtureCatalog.nodeName.fixture259() }),
		).toHaveAttribute("aria-selected", "true");
	});
	it("disambiguates usage detail node tabs when node names repeat", async () => {
		setupMocks({
			ipUsage: {
				user: {
					user_id: fixtureCatalog.identifier.userPrimary(),
					display_name: "Ivan",
				},
				window: "24h",
				partial: false,
				unreachable_nodes: [],
				warnings: [],
				groups: [
					{
						node: {
							node_id: fixtureCatalog.nodeId.fixture145(),
							node_name: fixtureCatalog.nodeName.fixture135(),
							api_base_url: fixtureCatalog.service.fixture261(),
							access_host: fixtureCatalog.host.fixture262(),
							quota_limit_bytes: fixtureCatalog.quota.usedBytes(),
							quota_reset: fixtureCatalog.quota.resetNode(),
						},
						geo_source: "country_is",
						window_start: fixtureCatalog.timestamp.t20260308T000000(),
						window_end: fixtureCatalog.timestamp.t20260308T000200(),
						warnings: [],
						unique_ip_series: [
							{
								minute: fixtureCatalog.timestamp.t20260308T000000(),
								count: 1,
							},
						],
						timeline: [],
						ips: [],
					},
					{
						node: {
							node_id: fixtureCatalog.nodeId.fixture263(),
							node_name: fixtureCatalog.nodeName.fixture135(),
							api_base_url: fixtureCatalog.service.fixture264(),
							access_host: fixtureCatalog.host.fixture265(),
							quota_limit_bytes: fixtureCatalog.quota.usedBytes(),
							quota_reset: fixtureCatalog.quota.resetNode(),
						},
						geo_source: "country_is",
						window_start: fixtureCatalog.timestamp.t20260308T000000(),
						window_end: fixtureCatalog.timestamp.t20260308T000200(),
						warnings: [],
						unique_ip_series: [
							{
								minute: fixtureCatalog.timestamp.t20260308T000000(),
								count: 1,
							},
						],
						timeline: [],
						ips: [],
					},
				],
			},
		});
		renderPage();

		fireEvent.click(await screenByRole("button", "Usage details"));

		await waitFor(() => {
			expect(
				screen.getByRole("tab", {
					name: `${fixtureCatalog.nodeName.fixture135()} · ${fixtureCatalog.host.fixture262()}`,
				}),
			).toBeInTheDocument();
		});
		expect(
			screen.getByRole("tab", {
				name: `${fixtureCatalog.nodeName.fixture135()} · ${fixtureCatalog.host.fixture265()}`,
			}),
		).toBeInTheDocument();
	});
	it("shows unreachable-only empty state when all usage nodes fail", async () => {
		setupMocks({
			ipUsage: {
				user: {
					user_id: fixtureCatalog.identifier.userPrimary(),
					display_name: "Ivan",
				},
				window: "24h",
				partial: true,
				unreachable_nodes: [fixtureCatalog.nodeId.fixture258()],
				warnings: [],
				groups: [],
			},
		});
		renderPage();

		fireEvent.click(await screenByRole("button", "Usage details"));
		await waitFor(() => {
			expect(
				screen.getByText("Usage details are partial."),
			).toBeInTheDocument();
		});
		expect(
			screen.getByText(
				`Unreachable nodes: ${fixtureCatalog.nodeId.fixture258()}`,
			),
		).toBeInTheDocument();
		expect(screen.getByText("Usage details unavailable")).toBeInTheDocument();
		expect(
			screen.getByText(
				"All nodes for this user's inbound IP usage are currently unreachable.",
			),
		).toBeInTheDocument();
		expect(
			screen.queryByText(
				"This user has no active node memberships to aggregate inbound IP usage from.",
			),
		).not.toBeInTheDocument();
	});
	it("shows token-required state when admin token is missing", async () => {
		mockReadAdminToken.mockReturnValue("");
		setupMocks();
		renderPage();

		expect(await screenByText("Admin token required")).toBeTruthy();
		expect(fetchAdminUser).not.toHaveBeenCalled();
	});
});
async function screenByRole(role: string, name: string): Promise<HTMLElement> {
	const { findByRole } = await import("@testing-library/react");
	const moduleTabNames = new Set([
		"User",
		"Access",
		"Quota status",
		"Devices",
		"Traffic",
		"Usage details",
	]);
	const resolvedRole =
		role === "button" && moduleTabNames.has(name) ? "tab" : role;
	return findByRole(document.body, resolvedRole as never, { name });
}
async function screenByLabel(label: string): Promise<HTMLElement> {
	const { findByLabelText } = await import("@testing-library/react");
	return findByLabelText(document.body, label);
}
async function screenByText(text: string): Promise<HTMLElement> {
	const { findByText } = await import("@testing-library/react");
	return findByText(document.body, text);
}
async function queryByLabel(label: string): Promise<HTMLElement | null> {
	const { queryByLabelText } = await import("@testing-library/react");
	return queryByLabelText(document.body, label);
}
async function queryByText(text: string): Promise<HTMLElement | null> {
	const { queryByText } = await import("@testing-library/react");
	return queryByText(document.body, text);
}
