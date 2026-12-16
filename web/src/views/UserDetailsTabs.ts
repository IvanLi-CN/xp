export type UserDetailsTab =
	| "user"
	| "access"
	| "quotaStatus"
	| "devices"
	| "traffic"
	| "usageDetails";

export const USER_TAB_OPTIONS: Array<{
	value: UserDetailsTab;
	label: string;
}> = [
	{ value: "user", label: "User" },
	{ value: "access", label: "Access" },
	{ value: "quotaStatus", label: "Quota status" },
	{ value: "devices", label: "Devices" },
	{ value: "traffic", label: "Traffic" },
	{ value: "usageDetails", label: "Usage details" },
];
