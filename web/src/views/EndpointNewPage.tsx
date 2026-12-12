import { zodResolver } from "@hookform/resolvers/zod";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { Link, useNavigate } from "@tanstack/react-router";
import { useEffect, useState } from "react";
import { useForm } from "react-hook-form";
import { z } from "zod";
import { fetchAdminConfig } from "../api/adminConfig";
import {
	type AdminEndpointsResponse,
	DEFAULT_MIHOMO_SMUX_CONFIG,
	type VlessRealityTransport,
	createAdminEndpoint,
	fetchAdminEndpoints,
} from "../api/adminEndpoints";
import { fetchAdminNodes } from "../api/adminNodes";
import { isBackendApiError } from "../api/backendError";
import { useApiCapability } from "../api/useApiCompatibility";
import { AdvancedSettings } from "../components/AdvancedSettings";
import { AutocompleteInput } from "../components/AutocompleteInput";
import { Button } from "../components/Button";
import { EndpointVlessTransportSettings } from "../components/EndpointVlessTransportSettings";
import {
	DEFAULT_HYSTERIA2_FORM_VALUES,
	Hysteria2FormFields,
	type Hysteria2FormValues,
	hysteria2PayloadFromForm,
} from "../components/Hysteria2FormFields";
import { InlineHelpTooltip } from "../components/InlineHelpTooltip";
import { PageHeader } from "../components/PageHeader";
import { CapabilityUnavailableState, PageState } from "../components/PageState";
import { TagInput } from "../components/TagInput";
import { useToast } from "../components/Toast";
import { readAdminToken } from "../components/auth";
import {
	Card,
	CardContent,
	CardHeader,
	CardTitle,
} from "../components/ui/card";
import { Checkbox } from "../components/ui/checkbox";
import {
	Form,
	FormControl,
	FormField,
	FormItem,
	FormLabel,
	FormMessage,
} from "../components/ui/form";
import { Input } from "../components/ui/input";
import {
	Select,
	SelectContent,
	SelectItem,
	SelectTrigger,
	SelectValue,
} from "../components/ui/select";
import { validateAcceptedAuthority } from "../utils/acceptedAuthority";
import {
	MANAGED_VLESS_ACCEPTED_HOST_HELPER_TEXT,
	MANAGED_VLESS_MODE_HELPER_TEXT,
	acceptedAuthoritySuggestionsFromAccessHost,
	canaryUpstreamSuggestionsFromAuthorities,
	canaryUpstreamSuggestionsFromManagedEndpointDests,
	mergeManagedVlessAutocompleteSuggestions,
	normalizeAcceptedAuthorities,
} from "../utils/managedVlessForm";
import { DEFAULT_XMUX_DRAFT, xmuxFromDraft } from "../utils/mihomoXmux";
import { resourceListCache } from "./adminEndpointsCache";

const kindOptions = [
	{
		value: "vless_reality_vision_tcp" as const,
		label: "VLESS Reality",
	},
	{
		value: "ss2022_2022_blake3_aes_128_gcm" as const,
		label: "SS2022 BLAKE3 AES-128-GCM",
	},
	{
		value: "hysteria2" as const,
		label: "Hysteria2 (QUIC)",
	},
];

const FORM_ROW_CLASS =
	"grid gap-2 md:grid-cols-[13rem_minmax(0,1fr)] md:items-center md:gap-x-3";

function formatErrorMessage(error: unknown): string {
	if (isBackendApiError(error)) {
		const code = error.code ? ` ${error.code}` : "";
		return `${error.status}${code}: ${error.message}`;
	}
	if (error instanceof Error) return error.message;
	return String(error);
}

const endpointSchema = z.object({
	kind: z.enum([
		"vless_reality_vision_tcp",
		"ss2022_2022_blake3_aes_128_gcm",
		"hysteria2",
	]),
	nodeId: z.string().min(1, "Node is required."),
	port: z.coerce.number().int().positive("Please enter a valid port."),
	canaryUpstreamUrl: z.string(),
	canaryUpstreamMode: z.enum(["auto", "http1", "h2c"]),
	acceptedAuthorities: z.array(z.string()),
	transport: z.enum(["vision_tcp", "xhttp"]),
	mihomoSmuxEnabled: z.boolean(),
	mihomoSmuxMaxConnections: z.coerce
		.number()
		.int()
		.min(1, "Enter a value from 1 to 16.")
		.max(16, "Enter a value from 1 to 16."),
	mihomoSmuxMinStreams: z.coerce
		.number()
		.int()
		.min(1, "Enter a value from 1 to 64.")
		.max(64, "Enter a value from 1 to 64."),
	mihomoSmuxOnlyTcp: z.boolean(),
});

type EndpointFormValues = z.infer<typeof endpointSchema>;
type EndpointFormInput = z.input<typeof endpointSchema>;

export function EndpointNewPage() {
	const navigate = useNavigate();
	const queryClient = useQueryClient();
	const { pushToast } = useToast();
	const adminToken = readAdminToken();
	const endpointsCapability = useApiCapability("admin.endpoints");
	const nodesCapability = useApiCapability("admin.nodes");
	const configCapability = useApiCapability("admin.config");
	const mihomoSmuxCapability = useApiCapability("admin.endpoint-mihomo-smux");
	const vlessXhttpCapability = useApiCapability("admin.endpoint-vless-xhttp");
	const xmuxCapability = useApiCapability(
		"admin.endpoint-vless-xmux-settings-v1",
	);
	const [xmux, setXmux] = useState(DEFAULT_XMUX_DRAFT);
	const hysteria2Capability = useApiCapability("admin.endpoint-hysteria2");
	const [hysteria2, setHysteria2] = useState<Hysteria2FormValues>(
		DEFAULT_HYSTERIA2_FORM_VALUES,
	);

	const nodesQuery = useQuery({
		queryKey: ["adminNodes", adminToken],
		enabled: adminToken.length > 0 && nodesCapability.available,
		queryFn: ({ signal }) => fetchAdminNodes(adminToken, signal),
	});
	const endpointsQuery = useQuery({
		queryKey: ["adminEndpoints", adminToken],
		enabled: adminToken.length > 0 && endpointsCapability.available,
		queryFn: ({ signal }) => fetchAdminEndpoints(adminToken, signal),
	});
	const adminConfigQuery = useQuery({
		queryKey: ["adminConfig", adminToken],
		enabled: adminToken.length > 0 && configCapability.available,
		queryFn: ({ signal }) => fetchAdminConfig(adminToken, signal),
	});
	const form = useForm<EndpointFormInput, unknown, EndpointFormValues>({
		resolver: zodResolver(endpointSchema),
		defaultValues: {
			kind: "vless_reality_vision_tcp",
			nodeId: "",
			port: 443,
			canaryUpstreamUrl: "",
			canaryUpstreamMode: "auto",
			acceptedAuthorities: [],
			transport: "xhttp",
			mihomoSmuxEnabled: DEFAULT_MIHOMO_SMUX_CONFIG.enabled,
			mihomoSmuxMaxConnections: DEFAULT_MIHOMO_SMUX_CONFIG.max_connections,
			mihomoSmuxMinStreams: DEFAULT_MIHOMO_SMUX_CONFIG.min_streams,
			mihomoSmuxOnlyTcp: DEFAULT_MIHOMO_SMUX_CONFIG.only_tcp,
		},
	});

	const kind = form.watch("kind");
	const nodeId = form.watch("nodeId");
	const port = form.watch("port") as number | string | undefined;
	const transport = form.watch("transport") as VlessRealityTransport;
	const mihomoSmuxEnabled = form.watch("mihomoSmuxEnabled");
	const resetMihomoSmuxFields = () => {
		form.resetField("mihomoSmuxEnabled");
		form.resetField("mihomoSmuxMaxConnections");
		form.resetField("mihomoSmuxMinStreams");
		form.resetField("mihomoSmuxOnlyTcp");
	};
	const nodes = nodesQuery.data?.items ?? [];
	const selectedNode = nodes.find((node) => node.node_id === nodeId);
	const canaryUpstreamSuggestions = mergeManagedVlessAutocompleteSuggestions([
		...canaryUpstreamSuggestionsFromManagedEndpointDests(
			endpointsQuery.data?.items ?? [],
			selectedNode?.node_id ?? nodeId,
		),
		...canaryUpstreamSuggestionsFromAuthorities([
			adminConfigQuery.data?.vless_https_canary_bind,
		]),
	]);
	const acceptedAuthoritySuggestions =
		acceptedAuthoritySuggestionsFromAccessHost(selectedNode?.access_host, port);

	useEffect(() => {
		if (nodes.length === 0) return;
		if (!nodeId || !nodes.some((node) => node.node_id === nodeId)) {
			form.setValue("nodeId", nodes[0]?.node_id ?? "", { shouldDirty: false });
		}
	}, [form, nodeId, nodes]);

	const createMutation = useMutation({
		mutationFn: async (values: EndpointFormValues) => {
			if (adminToken.length === 0) {
				throw new Error("Missing admin token.");
			}
			const mihomoSmux =
				values.kind === "ss2022_2022_blake3_aes_128_gcm" &&
				mihomoSmuxCapability.available
					? {
							enabled: values.mihomoSmuxEnabled,
							max_connections: values.mihomoSmuxMaxConnections,
							min_streams: values.mihomoSmuxMinStreams,
							only_tcp: values.mihomoSmuxOnlyTcp,
						}
					: undefined;

			if (values.kind === "vless_reality_vision_tcp") {
				const canaryUpstreamUrl = values.canaryUpstreamUrl.trim();
				const acceptedAuthorities = normalizeAcceptedAuthorities(
					values.acceptedAuthorities,
				);

				for (const authority of acceptedAuthorities) {
					const err = validateAcceptedAuthority(authority);
					if (err) throw new Error(err);
				}

				return createAdminEndpoint(adminToken, {
					...(xmuxCapability.available &&
					JSON.stringify(xmux) !== JSON.stringify(DEFAULT_XMUX_DRAFT)
						? { mihomo_xmux: xmuxFromDraft(xmux) }
						: {}),
					kind: values.kind,
					node_id: values.nodeId,
					port: values.port,
					...(vlessXhttpCapability.available
						? { transport: values.transport }
						: {}),
					canary_upstream: canaryUpstreamUrl
						? {
								url: canaryUpstreamUrl,
								mode: values.canaryUpstreamMode,
							}
						: undefined,
					accepted_authorities:
						acceptedAuthorities.length > 0 ? acceptedAuthorities : undefined,
					...(mihomoSmux ? { mihomo_smux: mihomoSmux } : {}),
				});
			}

			if (values.kind === "hysteria2") {
				const result = hysteria2PayloadFromForm(hysteria2);
				if (result.error !== null) throw new Error(result.error);
				const payload = result.payload;
				return createAdminEndpoint(adminToken, {
					kind: values.kind,
					node_id: values.nodeId,
					port: values.port,
					tls_mode: hysteria2.tlsMode,
					obfs_enabled: hysteria2.obfsEnabled,
					...(payload.masquerade ? { masquerade: payload.masquerade } : {}),
					...(payload.bandwidth ? { bandwidth: payload.bandwidth } : {}),
					...(payload.ports ? { ports: payload.ports } : {}),
					...(payload.hopIntervalSecs != null
						? { hop_interval_secs: payload.hopIntervalSecs }
						: {}),
				});
			}

			return createAdminEndpoint(adminToken, {
				kind: values.kind,
				node_id: values.nodeId,
				port: values.port,
				...(mihomoSmux ? { mihomo_smux: mihomoSmux } : {}),
			});
		},
		onSuccess: (endpoint) => {
			queryClient.setQueryData<AdminEndpointsResponse>(
				["adminEndpoints", adminToken],
				(previous) => resourceListCache.append(previous, endpoint),
			);
			void queryClient.invalidateQueries({
				queryKey: ["adminEndpoints", adminToken],
			});
			pushToast({
				variant: "success",
				message: "Endpoint created successfully.",
			});
			navigate({
				to: "/endpoints/$endpointId",
				params: { endpointId: endpoint.endpoint_id },
			});
		},
		onError: (error) => {
			pushToast({ variant: "error", message: formatErrorMessage(error) });
		},
	});

	if (
		endpointsCapability.unavailable ||
		nodesCapability.unavailable ||
		configCapability.unavailable
	) {
		return (
			<CapabilityUnavailableState
				title="Endpoint creation unavailable"
				reason={
					endpointsCapability.reason ??
					nodesCapability.reason ??
					configCapability.reason
				}
			/>
		);
	}

	if (adminToken.length === 0) {
		return (
			<div className="space-y-6">
				<PageHeader
					title="New endpoint"
					description="Create an ingress endpoint for a node."
					actions={
						<Button asChild variant="ghost" size="sm">
							<Link to="/endpoints">Back</Link>
						</Button>
					}
				/>
				<PageState
					variant="empty"
					title="Admin token required"
					description="Set an admin token to create endpoints."
					action={
						<Button asChild>
							<Link to="/login">Go to login</Link>
						</Button>
					}
				/>
			</div>
		);
	}

	if (nodesQuery.isLoading) {
		return (
			<div className="space-y-6">
				<PageHeader
					title="New endpoint"
					description="Create an ingress endpoint for a node."
					actions={
						<Button asChild variant="ghost" size="sm">
							<Link to="/endpoints">Back</Link>
						</Button>
					}
				/>
				<PageState
					variant="loading"
					title="Loading nodes"
					description="Fetching nodes for endpoint assignment."
				/>
			</div>
		);
	}

	if (nodesQuery.isError) {
		return (
			<div className="space-y-6">
				<PageHeader
					title="New endpoint"
					description="Create an ingress endpoint for a node."
					actions={
						<Button asChild variant="ghost" size="sm">
							<Link to="/endpoints">Back</Link>
						</Button>
					}
				/>
				<PageState
					variant="error"
					title="Failed to load nodes"
					description={formatErrorMessage(nodesQuery.error)}
					error={nodesQuery.error}
					action={
						<Button variant="secondary" onClick={() => nodesQuery.refetch()}>
							Retry
						</Button>
					}
				/>
			</div>
		);
	}

	if (nodes.length === 0) {
		return (
			<div className="space-y-6">
				<PageHeader
					title="New endpoint"
					description="Create an ingress endpoint for a node."
					actions={
						<Button asChild variant="ghost" size="sm">
							<Link to="/endpoints">Back</Link>
						</Button>
					}
				/>
				<PageState
					variant="empty"
					title="No nodes available"
					description="Create or register a node before adding endpoints."
					action={
						<Button asChild>
							<Link to="/nodes">Go to nodes</Link>
						</Button>
					}
				/>
			</div>
		);
	}

	return (
		<div className="space-y-6">
			<PageHeader
				title="New endpoint"
				description="Create an ingress endpoint for a node."
				actions={
					<Button asChild variant="ghost" size="sm">
						<Link to="/endpoints">Back</Link>
					</Button>
				}
			/>
			<Card>
				<CardHeader>
					<CardTitle>Create endpoint</CardTitle>
				</CardHeader>
				<CardContent>
					<Form {...form}>
						<form
							className="space-y-6"
							onSubmit={form.handleSubmit(async (values) => {
								try {
									form.clearErrors("root");
									await createMutation.mutateAsync(values);
								} catch (error) {
									form.setError("root", { message: formatErrorMessage(error) });
								}
							})}
						>
							<div className="space-y-3">
								<FormField
									control={form.control}
									name="kind"
									render={({ field }) => (
										<FormItem className={FORM_ROW_CLASS}>
											<FormLabel>Kind</FormLabel>
											<Select
												value={field.value}
												onValueChange={(nextKind) => {
													field.onChange(nextKind);
													if (nextKind === "vless_reality_vision_tcp") {
														resetMihomoSmuxFields();
													}
												}}
											>
												<FormControl>
													<SelectTrigger>
														<SelectValue />
													</SelectTrigger>
												</FormControl>
												<SelectContent>
													{kindOptions
														.filter(
															(option) =>
																option.value !== "hysteria2" ||
																hysteria2Capability.available,
														)
														.map((option) => (
															<SelectItem
																key={option.value}
																value={option.value}
															>
																{option.label}
															</SelectItem>
														))}
												</SelectContent>
											</Select>
											<FormMessage className="md:col-start-2" />
										</FormItem>
									)}
								/>

								<FormField
									control={form.control}
									name="nodeId"
									render={({ field }) => (
										<FormItem className={FORM_ROW_CLASS}>
											<div className="flex items-center gap-1">
												<FormLabel>Node</FormLabel>
												<InlineHelpTooltip label="About endpoint node">
													Endpoints are created on the selected node.
												</InlineHelpTooltip>
											</div>
											<Select
												value={field.value}
												onValueChange={field.onChange}
											>
												<FormControl>
													<SelectTrigger>
														<SelectValue placeholder="Choose a node" />
													</SelectTrigger>
												</FormControl>
												<SelectContent>
													{nodes.map((node) => (
														<SelectItem key={node.node_id} value={node.node_id}>
															{node.node_name} ({node.node_id})
														</SelectItem>
													))}
												</SelectContent>
											</Select>
											<FormMessage className="md:col-start-2" />
										</FormItem>
									)}
								/>
							</div>

							<div className="space-y-4 border-t border-border/70 pt-6">
								<h2 className="text-lg font-semibold">
									{kind === "vless_reality_vision_tcp"
										? "VLESS settings"
										: kind === "hysteria2"
											? "Hysteria2 settings"
											: "SS2022 settings"}
								</h2>

								<FormField
									control={form.control}
									name="port"
									render={({ field }) => (
										<FormItem className={FORM_ROW_CLASS}>
											<div className="flex items-center gap-1">
												<FormLabel className="font-mono">port</FormLabel>
												<InlineHelpTooltip label="About port">
													The inbound listen port on this node.
												</InlineHelpTooltip>
											</div>
											<FormControl>
												<Input
													type="number"
													min={1}
													name={field.name}
													ref={field.ref}
													onBlur={field.onBlur}
													value={
														typeof field.value === "number" ||
														typeof field.value === "string"
															? field.value
															: ""
													}
													onChange={(event) =>
														field.onChange(event.target.value)
													}
												/>
											</FormControl>
											<FormMessage className="md:col-start-2" />
										</FormItem>
									)}
								/>

								{kind === "vless_reality_vision_tcp" ? (
									<div className="space-y-4">
										<div className="space-y-3">
											<FormField
												control={form.control}
												name="canaryUpstreamUrl"
												render={({ field }) => (
													<FormItem className={FORM_ROW_CLASS}>
														<div className="flex items-center gap-1">
															<FormLabel className="font-mono">
																canaryUpstreamUrl
															</FormLabel>
															<InlineHelpTooltip label="About canary upstream URL">
																Requests other than GET/HEAD /generate_204 are
																proxied to this origin.
															</InlineHelpTooltip>
														</div>
														<FormControl>
															<AutocompleteInput
																{...field}
																type="url"
																placeholder="http://127.0.0.1:8080"
																suggestions={canaryUpstreamSuggestions}
																suggestionLabel="Show XP HTTPS listener suggestions"
																onSuggestionSelect={field.onChange}
															/>
														</FormControl>
														<FormMessage className="md:col-start-2" />
													</FormItem>
												)}
											/>
											<FormField
												control={form.control}
												name="canaryUpstreamMode"
												render={({ field }) => (
													<FormItem className={FORM_ROW_CLASS}>
														<div className="flex items-center gap-1">
															<FormLabel className="font-mono">mode</FormLabel>
															<InlineHelpTooltip label="About canary upstream mode">
																{MANAGED_VLESS_MODE_HELPER_TEXT}
															</InlineHelpTooltip>
														</div>
														<Select
															value={field.value}
															onValueChange={field.onChange}
														>
															<FormControl>
																<SelectTrigger aria-label="canary upstream mode">
																	<SelectValue />
																</SelectTrigger>
															</FormControl>
															<SelectContent>
																<SelectItem value="auto">auto</SelectItem>
																<SelectItem value="http1">http1</SelectItem>
																<SelectItem value="h2c">h2c</SelectItem>
															</SelectContent>
														</Select>
														<FormMessage className="md:col-start-2" />
													</FormItem>
												)}
											/>
										</div>
										<FormField
											control={form.control}
											name="acceptedAuthorities"
											render={({ field }) => (
												<FormItem>
													<FormControl>
														<TagInput
															label="accepted host[:port]"
															value={field.value ?? []}
															onChange={(next) =>
																field.onChange(
																	normalizeAcceptedAuthorities(next),
																)
															}
															placeholder="edge.example.com"
															disabled={createMutation.isPending}
															validateTag={validateAcceptedAuthority}
															allowPrimary={false}
															suggestions={acceptedAuthoritySuggestions}
															suggestionLabel="Show access host suggestions"
															compact
															tooltipText={
																MANAGED_VLESS_ACCEPTED_HOST_HELPER_TEXT
															}
														/>
													</FormControl>
													<FormMessage />
												</FormItem>
											)}
										/>
										{vlessXhttpCapability.available ? (
											<EndpointVlessTransportSettings
												value={transport}
												xmux={xmuxCapability.available ? xmux : undefined}
												onXmuxChange={setXmux}
												disabled={createMutation.isPending}
												onValueChange={(value) =>
													form.setValue("transport", value, {
														shouldDirty: true,
													})
												}
											/>
										) : null}
									</div>
								) : null}

								{kind === "hysteria2" ? (
									<Hysteria2FormFields
										values={hysteria2}
										disabled={createMutation.isPending}
										onChange={(patch) =>
											setHysteria2((current) => ({ ...current, ...patch }))
										}
									/>
								) : null}

								{kind === "ss2022_2022_blake3_aes_128_gcm" ? (
									mihomoSmuxCapability.available ? (
										<AdvancedSettings title="高级设置：SS2022 连接复用 (SMux)">
											<div className="space-y-3 pt-3">
												<div className="flex items-center gap-2">
													<Checkbox
														id="mihomo-smux-enabled"
														checked={mihomoSmuxEnabled}
														disabled={createMutation.isPending}
														onCheckedChange={(checked) =>
															form.setValue(
																"mihomoSmuxEnabled",
																checked === true,
																{
																	shouldDirty: true,
																},
															)
														}
													/>
													<label
														className="cursor-pointer text-sm font-medium"
														htmlFor="mihomo-smux-enabled"
													>
														启用 SMux
													</label>
													<InlineHelpTooltip label="About SS2022 SMux">
														仅写入 SS2022 Mihomo YAML，要求 Mihomo &gt;=
														v1.19.29。URI 不包含此设置。
													</InlineHelpTooltip>
												</div>
												<div className="grid gap-3 md:grid-cols-2">
													<div className="grid grid-cols-[minmax(0,1fr)_5rem] items-center gap-3">
														<label
															className="text-sm font-medium"
															htmlFor="mihomo-smux-max-connections"
														>
															最大物理连接数
														</label>
														<Input
															id="mihomo-smux-max-connections"
															type="number"
															min={1}
															max={16}
															disabled={
																createMutation.isPending || !mihomoSmuxEnabled
															}
															{...form.register("mihomoSmuxMaxConnections")}
														/>
														{form.formState.errors.mihomoSmuxMaxConnections
															?.message ? (
															<p className="text-xs text-destructive">
																{
																	form.formState.errors.mihomoSmuxMaxConnections
																		.message
																}
															</p>
														) : null}
													</div>
													<div className="grid grid-cols-[minmax(0,1fr)_5rem] items-center gap-3">
														<label
															className="text-sm font-medium"
															htmlFor="mihomo-smux-min-streams"
														>
															扩容前最小流数
														</label>
														<Input
															id="mihomo-smux-min-streams"
															type="number"
															min={1}
															max={64}
															disabled={
																createMutation.isPending || !mihomoSmuxEnabled
															}
															{...form.register("mihomoSmuxMinStreams")}
														/>
														{form.formState.errors.mihomoSmuxMinStreams
															?.message ? (
															<p className="text-xs text-destructive">
																{
																	form.formState.errors.mihomoSmuxMinStreams
																		.message
																}
															</p>
														) : null}
													</div>
												</div>
												<div className="flex items-center gap-2">
													<Checkbox
														id="mihomo-smux-only-tcp"
														checked={form.watch("mihomoSmuxOnlyTcp")}
														disabled={
															createMutation.isPending || !mihomoSmuxEnabled
														}
														onCheckedChange={(checked) =>
															form.setValue(
																"mihomoSmuxOnlyTcp",
																checked === true,
																{
																	shouldDirty: true,
																},
															)
														}
													/>
													<label
														className="cursor-pointer text-sm font-medium"
														htmlFor="mihomo-smux-only-tcp"
													>
														仅复用 TCP
													</label>
												</div>
											</div>
										</AdvancedSettings>
									) : (
										<p className="text-xs text-muted-foreground">
											This server does not support per-endpoint Mihomo SMux
											settings.
										</p>
									)
								) : null}
							</div>

							{form.formState.errors.root?.message ? (
								<p className="text-sm font-medium text-destructive">
									{form.formState.errors.root.message}
								</p>
							) : null}

							<div className="flex flex-wrap justify-end gap-2">
								<Button asChild variant="ghost">
									<Link to="/endpoints">Cancel</Link>
								</Button>
								<Button
									type="submit"
									loading={createMutation.isPending}
									disabled={createMutation.isPending}
								>
									Create endpoint
								</Button>
							</div>
						</form>
					</Form>
				</CardContent>
			</Card>
		</div>
	);
}
