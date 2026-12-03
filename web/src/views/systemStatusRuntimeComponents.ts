import type { AdminNodeRuntimeListItem } from "../api/adminNodeRuntime";

export type RuntimeComponentItem = {
	component: string;
	status: string;
};

export function localRuntimeComponents(
	item: AdminNodeRuntimeListItem | undefined,
): RuntimeComponentItem[] {
	if (!item) return [];
	const ingress =
		item.ingress_runtime && item.ingress_runtime.runtime !== "xray"
			? [
					{
						component: item.ingress_runtime.runtime,
						status: item.ingress_runtime.status,
					},
				]
			: [];
	return [
		...ingress,
		...item.components.map((component) => ({
			component: component.component,
			status: component.status,
		})),
	];
}
