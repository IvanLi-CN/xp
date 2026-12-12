import type {
	Hysteria2Bandwidth,
	Hysteria2Masquerade,
	Hysteria2MasqueradeMode,
	Hysteria2PortRange,
	Hysteria2TlsMode,
} from "../api/adminEndpoints";
import { InlineHelpTooltip } from "./InlineHelpTooltip";
import { Checkbox } from "./ui/checkbox";
import { Input } from "./ui/input";
import {
	Select,
	SelectContent,
	SelectItem,
	SelectTrigger,
	SelectValue,
} from "./ui/select";

export type Hysteria2FormValues = {
	tlsMode: Hysteria2TlsMode;
	obfsEnabled: boolean;
	bandwidthEnabled: boolean;
	bandwidthUpMbps: string;
	bandwidthDownMbps: string;
	masqueradeMode: Hysteria2MasqueradeMode;
	masqueradeTarget: string;
	masqueradeStatus: string;
	portRangeEnabled: boolean;
	portRangeStart: string;
	portRangeEnd: string;
	hopIntervalSecs: string;
};

export const DEFAULT_HYSTERIA2_FORM_VALUES: Hysteria2FormValues = {
	tlsMode: "managed",
	obfsEnabled: true,
	bandwidthEnabled: false,
	bandwidthUpMbps: "100",
	bandwidthDownMbps: "100",
	masqueradeMode: "string",
	masqueradeTarget: "Not Found",
	masqueradeStatus: "404",
	portRangeEnabled: false,
	portRangeStart: "",
	portRangeEnd: "",
	hopIntervalSecs: "30",
};

/** Ports must stay above 1024 and within the server's 128-port hop bound. */
export const HYSTERIA2_MAX_HOP_PORTS = 128;

export function hysteria2FormValuesFromMeta(meta: {
	tls_mode: Hysteria2TlsMode;
	obfs_password?: string;
	bandwidth?: Hysteria2Bandwidth;
	masquerade: Hysteria2Masquerade;
	ports?: Hysteria2PortRange;
	hop_interval_secs: number;
}): Hysteria2FormValues {
	return {
		tlsMode: meta.tls_mode,
		obfsEnabled: meta.obfs_password != null && meta.obfs_password.length > 0,
		bandwidthEnabled: meta.bandwidth != null,
		bandwidthUpMbps: String(meta.bandwidth?.up_mbps ?? 100),
		bandwidthDownMbps: String(meta.bandwidth?.down_mbps ?? 100),
		masqueradeMode: meta.masquerade.mode,
		masqueradeTarget: meta.masquerade.target,
		masqueradeStatus: String(meta.masquerade.status),
		portRangeEnabled: meta.ports != null,
		portRangeStart: meta.ports ? String(meta.ports.start) : "",
		portRangeEnd: meta.ports ? String(meta.ports.end) : "",
		hopIntervalSecs: String(meta.hop_interval_secs),
	};
}

export type Hysteria2Payload = {
	bandwidth?: Hysteria2Bandwidth;
	masquerade?: Hysteria2Masquerade;
	ports?: Hysteria2PortRange;
	hopIntervalSecs?: number;
};

/** Validates one form snapshot; returns the payload or a user-facing message. */
export function hysteria2PayloadFromForm(
	values: Hysteria2FormValues,
):
	| { payload: Hysteria2Payload; error: null }
	| { payload: null; error: string } {
	let bandwidth: Hysteria2Bandwidth | undefined;
	if (values.bandwidthEnabled) {
		const up = Number.parseInt(values.bandwidthUpMbps, 10);
		const down = Number.parseInt(values.bandwidthDownMbps, 10);
		if (
			!Number.isFinite(up) ||
			up <= 0 ||
			!Number.isFinite(down) ||
			down <= 0
		) {
			return { payload: null, error: "Bandwidth values must be positive." };
		}
		bandwidth = { up_mbps: up, down_mbps: down };
	}

	const status = Number.parseInt(values.masqueradeStatus, 10);
	if (!Number.isFinite(status) || status < 100 || status > 599) {
		return { payload: null, error: "Masquerade status must be 100-599." };
	}
	const masquerade: Hysteria2Masquerade = {
		mode: values.masqueradeMode,
		target: values.masqueradeTarget.trim(),
		status,
	};
	if (
		(masquerade.mode === "proxy" || masquerade.mode === "file") &&
		masquerade.target.length === 0
	) {
		return {
			payload: null,
			error: "Masquerade target is required for proxy and file modes.",
		};
	}
	if (
		masquerade.mode === "proxy" &&
		!/^https?:\/\/.+/.test(masquerade.target)
	) {
		return {
			payload: null,
			error: "Masquerade proxy target must be an http(s) URL.",
		};
	}

	let ports: Hysteria2PortRange | undefined;
	if (values.portRangeEnabled) {
		const start = Number.parseInt(values.portRangeStart, 10);
		const end = Number.parseInt(values.portRangeEnd, 10);
		if (!Number.isFinite(start) || !Number.isFinite(end)) {
			return { payload: null, error: "Port range values must be integers." };
		}
		if (start < 1024 || end > 65535 || start > end) {
			return {
				payload: null,
				error: "Port range must stay within 1024-65535 and start <= end.",
			};
		}
		if (end - start >= HYSTERIA2_MAX_HOP_PORTS) {
			return {
				payload: null,
				error: `Port range spans at most ${HYSTERIA2_MAX_HOP_PORTS} ports.`,
			};
		}
		ports = { start, end };
	}

	const hopIntervalSecs = Number.parseInt(values.hopIntervalSecs, 10);
	if (!Number.isFinite(hopIntervalSecs) || hopIntervalSecs < 5) {
		return { payload: null, error: "Hop interval must be at least 5 seconds." };
	}

	return {
		payload: { bandwidth, masquerade, ports, hopIntervalSecs },
		error: null,
	};
}

const ROW_CLASS =
	"grid gap-2 md:grid-cols-[13rem_minmax(0,1fr)] md:items-center md:gap-x-3";

export function Hysteria2FormFields(props: {
	values: Hysteria2FormValues;
	disabled: boolean;
	onChange: (patch: Partial<Hysteria2FormValues>) => void;
}) {
	const { values, disabled, onChange } = props;
	return (
		<div className="space-y-3">
			<div className={ROW_CLASS}>
				<div className="flex items-center gap-1">
					<span className="font-mono text-sm font-medium">tls_mode</span>
					<InlineHelpTooltip label="About Hysteria2 TLS mode">
						managed reuses the node's VLESS HTTPS canary certificate;
						self_signed pins the endpoint's own certificate in the subscription.
					</InlineHelpTooltip>
				</div>
				<Select
					value={values.tlsMode}
					disabled={disabled}
					onValueChange={(mode) =>
						onChange({ tlsMode: mode as Hysteria2TlsMode })
					}
				>
					<SelectTrigger aria-label="tls mode">
						<SelectValue />
					</SelectTrigger>
					<SelectContent>
						<SelectItem value="managed">managed</SelectItem>
						<SelectItem value="self_signed">self_signed</SelectItem>
					</SelectContent>
				</Select>
			</div>

			<div className="flex items-center gap-2">
				<Checkbox
					id="hysteria2-obfs"
					checked={values.obfsEnabled}
					disabled={disabled}
					onCheckedChange={(checked) =>
						onChange({ obfsEnabled: checked === true })
					}
				/>
				<label
					className="cursor-pointer text-sm font-medium"
					htmlFor="hysteria2-obfs"
				>
					Salamander obfs
				</label>
				<InlineHelpTooltip label="About Salamander">
					Obfuscates every QUIC packet with a per-endpoint password. Clients
					must match it; a wrong password looks like a timeout.
				</InlineHelpTooltip>
			</div>

			<div className={ROW_CLASS}>
				<div className="flex items-center gap-1">
					<span className="font-mono text-sm font-medium">masquerade</span>
					<InlineHelpTooltip label="About masquerade">
						What an unauthenticated HTTP/3 request receives.
					</InlineHelpTooltip>
				</div>
				<Select
					value={values.masqueradeMode}
					disabled={disabled}
					onValueChange={(mode) =>
						onChange({ masqueradeMode: mode as Hysteria2MasqueradeMode })
					}
				>
					<SelectTrigger aria-label="masquerade mode">
						<SelectValue />
					</SelectTrigger>
					<SelectContent>
						<SelectItem value="proxy">proxy</SelectItem>
						<SelectItem value="file">file</SelectItem>
						<SelectItem value="string">string</SelectItem>
						<SelectItem value="not_found">not_found</SelectItem>
					</SelectContent>
				</Select>
			</div>

			{values.masqueradeMode === "proxy" ||
			values.masqueradeMode === "file" ||
			values.masqueradeMode === "string" ? (
				<div className={ROW_CLASS}>
					<span className="font-mono text-sm font-medium">
						masquerade_target
					</span>
					<Input
						aria-label="masquerade target"
						value={values.masqueradeTarget}
						disabled={disabled}
						placeholder={
							values.masqueradeMode === "proxy"
								? "https://example.com"
								: values.masqueradeMode === "file"
									? "/var/lib/xp-proxy/masquerade/index.html"
									: "Not Found"
						}
						onChange={(event) =>
							onChange({ masqueradeTarget: event.target.value })
						}
					/>
				</div>
			) : null}

			<div className={ROW_CLASS}>
				<span className="font-mono text-sm font-medium">masquerade_status</span>
				<Input
					aria-label="masquerade status"
					type="number"
					min={100}
					max={599}
					disabled={disabled}
					value={values.masqueradeStatus}
					onChange={(event) =>
						onChange({ masqueradeStatus: event.target.value })
					}
				/>
			</div>

			<div className="flex items-center gap-2">
				<Checkbox
					id="hysteria2-bandwidth"
					checked={values.bandwidthEnabled}
					disabled={disabled}
					onCheckedChange={(checked) =>
						onChange({ bandwidthEnabled: checked === true })
					}
				/>
				<label
					className="cursor-pointer text-sm font-medium"
					htmlFor="hysteria2-bandwidth"
				>
					Brutal bandwidth
				</label>
				<InlineHelpTooltip label="About Brutal">
					Advertise a fixed rate instead of BBR. Leave disabled unless both
					sides share a known link capacity.
				</InlineHelpTooltip>
			</div>

			{values.bandwidthEnabled ? (
				<div className={ROW_CLASS}>
					<span className="font-mono text-sm font-medium">
						bandwidth (up/down Mbps)
					</span>
					<div className="flex gap-2">
						<Input
							aria-label="bandwidth up Mbps"
							type="number"
							min={1}
							disabled={disabled}
							value={values.bandwidthUpMbps}
							onChange={(event) =>
								onChange({ bandwidthUpMbps: event.target.value })
							}
						/>
						<Input
							aria-label="bandwidth down Mbps"
							type="number"
							min={1}
							disabled={disabled}
							value={values.bandwidthDownMbps}
							onChange={(event) =>
								onChange({ bandwidthDownMbps: event.target.value })
							}
						/>
					</div>
				</div>
			) : null}

			<div className="flex items-center gap-2">
				<Checkbox
					id="hysteria2-hop"
					checked={values.portRangeEnabled}
					disabled={disabled}
					onCheckedChange={(checked) =>
						onChange({ portRangeEnabled: checked === true })
					}
				/>
				<label
					className="cursor-pointer text-sm font-medium"
					htmlFor="hysteria2-hop"
				>
					Port hopping
				</label>
				<InlineHelpTooltip label="About port hopping">
					An additional UDP port range the proxy binds alongside the listen
					port. At most {HYSTERIA2_MAX_HOP_PORTS} ports, none below 1024.
				</InlineHelpTooltip>
			</div>

			{values.portRangeEnabled ? (
				<>
					<div className={ROW_CLASS}>
						<span className="font-mono text-sm font-medium">
							ports (start/end)
						</span>
						<div className="flex gap-2">
							<Input
								aria-label="port range start"
								type="number"
								min={1024}
								max={65535}
								disabled={disabled}
								value={values.portRangeStart}
								onChange={(event) =>
									onChange({ portRangeStart: event.target.value })
								}
							/>
							<Input
								aria-label="port range end"
								type="number"
								min={1024}
								max={65535}
								disabled={disabled}
								value={values.portRangeEnd}
								onChange={(event) =>
									onChange({ portRangeEnd: event.target.value })
								}
							/>
						</div>
					</div>
					<div className={ROW_CLASS}>
						<span className="font-mono text-sm font-medium">
							hop_interval_secs
						</span>
						<Input
							aria-label="hop interval seconds"
							type="number"
							min={5}
							disabled={disabled}
							value={values.hopIntervalSecs}
							onChange={(event) =>
								onChange({ hopIntervalSecs: event.target.value })
							}
						/>
					</div>
				</>
			) : null}
		</div>
	);
}
