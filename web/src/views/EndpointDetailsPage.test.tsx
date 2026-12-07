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
import { AppRuntimeProvider } from "../offline/appRuntime";

import { fetchAdminEndpointProbeHistory } from "../api/adminEndpointProbes";
import { fetchAdminEndpoint, patchAdminEndpoint } from "../api/adminEndpoints";
import { fetchAdminNodes } from "../api/adminNodes";
import { resolveApiCompatibility } from "../api/apiCompatibility";
import { API_CAPABILITIES } from "../api/releaseInventories";
import { ApiCompatibilityProvider } from "../api/useApiCompatibility";
import { ToastProvider } from "../components/Toast";
import { UiPrefsProvider } from "../components/UiPrefs";
import { createQueryClient } from "../queryClient";
import { EndpointDetailsPage } from "./EndpointDetailsPage";

const { mockNavigate, mockReadAdminToken, mockUseSearch } = vi.hoisted(() => ({
	mockNavigate: vi.fn(),
	mockReadAdminToken: vi.fn(() => "admintoken"),
	mockUseSearch: vi.fn(() => ({}) as Record<string, string>),
}));

vi.mock("@tanstack/react-router", async (importOriginal) => {
	const actual =
		await importOriginal<typeof import("@tanstack/react-router")>();
	return {
		...actual,
		Link: ({
			children,
			to,
			...rest
		}: {
			children: React.ReactNode;
			to?: string;
		}) => (
			<a href={to ?? "#"} {...rest}>
				{children}
			</a>
		),
		useNavigate: () => mockNavigate,
		useParams: () => ({ endpointId: fixtureCatalog.endpointId.fixture172() }),
		useSearch: () => mockUseSearch(),
	};
});

vi.mock("../api/adminEndpoints", async (importOriginal) => {
	const actual = await importOriginal<typeof import("../api/adminEndpoints")>();
	return {
		...actual,
		fetchAdminEndpoint: vi.fn(),
		patchAdminEndpoint: vi.fn(),
	};
});
vi.mock("../api/adminNodes");
vi.mock("../api/adminEndpointProbes", async (importOriginal) => {
	const actual =
		await importOriginal<typeof import("../api/adminEndpointProbes")>();
	return {
		...actual,
		fetchAdminEndpointProbeHistory: vi.fn(),
		runAdminEndpointCanaryProbe: vi.fn(),
		runAdminEndpointProbeRun: vi.fn(),
	};
});

vi.mock("../components/auth", async (importOriginal) => {
	const actual = await importOriginal<typeof import("../components/auth")>();
	return {
		...actual,
		readAdminToken: mockReadAdminToken,
	};
});

function renderPage({
	smuxSupported = true,
	xhttpSupported = true,
}: { smuxSupported?: boolean; xhttpSupported?: boolean } = {}) {
	const queryClient = createQueryClient();
	const compatibility = resolveApiCompatibility({
		capabilities: [
			...API_CAPABILITIES.filter(
				(capability) => capability !== "admin.endpoint-vless-xhttp",
			),
			...(xhttpSupported
				? [
						"admin.endpoint-vless-xhttp",
						"admin.endpoint-vless-xmux-settings-v1",
					]
				: []),
			...(smuxSupported ? ["admin.endpoint-mihomo-smux"] : []),
		],
	});
	return render(
		<QueryClientProvider client={queryClient}>
			<ApiCompatibilityProvider value={compatibility}>
				<UiPrefsProvider>
					<AppRuntimeProvider>
						<ToastProvider>
							<EndpointDetailsPage />
						</ToastProvider>
					</AppRuntimeProvider>
				</UiPrefsProvider>
			</ApiCompatibilityProvider>
		</QueryClientProvider>,
	);
}

function setupMocks() {
	vi.mocked(fetchAdminNodes).mockResolvedValue({
		items: [
			{
				node_id: fixtureCatalog.nodeId.fixture32(),
				node_name: fixtureCatalog.nodeName.fixture33(),
				access_host: fixtureCatalog.host.fixture119(),
				api_base_url: fixtureCatalog.service.fixture34(),
				quota_limit_bytes: fixtureCatalog.quota.usedBytes(),
				quota_reset: fixtureCatalog.quota.resetNode(),
			},
		],
	});
	vi.mocked(fetchAdminEndpoint).mockResolvedValue({
		endpoint_id: fixtureCatalog.endpointId.fixture172(),
		node_id: fixtureCatalog.nodeId.fixture32(),
		tag: fixtureCatalog.endpointTag.fixture121(),
		kind: fixtureCatalog.endpoint.vlessKind(),
		port: fixtureCatalog.endpoint.port53844(),
		meta: {
			reality: {
				dest: fixtureCatalog.address.loopback39043(),
				server_names: fixtureCatalog.hostList.edge5(),
				server_names_source: "manual",
				fingerprint: "chrome",
			},
			managed_default: true,
			canary_upstream: fixtureCatalog.canaryUpstream.httpLoopback(),
			accepted_authorities: fixtureCatalog.hostList.edge12(),
		},
	});
}

describe("EndpointDetailsPage", () => {
	beforeEach(() => {
		mockNavigate.mockReset();
		mockReadAdminToken.mockReset();
		mockReadAdminToken.mockReturnValue("admintoken");
		mockUseSearch.mockReset();
		mockUseSearch.mockReturnValue({ tab: "settings" });
		vi.clearAllMocks();
		setupMocks();
	});

	afterEach(() => {
		// The offline probe test flips the shared TanStack online manager.
		window.dispatchEvent(new Event("online"));
		cleanup();
	});

	it("renders Details by default with basic info and probe history", async () => {
		mockUseSearch.mockReturnValue({});
		vi.mocked(fetchAdminEndpointProbeHistory).mockResolvedValue({
			endpoint_id: fixtureCatalog.endpointId.fixture172(),
			participating_nodes: 0,
			expected_nodes: 0,
			slots: [],
		});
		renderPage();

		expect(await screen.findByText("Overview")).toBeInTheDocument();
		expect(await screen.findByText("Last 24 hours")).toBeInTheDocument();
		expect(screen.queryByText("Update endpoint")).toBeNull();
		await waitFor(() =>
			expect(vi.mocked(fetchAdminEndpointProbeHistory)).toHaveBeenCalledWith(
				"admintoken",
				fixtureCatalog.endpointId.fixture172(),
				24,
				expect.any(AbortSignal),
			),
		);
	});

	it("lists Details before Settings and writes a tab change into the URL", async () => {
		mockUseSearch.mockReturnValue({});
		vi.mocked(fetchAdminEndpointProbeHistory).mockResolvedValue({
			endpoint_id: fixtureCatalog.endpointId.fixture172(),
			participating_nodes: 0,
			expected_nodes: 0,
			slots: [],
		});
		renderPage();
		await screen.findByText("Last 24 hours");

		expect(screen.getAllByRole("tab").map((tab) => tab.textContent)).toEqual([
			"Details",
			"Settings",
		]);

		fireEvent.click(screen.getByRole("tab", { name: "Settings" }));

		expect(await screen.findByText("Update endpoint")).toBeInTheDocument();
		const navigation = mockNavigate.mock.calls.at(-1)?.[0] as {
			search?: (current: Record<string, unknown>) => Record<string, unknown>;
		};
		expect(mockNavigate).toHaveBeenCalledWith(
			expect.objectContaining({ ignoreBlocker: true }),
		);
		expect(navigation.search?.({})).toEqual({ tab: "settings" });
	});

	it("restores the Details tab from the URL with probe history", async () => {
		mockUseSearch.mockReturnValue({ tab: "details" });
		vi.mocked(fetchAdminEndpointProbeHistory).mockResolvedValue({
			endpoint_id: fixtureCatalog.endpointId.fixture172(),
			participating_nodes: 0,
			expected_nodes: 0,
			slots: [],
		});
		renderPage();

		expect(await screen.findByText("Overview")).toBeInTheDocument();
		expect(await screen.findByText("Last 24 hours")).toBeInTheDocument();
		await waitFor(() =>
			expect(vi.mocked(fetchAdminEndpointProbeHistory)).toHaveBeenCalled(),
		);
	});

	it("restores the Settings tab without loading probe history", async () => {
		mockUseSearch.mockReturnValue({ tab: "settings" });
		renderPage();

		expect(await screen.findByText("Update endpoint")).toBeInTheDocument();
		expect(screen.queryByText("Overview")).toBeNull();
		expect(vi.mocked(fetchAdminEndpointProbeHistory)).not.toHaveBeenCalled();
	});

	it("refreshes only the active tab's data", async () => {
		mockUseSearch.mockReturnValue({ tab: "settings" });
		renderPage();

		expect(await screen.findByText("Update endpoint")).toBeInTheDocument();
		const endpointFetches = vi.mocked(fetchAdminEndpoint).mock.calls.length;

		fireEvent.click(screen.getByRole("button", { name: "Refresh" }));

		await waitFor(() =>
			expect(vi.mocked(fetchAdminEndpoint).mock.calls.length).toBeGreaterThan(
				endpointFetches,
			),
		);
		expect(vi.mocked(fetchAdminEndpointProbeHistory)).not.toHaveBeenCalled();
	});

	it("refreshes probe history from the Details tab", async () => {
		mockUseSearch.mockReturnValue({ tab: "details" });
		vi.mocked(fetchAdminEndpointProbeHistory).mockResolvedValue({
			endpoint_id: fixtureCatalog.endpointId.fixture172(),
			participating_nodes: 0,
			expected_nodes: 0,
			slots: [],
		});
		renderPage();

		expect(await screen.findByText("Last 24 hours")).toBeInTheDocument();
		await waitFor(() =>
			expect(vi.mocked(fetchAdminEndpointProbeHistory)).toHaveBeenCalledTimes(
				1,
			),
		);

		fireEvent.click(await screen.findByRole("button", { name: "Refresh" }));

		await waitFor(() =>
			expect(vi.mocked(fetchAdminEndpointProbeHistory)).toHaveBeenCalledTimes(
				2,
			),
		);
	});

	it("shows probe evidence as unavailable while offline", async () => {
		mockUseSearch.mockReturnValue({ tab: "details" });
		vi.mocked(fetchAdminEndpointProbeHistory).mockReturnValue(
			new Promise(() => {}),
		);
		renderPage();

		expect(await screen.findByText("Overview")).toBeInTheDocument();
		window.dispatchEvent(new Event("offline"));

		expect(
			await screen.findByText("Probe history is unavailable offline"),
		).toBeInTheDocument();
		expect(
			screen.queryByText("Select an hour slot to view results"),
		).toBeNull();
	});

	it("falls back to the Details tab for an unknown tab value", async () => {
		mockUseSearch.mockReturnValue({ tab: "bogus" });
		vi.mocked(fetchAdminEndpointProbeHistory).mockResolvedValue({
			endpoint_id: fixtureCatalog.endpointId.fixture172(),
			participating_nodes: 0,
			expected_nodes: 0,
			slots: [],
		});
		renderPage();

		expect(await screen.findByText("Last 24 hours")).toBeInTheDocument();
		expect(screen.queryByText("Update endpoint")).toBeNull();
	});

	it("restores managed suggestions and keeps the managed patch payload stable", async () => {
		vi.mocked(patchAdminEndpoint).mockResolvedValue({
			endpoint_id: fixtureCatalog.endpointId.fixture172(),
			node_id: fixtureCatalog.nodeId.fixture32(),
			tag: fixtureCatalog.endpointTag.fixture121(),
			kind: fixtureCatalog.endpoint.vlessKind(),
			port: fixtureCatalog.endpoint.port53844(),
			meta: {
				reality: {
					dest: fixtureCatalog.address.loopback39043(),
					server_names: fixtureCatalog.hostList.edge5(),
					server_names_source: "manual",
					fingerprint: "chrome",
				},
				managed_default: true,
				canary_upstream: fixtureCatalog.canaryUpstream.httpsListener(),
				accepted_authorities: fixtureCatalog.hostList.edge13(),
			},
		});

		renderPage();

		fireEvent.click(
			await screen.findByRole("button", {
				name: "Show XP HTTPS listener suggestions",
			}),
		);
		fireEvent.click(
			await within(
				await screen.findByTestId("autocomplete-suggestions"),
			).findByText("https://127.0.0.1:39043"),
		);
		expect(await screen.findByLabelText("canary upstream url")).toHaveValue(
			"https://127.0.0.1:39043",
		);

		fireEvent.click(
			await screen.findByRole("button", {
				name: "Show access host suggestions",
			}),
		);
		fireEvent.click(
			await within(
				await screen.findByTestId("tag-input-suggestions"),
			).findByText(fixtureCatalog.authority.host119Port53844()[0]),
		);
		expect(
			await screen.findByTitle(fixtureCatalog.authority.host119Port53844()[0]),
		).toBeInTheDocument();

		fireEvent.click(
			await screen.findByRole("button", { name: "Save changes" }),
		);

		await waitFor(() => {
			expect(patchAdminEndpoint).toHaveBeenCalledWith(
				"admintoken",
				fixtureCatalog.endpointId.fixture172(),
				{
					port: fixtureCatalog.endpoint.port53844(),
					canary_upstream: fixtureCatalog.canaryUpstream.httpsListener(),
					accepted_authorities:
						fixtureCatalog.authority.existingAndHost119Port53844(),
				},
			);
		});
	});

	it("saves an XMUX policy and retains values across strategy switches", async () => {
		vi.mocked(fetchAdminEndpoint).mockResolvedValue({
			endpoint_id: fixtureCatalog.endpointId.fixture172(),
			node_id: fixtureCatalog.nodeId.fixture32(),
			tag: fixtureCatalog.endpointTag.fixture121(),
			kind: fixtureCatalog.endpoint.vlessKind(),
			port: fixtureCatalog.endpoint.port53844(),
			meta: {
				reality: {
					dest: fixtureCatalog.address.loopback39043(),
					server_names: fixtureCatalog.hostList.edge5(),
					server_names_source: "manual",
					fingerprint: "chrome",
				},
				transport: "xhttp",
				managed_default: false,
			},
		});
		renderPage();
		fireEvent.click(await screen.findByText("Advanced: VLESS transport"));
		fireEvent.change(screen.getByLabelText("Maximum connections"), {
			target: { value: "3-5" },
		});
		fireEvent.click(
			screen.getByRole("radio", { name: "Per-connection concurrency" }),
		);
		expect(screen.getByLabelText("Maximum concurrency")).toHaveValue("16-32");
		fireEvent.keyDown(
			screen.getByRole("slider", {
				name: "Maximum concurrency adjustment minimum",
			}),
			{ key: "ArrowRight" },
		);
		expect(screen.getByLabelText("Maximum concurrency")).toHaveValue("17-32");
		fireEvent.change(screen.getByLabelText("Maximum concurrency"), {
			target: { value: "16-32" },
		});
		fireEvent.click(
			screen.getByRole("radio", { name: "Limit total connections" }),
		);
		expect(screen.getByLabelText("Maximum connections")).toHaveValue("3-5");
		fireEvent.click(
			screen.getByRole("radio", { name: "Per-connection concurrency" }),
		);
		fireEvent.change(screen.getByLabelText("Maximum reuse times"), {
			target: { value: "5-10" },
		});
		fireEvent.click(screen.getByRole("button", { name: "Save changes" }));
		await waitFor(() =>
			expect(patchAdminEndpoint).toHaveBeenCalledWith(
				"admintoken",
				fixtureCatalog.endpointId.fixture172(),
				expect.objectContaining({
					mihomo_xmux: {
						max_connections: "0",
						max_concurrency: "16-32",
						c_max_reuse_times: "5-10",
						h_max_reusable_secs: "0",
						h_keep_alive_period: -1,
					},
				}),
			),
		);
	});

	it("clears a custom XMUX policy when the defaults are restored", async () => {
		vi.mocked(fetchAdminEndpoint).mockResolvedValue({
			endpoint_id: fixtureCatalog.endpointId.fixture172(),
			node_id: fixtureCatalog.nodeId.fixture32(),
			tag: fixtureCatalog.endpointTag.fixture121(),
			kind: fixtureCatalog.endpoint.vlessKind(),
			port: fixtureCatalog.endpoint.port53844(),
			meta: {
				reality: fixtureCatalog.endpoint.reality(),
				transport: "xhttp",
				managed_default: false,
				mihomo_xmux: {
					max_connections: "3",
					max_concurrency: "0",
					c_max_reuse_times: "0",
					h_max_reusable_secs: "0",
					h_keep_alive_period: -1,
				},
			},
		});
		renderPage();
		fireEvent.click(await screen.findByText("Advanced: VLESS transport"));
		fireEvent.change(screen.getByLabelText("Maximum connections"), {
			target: { value: "1" },
		});
		fireEvent.click(screen.getByRole("button", { name: "Save changes" }));
		await waitFor(() =>
			expect(patchAdminEndpoint).toHaveBeenCalledWith(
				"admintoken",
				fixtureCatalog.endpointId.fixture172(),
				expect.objectContaining({ mihomo_xmux: null }),
			),
		);
	});

	it("falls back missing legacy transport metadata and patches an XHTTP switch", async () => {
		vi.mocked(fetchAdminEndpoint).mockResolvedValue({
			endpoint_id: fixtureCatalog.endpointId.fixture172(),
			node_id: fixtureCatalog.nodeId.fixture32(),
			tag: fixtureCatalog.endpointTag.fixture121(),
			kind: fixtureCatalog.endpoint.vlessKind(),
			port: fixtureCatalog.endpoint.port53844(),
			meta: {
				reality: {
					dest: fixtureCatalog.address.loopback39043(),
					server_names: fixtureCatalog.hostList.edge5(),
					server_names_source: "manual",
					fingerprint: "chrome",
				},
				managed_default: false,
			},
		});
		vi.mocked(patchAdminEndpoint).mockResolvedValue({
			endpoint_id: fixtureCatalog.endpointId.fixture172(),
			node_id: fixtureCatalog.nodeId.fixture32(),
			tag: fixtureCatalog.endpointTag.fixture121(),
			kind: fixtureCatalog.endpoint.vlessKind(),
			port: fixtureCatalog.endpoint.port53844(),
			meta: { transport: "xhttp" },
		});

		renderPage();
		fireEvent.click(await screen.findByText("Advanced: VLESS transport"));
		expect(
			await screen.findByRole("radio", { name: "Vision TCP" }),
		).toBeChecked();
		fireEvent.click(await screen.findByRole("radio", { name: "XHTTP / XMUX" }));
		expect(
			await screen.findByRole("button", { name: "Transport change impact" }),
		).toBeInTheDocument();
		fireEvent.click(
			await screen.findByRole("button", { name: "Save changes" }),
		);

		await waitFor(() => {
			expect(patchAdminEndpoint).toHaveBeenCalledWith(
				"admintoken",
				fixtureCatalog.endpointId.fixture172(),
				{
					port: fixtureCatalog.endpoint.port53844(),
					transport: "xhttp",
				},
			);
		});
	});

	it("switches XHTTP back to Vision TCP and keeps the choice after an API error", async () => {
		vi.mocked(fetchAdminEndpoint).mockResolvedValue({
			endpoint_id: fixtureCatalog.endpointId.fixture172(),
			node_id: fixtureCatalog.nodeId.fixture32(),
			tag: fixtureCatalog.endpointTag.fixture121(),
			kind: fixtureCatalog.endpoint.vlessKind(),
			port: fixtureCatalog.endpoint.port53844(),
			meta: {
				reality: {
					dest: fixtureCatalog.address.loopback39043(),
					server_names: fixtureCatalog.hostList.edge5(),
					server_names_source: "manual",
					fingerprint: "chrome",
				},
				managed_default: false,
				transport: "xhttp",
			},
		});
		vi.mocked(patchAdminEndpoint).mockRejectedValue(
			new Error("409 inbound rebuild rejected"),
		);

		renderPage();
		fireEvent.click(await screen.findByText("Advanced: VLESS transport"));
		expect(
			await screen.findByRole("radio", { name: "XHTTP / XMUX" }),
		).toBeChecked();
		fireEvent.click(await screen.findByRole("radio", { name: "Vision TCP" }));
		fireEvent.click(
			await screen.findByRole("button", { name: "Save changes" }),
		);

		await waitFor(() => {
			expect(patchAdminEndpoint).toHaveBeenCalledWith(
				"admintoken",
				fixtureCatalog.endpointId.fixture172(),
				{
					port: fixtureCatalog.endpoint.port53844(),
					transport: "vision_tcp",
				},
			);
		});
		expect(
			await screen.findByText("409 inbound rebuild rejected"),
		).toBeVisible();
		expect(
			await screen.findByRole("radio", { name: "Vision TCP" }),
		).toBeChecked();
	});

	it("hides VLESS transport controls when the API capability is unavailable", async () => {
		renderPage({ xhttpSupported: false });

		expect(await screen.findByLabelText("port")).toBeInTheDocument();
		expect(
			screen.queryByText("Advanced: VLESS transport"),
		).not.toBeInTheDocument();
		fireEvent.click(
			await screen.findByRole("button", { name: "Save changes" }),
		);

		await waitFor(() => {
			expect(patchAdminEndpoint).toHaveBeenCalledWith(
				"admintoken",
				fixtureCatalog.endpointId.fixture172(),
				{
					port: fixtureCatalog.endpoint.port53844(),
					accepted_authorities:
						fixtureCatalog.authority.existingAuthoritiesPort443(),
				},
			);
		});
	});

	it("does not render or submit SMux settings for VLESS endpoints", async () => {
		vi.mocked(patchAdminEndpoint).mockResolvedValue({
			endpoint_id: fixtureCatalog.endpointId.fixture172(),
			node_id: fixtureCatalog.nodeId.fixture32(),
			tag: fixtureCatalog.endpointTag.fixture121(),
			kind: fixtureCatalog.endpoint.vlessKind(),
			port: fixtureCatalog.endpoint.port53844(),
			meta: {},
		});

		renderPage();
		expect(await screen.findByLabelText("port")).toBeInTheDocument();
		expect(screen.queryByLabelText("启用 SMux")).toBeNull();
		fireEvent.click(
			await screen.findByRole("button", { name: "Save changes" }),
		);

		await waitFor(() => {
			expect(patchAdminEndpoint).toHaveBeenCalledWith(
				"admintoken",
				fixtureCatalog.endpointId.fixture172(),
				{
					port: fixtureCatalog.endpoint.port53844(),
					accepted_authorities:
						fixtureCatalog.authority.existingAuthoritiesPort443(),
				},
			);
		});
	});

	it("does not render or submit SMux settings to a legacy endpoint API", async () => {
		vi.mocked(fetchAdminEndpoint).mockResolvedValue({
			endpoint_id: fixtureCatalog.endpointId.fixture172(),
			node_id: fixtureCatalog.nodeId.fixture32(),
			tag: fixtureCatalog.endpointTag.fixture121(),
			kind: fixtureCatalog.endpoint.ssKind(),
			port: fixtureCatalog.endpoint.port53844(),
			meta: {},
		});
		vi.mocked(patchAdminEndpoint).mockResolvedValue({
			endpoint_id: fixtureCatalog.endpointId.fixture172(),
			node_id: fixtureCatalog.nodeId.fixture32(),
			tag: fixtureCatalog.endpointTag.fixture121(),
			kind: fixtureCatalog.endpoint.ssKind(),
			port: fixtureCatalog.endpoint.port53844(),
			meta: {},
		});

		renderPage({ smuxSupported: false });

		expect(
			await screen.findByText(
				"This server does not support per-endpoint Mihomo SMux settings.",
			),
		).toBeInTheDocument();
		expect(screen.queryByLabelText("启用 SMux")).toBeNull();
		fireEvent.click(
			await screen.findByRole("button", { name: "Save changes" }),
		);

		await waitFor(() => {
			expect(patchAdminEndpoint).toHaveBeenCalledWith(
				"admintoken",
				fixtureCatalog.endpointId.fixture172(),
				{ port: fixtureCatalog.endpoint.port53844() },
			);
		});
	});

	it(
		[
			"keeps the XP HTTPS listener suggestion available",
			"when the managed endpoint has no canary history",
		].join(" "),
		{ timeout: 20_000 },
		async () => {
			vi.mocked(fetchAdminNodes).mockResolvedValue({
				items: [
					{
						node_id: fixtureCatalog.nodeId.fixture124(),
						node_name: fixtureCatalog.nodeName.fixture125(),
						access_host: fixtureCatalog.host.fixture126(),
						api_base_url: fixtureCatalog.service.fixture127(),
						quota_limit_bytes: fixtureCatalog.quota.usedBytes(),
						quota_reset: fixtureCatalog.quota.resetNode(),
					},
				],
			});
			vi.mocked(fetchAdminEndpoint).mockResolvedValue({
				endpoint_id: fixtureCatalog.endpointId.fixture172(),
				node_id: fixtureCatalog.nodeId.fixture124(),
				tag: fixtureCatalog.endpointTag.fixture129(),
				kind: fixtureCatalog.endpoint.vlessKind(),
				port: fixtureCatalog.endpoint.port53844(),
				meta: {
					reality: {
						dest: fixtureCatalog.address.loopback39043(),
						server_names: fixtureCatalog.hostList.edge7(),
						server_names_source: "manual",
						fingerprint: "chrome",
					},
					managed_default: true,
				},
			});
			vi.mocked(patchAdminEndpoint).mockResolvedValue({
				endpoint_id: fixtureCatalog.endpointId.fixture172(),
				node_id: fixtureCatalog.nodeId.fixture124(),
				tag: fixtureCatalog.endpointTag.fixture129(),
				kind: fixtureCatalog.endpoint.vlessKind(),
				port: fixtureCatalog.endpoint.port53844(),
				meta: {
					reality: {
						dest: fixtureCatalog.address.loopback39043(),
						server_names: fixtureCatalog.hostList.edge7(),
						server_names_source: "manual",
						fingerprint: "chrome",
					},
					managed_default: true,
					canary_upstream: fixtureCatalog.canaryUpstream.httpsListener(),
					accepted_authorities: fixtureCatalog.hostList.edge15(),
				},
			});

			renderPage();

			fireEvent.click(
				await screen.findByRole("button", {
					name: "Show XP HTTPS listener suggestions",
				}),
			);
			fireEvent.click(
				await within(
					await screen.findByTestId("autocomplete-suggestions"),
				).findByText("https://127.0.0.1:39043"),
			);
			expect(await screen.findByLabelText("canary upstream url")).toHaveValue(
				"https://127.0.0.1:39043",
			);

			fireEvent.click(
				await screen.findByRole("button", {
					name: "Show access host suggestions",
				}),
			);
			fireEvent.click(
				await within(
					await screen.findByTestId("tag-input-suggestions"),
				).findByText(fixtureCatalog.authority.host126Port53844()[0]),
			);
			expect(
				await screen.findByTitle(
					fixtureCatalog.authority.host126Port53844()[0],
				),
			).toBeInTheDocument();

			fireEvent.click(
				await screen.findByRole("button", { name: "Save changes" }),
			);

			await waitFor(() => {
				expect(patchAdminEndpoint).toHaveBeenCalledWith(
					"admintoken",
					fixtureCatalog.endpointId.fixture172(),
					{
						port: fixtureCatalog.endpoint.port53844(),
						canary_upstream: fixtureCatalog.canaryUpstream.httpsListener(),
						accepted_authorities: fixtureCatalog.authority.host126Port53844(),
					},
				);
			});
		},
	);

	it([
		"keeps the XP HTTPS listener suggestion",
		"when endpoint node access-host data is invalid",
	].join(" "), async () => {
		vi.mocked(fetchAdminNodes).mockResolvedValue({
			items: [
				{
					node_id: fixtureCatalog.nodeId.fixture32(),
					node_name: fixtureCatalog.nodeName.fixture33(),
					access_host: fixtureCatalog.string.none(),
					api_base_url: fixtureCatalog.service.fixture123(),
					quota_limit_bytes: fixtureCatalog.quota.usedBytes(),
					quota_reset: fixtureCatalog.quota.resetNode(),
				},
			],
		});

		renderPage();

		await screen.findByLabelText("canary upstream url");
		expect(
			screen.getByRole("button", {
				name: "Show XP HTTPS listener suggestions",
			}),
		).toBeInTheDocument();
		expect(
			screen.queryByRole("button", {
				name: "Show access host suggestions",
			}),
		).toBeNull();
	});
});
