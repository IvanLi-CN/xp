export const ENDPOINT_PANEL_TAB_VALUES = ["details", "probe"] as const;

export type EndpointPanelTab = (typeof ENDPOINT_PANEL_TAB_VALUES)[number];

export const ENDPOINT_PANEL_TAB_OPTIONS: Array<{
	value: EndpointPanelTab;
	label: string;
}> = [
	{ value: "details", label: "Details" },
	{ value: "probe", label: "Probe" },
];

export function isEndpointPanelTab(value: string): value is EndpointPanelTab {
	return ENDPOINT_PANEL_TAB_VALUES.includes(value as EndpointPanelTab);
}

export function endpointPanelTabOrDefault(
	value: string | undefined,
): EndpointPanelTab {
	if (value !== undefined && isEndpointPanelTab(value)) return value;
	return "details";
}
