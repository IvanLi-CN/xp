/**
 * Protocol columns the access matrix renders. A protocol listed here becomes a
 * column even before any endpoint of that kind exists.
 */
export const USER_ACCESS_PROTOCOLS = [
	{ protocolId: "vless_reality_vision_tcp", label: "VLESS" },
	{ protocolId: "ss2022_2022_blake3_aes_128_gcm", label: "SS2022" },
	{ protocolId: "hysteria2", label: "Hysteria2" },
] as const;

export type SupportedProtocolId =
	(typeof USER_ACCESS_PROTOCOLS)[number]["protocolId"];
