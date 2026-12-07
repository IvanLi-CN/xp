export const ENDPOINT_PANEL_TAB_VALUES = [
	"probe",
	"details",
	"settings",
] as const;

export type EndpointPanelTab = (typeof ENDPOINT_PANEL_TAB_VALUES)[number];

export const ENDPOINT_PANEL_TAB_OPTIONS: Array<{
	value: EndpointPanelTab;
	label: string;
}> = [
	{ value: "probe", label: "Probe" },
	{ value: "details", label: "Details" },
	{ value: "settings", label: "Settings" },
];

export function isEndpointPanelTab(value: string): value is EndpointPanelTab {
	return ENDPOINT_PANEL_TAB_VALUES.includes(value as EndpointPanelTab);
}

export function endpointPanelTabOrDefault(
	value: string | undefined,
): EndpointPanelTab {
	if (value !== undefined && isEndpointPanelTab(value)) return value;
	return "probe";
}
