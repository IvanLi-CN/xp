import type { IngressRuntimeSnapshot } from "../api/adminNodeRuntime";
import { componentBadgeVariant } from "../views/nodeDetailsStatus";
import { Badge } from "./ui/badge";

function formatTime(value: string | null | undefined): string {
	if (!value) return "—";
	const date = new Date(value);
	return Number.isNaN(date.getTime()) ? value : date.toLocaleString();
}

export function IngressRuntimeCard({
	snapshot,
}: {
	snapshot: IngressRuntimeSnapshot;
}) {
	const rows = [
		["last_ok", formatTime(snapshot.last_ok_at)],
		["last_fail", formatTime(snapshot.last_fail_at)],
		["down_since", formatTime(snapshot.down_since)],
		["fails", String(snapshot.consecutive_failures)],
		["generation", snapshot.generation?.toString() ?? ""],
		["generation_state", snapshot.generation_state ?? ""],
	].filter(([, value]) => value);

	return (
		<div className="space-y-2 rounded-2xl border border-border/70 bg-muted/35 p-3">
			<div className="flex items-center justify-between gap-2">
				<p className="font-semibold">{snapshot.runtime}</p>
				<Badge variant={componentBadgeVariant(snapshot.status)} size="sm">
					{snapshot.status}
				</Badge>
			</div>
			<div className="space-y-1 font-mono text-xs opacity-80">
				{rows.map(([label, value]) => (
					<p key={label}>
						{label}: {value}
					</p>
				))}
				{snapshot.last_error ? (
					<p className="break-all text-warning-text">{snapshot.last_error}</p>
				) : null}
			</div>
		</div>
	);
}
