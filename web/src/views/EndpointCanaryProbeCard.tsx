import { useMutation } from "@tanstack/react-query";
import { useState } from "react";

import {
	type AdminEndpointCanaryProbeResponse,
	runAdminEndpointCanaryProbe,
} from "../api/adminEndpointProbes";
import { Button } from "../components/Button";
import { useToast } from "../components/Toast";
import { Badge } from "../components/ui/badge";
import { formatBackendError } from "../utils/backendErrorMessage";

const CANARY_PROBE_NODE_CLASS = [
	"flex flex-col gap-1 rounded-lg border border-border/70 bg-background/60 px-3 py-2",
	"sm:flex-row sm:items-center sm:justify-between",
].join(" ");

export function EndpointCanaryProbeCard(props: {
	adminToken: string;
	endpointId: string;
	isReadOnly: boolean;
	probesUnavailable: boolean;
}) {
	const { adminToken, endpointId, isReadOnly, probesUnavailable } = props;
	const { pushToast } = useToast();
	const [canaryProbeResult, setCanaryProbeResult] = useState<{
		endpointId: string;
		result: AdminEndpointCanaryProbeResponse;
	} | null>(null);
	const canaryProbeMutation = useMutation({
		mutationFn: () => runAdminEndpointCanaryProbe(adminToken, endpointId),
		onSuccess: (data) => {
			setCanaryProbeResult({ endpointId, result: data });
			const okCount = data.nodes.filter((node) => node.ok).length;
			const totalCount = data.nodes.length;
			const allOk = totalCount > 0 && okCount === totalCount;
			const firstError = data.nodes.find((node) => !node.ok)?.error;
			pushToast({
				variant: allOk ? "success" : "error",
				message: allOk
					? `Canary probe returned 204 from ${okCount}/${totalCount} nodes.`
					: `Canary probe passed ${okCount}/${totalCount} nodes: ${firstError ?? "unexpected response"}`,
			});
		},
		onError: (error) => {
			pushToast({ variant: "error", message: formatBackendError(error) });
		},
	});
	const currentCanaryProbeResult =
		canaryProbeResult?.endpointId === endpointId
			? canaryProbeResult.result
			: null;

	return (
		<div className="xp-card">
			<div className="xp-card-body space-y-4">
				<h2 className="xp-card-title">Canary probe</h2>
				<div className="flex flex-col gap-3 md:flex-row md:items-start md:justify-between">
					<div className="space-y-2">
						<div className="space-y-1">
							<h3 className="text-sm font-semibold">Canary /generate_204</h3>
							<p className="text-sm text-muted-foreground">
								Test ordinary HTTPS access to the managed VLESS fallback. This
								checks DNS, public ingress, TLS, and xp canary without touching
								upstream.
							</p>
						</div>
						{currentCanaryProbeResult ? (
							<div className="space-y-3 text-xs">
								<p className="break-all font-mono">
									{currentCanaryProbeResult.url}
								</p>
								<div className="flex flex-wrap items-center gap-2">
									{(() => {
										const okCount = currentCanaryProbeResult.nodes.filter(
											(node) => node.ok,
										).length;
										const totalCount = currentCanaryProbeResult.nodes.length;
										return (
											<Badge
												variant={
													totalCount > 0 && okCount === totalCount
														? "default"
														: "destructive"
												}
											>
												{okCount} / {totalCount} nodes OK
											</Badge>
										);
									})()}
								</div>
								<div className="space-y-2">
									{currentCanaryProbeResult.nodes.map((node) => (
										<div key={node.node_id} className={CANARY_PROBE_NODE_CLASS}>
											<div className="flex min-w-0 flex-wrap items-center gap-2">
												<span className="font-mono text-muted-foreground">
													{node.node_id}
												</span>
												<Badge variant={node.ok ? "default" : "destructive"}>
													{node.ok ? "204 OK" : "failed"}
												</Badge>
												{node.status ? (
													<span className="font-mono text-muted-foreground">
														status={node.status}
													</span>
												) : null}
											</div>
											<div className="flex min-w-0 flex-wrap items-center gap-2 sm:justify-end">
												<span className="text-muted-foreground">
													{node.latency_ms} ms
												</span>
												{node.error ? (
													<span className="break-all text-destructive">
														{node.error}
													</span>
												) : null}
											</div>
										</div>
									))}
								</div>
								{currentCanaryProbeResult.nodes.length === 0 ? (
									<Badge variant="destructive">no nodes returned</Badge>
								) : null}
							</div>
						) : null}
					</div>
					<Button
						variant="secondary"
						loading={canaryProbeMutation.isPending}
						disabled={isReadOnly || probesUnavailable}
						onClick={() => canaryProbeMutation.mutate()}
					>
						Test canary
					</Button>
				</div>
			</div>
		</div>
	);
}
