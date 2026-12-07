import {
	fireEvent,
	render,
	screen,
	waitFor,
	within,
} from "@testing-library/react";
import { useState } from "react";
import { afterEach, describe, expect, it, vi } from "vitest";

import {
	ResourceNavigation,
	type ResourceNavigationGroup,
} from "./ResourceNavigation";

const groups: ResourceNavigationGroup[] = [
	{
		title: "Nav",
		items: [
			{
				id: "dashboard",
				label: "Dashboard",
				href: "/",
				icon: "tabler:layout-dashboard",
			},
			{
				id: "nodes",
				label: "Nodes",
				href: "/nodes",
				icon: "tabler:server",
				children: [
					{
						id: "node-01",
						label: "Node 01",
						href: "/nodes/node-01",
						ariaLabel: "Node 01 (node-01)",
						leadingIcon: {
							name: "tabler:server-2",
							tone: "muted",
						},
					},
				],
			},
			{
				id: "endpoints",
				label: "Endpoints",
				href: "/endpoints",
				icon: "tabler:plug",
				children: [
					{
						id: "endpoint-01",
						label: "Endpoint 01",
						href: "/endpoints/endpoint-01",
						ariaLabel: "Endpoint 01 (endpoint-01)",
						leadingIcon: {
							name: "tabler:link",
							tone: "muted",
						},
					},
				],
			},
			{
				id: "users",
				label: "Users",
				href: "/users",
				icon: "tabler:users",
				children: Array.from({ length: 12 }, (_, index) => {
					const number = String(index + 1).padStart(2, "0");
					return {
						id: `user-${number}`,
						label: `User ${number}`,
						href: `/users/user-${number}`,
						ariaLabel: `User ${number} (user-${number})`,
						leadingIcon: {
							name: "tabler:user-circle",
							tone: "muted",
						},
					};
				}),
			},
		],
	},
];

describe("<ResourceNavigation />", () => {
	afterEach(() => {
		vi.restoreAllMocks();
	});

	it("starts expanded at the exact index route and uses the shared scroll area", () => {
		const onNavigate = vi.fn();
		render(
			<ResourceNavigation
				ariaLabel="Primary navigation"
				groups={groups}
				pathname="/users"
				onNavigate={onNavigate}
			/>,
		);

		expect(
			screen.getByRole("button", { name: "Collapse Users" }),
		).toHaveAttribute("aria-expanded", "true");
		expect(screen.queryByRole("button", { name: "Expand Users" })).toBeNull();
		expect(screen.getByRole("link", { name: "Users" })).toHaveAttribute(
			"aria-current",
			"page",
		);
		expect(
			screen.getByRole("button", { name: "Expand Nodes" }),
		).toHaveAttribute("aria-expanded", "false");
		expect(screen.queryByText("Node 01")).toBeNull();

		expect(screen.getByText("User 01")).toBeInTheDocument();
		expect(screen.getByText("User 12")).toBeInTheDocument();
		const resourceList = screen.getByTestId("resource-list-users");
		expect(resourceList).toHaveClass("max-h-[20rem]");
		expect(resourceList).not.toHaveClass("h-[20rem]");
		expect(resourceList).toHaveClass("overflow-hidden");
		expect(resourceList).not.toHaveClass("overflow-y-auto");
		expect(
			resourceList.querySelector("[data-radix-scroll-area-viewport]"),
		).toBeInTheDocument();
		expect(resourceList.querySelector("ul")).toHaveClass("w-0", "min-w-full");

		fireEvent.click(screen.getByRole("link", { name: "Dashboard" }));
		expect(onNavigate).toHaveBeenCalledWith("/");
	});

	it("requests the resource whose section the current path expands", () => {
		const onResourceRequested = vi.fn();
		const { rerender } = render(
			<ResourceNavigation
				ariaLabel="Primary navigation"
				groups={groups}
				pathname="/users"
				onNavigate={vi.fn()}
				onResourceRequested={onResourceRequested}
			/>,
		);

		expect(onResourceRequested).toHaveBeenCalledTimes(1);
		expect(onResourceRequested).toHaveBeenCalledWith("users");

		rerender(
			<ResourceNavigation
				ariaLabel="Primary navigation"
				groups={groups}
				pathname="/"
				onNavigate={vi.fn()}
				onResourceRequested={onResourceRequested}
			/>,
		);
		expect(onResourceRequested).toHaveBeenCalledTimes(1);
	});

	it("keeps a child link active when its href carries a query string", () => {
		render(
			<ResourceNavigation
				ariaLabel="Primary navigation"
				groups={[
					{
						title: "Nav",
						items: [
							{
								id: "endpoints",
								label: "Endpoints",
								href: "/endpoints",
								icon: "tabler:link",
								children: [
									{
										id: "endpoint-01",
										label: "Endpoint 01",
										href: "/endpoints/endpoint-01?tab=settings",
										ariaLabel: "Endpoint 01 (endpoint-01)",
										leadingIcon: { name: "tabler:link", tone: "muted" },
									},
									{
										id: "endpoint-02",
										label: "Endpoint 02",
										href: "/endpoints/endpoint-02?tab=settings",
										ariaLabel: "Endpoint 02 (endpoint-02)",
										leadingIcon: { name: "tabler:link", tone: "muted" },
									},
								],
							},
						],
					},
				]}
				pathname="/endpoints/endpoint-01"
				onNavigate={vi.fn()}
			/>,
		);

		const current = screen.getByRole("link", {
			name: "Endpoint 01 (endpoint-01)",
		});
		expect(current).toHaveAttribute("aria-current", "page");
		expect(current).toHaveClass("bg-primary/10");
		expect(
			screen.getByRole("link", { name: "Endpoint 02 (endpoint-02)" }),
		).not.toHaveAttribute("aria-current");
	});

	it("navigates and stays expanded when the parent row is clicked", () => {
		const onNavigate = vi.fn();
		const onResourceNavigate = vi.fn();

		function NavigationHarness() {
			const [pathname, setPathname] = useState("/endpoints/endpoint-01");
			return (
				<ResourceNavigation
					ariaLabel="Primary navigation"
					groups={groups}
					pathname={pathname}
					onNavigate={(href) => {
						onNavigate(href);
						setPathname(href);
					}}
					onResourceNavigate={onResourceNavigate}
				/>
			);
		}

		render(<NavigationHarness />);

		expect(screen.getByText("Endpoint 01")).toBeInTheDocument();
		expect(
			screen.getByRole("button", { name: "Collapse Endpoints" }),
		).toHaveAttribute("aria-expanded", "true");

		fireEvent.click(screen.getByRole("link", { name: "Endpoints" }));

		expect(onNavigate).toHaveBeenCalledWith("/endpoints");
		expect(onNavigate).toHaveBeenCalledTimes(1);
		expect(onResourceNavigate).not.toHaveBeenCalled();
		expect(
			screen.getByRole("button", { name: "Collapse Endpoints" }),
		).toHaveAttribute("aria-expanded", "true");
		expect(screen.getByText("Endpoint 01")).toBeInTheDocument();

		fireEvent.click(screen.getByRole("link", { name: "Endpoints" }));
		expect(
			screen.getByRole("button", { name: "Collapse Endpoints" }),
		).toHaveAttribute("aria-expanded", "true");
		expect(screen.getByText("Endpoint 01")).toBeInTheDocument();
	});

	it("expands again when the row area outside the label and toggle is clicked", () => {
		const onNavigate = vi.fn();
		render(
			<ResourceNavigation
				ariaLabel="Primary navigation"
				groups={groups}
				pathname="/nodes"
				onNavigate={onNavigate}
			/>,
		);

		const nodesRow = screen.getByRole("link", { name: "Nodes" }).parentElement;
		if (!nodesRow) throw new Error("Nodes row is missing.");
		expect(screen.getByText("Node 01")).toBeInTheDocument();

		fireEvent.click(screen.getByRole("button", { name: "Collapse Nodes" }));
		expect(screen.queryByText("Node 01")).toBeNull();

		fireEvent.click(nodesRow);

		expect(onNavigate).toHaveBeenCalledWith("/nodes");
		expect(screen.getByText("Node 01")).toBeInTheDocument();
		expect(
			screen.getByRole("button", { name: "Collapse Nodes" }),
		).toHaveAttribute("aria-expanded", "true");
	});

	it("toggles only its own section from the disclosure button and never navigates", () => {
		const onNavigate = vi.fn();
		const onResourceRequested = vi.fn();
		const { rerender } = render(
			<ResourceNavigation
				ariaLabel="Primary navigation"
				groups={groups}
				pathname="/users"
				onNavigate={onNavigate}
				onResourceRequested={onResourceRequested}
			/>,
		);
		const mountRequests = onResourceRequested.mock.calls.length;
		expect(mountRequests).toBe(1);

		fireEvent.click(screen.getByRole("button", { name: "Collapse Users" }));
		expect(onNavigate).not.toHaveBeenCalled();
		expect(onResourceRequested).toHaveBeenCalledTimes(mountRequests);
		expect(screen.queryByText("User 01")).toBeNull();
		expect(
			screen.getByRole("button", { name: "Expand Users" }),
		).toHaveAttribute("aria-expanded", "false");

		rerender(
			<ResourceNavigation
				ariaLabel="Primary navigation"
				groups={groups}
				pathname="/users"
				onNavigate={onNavigate}
				onResourceRequested={onResourceRequested}
			/>,
		);
		expect(
			screen.getByRole("button", { name: "Expand Users" }),
		).toHaveAttribute("aria-expanded", "false");

		fireEvent.click(screen.getByRole("button", { name: "Expand Users" }));
		expect(
			screen.getByRole("button", { name: "Collapse Users" }),
		).toHaveAttribute("aria-expanded", "true");
		expect(screen.getByText("User 01")).toBeInTheDocument();
		expect(onNavigate).not.toHaveBeenCalled();
		expect(onResourceRequested).toHaveBeenCalledTimes(mountRequests + 1);
		expect(onResourceRequested).toHaveBeenLastCalledWith("users");
	});

	it("navigates and expands when another section's disclosure button is clicked", () => {
		const onNavigate = vi.fn();
		const onResourceRequested = vi.fn();
		render(
			<ResourceNavigation
				ariaLabel="Primary navigation"
				groups={groups}
				pathname="/users"
				onNavigate={onNavigate}
				onResourceRequested={onResourceRequested}
			/>,
		);

		fireEvent.click(screen.getByRole("button", { name: "Expand Nodes" }));

		expect(onNavigate).toHaveBeenCalledWith("/nodes");
		expect(onResourceRequested).toHaveBeenCalledWith("nodes");
		expect(
			screen.getByRole("button", { name: "Collapse Nodes" }),
		).toHaveAttribute("aria-expanded", "true");
		expect(
			screen.getByRole("button", { name: "Expand Users" }),
		).toHaveAttribute("aria-expanded", "false");
	});

	it("only navigates from an item without children", () => {
		const onNavigate = vi.fn();
		render(
			<ResourceNavigation
				ariaLabel="Primary navigation"
				groups={groups}
				pathname="/users"
				onNavigate={onNavigate}
			/>,
		);

		const dashboard = screen.getByRole("link", { name: "Dashboard" });
		expect(dashboard.parentElement?.querySelector("button")).toBeNull();
		expect(
			within(screen.getByRole("navigation")).getAllByRole("button"),
		).toHaveLength(3);

		fireEvent.click(dashboard);

		expect(onNavigate).toHaveBeenCalledWith("/");
		expect(
			screen.getByRole("button", { name: "Collapse Users" }),
		).toHaveAttribute("aria-expanded", "true");
		expect(screen.queryByText("Node 01")).toBeNull();
	});

	it("keeps only one resource group expanded and allows every group to close", () => {
		const onResourceRequested = vi.fn();
		const { rerender } = render(
			<ResourceNavigation
				ariaLabel="Primary navigation"
				groups={groups}
				pathname="/users"
				onNavigate={vi.fn()}
				onResourceRequested={onResourceRequested}
			/>,
		);

		fireEvent.click(screen.getByRole("button", { name: "Expand Nodes" }));
		expect(screen.getByText("Node 01")).toBeInTheDocument();
		expect(
			screen.getByRole("link", { name: "Node 01 (node-01)" }),
		).toHaveAttribute("data-leading-icon-name", "tabler:server-2");
		expect(
			screen.getByRole("button", { name: "Collapse Nodes" }),
		).toHaveAttribute("aria-expanded", "true");

		fireEvent.click(screen.getByRole("button", { name: "Expand Endpoints" }));
		expect(screen.queryByText("Node 01")).toBeNull();
		expect(screen.getByText("Endpoint 01")).toBeInTheDocument();
		expect(
			screen.getByRole("link", { name: "Endpoint 01 (endpoint-01)" }),
		).toHaveAttribute("data-leading-icon-name", "tabler:link");
		expect(
			screen.getByRole("button", { name: "Expand Nodes" }),
		).toHaveAttribute("aria-expanded", "false");

		rerender(
			<ResourceNavigation
				ariaLabel="Primary navigation"
				groups={groups}
				pathname="/endpoints"
				onNavigate={vi.fn()}
				onResourceRequested={onResourceRequested}
			/>,
		);

		fireEvent.click(screen.getByRole("button", { name: "Collapse Endpoints" }));
		expect(screen.queryByText("Endpoint 01")).toBeNull();
		expect(
			screen.getByRole("button", { name: "Expand Endpoints" }),
		).toHaveAttribute("aria-expanded", "false");
		expect(
			onResourceRequested.mock.calls.map(([resourceId]) => resourceId),
		).toEqual(["users", "nodes", "endpoints", "endpoints"]);
	});

	it("opens nested routes, scrolls active child, and uses guarded navigation", async () => {
		const onNavigate = vi.fn();
		const onResourceNavigate = vi.fn();
		const scrollIntoView = vi
			.spyOn(HTMLElement.prototype, "scrollIntoView")
			.mockImplementation(() => undefined);
		render(
			<ResourceNavigation
				ariaLabel="Primary navigation"
				groups={groups}
				pathname="/users/user-12"
				onNavigate={onNavigate}
				onResourceNavigate={onResourceNavigate}
			/>,
		);

		const activeUser = screen.getByRole("link", {
			name: "User 12 (user-12)",
		});
		expect(
			screen.getByRole("button", { name: "Collapse Users" }),
		).toHaveAttribute("aria-expanded", "true");
		expect(activeUser).toHaveClass("bg-primary/10");
		expect(activeUser).toHaveClass("rounded-full");
		expect(activeUser).toHaveAttribute("aria-current", "page");
		expect(activeUser).not.toHaveAttribute("title");
		expect(activeUser).toHaveAttribute(
			"data-leading-icon-name",
			"tabler:user-circle",
		);
		await waitFor(() => expect(scrollIntoView).toHaveBeenCalled());

		fireEvent.click(activeUser);
		expect(onResourceNavigate).toHaveBeenCalledWith("/users/user-12");
		expect(onNavigate).not.toHaveBeenCalled();
	});

	it("uses instance-specific disclosures and requests data outside the state updater", () => {
		const onResourceRequested = vi.fn();
		const { container } = render(
			<>
				<ResourceNavigation
					ariaLabel="Desktop navigation"
					groups={groups}
					pathname="/users"
					onNavigate={vi.fn()}
					onResourceRequested={onResourceRequested}
				/>
				<ResourceNavigation
					ariaLabel="Mobile navigation"
					groups={groups}
					pathname="/users"
					onNavigate={vi.fn()}
				/>
			</>,
		);

		const disclosureIds = [
			...container.querySelectorAll("[aria-controls]"),
		].map((button) => button.getAttribute("aria-controls"));
		expect(new Set(disclosureIds).size).toBe(disclosureIds.length);

		const collapseUsers = screen.getAllByRole("button", {
			name: "Collapse Users",
		})[0];
		if (!collapseUsers) throw new Error("Users disclosure is missing.");
		fireEvent.click(collapseUsers);
		expect(onResourceRequested).toHaveBeenCalledTimes(1);
		expect(onResourceRequested).toHaveBeenLastCalledWith("users");

		const expandUsers = screen.getAllByRole("button", {
			name: "Expand Users",
		})[0];
		if (!expandUsers) throw new Error("Users disclosure is missing.");
		fireEvent.click(expandUsers);
		expect(onResourceRequested).toHaveBeenCalledTimes(2);
		expect(onResourceRequested).toHaveBeenLastCalledWith("users");
	});
});
