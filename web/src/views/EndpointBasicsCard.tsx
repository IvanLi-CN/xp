import type { ReactNode } from "react";

import {
	type AdminEndpoint,
	type Hysteria2Meta,
	parseHysteria2Meta,
} from "../api/adminEndpoints";
import type { AdminNode } from "../api/adminNodes";
import { CopyButton } from "../components/CopyButton";
import { NodeNameLink } from "../components/NodeNameLink";
import { badgeClass } from "../components/ui-helpers";
import { Badge } from "../components/ui/badge";
import {
	type VlessMetaSnapshot,
	routeAuthority,
} from "../utils/endpointDetailsVless";

/** One read-only row of the endpoint spec sheet: field name, value, copy affordance. */
function Fact(props: {
	label: string;
	children: ReactNode;
	copy?: string;
	copyLabel?: string;
	wrap?: boolean;
}) {
	const { label, children, copy, copyLabel, wrap } = props;
	return (
		<>
			<dt className="font-mono text-xs text-muted-foreground">{label}</dt>
			<dd
				className={[
					wrap ? "flex flex-wrap gap-2" : "min-w-0",
					copy ? "relative pr-7" : "",
				]
					.filter(Boolean)
					.join(" ")}
			>
				{children}
				{copy ? (
					<CopyButton
						text={copy}
						iconOnly
						size="sm"
						variant="ghost"
						ariaLabel={copyLabel ?? `Copy ${label}`}
						className="absolute right-0 top-1/2 -translate-y-1/2"
					/>
				) : null}
			</dd>
		</>
	);
}

export function EndpointBasicsCard(props: {
	endpoint: AdminEndpoint;
	endpointNode: AdminNode | undefined;
	vlessMeta: VlessMetaSnapshot | null;
}) {
	const { endpoint, endpointNode, vlessMeta } = props;
	const hysteria2Meta: Hysteria2Meta | null =
		endpoint.kind === "hysteria2" ? parseHysteria2Meta(endpoint.meta) : null;

	return (
		<div className="xp-card">
			<div className="xp-card-body grid gap-6 lg:grid-cols-2">
				<div className="space-y-4">
					<h2 className="xp-card-title">Overview</h2>
					<dl className="grid grid-cols-[minmax(0,auto)_minmax(0,1fr)] items-baseline gap-x-5 gap-y-2">
						<Fact
							label="endpoint_id"
							copy={endpoint.endpoint_id}
							copyLabel={`Copy endpoint ID ${endpoint.endpoint_id}`}
						>
							<span className="truncate font-mono text-sm">
								{endpoint.endpoint_id}
							</span>
						</Fact>
						<Fact label="node">
							{endpointNode ? (
								<NodeNameLink
									nodeId={endpoint.node_id}
									nodeName={endpointNode.node_name}
								/>
							) : (
								<span className="truncate font-mono text-sm">
									{endpoint.node_id}
								</span>
							)}
						</Fact>
						<Fact
							label="listen_port"
							copy={String(endpoint.port)}
							copyLabel={`Copy listen port ${endpoint.port}`}
						>
							<span className="font-mono text-sm tabular-nums">
								{endpoint.port}
							</span>
						</Fact>
						<Fact label="kind">
							<span className="break-all font-mono text-sm">
								{endpoint.kind}
							</span>
						</Fact>
					</dl>
				</div>

				<div className="space-y-3 border-t border-border/70 pt-6 lg:border-t-0 lg:pt-0">
					<h2 className="text-sm font-semibold">Configuration</h2>
					{vlessMeta ? (
						<dl className="grid grid-cols-[minmax(0,auto)_minmax(0,1fr)] items-baseline gap-x-5 gap-y-2">
							<Fact label="effectiveSni">
								<span className="truncate font-mono text-sm">
									{vlessMeta.realityServerNames[0] ?? "-"}
								</span>
							</Fact>
							<Fact label="fallbackTarget">
								<span className="break-all font-mono text-sm">
									{vlessMeta.realityDest}
								</span>
							</Fact>
							<Fact label="routeAuthority">
								<span className="break-all font-mono text-sm">
									{routeAuthority(
										vlessMeta.managedDefault
											? endpointNode?.access_host
											: vlessMeta.realityServerNames[0],
										endpoint.port,
									)}
								</span>
							</Fact>
							<Fact label="fingerprint">
								<span className="font-mono text-sm">
									{vlessMeta.realityFingerprint}
								</span>
							</Fact>
							<Fact label="managedDefault">
								<Badge variant="ghost">
									{String(vlessMeta.managedDefault)}
								</Badge>
							</Fact>
							{vlessMeta.managedDefault ? (
								<Fact label="acceptedAuthorities" wrap>
									{vlessMeta.acceptedAuthorities.length > 0 ? (
										vlessMeta.acceptedAuthorities.map((authority) => (
											<Badge
												key={authority}
												variant="ghost"
												className="font-mono"
											>
												{authority}
											</Badge>
										))
									) : (
										<span className="font-mono text-sm">-</span>
									)}
								</Fact>
							) : null}
							<Fact label="serverNames" wrap>
								{vlessMeta.realityServerNames.length > 0 ? (
									vlessMeta.realityServerNames.map((name, idx) => (
										<span
											key={`${idx}:${name}`}
											className={badgeClass(
												idx === 0 ? "primary" : "ghost",
												"default",
												"font-mono gap-2 flex-wrap",
											)}
										>
											<span>{name}</span>
											{idx === 0 ? (
												<span className="opacity-80">primary</span>
											) : null}
										</span>
									))
								) : (
									<span className="font-mono text-sm">-</span>
								)}
							</Fact>
						</dl>
					) : hysteria2Meta ? (
						<dl className="grid grid-cols-[minmax(0,auto)_minmax(0,1fr)] items-baseline gap-x-5 gap-y-2">
							<Fact label="tls_mode">
								<span className="font-mono text-sm">
									{hysteria2Meta.tls_mode}
								</span>
							</Fact>
							<Fact label="transport">
								<span className="font-mono text-sm">QUIC / HTTP-3 / UDP</span>
							</Fact>
							<Fact label="obfs">
								<Badge variant="ghost">
									{hysteria2Meta.obfs_password ? "salamander" : "off"}
								</Badge>
							</Fact>
							<Fact label="bandwidth">
								<span className="font-mono text-sm">
									{hysteria2Meta.bandwidth
										? `${hysteria2Meta.bandwidth.up_mbps}/${hysteria2Meta.bandwidth.down_mbps} Mbps`
										: "BBR"}
								</span>
							</Fact>
							<Fact label="masquerade">
								<span className="break-all font-mono text-sm">
									{hysteria2Meta.masquerade.mode}
									{hysteria2Meta.masquerade.target
										? ` ${hysteria2Meta.masquerade.target}`
										: ` ${hysteria2Meta.masquerade.status}`}
								</span>
							</Fact>
							<Fact label="hop_ports">
								<span className="font-mono text-sm">
									{hysteria2Meta.ports
										? `${hysteria2Meta.ports.start}-${hysteria2Meta.ports.end}`
										: "off"}
								</span>
							</Fact>
							{hysteria2Meta.obfs_password ? (
								<Fact
									label="obfs_password"
									copy={hysteria2Meta.obfs_password}
									copyLabel="Copy Hysteria2 obfs password"
								>
									<span className="truncate font-mono text-sm">
										{hysteria2Meta.obfs_password}
									</span>
								</Fact>
							) : null}
							{hysteria2Meta.cert_pin_sha256 ? (
								<Fact
									label="cert_pin_sha256"
									copy={hysteria2Meta.cert_pin_sha256}
									copyLabel="Copy Hysteria2 certificate pin"
								>
									<span className="truncate font-mono text-sm">
										{hysteria2Meta.cert_pin_sha256}
									</span>
								</Fact>
							) : null}
						</dl>
					) : (
						<p className="text-sm text-muted-foreground">
							This endpoint has no editable protocol configuration.
						</p>
					)}
				</div>
			</div>
		</div>
	);
}
