import type { ReactNode } from "react";

import { AppShell } from "./AppShell";
import { ObjectNavigationGuardProvider } from "./ObjectNavigationGuard";

type AppLayoutProps = {
	children?: ReactNode;
};

export function AppLayout({ children }: AppLayoutProps) {
	return (
		<ObjectNavigationGuardProvider>
			<AppShell
				brand={{
					name: "xp",
					subtitle: "cluster manager",
					logo: "xp-lockup",
				}}
				navGroups={[
					{
						title: "Nav",
						items: [
							{ label: "Dashboard", to: "/", icon: "tabler:layout-dashboard" },
							{
								label: "System status",
								to: "/system-status",
								icon: "tabler:activity-heartbeat",
							},
							{ label: "Nodes", to: "/nodes", icon: "tabler:server" },
							{ label: "Endpoints", to: "/endpoints", icon: "tabler:plug" },
							{
								label: "Virtual LANs",
								to: "/virtual-lans",
								icon: "tabler:network",
							},
							{
								label: "Service monitoring",
								to: "/monitors",
								icon: "tabler:activity-heartbeat",
							},
							{ label: "Users", to: "/users", icon: "tabler:users" },
						],
					},
					{
						title: "Settings",
						items: [
							{
								label: "Quota policy",
								to: "/quota-policy",
								icon: "tabler:gauge",
							},
							{
								label: "Service config",
								to: "/service-config",
								icon: "tabler:settings",
							},
							{
								label: "Tools",
								to: "/tools",
								icon: "tabler:tool",
							},
						],
					},
				]}
			>
				{children}
			</AppShell>
		</ObjectNavigationGuardProvider>
	);
}
