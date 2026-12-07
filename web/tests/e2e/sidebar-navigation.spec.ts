import { expect, test } from "@playwright/test";

import { setAdminToken, setupApiMocks } from "./helpers";

test("sidebar lists section children at the index route", async ({ page }) => {
	await setAdminToken(page);
	await setupApiMocks(page);

	await page.goto("/users");

	const navigation = page.getByRole("navigation");
	await expect(navigation.getByText("No users yet")).toHaveCount(0);
	await expect(
		navigation.getByRole("link", { name: /Demo user/ }).first(),
	).toBeVisible();
});
