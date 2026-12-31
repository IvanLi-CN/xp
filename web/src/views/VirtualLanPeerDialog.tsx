import { useMutation } from "@tanstack/react-query";
import { useEffect, useState } from "react";

import { Alert } from "@/components/ui/alert";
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

import type { AdminUser } from "../api/adminUsers";
import {
	type AdminExportedSubnet,
	type AdminPeerCandidate,
	type AdminVirtualLan,
	type AdminVirtualLanPeer,
	type ExportedSubnetSnatMode,
	createAdminVirtualLanPeer,
	patchAdminVirtualLanPeer,
} from "../api/adminVirtualLans";
import { isBackendApiError } from "../api/backendError";
import { Button } from "../components/Button";
import { Icon } from "../components/Icon";

type SubnetDraft = {
	id: number;
	cidr: string;
	label: string;
	snat_mode: ExportedSubnetSnatMode;
};

export type VirtualLanPeerDialogMode =
	| { kind: "enroll"; candidate?: AdminPeerCandidate }
	| { kind: "edit"; peer: AdminVirtualLanPeer };

type VirtualLanPeerDialogProps = {
	open: boolean;
	mode: VirtualLanPeerDialogMode | null;
	vlan: AdminVirtualLan;
	users: AdminUser[];
	adminToken: string;
	onOpenChange: (open: boolean) => void;
	onSaved: (peer: AdminVirtualLanPeer, isEdit: boolean) => void;
};

function formatApiError(error: unknown): string {
	if (isBackendApiError(error)) {
		const code = error.code ? ` ${error.code}` : "";
		return `${error.status}${code}: ${error.message}`;
	}
	if (error instanceof Error) return error.message;
	return String(error);
}

let nextRowId = 1;

function toDraft(subnet: AdminExportedSubnet): SubnetDraft {
	const id = nextRowId;
	nextRowId += 1;
	return {
		id,
		cidr: subnet.cidr,
		label: subnet.label ?? "",
		snat_mode: subnet.snat_mode,
	};
}

export function VirtualLanPeerDialog({
	open,
	mode,
	vlan,
	users,
	adminToken,
	onOpenChange,
	onSaved,
}: VirtualLanPeerDialogProps) {
	const isEdit = mode?.kind === "edit";
	const [userId, setUserId] = useState("");
	const [publicKey, setPublicKey] = useState("");
	const [name, setName] = useState("");
	const [virtualIpv4, setVirtualIpv4] = useState("");
	const [virtualIpv6, setVirtualIpv6] = useState("");
	const [subnets, setSubnets] = useState<SubnetDraft[]>([]);
	const [formError, setFormError] = useState<string | null>(null);

	useEffect(() => {
		if (!open || !mode) return;
		setFormError(null);
		if (mode.kind === "edit") {
			setUserId(mode.peer.user_id);
			setPublicKey(mode.peer.public_key);
			setName(mode.peer.name);
			setVirtualIpv4(mode.peer.virtual_ipv4 ?? "");
			setVirtualIpv6(mode.peer.virtual_ipv6 ?? "");
			setSubnets(mode.peer.exported_subnets.map(toDraft));
		} else if (mode.candidate) {
			setUserId(mode.candidate.user_id);
			setPublicKey(mode.candidate.public_key);
			setName(mode.candidate.peer_name ?? "");
			setVirtualIpv4("");
			setVirtualIpv6("");
			setSubnets([]);
		} else {
			setUserId(users[0]?.user_id ?? "");
			setPublicKey("");
			setName("");
			setVirtualIpv4("");
			setVirtualIpv6("");
			setSubnets([]);
		}
	}, [open, mode, users]);

	const saveMutation = useMutation({
		mutationFn: async () => {
			if (!mode) throw new Error("Missing dialog mode.");
			const exported_subnets: AdminExportedSubnet[] = subnets
				.map((row) => ({
					cidr: row.cidr.trim(),
					label: row.label.trim() || undefined,
					snat_mode: row.snat_mode,
				}))
				.filter((row) => row.cidr.length > 0);
			if (mode.kind === "edit") {
				return patchAdminVirtualLanPeer(
					adminToken,
					vlan.vlan_id,
					mode.peer.peer_id,
					{
						name: name.trim() || undefined,
						virtual_ipv4: vlan.virtual_ipv4_cidr
							? virtualIpv4.trim() || null
							: undefined,
						virtual_ipv6: vlan.virtual_ipv6_cidr
							? virtualIpv6.trim() || null
							: undefined,
						exported_subnets,
					},
				);
			}
			const trimmedUser = userId.trim();
			const trimmedKey = publicKey.trim();
			if (!trimmedUser) throw new Error("Select a user for this peer.");
			if (!/^[A-Za-z0-9_-]{43}$/.test(trimmedKey)) {
				throw new Error(
					"Public key must be 43 unpadded base64url characters (32B Ed25519).",
				);
			}
			return createAdminVirtualLanPeer(adminToken, vlan.vlan_id, {
				user_id: trimmedUser,
				public_key: trimmedKey,
				name: name.trim() || undefined,
				virtual_ipv4: virtualIpv4.trim() || undefined,
				virtual_ipv6: virtualIpv6.trim() || undefined,
				exported_subnets,
			});
		},
		onSuccess: (peer) => {
			setFormError(null);
			onSaved(peer, isEdit);
			onOpenChange(false);
		},
		onError: (error) => {
			setFormError(formatApiError(error));
		},
	});

	const title =
		mode?.kind === "edit"
			? `Edit peer ${mode.peer.name}`
			: mode?.candidate
				? "Approve peer candidate"
				: "Enroll peer by public key";

	return (
		<Dialog open={open} onOpenChange={onOpenChange}>
			<DialogContent className="max-h-[90vh] max-w-2xl overflow-y-auto">
				<DialogHeader>
					<DialogTitle>{title}</DialogTitle>
					<DialogDescription>
						Bind an Ed25519 peer identity to {vlan.name} ({vlan.vlan_id}) and
						declare approved remote subnets.
					</DialogDescription>
				</DialogHeader>
				<form
					className="space-y-4"
					onSubmit={(event) => {
						event.preventDefault();
						setFormError(null);
						saveMutation.mutate();
					}}
				>
					{formError ? (
						<Alert tone="error" role="alert" className="text-sm">
							{formError}
						</Alert>
					) : null}
					<div className="grid gap-4 sm:grid-cols-2">
						<div className="space-y-1.5">
							<Label htmlFor="vlan-peer-user">User</Label>
							{users.length > 0 && !isEdit ? (
								<Select value={userId} onValueChange={setUserId}>
									<SelectTrigger id="vlan-peer-user">
										<SelectValue placeholder="Select user" />
									</SelectTrigger>
									<SelectContent>
										{users.map((user) => (
											<SelectItem key={user.user_id} value={user.user_id}>
												{user.display_name} ({user.user_id})
											</SelectItem>
										))}
									</SelectContent>
								</Select>
							) : (
								<Input
									id="vlan-peer-user"
									value={userId}
									disabled={isEdit}
									onChange={(event) => setUserId(event.target.value)}
									placeholder="user_id"
								/>
							)}
						</div>
						<div className="space-y-1.5">
							<Label htmlFor="vlan-peer-name">Peer name</Label>
							<Input
								id="vlan-peer-name"
								value={name}
								onChange={(event) => setName(event.target.value)}
								placeholder="Home OpenWrt / MacBook Pro"
							/>
						</div>
					</div>
					<div className="space-y-1.5">
						<Label htmlFor="vlan-peer-key">Ed25519 public key</Label>
						<Input
							id="vlan-peer-key"
							value={publicKey}
							disabled={isEdit}
							onChange={(event) => setPublicKey(event.target.value)}
							placeholder="43-char unpadded base64url key"
							className="font-mono text-xs"
						/>
						<p className="text-xs text-muted-foreground">
							Fixed 32-byte raw Ed25519 public key encoded in unpadded
							base64url.
						</p>
					</div>
					<div className="grid gap-4 sm:grid-cols-2">
						{vlan.virtual_ipv4_cidr ? (
							<div className="space-y-1.5">
								<Label htmlFor="vlan-peer-ipv4">Virtual IPv4 (optional)</Label>
								<Input
									id="vlan-peer-ipv4"
									value={virtualIpv4}
									onChange={(event) => setVirtualIpv4(event.target.value)}
									placeholder="Auto-assign lowest free host"
									className="font-mono text-xs"
								/>
							</div>
						) : null}
						{vlan.virtual_ipv6_cidr ? (
							<div className="space-y-1.5">
								<Label htmlFor="vlan-peer-ipv6">Virtual IPv6 (optional)</Label>
								<Input
									id="vlan-peer-ipv6"
									value={virtualIpv6}
									onChange={(event) => setVirtualIpv6(event.target.value)}
									placeholder="Auto-assign lowest free host"
									className="font-mono text-xs"
								/>
							</div>
						) : null}
					</div>
					<div className="space-y-2 rounded-xl border border-border/70 p-3">
						<div className="flex flex-wrap items-center justify-between gap-2">
							<div>
								<p className="text-sm font-medium">Exported subnets</p>
								<p className="text-xs text-muted-foreground">
									Remote CIDRs this peer is authorized to advertise into the
									VLAN.
								</p>
							</div>
							<Button
								type="button"
								variant="secondary"
								size="sm"
								iconLeft={<Icon name="tabler:plus" size={14} />}
								onClick={() => {
									const id = nextRowId;
									nextRowId += 1;
									setSubnets((prev) => [
										...prev,
										{ id, cidr: "", label: "", snat_mode: "masquerade" },
									]);
								}}
							>
								Add subnet
							</Button>
						</div>
						{subnets.length === 0 ? (
							<p className="text-xs text-muted-foreground">
								No subnets exported (endpoint peer only).
							</p>
						) : (
							<div className="space-y-2">
								{subnets.map((row) => (
									<div
										key={row.id}
										className="grid gap-2 sm:grid-cols-[1.2fr_1fr_1fr_auto]"
									>
										<Input
											aria-label="Subnet CIDR"
											placeholder="192.168.31.0/24"
											value={row.cidr}
											className="font-mono text-xs"
											onChange={(event) => {
												const val = event.target.value;
												setSubnets((prev) =>
													prev.map((item) =>
														item.id === row.id ? { ...item, cidr: val } : item,
													),
												);
											}}
										/>
										<Input
											aria-label="Subnet label"
											placeholder="Label (optional)"
											value={row.label}
											onChange={(event) => {
												const val = event.target.value;
												setSubnets((prev) =>
													prev.map((item) =>
														item.id === row.id ? { ...item, label: val } : item,
													),
												);
											}}
										/>
										<Select
											value={row.snat_mode}
											onValueChange={(val) => {
												const modeVal = val as ExportedSubnetSnatMode;
												setSubnets((prev) =>
													prev.map((item) =>
														item.id === row.id
															? { ...item, snat_mode: modeVal }
															: item,
													),
												);
											}}
										>
											<SelectTrigger aria-label="SNAT mode">
												<SelectValue />
											</SelectTrigger>
											<SelectContent>
												<SelectItem value="masquerade">masquerade</SelectItem>
												<SelectItem value="preserve_source">
													preserve_source
												</SelectItem>
											</SelectContent>
										</Select>
										<Button
											type="button"
											variant="ghost"
											size="sm"
											aria-label="Remove subnet"
											onClick={() =>
												setSubnets((prev) =>
													prev.filter((item) => item.id !== row.id),
												)
											}
										>
											<Icon name="tabler:trash" size={16} />
										</Button>
									</div>
								))}
							</div>
						)}
					</div>
					<DialogFooter>
						<Button
							type="button"
							variant="ghost"
							onClick={() => onOpenChange(false)}
						>
							Cancel
						</Button>
						<Button type="submit" loading={saveMutation.isPending}>
							{isEdit ? "Save peer" : "Enroll peer"}
						</Button>
					</DialogFooter>
				</form>
			</DialogContent>
		</Dialog>
	);
}
