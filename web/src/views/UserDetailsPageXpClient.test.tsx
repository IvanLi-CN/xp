import {
	cleanup,
	fireEvent,
	screen,
	waitFor,
	within,
} from "@testing-library/react";
import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";

import { fixtureCatalog } from "../fixture-policy/catalog";
import {
	mockFetchSubscription,
	mockReadAdminToken,
	mockUserId,
	renderPage,
	setupMocks,
} from "./UserDetailsPage.testSupport";

describe("<UserDetailsPage /> XP Client format", () => {
	beforeEach(() => {
		vi.resetAllMocks();
		mockReadAdminToken.mockReturnValue("admintoken");
		mockUserId.mockReturnValue(fixtureCatalog.identifier.userPrimary());
	});

	afterEach(() => cleanup());

	async function selectXpClient() {
		const group = await screen.findByTestId("subscription-format");
		fireEvent.click(within(group).getByLabelText("XP Client"));
	}

	it("copies the token URL without a format query", async () => {
		const writeText = vi.fn().mockResolvedValue(undefined);
		Object.defineProperty(navigator, "clipboard", { value: { writeText } });
		setupMocks();
		renderPage();
		await selectXpClient();
		fireEvent.click(
			await screen.findByRole("button", { name: "Copy subscription URL" }),
		);
		expect(writeText).toHaveBeenCalledWith(
			expect.stringMatching(
				/^https:\/\/[^/]+\/api\/sub\/fixture-token-254\/xp-client$/,
			),
		);
	});

	it("fetches the projection preview and hides the Mihomo-only mirror toggle", async () => {
		setupMocks();
		renderPage();
		await selectXpClient();
		expect(
			screen.queryByLabelText("Use XP mirror for external resources"),
		).toBeNull();
		fireEvent.click(await screen.findByRole("button", { name: "Fetch" }));
		await waitFor(() => {
			expect(mockFetchSubscription).toHaveBeenCalledWith(
				fixtureCatalog.token.fixture254(),
				"xp-client",
			);
		});
	});
});
