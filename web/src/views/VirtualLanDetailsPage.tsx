import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { Link, useNavigate, useParams } from "@tanstack/react-router";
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
	type AdminVirtualLanPeer,
	deleteAdminVirtualLan,
	deleteAdminVirtualLanPeer,
	fetchAdminVirtualLan,
	fetchAdminVirtualLanCandidates,
	patchAdminVirtualLan,
	revokeAdminUserPeerKey,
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
import {
	VirtualLanPeerDialog,
	type VirtualLanPeerDialogMode,
} from "./VirtualLanPeerDialog";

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

const peerHeaders: ResourceTableHeader[] = [
	{ key: "peer", label: "Peer" },
	{ key: "user", label: "User" },
	{ key: "ips", label: "Virtual IPs" },
	{ key: "key", label: "Public key" },
	{ key: "subnets", label: "Exported subnets" },
	{ key: "actions", label: "Actions", align: "right" },
];

const candidateHeaders: ResourceTableHeader[] = [
	{ key: "user", label: "User" },
	{ key: "peer", label: "Peer / version" },
	{ key: "key", label: "Public key" },
	{ key: "nodes", label: "Observed nodes" },
	{ key: "actions", label: "Actions", align: "right" },
];

export function VirtualLanDetailsPage() {
	const { vlanId } = useParams({ from: "/app/virtual-lans/$vlanId" });
	const navigate = useNavigate();
	const queryClient = useQueryClient();
	const { pushToast } = useToast();
	const runtime = useAppRuntime();
	const adminToken = readAdminToken();
	const vlanCapability = useApiCapability("admin.virtual-lan-v1");
	const nodesCapability = useApiCapability("admin.nodes");
	const usersCapability = useApiCapability("admin.users");

	const [peerDialogMode, setPeerDialogMode] =
		useState<VirtualLanPeerDialogMode | null>(null);
	const [editOpen, setEditOpen] = useState(false);
	const [editName, setEditName] = useState("");
	const [editMtu, setEditMtu] = useState("1380");
	const [editHub, setEditHub] = useState("");
	const [editV4, setEditV4] = useState("");
	const [editV6, setEditV6] = useState("");
	const [editError, setEditError] = useState<string | null>(null);
	const [missingHubPeers, setMissingHubPeers] = useState<string[]>([]);
	const [removePeer, setRemovePeer] = useState<AdminVirtualLanPeer | null>(
		null,
	);
	const [revokePeer, setRevokePeer] = useState<AdminVirtualLanPeer | null>(
		null,
	);
	const [deleteVlanOpen, setDeleteVlanOpen] = useState(false);

	const detailsQuery = useQuery({
		queryKey: ["adminVirtualLan", adminToken, vlanId],
		enabled: adminToken.length > 0 && vlanCapability.available,
		queryFn: ({ signal }) => fetchAdminVirtualLan(adminToken, vlanId, signal),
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

	const invalidateAll = () => {
		queryClient.invalidateQueries({
			queryKey: ["adminVirtualLan", adminToken, vlanId],
		});
		queryClient.invalidateQueries({
			queryKey: ["adminVirtualLans", adminToken],
		});
	};

	const patchMutation = useMutation({
		mutationFn: async () => {
			const current = detailsQuery.data?.vlan;
			if (!current) throw new Error("Virtual LAN not loaded.");
			const mtu = Number.parseInt(editMtu, 10);
			if (Number.isNaN(mtu) || mtu < 1280 || mtu > 1400) {
				throw new Error("Payload MTU must be between 1280 and 1400.");
			}
			return patchAdminVirtualLan(adminToken, vlanId, {
				name: editName.trim() || undefined,
				payload_mtu: mtu,
				hub_node_id: editHub.trim() || undefined,
				virtual_ipv4_cidr:
					!current.virtual_ipv4_cidr && editV4.trim()
						? editV4.trim()
						: undefined,
				virtual_ipv6_cidr:
					!current.virtual_ipv6_cidr && editV6.trim()
						? editV6.trim()
						: undefined,
			});
		},
		onSuccess: (res) => {
			setEditOpen(false);
			setEditError(null);
			setMissingHubPeers(res.peers_missing_hub_membership);
			invalidateAll();
			pushToast({
				variant: "success",
				message:
					res.peers_missing_hub_membership.length > 0
						? "Updated Virtual LAN; some peers lack membership on the new Hub."
						: "Updated Virtual LAN settings.",
			});
		},
		onError: (error) => {
			setEditError(formatApiError(error));
		},
	});

	const removePeerMutation = useMutation({
		mutationFn: (peerId: string) =>
			deleteAdminVirtualLanPeer(adminToken, vlanId, peerId),
		onSuccess: () => {
			setRemovePeer(null);
			invalidateAll();
			pushToast({ variant: "success", message: "Removed peer from VLAN." });
		},
		onError: (error) => {
			pushToast({ variant: "error", message: formatApiError(error) });
		},
	});

	const revokeKeyMutation = useMutation({
		mutationFn: (peer: AdminVirtualLanPeer) =>
			revokeAdminUserPeerKey(adminToken, peer.user_id, peer.public_key),
		onSuccess: (res) => {
			setRevokePeer(null);
			invalidateAll();
			pushToast({
				variant: "success",
				message: `Revoked key across ${res.revoked_peer_ids.length} peer(s).`,
			});
		},
		onError: (error) => {
			pushToast({ variant: "error", message: formatApiError(error) });
		},
	});

	const deleteVlanMutation = useMutation({
		mutationFn: () => deleteAdminVirtualLan(adminToken, vlanId),
		onSuccess: () => {
			setDeleteVlanOpen(false);
			queryClient.invalidateQueries({
				queryKey: ["adminVirtualLans", adminToken],
			});
			pushToast({ variant: "success", message: `Deleted ${vlanId}.` });
			navigate({ to: "/virtual-lans" });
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
				description="Set an admin token to inspect this Virtual LAN."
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
	if (detailsQuery.isLoading) {
		return <PageState variant="loading" title="Loading Virtual LAN" />;
	}
	if (detailsQuery.isError || !detailsQuery.data) {
		return (
			<PageState
				variant="error"
				title="Failed to load Virtual LAN"
				description={
					detailsQuery.error ? formatApiError(detailsQuery.error) : undefined
				}
				error={detailsQuery.error}
				action={
					<Button asChild variant="secondary">
						<Link to="/virtual-lans">Back to Virtual LANs</Link>
					</Button>
				}
			/>
		);
	}

	const { vlan, peers } = detailsQuery.data;
	const enrolledKeys = new Set(peers.map((peer) => peer.public_key));
	const candidatesData = candidatesQuery.data;
	const pendingCandidates = (candidatesData?.items ?? []).filter(
		(cand) => !enrolledKeys.has(cand.public_key),
	);

	return (
		<div className="space-y-6">
			<div>
				<Link
					to="/virtual-lans"
					className={
						"inline-flex items-center gap-1.5 text-sm " +
						"text-muted-foreground hover:text-foreground"
					}
				>
					<Icon name="tabler:arrow-left" size={16} />
					Back to Virtual LANs
				</Link>
			</div>

			<PageHeader
				title={vlan.name}
				description={`Overlay network ${vlan.vlan_id} relayed by ${
					nodeMap.get(vlan.hub_node_id) ?? vlan.hub_node_id
				}.`}
				meta={
					<>
						<Badge variant="outline" className="font-mono text-xs">
							{vlan.vlan_id}
						</Badge>
						<Badge variant="secondary">
							Hub: {nodeMap.get(vlan.hub_node_id) ?? vlan.hub_node_id}
						</Badge>
						<Badge variant="outline">MTU {vlan.payload_mtu}</Badge>
					</>
				}
				actions={
					<>
						<Button
							variant="secondary"
							disabled={runtime.isReadOnly}
							iconLeft={<Icon name="tabler:pencil" size={16} />}
							onClick={() => {
								setEditName(vlan.name);
								setEditMtu(String(vlan.payload_mtu));
								setEditHub(vlan.hub_node_id);
								setEditV4("");
								setEditV6("");
								setEditError(null);
								setEditOpen(true);
							}}
						>
							Edit settings
						</Button>
						<Button
							disabled={runtime.isReadOnly}
							iconLeft={<Icon name="tabler:user-plus" size={16} />}
							onClick={() => setPeerDialogMode({ kind: "enroll" })}
						>
							Enroll peer
						</Button>
						<Button
							variant="ghost"
							disabled={runtime.isReadOnly}
							onClick={() => setDeleteVlanOpen(true)}
						>
							<Icon name="tabler:trash" size={16} />
							Delete
						</Button>
					</>
				}
			/>

			{missingHubPeers.length > 0 ? (
				<Alert tone="warning" role="alert" className="text-sm">
					Hub migrated, but the following peer(s) lack compatible XHTTP or
					Hysteria2 membership on {vlan.hub_node_id} and stay in{" "}
					<span className="font-mono">missing_hub_membership</span>:{" "}
					<span className="font-mono">{missingHubPeers.join(", ")}</span>.
				</Alert>
			) : null}

			<Card>
				<CardHeader className="pb-3">
					<CardTitle>Network settings</CardTitle>
					<CardDescription>
						Active virtual address pools are immutable once enabled; an unset
						address family can be added later to backfill existing peers.
					</CardDescription>
				</CardHeader>
				<CardContent>
					<dl className="grid gap-4 text-sm sm:grid-cols-2 lg:grid-cols-4">
						<div>
							<dt className="text-muted-foreground">Hub node</dt>
							<dd className="mt-1 font-medium">
								{nodeMap.get(vlan.hub_node_id) ?? vlan.hub_node_id}
							</dd>
							<dd className="font-mono text-xs text-muted-foreground">
								{vlan.hub_node_id}
							</dd>
						</div>
						<div>
							<dt className="text-muted-foreground">IPv4 pool</dt>
							<dd className="mt-1 font-mono text-xs">
								{vlan.virtual_ipv4_cidr ?? "Disabled"}
							</dd>
						</div>
						<div>
							<dt className="text-muted-foreground">IPv6 pool</dt>
							<dd className="mt-1 font-mono text-xs">
								{vlan.virtual_ipv6_cidr ?? "Disabled"}
							</dd>
						</div>
						<div>
							<dt className="text-muted-foreground">Payload MTU</dt>
							<dd className="mt-1 font-mono text-xs">{vlan.payload_mtu}</dd>
						</div>
					</dl>
				</CardContent>
			</Card>

			<Card>
				<CardHeader className="pb-3">
					<CardTitle>Enrolled peers ({peers.length})</CardTitle>
					<CardDescription>
						Authorized devices and the remote subnets they export into{" "}
						{vlan.vlan_id}.
					</CardDescription>
				</CardHeader>
				<CardContent className="p-0">
					{peers.length === 0 ? (
						<p className="px-6 pb-6 text-sm text-muted-foreground">
							No peers enrolled yet. Approve a candidate below or enroll by
							public key.
						</p>
					) : (
						<ResourceTable ariaLabel="Enrolled peers" headers={peerHeaders}>
							{peers.map((peer) => (
								<tr key={peer.peer_id}>
									<TableCell>
										<div className="font-medium">{peer.name}</div>
										<div className="font-mono text-xs text-muted-foreground">
											{peer.peer_id}
										</div>
									</TableCell>
									<TableCell>
										<Link
											to="/users/$userId"
											params={{ userId: peer.user_id }}
											className="text-sm hover:underline"
										>
											{userMap.get(peer.user_id) ?? peer.user_id}
										</Link>
										<div className="font-mono text-xs text-muted-foreground">
											{peer.user_id}
										</div>
									</TableCell>
									<TableCell>
										<div className="space-y-0.5 font-mono text-xs">
											{peer.virtual_ipv4 ? (
												<div>{peer.virtual_ipv4}</div>
											) : null}
											{peer.virtual_ipv6 ? (
												<div>{peer.virtual_ipv6}</div>
											) : null}
										</div>
									</TableCell>
									<TableCell>
										<div className="flex items-center gap-1.5">
											<span className="font-mono text-xs">
												{truncateKey(peer.public_key)}
											</span>
											<CopyButton
												text={peer.public_key}
												iconOnly
												size="sm"
												variant="ghost"
												ariaLabel={`Copy key for ${peer.name}`}
											/>
										</div>
									</TableCell>
									<TableCell>
										{peer.exported_subnets.length === 0 ? (
											<span className="text-xs text-muted-foreground">
												None
											</span>
										) : (
											<div className="flex flex-col items-start gap-1.5">
												{peer.exported_subnets.map((subnet) => (
													<Badge
														key={subnet.cidr}
														variant="outline"
														size="sm"
														className={
															"h-auto min-h-5 max-w-[16rem] rounded-lg " +
															"py-0.5 text-left font-mono leading-snug"
														}
													>
														{subnet.cidr}
														{subnet.label ? ` · ${subnet.label}` : ""}
														{` (${subnet.snat_mode})`}
													</Badge>
												))}
											</div>
										)}
									</TableCell>
									<TableCell className="text-right">
										<div className="flex flex-col items-end gap-1">
											<Button
												variant="secondary"
												size="sm"
												disabled={runtime.isReadOnly}
												onClick={() =>
													setPeerDialogMode({ kind: "edit", peer })
												}
											>
												Edit
											</Button>
											<Button
												variant="ghost"
												size="sm"
												disabled={runtime.isReadOnly}
												onClick={() => setRemovePeer(peer)}
											>
												Remove
											</Button>
											<Button
												variant="ghost"
												size="sm"
												disabled={runtime.isReadOnly}
												onClick={() => setRevokePeer(peer)}
											>
												Revoke key
											</Button>
										</div>
									</TableCell>
								</tr>
							))}
						</ResourceTable>
					)}
				</CardContent>
			</Card>

			<Card>
				<CardHeader className="pb-3">
					<div className="flex flex-wrap items-center justify-between gap-2">
						<div>
							<CardTitle>Pending peer candidates</CardTitle>
							<CardDescription>
								Keys seen across cluster nodes that are not yet enrolled in{" "}
								{vlan.vlan_id}.
							</CardDescription>
						</div>
						<Button
							variant="secondary"
							size="sm"
							disabled={runtime.isReadOnly}
							iconLeft={<Icon name="tabler:key" size={14} />}
							onClick={() => setPeerDialogMode({ kind: "enroll" })}
						>
							Manual Key Enrollment
						</Button>
					</div>
				</CardHeader>
				<CardContent className="space-y-3">
					{candidatesData?.partial ||
					(candidatesData?.unreachable_nodes.length ?? 0) > 0 ? (
						<Alert as="output" tone="warning" className="text-sm">
							Partial candidate list: unreachable nodes{" "}
							<span className="font-mono">
								{candidatesData?.unreachable_nodes.join(", ")}
							</span>
							.
						</Alert>
					) : null}
					{pendingCandidates.length === 0 ? (
						<p className="text-sm text-muted-foreground">
							No unenrolled candidates observed.
						</p>
					) : (
						<ResourceTable
							ariaLabel="Pending peer candidates"
							headers={candidateHeaders}
						>
							{pendingCandidates.map((cand) => (
								<tr key={`${cand.user_id}:${cand.public_key}`}>
									<TableCell>
										<div className="font-medium">
											{userMap.get(cand.user_id) ?? cand.user_id}
										</div>
										<div className="font-mono text-xs text-muted-foreground">
											{cand.user_id}
										</div>
									</TableCell>
									<TableCell>
										<div>{cand.peer_name ?? "Unnamed"}</div>
										<div className="font-mono text-xs text-muted-foreground">
											v{cand.version}
										</div>
									</TableCell>
									<TableCell className="font-mono text-xs">
										{truncateKey(cand.public_key)}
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
									<TableCell className="text-right">
										<Button
											size="sm"
											disabled={runtime.isReadOnly}
											onClick={() =>
												setPeerDialogMode({ kind: "enroll", candidate: cand })
											}
										>
											Approve &amp; Enroll
										</Button>
									</TableCell>
								</tr>
							))}
						</ResourceTable>
					)}
				</CardContent>
			</Card>

			<VirtualLanPeerDialog
				open={peerDialogMode !== null}
				mode={peerDialogMode}
				vlan={vlan}
				users={users}
				adminToken={adminToken}
				onOpenChange={(open) => {
					if (!open) setPeerDialogMode(null);
				}}
				onSaved={(peer, isEdit) => {
					invalidateAll();
					pushToast({
						variant: "success",
						message: isEdit
							? `Updated peer ${peer.name}.`
							: `Enrolled peer ${peer.name}.`,
					});
				}}
			/>

			<Dialog open={editOpen} onOpenChange={setEditOpen}>
				<DialogContent className="max-h-[90vh] max-w-xl overflow-y-auto">
					<DialogHeader>
						<DialogTitle>Edit Virtual LAN settings</DialogTitle>
						<DialogDescription>
							Migrate the Hub node, adjust MTU, or enable a previously unset
							address family.
						</DialogDescription>
					</DialogHeader>
					<form
						className="space-y-4"
						onSubmit={(event) => {
							event.preventDefault();
							setEditError(null);
							patchMutation.mutate();
						}}
					>
						{editError ? (
							<Alert tone="error" role="alert" className="text-sm">
								{editError}
							</Alert>
						) : null}
						<div className="grid gap-4 sm:grid-cols-2">
							<div className="space-y-1.5">
								<Label htmlFor="vlan-edit-name">Name</Label>
								<Input
									id="vlan-edit-name"
									value={editName}
									onChange={(event) => setEditName(event.target.value)}
									required
								/>
							</div>
							<div className="space-y-1.5">
								<Label htmlFor="vlan-edit-mtu">Payload MTU</Label>
								<Input
									id="vlan-edit-mtu"
									type="number"
									min={1280}
									max={1400}
									value={editMtu}
									onChange={(event) => setEditMtu(event.target.value)}
									required
								/>
							</div>
						</div>
						<div className="space-y-1.5">
							<Label htmlFor="vlan-edit-hub">Hub node</Label>
							{nodes.length > 0 ? (
								<Select value={editHub} onValueChange={setEditHub}>
									<SelectTrigger id="vlan-edit-hub">
										<SelectValue />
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
									id="vlan-edit-hub"
									value={editHub}
									onChange={(event) => setEditHub(event.target.value)}
								/>
							)}
						</div>
						<div className="grid gap-4 sm:grid-cols-2">
							<div className="space-y-1.5">
								<Label htmlFor="vlan-edit-v4">IPv4 pool</Label>
								<Input
									id="vlan-edit-v4"
									value={vlan.virtual_ipv4_cidr ?? editV4}
									disabled={Boolean(vlan.virtual_ipv4_cidr)}
									onChange={(event) => setEditV4(event.target.value)}
									placeholder="Optional backfill CIDR"
									className="font-mono text-xs"
								/>
							</div>
							<div className="space-y-1.5">
								<Label htmlFor="vlan-edit-v6">IPv6 pool</Label>
								<Input
									id="vlan-edit-v6"
									value={vlan.virtual_ipv6_cidr ?? editV6}
									disabled={Boolean(vlan.virtual_ipv6_cidr)}
									onChange={(event) => setEditV6(event.target.value)}
									placeholder="Optional backfill CIDR"
									className="font-mono text-xs"
								/>
							</div>
						</div>
						<DialogFooter>
							<Button
								type="button"
								variant="ghost"
								onClick={() => setEditOpen(false)}
							>
								Cancel
							</Button>
							<Button type="submit" loading={patchMutation.isPending}>
								Save settings
							</Button>
						</DialogFooter>
					</form>
				</DialogContent>
			</Dialog>

			<ConfirmDialog
				open={removePeer !== null}
				title={removePeer ? `Remove ${removePeer.name}?` : "Remove peer?"}
				description={
					removePeer
						? `Removes ${removePeer.peer_id} from ${vlan.vlan_id} only.`
						: undefined
				}
				confirmLabel="Remove"
				onCancel={() => setRemovePeer(null)}
				onConfirm={() => {
					if (removePeer) removePeerMutation.mutate(removePeer.peer_id);
				}}
			/>

			<ConfirmDialog
				open={revokePeer !== null}
				title={
					revokePeer
						? `Revoke key for ${revokePeer.name} across all Virtual LANs?`
						: "Revoke device key?"
				}
				description={
					revokePeer
						? "Revokes this device public key from every Virtual LAN " +
							"without rotating the user subscription token."
						: undefined
				}
				confirmLabel="Revoke key"
				onCancel={() => setRevokePeer(null)}
				onConfirm={() => {
					if (revokePeer) revokeKeyMutation.mutate(revokePeer);
				}}
			/>

			<ConfirmDialog
				open={deleteVlanOpen}
				title={`Delete Virtual LAN ${vlan.name}?`}
				description={`Removes ${vlan.vlan_id} and its ${peers.length} peer(s).`}
				confirmLabel="Delete"
				onCancel={() => setDeleteVlanOpen(false)}
				onConfirm={() => deleteVlanMutation.mutate()}
			/>
		</div>
	);
}
