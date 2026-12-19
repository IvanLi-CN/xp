import { Alert } from "@/components/ui/alert";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import { Link, useNavigate, useParams } from "@tanstack/react-router";
import { useRouterState } from "@tanstack/react-router";
import { useCallback, useEffect, useMemo, useRef, useState } from "react";

import { fetchAdminClientDevices } from "../api/adminClientDevices";
import { fetchAdminEndpoints } from "../api/adminEndpoints";
import type {
	AdminIpUsageWindow,
	AdminUserIpUsageNodeGroup,
} from "../api/adminIpUsage";
import { fetchAdminNodes } from "../api/adminNodes";
import type { UserTrafficNodeOption } from "../api/adminTraffic";
import {
	fetchAdminUserAccess,
	putAdminUserAccess,
} from "../api/adminUserAccess";
import { fetchAdminUserNodeQuotaStatus } from "../api/adminUserNodeQuotaStatus";
import { fetchAdminUserNodeQuotas } from "../api/adminUserNodeQuotas";
import {
	type AdminUserMihomoProfile,
	type AdminUsersResponse,
	deleteAdminUser,
	fetchAdminUser,
	fetchAdminUserMihomoProfile,
	patchAdminUser,
	putAdminUserMihomoProfile,
	resetAdminUserCredentials,
	resetAdminUserToken,
} from "../api/adminUsers";
import { isBackendApiError } from "../api/backendError";
import type { UserQuotaReset } from "../api/quotaReset";
import {
	DEFAULT_SUBSCRIPTION_FORMAT,
	type SubscriptionFormat,
	buildSubscriptionUrl,
} from "../api/subscription";
import { useApiCapability } from "../api/useApiCompatibility";
import { usePrimaryBackend } from "../backend/PrimaryBackendProvider";
import {
	AccessMatrix,
	type AccessMatrixCellState,
} from "../components/AccessMatrix";
import { Button } from "../components/Button";
import { ConfirmDialog } from "../components/ConfirmDialog";
import { CopyButton } from "../components/CopyButton";
import { Icon } from "../components/Icon";
import { IpUsageView } from "../components/IpUsageView";
import { MihomoProfileEditor } from "../components/MihomoProfileEditor";
import {
	ModuleTabsLayout,
	ModuleTabsPanel,
} from "../components/ModuleTabsLayout";
import { NodeQuotaEditor } from "../components/NodeQuotaEditor";
import {
	useObjectNavigationDirtySections,
	useObjectNavigationGuard,
} from "../components/ObjectNavigationGuard";
import { PageHeader } from "../components/PageHeader";
import { CapabilityUnavailableState, PageState } from "../components/PageState";
import { QueryErrorState } from "../components/QueryErrorState";
import { QueryRefreshError } from "../components/QueryRefreshError";
import { ReadStateBanner } from "../components/ReadStateBanner";
import { SubscriptionFormatSegmentedControl } from "../components/SubscriptionFormatSegmentedControl";
import { SubscriptionPreviewDialog } from "../components/SubscriptionPreviewDialog";
import { SubscriptionResourceMirrorToggle } from "../components/SubscriptionResourceMirrorToggle";
import { useToast } from "../components/Toast";
import { TrafficView } from "../components/TrafficView";
import { useUiPrefs } from "../components/UiPrefs";
import { readAdminToken } from "../components/auth";
import {
	inputClass as inputControlClass,
	selectClass as selectControlClass,
} from "../components/ui-helpers";
import { Input } from "../components/ui/input";
import {
	Select,
	SelectContent,
	SelectItem,
	SelectTrigger,
	SelectValue,
} from "../components/ui/select";
import { isDemoRuntime } from "../demo/runtimeMode";
import { useDemoSubscriptionNavigation } from "../demo/useDemoSubscriptionNavigation";
import { useMihomoProfileDraft } from "../hooks/useMihomoProfileDraft";
import { useUserTimeWindowReports } from "../hooks/useUserTimeWindowReports";
import { useAppRuntime } from "../offline/appRuntime";
import {
	formatSyncTimestamp,
	hasQueryData,
	latestQueryDataUpdatedAt,
	queryIsOfflineBlocked,
} from "../offline/queryReadState";
import {
	MihomoSaveOutcomeUnknownError,
	formatMihomoSaveError,
	isMihomoWriteOutcomeUnknown,
} from "../utils/mihomoSaveOutcome";
import * as mihomoSaveQueue from "../utils/mihomoSaveQueue";
import { formatQuotaBytesHuman } from "../utils/quota";
import { normalizeMihomoProfileDraftForSave } from "../utils/userMihomoProfile";
import { USER_TAB_OPTIONS, type UserDetailsTab } from "./UserDetailsTabs";
import { removeAdminUser, replaceAdminUser } from "./adminUsersCache";
import { useUserRouteTransientState } from "./useUserRouteTransientState";
import {
	type SupportedProtocolId,
	USER_ACCESS_PROTOCOLS,
} from "./userAccessProtocols";
import { resolveUserTrafficNodeFilter } from "./userTrafficNodeFilter";

function formatError(err: unknown): string {
	if (isBackendApiError(err)) {
		const code = err.code ? ` ${err.code}` : "";
		return `${err.status}${code}: ${err.message}`;
	}
	if (err instanceof Error) return err.message;
	return String(err);
}
function formatClientDeviceTimestamp(value: string): string {
	const parsed = new Date(value);
	if (Number.isNaN(parsed.getTime())) return value;
	return parsed.toLocaleString();
}
function buildCellKey(nodeId: string, protocolId: string): string {
	return `${nodeId}::${protocolId}`;
}
function formatInlineList(items: string[]): string {
	if (items.length === 0) return "";
	if (items.length === 1) return items[0] ?? "";
	if (items.length === 2) return `${items[0]} and ${items[1]}`;
	return `${items.slice(0, -1).join(", ")}, and ${items.at(-1)}`;
}
export function UserDetailsPage() {
	const adminToken = readAdminToken();
	const runtime = useAppRuntime();
	const primaryBackend = usePrimaryBackend();
	const navigate = useNavigate();
	const demoSearch = useRouterState({
		select: (state) => state.location.searchStr,
	});
	const queryClient = useQueryClient();
	const { userId } = useParams({ from: "/app/users/$userId" });
	const { pushToast } = useToast();
	const { requestNavigation } = useObjectNavigationGuard();
	const prefs = useUiPrefs();
	const usersCapability = useApiCapability("admin.users");
	const nodesCapability = useApiCapability("admin.nodes");
	const endpointsCapability = useApiCapability("admin.endpoints");
	const quotaCapability = useApiCapability("admin.quota-policy");
	const trafficCapability = useApiCapability("admin.traffic-usage");
	const mihomoImportCapability = useApiCapability(
		"admin.mihomo-subscription-import",
	);
	const enabledFor = (capability: { available: boolean }) =>
		adminToken.length > 0 && capability.available;
	const [tab, setTab] = useState<UserDetailsTab>("user");
	const [ipUsageWindow, setIpUsageWindow] = useState<AdminIpUsageWindow>("24h");
	const [activeUsageNodeId, setActiveUsageNodeId] = useState<string | null>(
		null,
	);
	const [activeTrafficNodeId, setActiveTrafficNodeId] = useState<string | null>(
		null,
	);
	const [trafficNodeOptions, setTrafficNodeOptions] = useState<
		UserTrafficNodeOption[]
	>([]);
	const [trafficNodeOptionsUserId, setTrafficNodeOptionsUserId] =
		useState(userId);
	const [displayName, setDisplayName] = useState("");
	const [resetPolicy, setResetPolicy] = useState<"monthly" | "unlimited">(
		"monthly",
	);
	const [resetDay, setResetDay] = useState(1);
	const [resetTzOffsetMinutes, setResetTzOffsetMinutes] = useState(480);
	const [isSavingUser, setIsSavingUser] = useState(false);
	const [userSaveError, setUserSaveError] = useState<string | null>(null);
	const [selectedByCell, setSelectedByCell] = useState<
		Record<string, string[]>
	>({});
	const [accessInitForUserId, setAccessInitForUserId] = useState<string | null>(
		null,
	);
	const [isApplyingAccess, setIsApplyingAccess] = useState(false);
	const [accessError, setAccessError] = useState<string | null>(null);
	const [subFormat, setSubFormat] = useState<SubscriptionFormat>(() => {
		if (!isDemoRuntime()) return DEFAULT_SUBSCRIPTION_FORMAT;
		const value = new URLSearchParams(demoSearch).get("d_format");
		return value === "raw" || value === "clash" || value === "mihomo"
			? value
			: DEFAULT_SUBSCRIPTION_FORMAT;
	});
	const [useExternalResourceMirror, setUseExternalResourceMirror] = useState(
		() =>
			isDemoRuntime() &&
			["1", "mirror"].includes(
				new URLSearchParams(demoSearch).get("d_mirror") ?? "",
			),
	);
	const {
		currentUserIdRef,
		deleteOpen,
		isCurrentTransientState,
		isDeleting,
		isResettingCredentials,
		isResettingToken,
		loadSubscriptionPreview: loadUserSubscriptionPreview,
		resetCredentialsOpen,
		resetTokenOpen,
		setDeleteOpen,
		setIsDeleting,
		setIsResettingCredentials,
		setIsResettingToken,
		setResetCredentialsOpen,
		setResetTokenOpen,
		setSubOpen,
		subError,
		subLoading,
		subOpen,
		subText,
	} = useUserRouteTransientState(userId);
	const inputClassName = inputControlClass(prefs.density);
	const selectClassName = selectControlClass(prefs.density);
	const mihomoRouteIdentity = `${adminToken}\u0000${userId}`;
	const mihomoActiveIdentityRef = useRef<string | null>(null);
	useEffect(() => {
		mihomoActiveIdentityRef.current = mihomoRouteIdentity;
		return () => {
			if (mihomoActiveIdentityRef.current === mihomoRouteIdentity) {
				mihomoActiveIdentityRef.current = null;
			}
		};
	}, [mihomoRouteIdentity]);
	const userQuery = useQuery({
		queryKey: ["adminUser", adminToken, userId],
		enabled: enabledFor(usersCapability),
		queryFn: ({ signal }) => fetchAdminUser(adminToken, userId, signal),
	});
	const mihomoProfileQuery = useQuery({
		queryKey: ["adminUserMihomoProfile", adminToken, userId],
		enabled: enabledFor(usersCapability),
		staleTime: 0,
		refetchOnMount: "always",
		queryFn: ({ signal }) =>
			mihomoSaveQueue.fetchMihomoProfileWithSaveSnapshot(
				`${adminToken}\u0000${userId}`,
				() => fetchAdminUserMihomoProfile(adminToken, userId, signal),
			),
	});
	const nodesQuery = useQuery({
		queryKey: ["adminNodes", adminToken],
		enabled: enabledFor(nodesCapability),
		queryFn: ({ signal }) => fetchAdminNodes(adminToken, signal),
	});
	const endpointsQuery = useQuery({
		queryKey: ["adminEndpoints", adminToken],
		enabled: enabledFor(endpointsCapability),
		queryFn: ({ signal }) => fetchAdminEndpoints(adminToken, signal),
	});
	const accessQuery = useQuery({
		queryKey: ["adminUserAccess", adminToken, userId],
		enabled: enabledFor(usersCapability) && endpointsCapability.available,
		queryFn: ({ signal }) => fetchAdminUserAccess(adminToken, userId, signal),
	});
	const nodeQuotasQuery = useQuery({
		queryKey: ["adminUserNodeQuotas", adminToken, userId],
		enabled: enabledFor(quotaCapability),
		queryFn: ({ signal }) =>
			fetchAdminUserNodeQuotas(adminToken, userId, signal),
	});
	const nodeQuotaStatusQuery = useQuery({
		queryKey: ["adminUserNodeQuotaStatus", adminToken, userId],
		enabled:
			enabledFor(quotaCapability) &&
			(tab === "quotaStatus" || tab === "access"),
		queryFn: ({ signal }) =>
			fetchAdminUserNodeQuotaStatus(adminToken, userId, signal),
	});
	const clientDevicesQuery = useQuery({
		queryKey: ["adminClientDevices", adminToken, userId],
		enabled: enabledFor(usersCapability) && tab === "devices",
		queryFn: ({ signal }) =>
			fetchAdminClientDevices(adminToken, userId, signal),
	});
	const hasCurrentTrafficNodeOptions = trafficNodeOptionsUserId === userId;
	const activeTrafficNodeForUser = resolveUserTrafficNodeFilter({
		activeNodeId: activeTrafficNodeId,
		options: trafficNodeOptions,
		optionsUserId: trafficNodeOptionsUserId,
		userId,
	});
	const { ipUsageDisplay, ipUsageQuery, trafficDisplay, trafficQuery } =
		useUserTimeWindowReports({
			adminToken,
			ipUsageEnabled: enabledFor(trafficCapability) && tab === "usageDetails",
			ipUsageWindow,
			nodeId: activeTrafficNodeForUser,
			trafficEnabled: enabledFor(trafficCapability) && tab === "traffic",
			trafficWindow: prefs.trafficWindow,
			userId,
		});
	useEffect(() => {
		const nodes = trafficQuery.data?.nodes;
		if (!nodes) return;
		setTrafficNodeOptions(nodes);
		setTrafficNodeOptionsUserId(userId);
		setActiveTrafficNodeId((current) =>
			current && nodes.some((node) => node.node_id === current)
				? current
				: null,
		);
	}, [trafficQuery.data?.nodes, userId]);
	const user = userQuery.data;
	const availableTrafficNodes =
		trafficQuery.data?.nodes ??
		(hasCurrentTrafficNodeOptions && trafficNodeOptions.length > 0
			? trafficNodeOptions
			: (nodesQuery.data?.items ?? []).map((node) => ({
					node_id: node.node_id,
					node_name: node.node_name,
				})));
	const trafficNodeSelector = (
		<Select
			value={activeTrafficNodeForUser ?? "all"}
			onValueChange={(value) =>
				setActiveTrafficNodeId(value === "all" ? null : value)
			}
		>
			<SelectTrigger className="w-[12rem]" aria-label="Traffic nodes">
				<SelectValue placeholder="All nodes" />
			</SelectTrigger>
			<SelectContent>
				<SelectItem value="all">All nodes</SelectItem>
				{availableTrafficNodes.map((node) => (
					<SelectItem key={node.node_id} value={node.node_id}>
						{node.node_name}
					</SelectItem>
				))}
			</SelectContent>
		</Select>
	);
	const usageGroups = ipUsageDisplay.data?.groups ?? [];
	const usageTabLabels = useMemo(() => {
		const counts = new Map<string, number>();
		for (const group of usageGroups) {
			counts.set(
				group.node.node_name,
				(counts.get(group.node.node_name) ?? 0) + 1,
			);
		}
		return new Map(
			usageGroups.map((group) => {
				const hasDuplicateName = (counts.get(group.node.node_name) ?? 0) > 1;
				const disambiguator =
					group.node.access_host ||
					group.node.api_base_url ||
					group.node.node_id.slice(0, 8);
				return [
					group.node.node_id,
					hasDuplicateName
						? `${group.node.node_name} · ${disambiguator}`
						: group.node.node_name,
				] as const;
			}),
		);
	}, [usageGroups]);
	const activeUsageGroup = useMemo<AdminUserIpUsageNodeGroup | null>(() => {
		if (usageGroups.length === 0) return null;
		return (
			usageGroups.find((group) => group.node.node_id === activeUsageNodeId) ??
			usageGroups[0] ??
			null
		);
	}, [activeUsageNodeId, usageGroups]);
	useEffect(() => {
		if (usageGroups.length === 0) {
			setActiveUsageNodeId(null);
			return;
		}
		setActiveUsageNodeId((current) => {
			if (
				current &&
				usageGroups.some((group) => group.node.node_id === current)
			) {
				return current;
			}
			return usageGroups[0]?.node.node_id ?? null;
		});
	}, [usageGroups]);
	const subscriptionToken = user?.subscription_token ?? "";
	const subscriptionUrl = useMemo(() => {
		return buildSubscriptionUrl({
			origin: primaryBackend.primaryOrigin,
			subscriptionToken,
			format: subFormat,
			externalResources:
				subFormat === "mihomo" && useExternalResourceMirror
					? "mirror"
					: undefined,
		});
	}, [
		primaryBackend.primaryOrigin,
		subFormat,
		subscriptionToken,
		useExternalResourceMirror,
	]);
	useEffect(() => {
		if (!user) return;
		setDisplayName(user.display_name);
		if (user.quota_reset.policy === "monthly") {
			setResetPolicy("monthly");
			setResetDay(user.quota_reset.day_of_month);
			setResetTzOffsetMinutes(user.quota_reset.tz_offset_minutes);
		} else {
			setResetPolicy("unlimited");
			setResetDay(1);
			setResetTzOffsetMinutes(user.quota_reset.tz_offset_minutes);
		}
		setUserSaveError(null);
	}, [user]);
	const saveMihomoProfileRequest = useCallback(
		async (
			draft: AdminUserMihomoProfile,
			baseline: AdminUserMihomoProfile,
			allowOverwrite = false,
		) => {
			if (!adminToken || !userId)
				throw new Error("Admin session is unavailable.");
			const saveKey = `${adminToken}\u0000${userId}`;
			const queryKey = ["adminUserMihomoProfile", adminToken, userId] as const;
			const saveGeneration = mihomoSaveQueue.nextMihomoSaveGeneration(saveKey);
			return mihomoSaveQueue.enqueueMihomoSave(saveKey, userId, async () => {
				await queryClient.cancelQueries({ queryKey });
				await mihomoSaveQueue.ensureMihomoProfileBaseline(
					baseline,
					() => fetchAdminUserMihomoProfile(adminToken, userId),
					(latestProfile) => queryClient.setQueryData(queryKey, latestProfile),
					allowOverwrite,
				);
				const submit = async (payload: AdminUserMihomoProfile) => {
					try {
						return await putAdminUserMihomoProfile(adminToken, userId, payload);
					} catch (error) {
						if (isMihomoWriteOutcomeUnknown(error)) {
							if (error instanceof MihomoSaveOutcomeUnknownError) throw error;
							throw new MihomoSaveOutcomeUnknownError(error, payload);
						}
						throw error;
					}
				};
				let saved: AdminUserMihomoProfile;
				try {
					saved = await submit(draft);
				} catch (error) {
					if (
						!isBackendApiError(error) ||
						error.code !== "invalid_request" ||
						!error.message.includes("cannot be combined with extra_")
					) {
						throw error;
					}
					const migratedDraft = normalizeMihomoProfileDraftForSave(draft);
					if (migratedDraft === draft) throw error;
					saved = await submit(migratedDraft);
				}
				if (
					mihomoActiveIdentityRef.current !== saveKey ||
					!mihomoSaveQueue.isCurrent(saveKey, saveGeneration)
				) {
					throw new Error(
						"Mihomo profile changed while this save was pending. Review and retry.",
					);
				}
				mihomoSaveQueue.recordMihomoProfileSave(saveKey, saved);
				queryClient.setQueryData<AdminUserMihomoProfile>(queryKey, saved);
				return saved;
			});
		},
		[adminToken, queryClient, userId],
	);
	const verifyMihomoProfile = useCallback(
		async (_submitted: AdminUserMihomoProfile) => {
			if (!adminToken || !userId)
				throw new Error("Admin session is unavailable.");
			const latest = await fetchAdminUserMihomoProfile(adminToken, userId);
			queryClient.setQueryData<AdminUserMihomoProfile>(
				["adminUserMihomoProfile", adminToken, userId],
				latest,
			);
			return latest;
		},
		[adminToken, queryClient, userId],
	);
	const mihomoDraft = useMihomoProfileDraft({
		clusterId: primaryBackend.clusterId ?? primaryBackend.primaryOrigin,
		userId,
		sessionKey: adminToken,
		profile: mihomoProfileQuery.data,
		readOnly: runtime.isReadOnly,
		saveProfile: saveMihomoProfileRequest,
		onSaveSuccess: () =>
			pushToast({ variant: "success", message: "Mihomo profile updated" }),
		verifyProfile: verifyMihomoProfile,
		formatError: (error) => {
			if (isMihomoWriteOutcomeUnknown(error)) {
				return formatMihomoSaveError(error);
			}
			return formatError(error);
		},
	});
	const mihomoSavingRef = useRef(false);
	mihomoSavingRef.current = mihomoDraft.isSaving;
	const endpoints = endpointsQuery.data?.items ?? [];
	const access = accessQuery.data?.items ?? [];
	const endpointById = useMemo(() => {
		const map = new Map<string, (typeof endpoints)[number]>();
		for (const endpoint of endpoints) {
			map.set(endpoint.endpoint_id, endpoint);
		}
		return map;
	}, [endpoints]);
	const optionsByCell = useMemo(() => {
		const map = new Map<
			string,
			Array<{ endpointId: string; tag: string; port: number }>
		>();
		for (const endpoint of endpoints) {
			const key = buildCellKey(endpoint.node_id, endpoint.kind);
			const list = map.get(key) ?? [];
			list.push({
				endpointId: endpoint.endpoint_id,
				tag: endpoint.tag,
				port: endpoint.port,
			});
			list.sort((a, b) => a.port - b.port || a.tag.localeCompare(b.tag));
			map.set(key, list);
		}
		return map;
	}, [endpoints]);
	useEffect(() => {
		if (!userId || accessInitForUserId === userId) return;
		if (endpointsQuery.isError || accessQuery.isError) return;
		if (!endpointsQuery.data || !accessQuery.data) return;

		const next: Record<string, string[]> = {};
		for (const item of access) {
			const endpoint = endpointById.get(item.endpoint_id);
			if (!endpoint) continue;
			const key = buildCellKey(endpoint.node_id, endpoint.kind);
			const current = next[key] ?? [];
			if (!current.includes(endpoint.endpoint_id)) {
				current.push(endpoint.endpoint_id);
			}
			next[key] = current;
		}
		setSelectedByCell(next);
		setAccessError(null);
		setAccessInitForUserId(userId);
	}, [
		accessInitForUserId,
		endpointById,
		endpointsQuery.isError,
		endpointsQuery.data,
		access,
		accessQuery.isError,
		accessQuery.data,
		userId,
	]);

	const cells = useMemo(() => {
		const byNode: Record<string, Record<string, AccessMatrixCellState>> = {};
		const nodeList = nodesQuery.data?.items ?? [];
		for (const node of nodeList) {
			const row: Record<string, AccessMatrixCellState> = {};
			for (const protocol of USER_ACCESS_PROTOCOLS) {
				const key = buildCellKey(node.node_id, protocol.protocolId);
				const options = optionsByCell.get(key) ?? [];
				if (options.length === 0) {
					row[protocol.protocolId] = {
						value: "disabled",
						reason: "No endpoint",
					};
					continue;
				}

				const selectedEndpointIds = selectedByCell[key] ?? [];
				const optionIdSet = new Set(options.map((option) => option.endpointId));
				const matchedSelectedEndpointIds = selectedEndpointIds.filter(
					(endpointId) => optionIdSet.has(endpointId),
				);
				const selectedEndpoints = options.filter((option) =>
					matchedSelectedEndpointIds.includes(option.endpointId),
				);
				const selected = selectedEndpoints[0];
				const display = selected ?? options[0];
				row[protocol.protocolId] = {
					value: matchedSelectedEndpointIds.length > 0 ? "on" : "off",
					meta: {
						endpointId: display?.endpointId,
						selectedEndpointId: selected?.endpointId,
						selectedEndpointIds: matchedSelectedEndpointIds,
						tag: display?.tag,
						port: display?.port,
						options: options.map((option) => ({
							endpointId: option.endpointId,
							tag: option.tag,
							port: option.port,
						})),
					},
				};
			}
			byNode[node.node_id] = row;
		}
		return byNode;
	}, [nodesQuery.data?.items, optionsByCell, selectedByCell]);
	function toggleCell(nodeId: string, protocolId: SupportedProtocolId) {
		const key = buildCellKey(nodeId, protocolId);
		const allEndpointIds = (optionsByCell.get(key) ?? []).map(
			(option) => option.endpointId,
		);
		if (allEndpointIds.length === 0) return;
		setSelectedByCell((prev) => {
			const next = { ...prev };
			if ((next[key] ?? []).length > 0) {
				delete next[key];
			} else {
				next[key] = allEndpointIds;
			}
			return next;
		});
	}

	function toggleCellEndpoint(
		nodeId: string,
		protocolId: SupportedProtocolId,
		endpointId: string,
		checked: boolean,
	) {
		const key = buildCellKey(nodeId, protocolId);
		setSelectedByCell((prev) => {
			const existing = prev[key] ?? [];
			let nextSelected = existing;
			if (checked) {
				if (!existing.includes(endpointId)) {
					nextSelected = [...existing, endpointId];
				}
			} else {
				nextSelected = existing.filter((item) => item !== endpointId);
			}
			const next = { ...prev };
			if (nextSelected.length === 0) {
				delete next[key];
			} else {
				next[key] = nextSelected;
			}
			return next;
		});
	}

	function toggleRow(nodeId: string) {
		const keys = USER_ACCESS_PROTOCOLS.map((protocol) =>
			buildCellKey(nodeId, protocol.protocolId),
		).filter((key) => (optionsByCell.get(key) ?? []).length > 0);
		if (keys.length === 0) return;
		const hasOn = keys.some((key) => (selectedByCell[key] ?? []).length > 0);
		setSelectedByCell((prev) => {
			const next = { ...prev };
			for (const key of keys) {
				if (hasOn) {
					delete next[key];
				} else {
					const allEndpointIds = (optionsByCell.get(key) ?? []).map(
						(option) => option.endpointId,
					);
					if (allEndpointIds.length > 0) {
						next[key] = allEndpointIds;
					}
				}
			}
			return next;
		});
	}

	function toggleColumn(protocolId: SupportedProtocolId) {
		const nodeIds = nodesQuery.data?.items?.map((node) => node.node_id) ?? [];
		const keys = nodeIds
			.map((nodeId) => buildCellKey(nodeId, protocolId))
			.filter((key) => (optionsByCell.get(key) ?? []).length > 0);
		if (keys.length === 0) return;
		const hasOn = keys.some((key) => (selectedByCell[key] ?? []).length > 0);
		setSelectedByCell((prev) => {
			const next = { ...prev };
			for (const key of keys) {
				if (hasOn) {
					delete next[key];
				} else {
					const allEndpointIds = (optionsByCell.get(key) ?? []).map(
						(option) => option.endpointId,
					);
					if (allEndpointIds.length > 0) {
						next[key] = allEndpointIds;
					}
				}
			}
			return next;
		});
	}

	function toggleAll() {
		const keys = Array.from(optionsByCell.keys()).filter(
			(key) => (optionsByCell.get(key) ?? []).length > 0,
		);
		if (keys.length === 0) return;
		const hasOn = keys.some((key) => (selectedByCell[key] ?? []).length > 0);
		setSelectedByCell((prev) => {
			const next = { ...prev };
			for (const key of keys) {
				if (hasOn) {
					delete next[key];
				} else {
					const allEndpointIds = (optionsByCell.get(key) ?? []).map(
						(option) => option.endpointId,
					);
					if (allEndpointIds.length > 0) {
						next[key] = allEndpointIds;
					}
				}
			}
			return next;
		});
	}

	const selectedEndpointIds = useMemo(() => {
		const validEndpointIds = new Set(
			Array.from(optionsByCell.values())
				.flat()
				.map((option) => option.endpointId),
		);
		return Array.from(
			new Set(
				Object.values(selectedByCell)
					.flat()
					.filter((endpointId) => validEndpointIds.has(endpointId)),
			),
		);
	}, [optionsByCell, selectedByCell]);

	const accessSelectionHints = useMemo(() => {
		const selected = new Set(selectedEndpointIds);
		const protocolLabels = USER_ACCESS_PROTOCOLS.filter((protocol) => {
			const protocolEndpointIds = endpoints
				.filter((endpoint) => endpoint.kind === protocol.protocolId)
				.map((endpoint) => endpoint.endpoint_id);
			return (
				protocolEndpointIds.length > 0 &&
				protocolEndpointIds.every((endpointId) => selected.has(endpointId))
			);
		}).map((protocol) => protocol.label);
		const nodeLabels = (nodesQuery.data?.items ?? [])
			.filter((node) => {
				const nodeEndpointIds = endpoints
					.filter((endpoint) => endpoint.node_id === node.node_id)
					.map((endpoint) => endpoint.endpoint_id);
				return (
					nodeEndpointIds.length > 0 &&
					nodeEndpointIds.every((endpointId) => selected.has(endpointId))
				);
			})
			.map((node) => node.node_name);
		const hints: string[] = [];
		if (protocolLabels.length > 0) {
			hints.push(
				`After Apply access, new ${formatInlineList(protocolLabels)} endpoints will be assigned to this user automatically.`,
			);
		}
		if (nodeLabels.length > 0) {
			hints.push(
				`Node all-select covers current endpoints on ${formatInlineList(nodeLabels)} only. Future endpoints still follow protocol all-select defaults.`,
			);
		}
		return hints;
	}, [endpoints, nodesQuery.data?.items, selectedEndpointIds]);

	const isAccessDataLoading =
		nodesQuery.isLoading || endpointsQuery.isLoading || accessQuery.isLoading;
	const accessDataError = nodesQuery.isError
		? `Nodes: ${formatError(nodesQuery.error)}`
		: endpointsQuery.isError
			? `Endpoints: ${formatError(endpointsQuery.error)}`
			: accessQuery.isError
				? `Access: ${formatError(accessQuery.error)}`
				: null;
	const isAccessReady =
		accessInitForUserId === userId &&
		!isAccessDataLoading &&
		!nodesQuery.isError &&
		!endpointsQuery.isError &&
		!accessQuery.isError;
	const profileDirty = useMemo(() => {
		if (!user) return false;
		const quotaReset = user.quota_reset;
		return (
			displayName.trim() !== user.display_name ||
			resetPolicy !== quotaReset.policy ||
			(resetPolicy === "monthly" &&
				(quotaReset.policy !== "monthly" ||
					resetDay !== quotaReset.day_of_month)) ||
			resetTzOffsetMinutes !== quotaReset.tz_offset_minutes
		);
	}, [displayName, resetDay, resetPolicy, resetTzOffsetMinutes, user]);
	const accessDirty = useMemo(() => {
		if (!isAccessReady) return false;
		const currentIds = access
			.map((item) => item.endpoint_id)
			.sort()
			.join("|");
		return [...selectedEndpointIds].sort().join("|") !== currentIds;
	}, [access, isAccessReady, selectedEndpointIds]);
	const mihomoProfileDirty = mihomoDraft.dirty;

	useObjectNavigationDirtySections(`user:${userId}`, [
		{
			id: "profile",
			label: "user profile",
			isDirty: () => profileDirty,
			save: saveUserProfile,
			discard: discardUserProfileDraft,
		},
		{
			id: "access",
			label: "access",
			isDirty: () => accessDirty,
			save: applyAccessMatrix,
			discard: discardAccessDraft,
		},
		{
			id: "mihomo-profile",
			label: "Mihomo profile",
			isDirty: () => mihomoProfileDirty,
			isBusy: () => mihomoSavingRef.current,
			save: mihomoDraft.save,
			discard: mihomoDraft.discard,
		},
	]);

	async function applyAccessMatrix(): Promise<boolean> {
		if (runtime.isReadOnly || !adminToken || !userId || !isAccessReady)
			return false;
		setIsApplyingAccess(true);
		setAccessError(null);
		try {
			const items = selectedEndpointIds.map((endpointId) => ({
				endpoint_id: endpointId,
			}));
			const res = await putAdminUserAccess(adminToken, userId, { items });
			await accessQuery.refetch();
			// Refresh local matrix from server response (unless the user edits again).
			setAccessInitForUserId(null);
			pushToast({
				variant: "success",
				message: `Access updated (+${res.created} -${res.deleted})`,
			});
			return true;
		} catch (error) {
			setAccessError(formatError(error));
			return false;
		} finally {
			setIsApplyingAccess(false);
		}
	}
	async function loadSubscriptionPreview(
		nextFormat = subFormat,
		nextMirror = useExternalResourceMirror,
	) {
		setSubFormat(nextFormat);
		setUseExternalResourceMirror(nextMirror);
		updateDemoSubscriptionSearch(nextFormat, nextMirror, true);
		if (isDemoRuntime()) return;
		await loadUserSubscriptionPreview(
			subscriptionToken,
			nextFormat,
			nextMirror,
			formatError,
		);
	}
	const {
		updateSearch: updateDemoSubscriptionSearch,
		closePreview: closeSubscriptionPreview,
	} = useDemoSubscriptionNavigation({
		userId,
		subscriptionToken,
		setFormat: setSubFormat,
		setMirror: setUseExternalResourceMirror,
		setOpen: setSubOpen,
		loadPreview: loadUserSubscriptionPreview,
		formatError,
	});
	async function retryAccessData() {
		await Promise.all([
			nodesQuery.refetch(),
			endpointsQuery.refetch(),
			accessQuery.refetch(),
		]);
	}

	async function saveUserProfile(): Promise<boolean> {
		if (runtime.isReadOnly || !adminToken || !userId) return false;
		const normalizedDisplayName = displayName.trim();
		if (normalizedDisplayName.length === 0) {
			setUserSaveError("Display name is required.");
			return false;
		}
		if (
			resetPolicy === "monthly" &&
			(!Number.isInteger(resetDay) || resetDay < 1 || resetDay > 31)
		) {
			setUserSaveError("Day of month must be between 1 and 31.");
			return false;
		}
		if (
			!Number.isInteger(resetTzOffsetMinutes) ||
			resetTzOffsetMinutes < -720 ||
			resetTzOffsetMinutes > 840
		) {
			setUserSaveError("TZ offset must be between -720 and 840 minutes.");
			return false;
		}

		setIsSavingUser(true);
		setUserSaveError(null);
		try {
			const quotaReset: UserQuotaReset =
				resetPolicy === "monthly"
					? {
							policy: "monthly",
							day_of_month: resetDay,
							tz_offset_minutes: resetTzOffsetMinutes,
						}
					: {
							policy: "unlimited",
							tz_offset_minutes: resetTzOffsetMinutes,
						};
			const savedUser = await patchAdminUser(adminToken, userId, {
				display_name: normalizedDisplayName,
				quota_reset: quotaReset,
			});
			await userQuery.refetch();
			queryClient.setQueryData<AdminUsersResponse>(
				["adminUsers", adminToken],
				(previous) => replaceAdminUser(previous, savedUser),
			);
			void queryClient.invalidateQueries({
				queryKey: ["adminUsers", adminToken],
			});
			pushToast({ variant: "success", message: "User updated" });
			return true;
		} catch (error) {
			setUserSaveError(formatError(error));
			return false;
		} finally {
			setIsSavingUser(false);
		}
	}
	function discardUserProfileDraft() {
		if (!user) return;
		setDisplayName(user.display_name);
		if (user.quota_reset.policy === "monthly") {
			setResetPolicy("monthly");
			setResetDay(user.quota_reset.day_of_month);
		} else {
			setResetPolicy("unlimited");
			setResetDay(1);
		}
		setResetTzOffsetMinutes(user.quota_reset.tz_offset_minutes);
		setUserSaveError(null);
	}
	function discardAccessDraft() {
		setAccessError(null);
		setAccessInitForUserId(null);
	}

	async function confirmResetToken() {
		if (!adminToken || !userId) return;
		const targetUserId = userId;
		setIsResettingToken(true);
		try {
			const result = await resetAdminUserToken(adminToken, targetUserId);
			if (currentUserIdRef.current !== targetUserId) return;
			await userQuery.refetch();
			if (currentUserIdRef.current !== targetUserId) return;
			pushToast({
				variant: "success",
				message: `Subscription token reset: ${result.subscription_token}`,
			});
			setResetTokenOpen(false);
		} catch (error) {
			if (currentUserIdRef.current !== targetUserId) return;
			pushToast({
				variant: "error",
				message: `Failed to reset token: ${formatError(error)}`,
			});
		} finally {
			if (currentUserIdRef.current === targetUserId) {
				setIsResettingToken(false);
			}
		}
	}

	async function confirmResetCredentials() {
		if (!adminToken || !userId) return;
		const targetUserId = userId;
		setIsResettingCredentials(true);
		try {
			const result = await resetAdminUserCredentials(adminToken, targetUserId);
			if (currentUserIdRef.current !== targetUserId) return;
			await userQuery.refetch();
			if (currentUserIdRef.current !== targetUserId) return;
			pushToast({
				variant: "success",
				message: `Credentials reset: epoch=${result.credential_epoch}`,
			});
			setResetCredentialsOpen(false);
		} catch (error) {
			if (currentUserIdRef.current !== targetUserId) return;
			pushToast({
				variant: "error",
				message: `Failed to reset credentials: ${formatError(error)}`,
			});
		} finally {
			if (currentUserIdRef.current === targetUserId) {
				setIsResettingCredentials(false);
			}
		}
	}

	async function confirmDeleteUser() {
		if (!adminToken || !userId) return;
		const targetUserId = userId;
		setIsDeleting(true);
		try {
			await deleteAdminUser(adminToken, targetUserId);
			queryClient.setQueryData<AdminUsersResponse>(
				["adminUsers", adminToken],
				(previous) => removeAdminUser(previous, targetUserId),
			);
			void queryClient.invalidateQueries({
				queryKey: ["adminUsers", adminToken],
			});
			if (currentUserIdRef.current !== targetUserId) return;
			pushToast({ variant: "success", message: "User deleted" });
			navigate({ to: "/users" });
		} catch (error) {
			if (currentUserIdRef.current !== targetUserId) return;
			pushToast({
				variant: "error",
				message: `Failed to delete user: ${formatError(error)}`,
			});
		} finally {
			if (currentUserIdRef.current === targetUserId) {
				setIsDeleting(false);
				setDeleteOpen(false);
			}
		}
	}

	function requestDeleteUser() {
		setDeleteOpen(false);
		requestNavigation(() => {
			void confirmDeleteUser();
		});
	}

	if (adminToken.length === 0) {
		return (
			<PageState
				variant="empty"
				title="Admin token required"
				description="Set an admin token to manage user details."
			/>
		);
	}
	if (usersCapability.unavailable) {
		return (
			<CapabilityUnavailableState
				title="User details unavailable"
				reason={usersCapability.reason}
			/>
		);
	}
	if (userQuery.isLoading && !hasQueryData(userQuery)) {
		return <PageState variant="loading" title="Loading user" />;
	}
	if (
		!hasQueryData(userQuery) &&
		queryIsOfflineBlocked(userQuery, runtime.isOnline)
	) {
		return (
			<PageState
				variant="offline"
				title="Offline cache unavailable"
				description="Open this user once while online to keep the latest profile, access matrix, and quota snapshot available offline."
			/>
		);
	}
	if (userQuery.isError && !hasQueryData(userQuery)) {
		return (
			<QueryErrorState
				title="Failed to load user"
				description={formatError(userQuery.error)}
				error={userQuery.error}
				loading={userQuery.isFetching}
				onRetry={() => userQuery.refetch()}
			/>
		);
	}
	if (!user) {
		return <PageState variant="empty" title="User not found" />;
	}
	const nodeCards = nodesQuery.data?.items ?? [];
	const nodeQuotasByNodeId = new Map(
		(nodeQuotasQuery.data?.items ?? []).map((quota) => [quota.node_id, quota]),
	);
	const nodeQuotaStatusByNodeId = new Map(
		(nodeQuotaStatusQuery.data?.items ?? []).map((item) => [
			item.node_id,
			item,
		]),
	);
	const unreachableNodeIds = new Set(
		nodeQuotaStatusQuery.data?.unreachable_nodes ?? [],
	);

	function accessNodeRemainingText(nodeId: string): string {
		if (nodeQuotaStatusQuery.isLoading) return "Remaining: loading...";
		if (nodeQuotaStatusQuery.isError) return "Remaining: unavailable";
		if (unreachableNodeIds.has(nodeId)) return "Remaining: unreachable";

		const item = nodeQuotaStatusByNodeId.get(nodeId);
		if (!item) return "Remaining: unknown";

		if (item.quota_limit_bytes === 0) return "Remaining: unlimited";
		return `Remaining: ${formatQuotaBytesHuman(item.remaining_bytes)}`;
	}
	const cachedReadQueries = [
		userQuery,
		mihomoProfileQuery,
		nodesQuery,
		endpointsQuery,
		accessQuery,
		nodeQuotasQuery,
		nodeQuotaStatusQuery,
		clientDevicesQuery,
		ipUsageQuery,
		trafficQuery,
	];
	const latestSyncedAt = latestQueryDataUpdatedAt(cachedReadQueries);
	const showCachedBanner =
		latestSyncedAt !== null &&
		(hasQueryData(userQuery) ||
			hasQueryData(accessQuery) ||
			hasQueryData(nodeQuotaStatusQuery)) &&
		(!runtime.isOnline || cachedReadQueries.some((query) => query.isError));

	return (
		<div className="space-y-6">
			<PageHeader
				title={user.display_name}
				description="Manage profile, access, quota status, and usage details"
				actions={
					<div className="flex items-center gap-2">
						<Button
							variant="ghost"
							disabled={runtime.isReadOnly}
							onClick={() => setResetTokenOpen(true)}
						>
							Reset token
						</Button>
						<Button
							variant="ghost"
							disabled={runtime.isReadOnly}
							onClick={() => setResetCredentialsOpen(true)}
						>
							Reset credentials
						</Button>
						<Button
							variant="danger"
							disabled={runtime.isReadOnly}
							onClick={() => setDeleteOpen(true)}
						>
							Delete user
						</Button>
					</div>
				}
			/>
			{showCachedBanner ? (
				<ReadStateBanner
					tone={!runtime.isOnline ? "warning" : "info"}
					variant="inline"
					dismissible
					errors={cachedReadQueries.map((query) => query.error)}
					title={
						!runtime.isOnline
							? "Offline user snapshot"
							: "Showing cached user data"
					}
					description={`Last successful sync: ${formatSyncTimestamp(latestSyncedAt)}.`}
				/>
			) : null}

			<ModuleTabsLayout
				options={USER_TAB_OPTIONS}
				value={tab}
				onValueChange={(value) => setTab(value as UserDetailsTab)}
				ariaLabel="User detail sections"
			>
				<ModuleTabsPanel value="user" keepMounted>
					<div className="space-y-6">
						<section
							aria-labelledby="user-profile-heading"
							className="xp-card p-4 space-y-4"
						>
							<h3 id="user-profile-heading" className="font-semibold">
								User profile
							</h3>
							<div className="xp-field-stack gap-2">
								<span className="text-sm font-medium">Display name</span>
								<Input
									aria-label="Display name"
									className={inputClassName}
									value={displayName}
									onChange={(event) => setDisplayName(event.target.value)}
								/>
							</div>
							<div className="grid gap-3 md:grid-cols-3">
								<div className="xp-field-stack gap-2">
									<span className="text-sm font-medium">
										Quota reset policy
									</span>
									<Select
										value={resetPolicy}
										onValueChange={(value) =>
											setResetPolicy(value as "monthly" | "unlimited")
										}
									>
										<SelectTrigger
											className={selectClassName}
											aria-label="Quota reset policy"
										>
											<SelectValue />
										</SelectTrigger>
										<SelectContent>
											<SelectItem value="monthly">monthly</SelectItem>
											<SelectItem value="unlimited">unlimited</SelectItem>
										</SelectContent>
									</Select>
								</div>
								<div className="xp-field-stack gap-2">
									<span className="text-sm font-medium">Day of month</span>
									<Input
										type="number"
										className={inputClassName}
										min={1}
										max={31}
										disabled={resetPolicy !== "monthly"}
										value={resetDay}
										onChange={(event) =>
											setResetDay(Number(event.target.value || "1"))
										}
									/>
								</div>
								<div className="xp-field-stack gap-2">
									<span className="text-sm font-medium">
										TZ offset (minutes)
									</span>
									<Input
										type="number"
										className={inputClassName}
										value={resetTzOffsetMinutes}
										onChange={(event) =>
											setResetTzOffsetMinutes(Number(event.target.value || "0"))
										}
									/>
								</div>
							</div>
							<div className="flex items-center gap-3 text-sm">
								<span className="font-medium">User ID:</span>
								<span className="font-mono">{user.user_id}</span>
							</div>
							<div className="flex items-center gap-3 text-sm">
								<span className="font-medium">Subscription token:</span>
								<span className="font-mono break-all">
									{user.subscription_token}
								</span>
							</div>
							{userSaveError ? (
								<Alert tone="error" className="px-4 py-2">
									{userSaveError}
								</Alert>
							) : null}
							<div>
								<Button
									onClick={saveUserProfile}
									loading={isSavingUser}
									disabled={runtime.isReadOnly}
								>
									Save user
								</Button>
							</div>
						</section>
						<section
							aria-labelledby="mihomo-config-heading"
							className="xp-card p-4 space-y-4"
						>
							<h3 id="mihomo-config-heading" className="font-semibold">
								Mihomo configuration
							</h3>
							<div className="space-y-3">
								<div className="flex flex-wrap items-end gap-3">
									<SubscriptionFormatSegmentedControl
										className="w-full sm:w-auto"
										onValueChange={(value) => {
											setSubFormat(value);
											updateDemoSubscriptionSearch(
												value,
												value === "mihomo" && useExternalResourceMirror,
											);
										}}
										testId="subscription-format"
										value={subFormat}
									/>
									{subFormat === "mihomo" ? (
										<SubscriptionResourceMirrorToggle
											checked={useExternalResourceMirror}
											onCheckedChange={(checked) => {
												setUseExternalResourceMirror(checked);
												updateDemoSubscriptionSearch(subFormat, checked);
											}}
										/>
									) : null}
									<CopyButton
										text={subscriptionUrl}
										label="Copy URL"
										ariaLabel="Copy subscription URL"
										className="self-end"
									/>
									<Button
										className="self-end"
										data-testid="subscription-fetch"
										iconLeft={<Icon name="tabler:cloud-download" />}
										loading={subLoading}
										disabled={runtime.isReadOnly}
										onClick={async () => {
											setSubOpen(true);
											await loadSubscriptionPreview();
										}}
									>
										Fetch
									</Button>
								</div>
							</div>
							<div className="border-t border-border/70 pt-4 space-y-3">
								{mihomoProfileQuery.isLoading ? (
									<div className="text-xs text-muted-foreground">
										Loading profile…
									</div>
								) : null}
								{mihomoProfileQuery.isError ? (
									<Alert tone="error" className="px-4 py-2">
										{formatError(mihomoProfileQuery.error)}
									</Alert>
								) : null}
								<MihomoProfileEditor
									userName={user.display_name}
									userId={user.user_id}
									profile={mihomoDraft.baseline}
									draft={mihomoDraft.draft}
									dirty={mihomoDraft.dirty}
									isSaving={mihomoDraft.isSaving}
									isVerifying={mihomoDraft.isVerifying}
									readOnly={runtime.isReadOnly}
									error={mihomoDraft.error}
									saveFeedback={mihomoDraft.saveFeedback}
									storageError={mihomoDraft.storageError}
									conflict={mihomoDraft.conflict}
									isLoaded={
										mihomoDraft.isLoaded &&
										mihomoProfileQuery.isFetchedAfterMount &&
										!mihomoProfileQuery.isFetching
									}
									adminToken={adminToken}
									importAvailable={enabledFor(mihomoImportCapability)}
									onChange={mihomoDraft.setField}
									onSave={mihomoDraft.save}
									onVerify={mihomoDraft.verify}
									onContinueDraft={mihomoDraft.continueDraft}
									onUseServer={mihomoDraft.useServer}
								/>
							</div>
						</section>
						<div className="xp-card p-4 space-y-3">
							<h3 className="font-semibold">Node quotas</h3>
							<div className="rounded-xl border border-border/70 bg-muted/35 px-4 py-2 text-sm">
								Node quota editing is currently unavailable in this view.
							</div>
							{nodesQuery.isLoading && !hasQueryData(nodesQuery) ? (
								<PageState variant="loading" title="Loading nodes" />
							) : null}
							{nodesQuery.isError && !hasQueryData(nodesQuery) ? (
								<PageState
									variant="error"
									title="Failed to load nodes"
									description={formatError(nodesQuery.error)}
								/>
							) : null}
							{nodeQuotasQuery.isLoading && !hasQueryData(nodeQuotasQuery) ? (
								<PageState variant="loading" title="Loading node quotas" />
							) : null}
							{nodeQuotasQuery.isError && !hasQueryData(nodeQuotasQuery) ? (
								<PageState
									variant="error"
									title="Failed to load node quotas"
									description={formatError(nodeQuotasQuery.error)}
								/>
							) : null}
							{!nodeQuotasQuery.isLoading && !nodeQuotasQuery.isError
								? nodeCards.map((node) => {
										const quota = nodeQuotasByNodeId.get(node.node_id);
										return (
											<div
												key={node.node_id}
												className="flex items-center justify-between rounded-2xl border border-border/70 p-3"
											>
												<div>
													<div className="font-medium">{node.node_name}</div>
													<div className="text-xs opacity-70 font-mono">
														{node.node_id}
													</div>
												</div>
												<NodeQuotaEditor
													value={quota?.quota_limit_bytes ?? 0}
													onApply={() => Promise.resolve()}
													disabled
												/>
											</div>
										);
									})
								: null}
						</div>
					</div>
				</ModuleTabsPanel>
				<ModuleTabsPanel value="access">
					<div className="space-y-4">
						<div className="flex items-center justify-between">
							<div className="text-sm opacity-70">
								Selected endpoints: {selectedEndpointIds.length}
							</div>
							<Button
								onClick={applyAccessMatrix}
								loading={isApplyingAccess}
								disabled={!isAccessReady || runtime.isReadOnly}
							>
								Apply access
							</Button>
						</div>
						{accessError ? (
							<Alert tone="error" className="px-4 py-2">
								{accessError}
							</Alert>
						) : null}
						{accessSelectionHints.length > 0 ? (
							<output
								aria-live="polite"
								className="flex items-start gap-2 rounded-lg border border-border/70 bg-muted/30 px-3 py-2 text-xs leading-5 text-muted-foreground"
							>
								<Icon
									name="tabler:info-circle"
									size={16}
									className="mt-0.5 shrink-0 text-primary"
								/>
								<div className="space-y-0.5">
									{accessSelectionHints.map((hint) => (
										<p key={hint}>{hint}</p>
									))}
								</div>
							</output>
						) : null}
						{isAccessDataLoading &&
						(!hasQueryData(nodesQuery) ||
							!hasQueryData(endpointsQuery) ||
							!hasQueryData(accessQuery)) ? (
							<PageState variant="loading" title="Loading access matrix" />
						) : null}
						{accessDataError &&
						(!hasQueryData(nodesQuery) ||
							!hasQueryData(endpointsQuery) ||
							!hasQueryData(accessQuery)) ? (
							<div className="space-y-3">
								<PageState
									variant="error"
									title="Failed to load access matrix"
									description={accessDataError}
								/>
								<Button variant="ghost" onClick={() => void retryAccessData()}>
									Retry access data
								</Button>
							</div>
						) : null}
						{!isAccessDataLoading && !accessDataError ? (
							<AccessMatrix
								nodes={(nodesQuery.data?.items ?? []).map((node) => ({
									nodeId: node.node_id,
									label: node.node_name,
									details: (
										<div className="space-y-0.5">
											<div className="text-xs text-muted-foreground">
												{accessNodeRemainingText(node.node_id)}
											</div>
										</div>
									),
								}))}
								protocols={USER_ACCESS_PROTOCOLS.map((protocol) => ({
									protocolId: protocol.protocolId,
									label: protocol.label,
								}))}
								cells={cells}
								disabled={
									isAccessDataLoading || !isAccessReady || runtime.isReadOnly
								}
								onToggleCell={(nodeId, protocolId) =>
									toggleCell(nodeId, protocolId as SupportedProtocolId)
								}
								onToggleRow={toggleRow}
								onToggleColumn={(protocolId) =>
									toggleColumn(protocolId as SupportedProtocolId)
								}
								onToggleAll={toggleAll}
								onToggleCellEndpoint={(
									nodeId,
									protocolId,
									endpointId,
									checked,
								) =>
									toggleCellEndpoint(
										nodeId,
										protocolId as SupportedProtocolId,
										endpointId,
										checked,
									)
								}
							/>
						) : null}
					</div>
				</ModuleTabsPanel>
				<ModuleTabsPanel value="traffic">
					<div className="space-y-4">
						{trafficQuery.isLoading && !trafficDisplay.data ? (
							<PageState
								variant="loading"
								title="Loading traffic"
								description="Fetching actual user traffic across the selected nodes."
							/>
						) : null}
						{!trafficDisplay.data &&
						queryIsOfflineBlocked(trafficQuery, runtime.isOnline) ? (
							<PageState
								variant="offline"
								title="Offline traffic cache unavailable"
								description="Open this tab while online to keep the latest traffic report available offline."
								action={trafficNodeSelector}
							/>
						) : null}
						{trafficQuery.isError &&
						!trafficDisplay.data &&
						!queryIsOfflineBlocked(trafficQuery, runtime.isOnline) ? (
							<QueryErrorState
								title="Failed to load traffic"
								description={formatError(trafficQuery.error)}
								error={trafficQuery.error}
								loading={trafficQuery.isFetching}
								onRetry={() => trafficQuery.refetch()}
								beforeRetry={trafficNodeSelector}
							/>
						) : null}
						{trafficQuery.isError && trafficDisplay.data ? (
							<QueryRefreshError
								title="Traffic refresh failed"
								description={formatError(trafficQuery.error)}
								error={trafficQuery.error}
								loading={trafficQuery.isFetching}
								onRetry={() => trafficQuery.refetch()}
							/>
						) : null}
						{trafficDisplay.data ? (
							<TrafficView
								report={{
									...trafficDisplay.data.traffic,
									partial:
										trafficDisplay.data.traffic.partial ||
										trafficDisplay.data.partial,
									warnings: [
										...trafficDisplay.data.traffic.warnings,
										...(trafficDisplay.data.unreachable_nodes.length > 0
											? [
													`Unreachable nodes: ${trafficDisplay.data.unreachable_nodes.join(", ")}`,
												]
											: []),
									],
								}}
								window={trafficDisplay.displayWindow ?? prefs.trafficWindow}
								onWindowChange={(next) => prefs.setTrafficWindow(next)}
								isFetching={trafficQuery.isFetching}
								isWindowPending={trafficDisplay.isWindowPending}
								showTitle={false}
								nodeSelector={trafficNodeSelector}
							/>
						) : null}
					</div>
				</ModuleTabsPanel>
				<ModuleTabsPanel value="usageDetails">
					<div className="space-y-4">
						{ipUsageQuery.isLoading && !ipUsageDisplay.data ? (
							<PageState
								variant="loading"
								title="Loading usage details"
								description="Fetching minute-level inbound IP usage grouped by node."
							/>
						) : null}
						{!ipUsageDisplay.data &&
						queryIsOfflineBlocked(ipUsageQuery, runtime.isOnline) ? (
							<PageState
								variant="offline"
								title="Offline usage cache unavailable"
								description="Open this usage tab while online to keep the latest inbound IP timeline available offline."
							/>
						) : null}
						{ipUsageQuery.isError &&
						!ipUsageDisplay.data &&
						!queryIsOfflineBlocked(ipUsageQuery, runtime.isOnline) ? (
							<QueryErrorState
								title="Failed to load usage details"
								description={formatError(ipUsageQuery.error)}
								error={ipUsageQuery.error}
								loading={ipUsageQuery.isFetching}
								onRetry={() => ipUsageQuery.refetch()}
							/>
						) : null}
						{ipUsageQuery.isError && ipUsageDisplay.data ? (
							<QueryRefreshError
								title="Usage details refresh failed"
								description={formatError(ipUsageQuery.error)}
								error={ipUsageQuery.error}
								loading={ipUsageQuery.isFetching}
								onRetry={() => ipUsageQuery.refetch()}
							/>
						) : null}
						{ipUsageDisplay.data?.partial ? (
							<Alert tone="warning" className="px-4 py-2">
								<div className="space-y-1">
									<div>Usage details are partial.</div>
									<div className="font-mono text-xs">
										Unreachable nodes:{" "}
										{ipUsageDisplay.data.unreachable_nodes.join(", ")}
									</div>
								</div>
							</Alert>
						) : null}
						{ipUsageDisplay.data ? (
							usageGroups.length > 0 ? (
								<div className="space-y-4">
									<div className="overflow-x-auto">
										<div
											className="inline-flex min-w-max items-center gap-1 rounded-2xl border border-border/70 bg-card p-1 shadow-sm"
											role="tablist"
											aria-label="Usage detail nodes"
										>
											{usageGroups.map((group) => {
												const selected =
													group.node.node_id === activeUsageGroup?.node.node_id;
												const label =
													usageTabLabels.get(group.node.node_id) ??
													group.node.node_name;
												return (
													<Button
														key={group.node.node_id}
														type="button"
														size="sm"
														variant={selected ? "primary" : "ghost"}
														role="tab"
														aria-selected={selected}
														title={`${group.node.node_name} · ${group.node.node_id}`}
														onClick={() =>
															setActiveUsageNodeId(group.node.node_id)
														}
													>
														{label}
													</Button>
												);
											})}
										</div>
									</div>
									{activeUsageGroup ? (
										<IpUsageView
											title={`Usage details · ${activeUsageGroup.node.node_name}`}
											description={`${activeUsageGroup.node.node_id} · ${
												activeUsageGroup.node.access_host ||
												activeUsageGroup.node.api_base_url ||
												"local node"
											}`}
											window={ipUsageDisplay.displayWindow ?? ipUsageWindow}
											geoSource={activeUsageGroup.geo_source}
											onWindowChange={setIpUsageWindow}
											report={activeUsageGroup}
											isFetching={ipUsageQuery.isFetching}
											isWindowPending={ipUsageDisplay.isWindowPending}
											emptyTitle="No inbound IP activity for this node"
										/>
									) : null}
								</div>
							) : ipUsageDisplay.data.partial ? (
								<PageState
									variant="empty"
									title="Usage details unavailable"
									description="All nodes for this user's inbound IP usage are currently unreachable."
								/>
							) : (
								<PageState
									variant="empty"
									title="No usage groups"
									description="This user has no active node memberships to aggregate inbound IP usage from."
								/>
							)
						) : null}
					</div>
				</ModuleTabsPanel>
				<ModuleTabsPanel value="quotaStatus">
					<div className="xp-card p-4 space-y-3">
						{nodeQuotaStatusQuery.isLoading &&
						!hasQueryData(nodeQuotaStatusQuery) ? (
							<PageState variant="loading" title="Loading quota status" />
						) : null}
						{!hasQueryData(nodeQuotaStatusQuery) &&
						queryIsOfflineBlocked(nodeQuotaStatusQuery, runtime.isOnline) ? (
							<PageState
								variant="offline"
								title="Offline quota cache unavailable"
								description="Open the quota status tab while online to keep the latest remaining-quota snapshot available offline."
							/>
						) : null}
						{nodeQuotaStatusQuery.isError &&
						!hasQueryData(nodeQuotaStatusQuery) ? (
							<QueryErrorState
								title="Failed to load quota status"
								description={formatError(nodeQuotaStatusQuery.error)}
								error={nodeQuotaStatusQuery.error}
								loading={nodeQuotaStatusQuery.isFetching}
								onRetry={() => nodeQuotaStatusQuery.refetch()}
							/>
						) : null}
						{nodeQuotaStatusQuery.data?.partial ? (
							<Alert tone="warning" className="px-4 py-2">
								<div className="space-y-1">
									<div>Quota status is partial.</div>
									<div className="font-mono text-xs">
										Unreachable nodes:{" "}
										{nodeQuotaStatusQuery.data.unreachable_nodes.join(", ")}
									</div>
								</div>
							</Alert>
						) : null}
						{(nodeQuotaStatusQuery.data?.items ?? []).map((item) => {
							const isUnlimited = item.quota_limit_bytes === 0;
							const quotaLimitText = isUnlimited
								? "unlimited"
								: formatQuotaBytesHuman(item.quota_limit_bytes);
							const remainingText = isUnlimited
								? "unlimited"
								: formatQuotaBytesHuman(item.remaining_bytes);
							return (
								<div
									key={`${item.node_id}::${item.user_id}`}
									className="rounded-2xl border border-border/70 p-3 space-y-1"
								>
									<div className="font-medium">{item.node_id}</div>
									<div className="text-sm">
										Used {formatQuotaBytesHuman(item.used_bytes)} /{" "}
										{quotaLimitText}
									</div>
									<div className="text-sm opacity-70">
										Remaining: {remainingText}
									</div>
								</div>
							);
						})}
					</div>
				</ModuleTabsPanel>
				<ModuleTabsPanel value="devices">
					<div className="xp-card p-4 space-y-3">
						<div>
							<h3 className="font-semibold">Client devices</h3>
							<p className="text-sm opacity-70">
								A device shows up here after it pulls its projection. The log is
								kept in this node's memory, so a restart forgets it and the next
								pull puts the device back.
							</p>
						</div>
						{clientDevicesQuery.isLoading &&
						!hasQueryData(clientDevicesQuery) ? (
							<PageState variant="loading" title="Loading client devices" />
						) : null}
						{!hasQueryData(clientDevicesQuery) &&
						queryIsOfflineBlocked(clientDevicesQuery, runtime.isOnline) ? (
							<PageState
								variant="offline"
								title="Offline device list unavailable"
								description="Open the devices tab while online to keep the latest device list available offline."
							/>
						) : null}
						{clientDevicesQuery.isError && !hasQueryData(clientDevicesQuery) ? (
							<QueryErrorState
								title="Failed to load client devices"
								description={formatError(clientDevicesQuery.error)}
								error={clientDevicesQuery.error}
								loading={clientDevicesQuery.isFetching}
								onRetry={() => clientDevicesQuery.refetch()}
							/>
						) : null}
						{(clientDevicesQuery.data?.devices ?? []).length === 0 &&
						hasQueryData(clientDevicesQuery) ? (
							<PageState
								variant="empty"
								title="No client devices yet"
								description="Nothing has pulled its projection from this node since it started."
							/>
						) : null}
						{(clientDevicesQuery.data?.devices ?? []).map((device) => (
							<div
								key={device.device_id}
								className="rounded-2xl border border-border/70 p-3 space-y-1"
							>
								<div className="font-mono text-sm">{device.device_id}</div>
								<div className="text-sm">{`Version ${device.version}`}</div>
								<div className="text-sm opacity-70">
									First seen {formatClientDeviceTimestamp(device.first_seen_at)}
								</div>
								<div className="text-sm opacity-70">
									Last pull{" "}
									{formatClientDeviceTimestamp(device.last_success_at)}
								</div>
							</div>
						))}
					</div>
				</ModuleTabsPanel>
			</ModuleTabsLayout>

			<SubscriptionPreviewDialog
				open={isCurrentTransientState && subOpen}
				onClose={closeSubscriptionPreview}
				subscriptionUrl={subscriptionUrl}
				format={subFormat}
				loading={subLoading}
				content={subText}
				error={subError}
				onFormatChange={loadSubscriptionPreview}
				externalResourceMirror={useExternalResourceMirror}
				onExternalResourceMirrorChange={(checked) =>
					loadSubscriptionPreview(subFormat, checked)
				}
			/>
			<ConfirmDialog
				open={isCurrentTransientState && resetTokenOpen}
				title="Reset subscription token"
				description="This invalidates the old token immediately."
				confirmLabel={isResettingToken ? "Resetting..." : "Reset"}
				cancelLabel="Cancel"
				onCancel={() => setResetTokenOpen(false)}
				onConfirm={confirmResetToken}
			/>

			<ConfirmDialog
				open={isCurrentTransientState && resetCredentialsOpen}
				title="Reset credentials"
				description="This rotates derived credentials for the user (VLESS UUID / SS2022 user PSK)."
				confirmLabel={isResettingCredentials ? "Resetting..." : "Reset"}
				cancelLabel="Cancel"
				onCancel={() => setResetCredentialsOpen(false)}
				onConfirm={confirmResetCredentials}
			/>

			<ConfirmDialog
				open={isCurrentTransientState && deleteOpen}
				title="Delete user"
				description="This cannot be undone."
				cancelLabel="Cancel"
				onCancel={() => setDeleteOpen(false)}
				footer={
					<div className="flex justify-end gap-2">
						<Button
							variant="secondary"
							disabled={isDeleting}
							onClick={() => setDeleteOpen(false)}
						>
							Cancel
						</Button>
						<Button
							variant="danger"
							disabled={isDeleting || runtime.isReadOnly}
							onClick={requestDeleteUser}
						>
							{isDeleting ? "Deleting..." : "Delete"}
						</Button>
					</div>
				}
			/>

			<div className="text-xs text-muted-foreground">
				Tip: use the Access tab to control endpoint membership directly in
				user/node/endpoint mode.
			</div>
			<Button asChild variant="ghost" size="sm">
				<Link
					to="/users"
					onClick={(event) => {
						event.preventDefault();
						requestNavigation(() => {
							void navigate({ to: "/users" });
						});
					}}
				>
					Back to users
				</Link>
			</Button>
		</div>
	);
}
