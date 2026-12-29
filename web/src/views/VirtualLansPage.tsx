import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { Link } from "@tanstack/react-router";
import { useState } from "react";

import { Alert } from "@/components/ui/alert";
import { Badge } from "@/components/ui/badge";
import {
	Card,
	CardContent,
	CardDescription,
	CardHeader,
	CardTitle,
} from "@/components/ui/card";
import {
	Dialog,
	DialogContent,
	DialogDescription,
	DialogFooter,
	DialogHeader,
	DialogTitle,
} from "@/components/ui/dialog";
import { Input } from "@/components/ui/input";
import { Label } from "@/components/ui/label";
import {
	Select,
	SelectContent,
	SelectItem,
	SelectTrigger,
	SelectValue,
} from "@/components/ui/select";

import { fetchAdminNodes } from "../api/adminNodes";
import { fetchAdminUsers } from "../api/adminUsers";
import {
	type AdminVirtualLanSummary,
	createAdminVirtualLan,
	deleteAdminVirtualLan,
	fetchAdminVirtualLanCandidates,
	fetchAdminVirtualLans,
} from "../api/adminVirtualLans";
import { isBackendApiError } from "../api/backendError";
import { useApiCapability } from "../api/useApiCompatibility";
import { Button } from "../components/Button";
import { ConfirmDialog } from "../components/ConfirmDialog";
import { CopyButton } from "../components/CopyButton";
import { TableCell } from "../components/DataTable";
import { Icon } from "../components/Icon";
import { PageHeader } from "../components/PageHeader";
import { CapabilityUnavailableState, PageState } from "../components/PageState";
import {
	ResourceTable,
	type ResourceTableHeader,
} from "../components/ResourceTable";
import { useToast } from "../components/Toast";
import { readAdminToken } from "../components/auth";
import { useAppRuntime } from "../offline/appRuntime";

function formatApiError(error: unknown): string {
	if (isBackendApiError(error)) {
		const code = error.code ? ` ${error.code}` : "";
		return `${error.status}${code}: ${error.message}`;
	}
	if (error instanceof Error) return error.message;
	return String(error);
}

function truncateKey(key: string): string {
	return key.length > 16 ? `${key.slice(0, 8)}...${key.slice(-6)}` : key;
}

const vlanHeaders: ResourceTableHeader[] = [
	{ key: "name", label: "Virtual LAN" },
	{ key: "hub", label: "Hub node" },
	{ key: "pools", label: "Address pools" },
	{ key: "mtu", label: "MTU", align: "right" },
	{ key: "peers", label: "Peers", align: "right" },
	{ key: "actions", label: "Actions", align: "right" },
];

const candidateHeaders: ResourceTableHeader[] = [
	{ key: "user", label: "User" },
	{ key: "peer", label: "Peer / version" },
	{ key: "key", label: "Public key" },
	{ key: "nodes", label: "Observed nodes" },
	{ key: "seen", label: "Last seen" },
];

export function VirtualLansPage() {
	const adminToken = readAdminToken();
	const runtime = useAppRuntime();
	const queryClient = useQueryClient();
	const { pushToast } = useToast();
	const vlanCapability = useApiCapability("admin.virtual-lan-v1");
	const nodesCapability = useApiCapability("admin.nodes");
	const usersCapability = useApiCapability("admin.users");

	const [createOpen, setCreateOpen] = useState(false);
	const [vlanId, setVlanId] = useState("");
	const [vlanName, setVlanName] = useState("");
	const [hubNodeId, setHubNodeId] = useState("");
	const [ipv4Cidr, setIpv4Cidr] = useState("100.64.10.0/24");
	const [ipv6Cidr, setIpv6Cidr] = useState("");
	const [payloadMtu, setPayloadMtu] = useState("1380");
	const [createError, setCreateError] = useState<string | null>(null);
	const [deleteTarget, setDeleteTarget] =
		useState<AdminVirtualLanSummary | null>(null);

	const vlansQuery = useQuery({
		queryKey: ["adminVirtualLans", adminToken],
		enabled: adminToken.length > 0 && vlanCapability.available,
		queryFn: ({ signal }) => fetchAdminVirtualLans(adminToken, signal),
	});
	const nodesQuery = useQuery({
		queryKey: ["adminNodes", adminToken],
		enabled: adminToken.length > 0 && nodesCapability.available,
		queryFn: ({ signal }) => fetchAdminNodes(adminToken, signal),
	});
	const usersQuery = useQuery({
		queryKey: ["adminUsers", adminToken],
		enabled: adminToken.length > 0 && usersCapability.available,
		queryFn: ({ signal }) => fetchAdminUsers(adminToken, signal),
	});
	const candidatesQuery = useQuery({
		queryKey: ["adminVirtualLanCandidates", adminToken],
		enabled: adminToken.length > 0 && vlanCapability.available,
		queryFn: ({ signal }) =>
			fetchAdminVirtualLanCandidates(adminToken, undefined, signal),
	});

	const nodes = nodesQuery.data?.items ?? [];
	const users = usersQuery.data?.items ?? [];
	const nodeMap = new Map(
		nodes.map((node) => [node.node_id, node.node_name || node.node_id]),
	);
	const userMap = new Map(
		users.map((user) => [user.user_id, user.display_name || user.user_id]),
	);

	const createMutation = useMutation({
		mutationFn: async () => {
			const mtu = Number.parseInt(payloadMtu, 10);
			if (Number.isNaN(mtu) || mtu < 1280 || mtu > 1400) {
				throw new Error("Payload MTU must be between 1280 and 1400.");
			}
			const trimmedHub = hubNodeId.trim() || nodes[0]?.node_id || "";
			if (!trimmedHub) throw new Error("Select a Hub node.");
			return createAdminVirtualLan(adminToken, {
				vlan_id: vlanId.trim(),
				name: vlanName.trim(),
				hub_node_id: trimmedHub,
				virtual_ipv4_cidr: ipv4Cidr.trim() || undefined,
				virtual_ipv6_cidr: ipv6Cidr.trim() || undefined,
				payload_mtu: mtu,
			});
		},
		onSuccess: (vlan) => {
			setCreateOpen(false);
			setCreateError(null);
			setVlanId("");
			setVlanName("");
			setIpv6Cidr("");
			queryClient.invalidateQueries({
				queryKey: ["adminVirtualLans", adminToken],
			});
			pushToast({
				variant: "success",
				message: `Created Virtual LAN ${vlan.vlan_id}.`,
			});
		},
		onError: (error) => {
			setCreateError(formatApiError(error));
		},
	});

	const deleteMutation = useMutation({
		mutationFn: (id: string) => deleteAdminVirtualLan(adminToken, id),
		onSuccess: (_void, id) => {
			setDeleteTarget(null);
			queryClient.invalidateQueries({
				queryKey: ["adminVirtualLans", adminToken],
			});
			pushToast({
				variant: "success",
				message: `Deleted Virtual LAN ${id}.`,
			});
		},
		onError: (error) => {
			pushToast({ variant: "error", message: formatApiError(error) });
		},
	});

	if (!adminToken) {
		return (
			<PageState
				variant="empty"
				title="Admin token required"
				description="Set an admin token to manage Virtual LANs."
			/>
		);
	}
	if (vlanCapability.unavailable) {
		return (
			<CapabilityUnavailableState
				title="Virtual LANs unavailable"
				reason={vlanCapability.reason}
			/>
		);
	}
	if (vlansQuery.isLoading) {
		return <PageState variant="loading" title="Loading Virtual LANs" />;
	}
	if (vlansQuery.isError) {
		return (
			<PageState
				variant="error"
				title="Failed to load Virtual LANs"
				description={formatApiError(vlansQuery.error)}
				error={vlansQuery.error}
				action={
					<Button variant="secondary" onClick={() => vlansQuery.refetch()}>
						Retry
					</Button>
				}
			/>
		);
	}

	const vlans = vlansQuery.data?.items ?? [];
	const candidatesData = candidatesQuery.data;
	const candidates = candidatesData?.items ?? [];

	return (
		<div className="space-y-6">
			<PageHeader
				title="Virtual LANs"
				description={
					"Hub-relayed L3 overlay networks, device enrollments, " +
					"and exported remote subnets."
				}
				actions={
					<>
						<Button
							variant="secondary"
							loading={vlansQuery.isFetching || candidatesQuery.isFetching}
							iconLeft={<Icon name="tabler:refresh" size={16} />}
							onClick={() => {
								vlansQuery.refetch();
								candidatesQuery.refetch();
							}}
						>
							Refresh
						</Button>
						<Button
							disabled={runtime.isReadOnly}
							iconLeft={<Icon name="tabler:plus" size={16} />}
							onClick={() => {
								setCreateError(null);
								if (!hubNodeId && nodes[0]) setHubNodeId(nodes[0].node_id);
								setCreateOpen(true);
							}}
						>
							New Virtual LAN
						</Button>
					</>
				}
			/>

			{vlans.length === 0 ? (
				<PageState
					variant="empty"
					title="No Virtual LANs configured"
					description="Create a Virtual LAN anchored to an xp-proxy host node."
					action={
						<Button
							disabled={runtime.isReadOnly}
							onClick={() => {
								setCreateError(null);
								if (!hubNodeId && nodes[0]) setHubNodeId(nodes[0].node_id);
								setCreateOpen(true);
							}}
						>
							Create Virtual LAN
						</Button>
					}
				/>
			) : (
				<Card>
					<CardHeader className="pb-3">
						<CardTitle>Networks</CardTitle>
						<CardDescription>
							Select a Virtual LAN to enroll peers, approve candidates, or
							configure exported subnets.
						</CardDescription>
					</CardHeader>
					<CardContent className="p-0">
						<ResourceTable
							ariaLabel="Virtual LANs"
							headers={vlanHeaders}
							tableClassName="w-full"
						>
							{vlans.map((vlan) => (
								<tr key={vlan.vlan_id}>
									<TableCell>
										<Link
											to="/virtual-lans/$vlanId"
											params={{ vlanId: vlan.vlan_id }}
											className="font-medium text-foreground hover:underline"
										>
											{vlan.name}
										</Link>
										<div className="font-mono text-xs text-muted-foreground">
											{vlan.vlan_id}
										</div>
									</TableCell>
									<TableCell>
										<div className="text-sm">
											{nodeMap.get(vlan.hub_node_id) ?? vlan.hub_node_id}
										</div>
										<div className="font-mono text-xs text-muted-foreground">
											{vlan.hub_node_id}
										</div>
									</TableCell>
									<TableCell>
										<div className="flex flex-wrap gap-1">
											{vlan.virtual_ipv4_cidr ? (
												<Badge variant="outline" className="font-mono text-xs">
													{vlan.virtual_ipv4_cidr}
												</Badge>
											) : null}
											{vlan.virtual_ipv6_cidr ? (
												<Badge variant="outline" className="font-mono text-xs">
													{vlan.virtual_ipv6_cidr}
												</Badge>
											) : null}
										</div>
									</TableCell>
									<TableCell className="text-right font-mono text-xs">
										{vlan.payload_mtu}
									</TableCell>
									<TableCell className="text-right font-mono text-xs">
										{vlan.peer_count}
									</TableCell>
									<TableCell className="text-right">
										<div className="flex justify-end gap-1.5">
											<Button asChild variant="secondary" size="sm">
												<Link
													to="/virtual-lans/$vlanId"
													params={{ vlanId: vlan.vlan_id }}
												>
													Manage
												</Link>
											</Button>
											<Button
												variant="ghost"
												size="sm"
												disabled={runtime.isReadOnly}
												aria-label={`Delete ${vlan.vlan_id}`}
												onClick={() => setDeleteTarget(vlan)}
											>
												<Icon name="tabler:trash" size={16} />
											</Button>
										</div>
									</TableCell>
								</tr>
							))}
						</ResourceTable>
					</CardContent>
				</Card>
			)}

			<Card>
				<CardHeader className="pb-3">
					<CardTitle>Observed Peer Candidates</CardTitle>
					<CardDescription>
						Device public keys seen on subscription pulls across cluster nodes.
						Open a Virtual LAN to approve and enroll them.
					</CardDescription>
				</CardHeader>
				<CardContent className="space-y-3">
					{candidatesData?.partial ||
					(candidatesData?.unreachable_nodes.length ?? 0) > 0 ? (
						<Alert as="output" tone="warning" className="text-sm">
							Partial candidate view: unreachable nodes{" "}
							<span className="font-mono">
								{candidatesData?.unreachable_nodes.join(", ")}
							</span>
							.
						</Alert>
					) : null}
					{candidatesQuery.isLoading ? (
						<p className="text-sm text-muted-foreground">
							Querying peer candidates across cluster nodes...
						</p>
					) : candidatesQuery.isError ? (
						<Alert tone="error" role="alert" className="text-sm">
							Failed to query peer candidates:{" "}
							{formatApiError(candidatesQuery.error)}
						</Alert>
					) : candidates.length === 0 ? (
						<p className="text-sm text-muted-foreground">
							No peer candidates observed yet.
						</p>
					) : (
						<ResourceTable
							ariaLabel="Observed Peer Candidates"
							headers={candidateHeaders}
						>
							{candidates.map((cand) => (
								<tr key={`${cand.user_id}:${cand.public_key}`}>
									<TableCell>
										<div className="text-sm font-medium">
											{userMap.get(cand.user_id) ?? cand.user_id}
										</div>
										<div className="font-mono text-xs text-muted-foreground">
											{cand.user_id}
										</div>
									</TableCell>
									<TableCell>
										<div className="text-sm">{cand.peer_name ?? "Unnamed"}</div>
										<div className="font-mono text-xs text-muted-foreground">
											v{cand.version}
										</div>
									</TableCell>
									<TableCell>
										<div className="flex items-center gap-1.5">
											<span className="font-mono text-xs">
												{truncateKey(cand.public_key)}
											</span>
											<CopyButton
												text={cand.public_key}
												iconOnly
												size="sm"
												variant="ghost"
												ariaLabel={`Copy public key for ${cand.peer_name ?? cand.user_id}`}
											/>
										</div>
									</TableCell>
									<TableCell>
										<div className="flex flex-wrap gap-1">
											{cand.observed_node_ids.map((id) => (
												<Badge key={id} variant="secondary" size="sm">
													{nodeMap.get(id) ?? id}
												</Badge>
											))}
										</div>
									</TableCell>
									<TableCell className="whitespace-nowrap font-mono text-xs">
										{cand.last_seen_at}
									</TableCell>
								</tr>
							))}
						</ResourceTable>
					)}
				</CardContent>
			</Card>

			<Dialog open={createOpen} onOpenChange={setCreateOpen}>
				<DialogContent className="max-h-[90vh] max-w-xl overflow-y-auto">
					<DialogHeader>
						<DialogTitle>New Virtual LAN</DialogTitle>
						<DialogDescription>
							Assign a unique ID, an eligible host xp-proxy Hub node, and at
							least one virtual CIDR pool.
						</DialogDescription>
					</DialogHeader>
					<form
						className="space-y-4"
						onSubmit={(event) => {
							event.preventDefault();
							setCreateError(null);
							createMutation.mutate();
						}}
					>
						{createError ? (
							<Alert tone="error" role="alert" className="text-sm">
								{createError}
							</Alert>
						) : null}
						<div className="grid gap-4 sm:grid-cols-2">
							<div className="space-y-1.5">
								<Label htmlFor="vlan-create-id">VLAN ID</Label>
								<Input
									id="vlan-create-id"
									value={vlanId}
									onChange={(event) => setVlanId(event.target.value)}
									placeholder="vlan-home"
									className="font-mono text-xs"
									required
								/>
							</div>
							<div className="space-y-1.5">
								<Label htmlFor="vlan-create-name">Name</Label>
								<Input
									id="vlan-create-name"
									value={vlanName}
									onChange={(event) => setVlanName(event.target.value)}
									placeholder="Home & Lab"
									required
								/>
							</div>
						</div>
						<div className="grid gap-4 sm:grid-cols-2">
							<div className="space-y-1.5">
								<Label htmlFor="vlan-create-hub">Hub node</Label>
								{nodes.length > 0 ? (
									<Select value={hubNodeId} onValueChange={setHubNodeId}>
										<SelectTrigger id="vlan-create-hub">
											<SelectValue placeholder="Select hub node" />
										</SelectTrigger>
										<SelectContent>
											{nodes.map((node) => (
												<SelectItem key={node.node_id} value={node.node_id}>
													{node.node_name || node.node_id} ({node.node_id})
												</SelectItem>
											))}
										</SelectContent>
									</Select>
								) : (
									<Input
										id="vlan-create-hub"
										value={hubNodeId}
										onChange={(event) => setHubNodeId(event.target.value)}
										placeholder="node_id"
										required
									/>
								)}
							</div>
							<div className="space-y-1.5">
								<Label htmlFor="vlan-create-mtu">Payload MTU</Label>
								<Input
									id="vlan-create-mtu"
									type="number"
									min={1280}
									max={1400}
									value={payloadMtu}
									onChange={(event) => setPayloadMtu(event.target.value)}
									required
								/>
							</div>
						</div>
						<div className="grid gap-4 sm:grid-cols-2">
							<div className="space-y-1.5">
								<Label htmlFor="vlan-create-v4">IPv4 pool (optional)</Label>
								<Input
									id="vlan-create-v4"
									value={ipv4Cidr}
									onChange={(event) => setIpv4Cidr(event.target.value)}
									placeholder="100.64.10.0/24"
									className="font-mono text-xs"
								/>
							</div>
							<div className="space-y-1.5">
								<Label htmlFor="vlan-create-v6">IPv6 pool (optional)</Label>
								<Input
									id="vlan-create-v6"
									value={ipv6Cidr}
									onChange={(event) => setIpv6Cidr(event.target.value)}
									placeholder="fd7a:115c:a1e0:10::/64"
									className="font-mono text-xs"
								/>
							</div>
						</div>
						<DialogFooter>
							<Button
								type="button"
								variant="ghost"
								onClick={() => setCreateOpen(false)}
							>
								Cancel
							</Button>
							<Button type="submit" loading={createMutation.isPending}>
								Create Virtual LAN
							</Button>
						</DialogFooter>
					</form>
				</DialogContent>
			</Dialog>

			<ConfirmDialog
				open={deleteTarget !== null}
				title={
					deleteTarget
						? `Delete Virtual LAN ${deleteTarget.name}?`
						: "Delete Virtual LAN?"
				}
				description={
					deleteTarget
						? `Removes ${deleteTarget.vlan_id} and its ${deleteTarget.peer_count} peer(s).`
						: undefined
				}
				confirmLabel="Delete"
				onCancel={() => setDeleteTarget(null)}
				onConfirm={() => {
					if (deleteTarget) deleteMutation.mutate(deleteTarget.vlan_id);
				}}
			/>
		</div>
	);
}
