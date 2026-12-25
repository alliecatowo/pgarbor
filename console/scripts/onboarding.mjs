// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { setTimeout as delay } from "node:timers/promises";
import { expect } from "@playwright/test";
export async function onboarding({
  browser,
  page,
  login,
  origin,
  team,
  errors,
}) {
  const email = "lee@example.org";
  const denied = await browser.newContext({ ignoreHTTPSErrors: true });
  try {
    expect(await login(await denied.newPage(), "guest")).toBeNull();
  } finally {
    await denied.close();
  }
  const invite = async (address) => {
    await page.getByRole("button", { name: "Invite member" }).click();
    const dialog = page.getByRole("dialog");
    await dialog.getByLabel("Email address").fill(address);
    await dialog.locator('select[name="team"]').selectOption(team.id);
    await dialog.getByRole("button", { name: "Create invitation" }).click();
    await expect(
      page.getByRole("button", { name: "Cancel invitation" }),
    ).toBeVisible();
  };
  await invite("cancel@example.org");
  await page.getByRole("button", { name: "Cancel invitation" }).click();
  await expect(page.getByText("cancel@example.org")).toHaveCount(0);
  const canceled = await browser.newContext({ ignoreHTTPSErrors: true });
  try {
    const view = await canceled.newPage();
    expect(await login(view, "cancel")).toBeNull();
    await expect(
      view.getByText(/New accounts need an invitation/),
    ).toBeVisible();
  } finally {
    await canceled.close();
  }
  await invite(email);
  const guest = await browser.newContext({
    ignoreHTTPSErrors: true,
    viewport: { width: 390, height: 850 },
  });
  try {
    const view = await guest.newPage();
    view.on("pageerror", (e) => errors.push(e.message));
    view.setDefaultTimeout(9000);
    const session = await login(view, "lee");
    expect(session?.user.email).toBe(email);
    expect(session.user.emailVerified).toBe(true);
    const person = session.user;
    const signedInAt = Date.now();
    const teams = async () => {
      await view.goto(origin);
      await view.getByRole("button", { name: "Teams" }).click();
    };
    await teams();
    await expect(view.getByText(/Accept an invitation above/)).toBeVisible();
    await expect(view.getByLabel("Organization name")).toHaveCount(0);
    const create = () =>
      guest.request.post(origin + "/api/auth/organization/create", {
        headers: { origin },
        data: { name: "Garden", slug: "garden" },
      });
    expect((await create()).status()).toBe(403);
    const inbox = view.getByRole("region", { name: "Invitations" });
    await expect(inbox.getByText("Maple", { exact: true })).toBeVisible();
    await inbox.getByRole("button", { name: "Review invitation" }).click();
    const dialog = view.getByRole("dialog");
    await expect(dialog.getByText("owner@example.org")).toBeVisible();
    await dialog.getByRole("button", { name: "Accept invitation" }).click();
    await expect(
      view.getByText("Browser check", { exact: true }).first(),
    ).toBeVisible();
    await expect(
      view.getByRole("button", { name: "Invite member" }),
    ).toHaveCount(0);
    await expect(view.getByRole("button", { name: "Add team" })).toHaveCount(0);
    await expect(view.getByText("Download", { exact: true })).toHaveCount(0);
    await expect(view.getByRole("link", { name: "Open in SQL" })).toHaveCount(
      0,
    );
    const direct = await guest.newPage();
    await direct.goto(
      origin +
        (await page
          .getByRole("link", { name: "Open in SQL" })
          .getAttribute("href")),
    );
    await expect(direct.getByText(/Link unavailable/)).toBeVisible();
    await expect(
      direct.getByRole("button", { name: "Open private branch" }),
    ).toHaveCount(0);
    await direct.close();
    expect((await create()).status()).toBe(403);
    console.log(
      "Canceled invitation denied, active invite admitted without organization creation",
    );
    const people = view.getByRole("region", { name: "Organization members" });
    expect(
      await people.evaluate((el) => el.scrollWidth <= el.clientWidth),
    ).toBe(true);
    const endpoint = origin + "/api/teams/" + team.id + "/projects";
    const status = async () => (await guest.request.get(endpoint)).status();
    expect(await status()).toBe(200);
    await page.getByRole("button", { name: "Refresh directory" }).click();
    await page.getByText(/Research members/).click();
    await page
      .getByRole("button", { name: "Remove " + email + " from Research" })
      .click();
    await page
      .getByRole("button", { name: "Remove from team", exact: true })
      .click();
    await expect.poll(status).toBe(404);
    await page.getByLabel("Add to Research").selectOption(person.id);
    await page
      .getByRole("button", { name: "Add to team", exact: true })
      .click();
    await expect.poll(status).toBe(200);
    await page
      .getByRole("button", { name: "Remove " + email + " from organization" })
      .click();
    await page
      .getByRole("button", { name: "Remove from organization", exact: true })
      .click();
    await expect.poll(status).toBe(404);
    await teams();
    await expect(
      view.getByRole("region", { name: "Invitations" }),
    ).toBeVisible();
    await expect(view.getByText("Browser check", { exact: true })).toHaveCount(
      0,
    );
    // Four fresh sign-ins share one client address. Respect the provider's
    // three attempts per ten seconds, even on a fast local browser.
    await delay(Math.max(0, signedInAt + 11000 - Date.now()));
    const returning = await browser.newContext({ ignoreHTTPSErrors: true });
    try {
      const again = await login(await returning.newPage(), "lee");
      expect(again?.user.id).toBe(person.id);
      const summary = origin + "/api/directory/sessions";
      const response = await guest.request.get(summary);
      expect(response.status()).toBe(200);
      expect(response.headers()["cache-control"]).toContain("no-store");
      const { sessions } = await response.json();
      expect(sessions.map((item) => item.current)).toEqual([true, false]);
      for (const item of sessions) {
        expect(Object.keys(item).sort()).toEqual([
          "browser",
          "current",
          "expires",
          "started",
        ]);
        expect(item.browser).toBe("Chrome");
        expect(Date.parse(item.started)).toBeLessThan(Date.parse(item.expires));
      }
      await view.getByRole("button", { name: "Sessions", exact: true }).click();
      const panel = view.getByRole("dialog", { name: "Active sessions" });
      await expect(panel.getByText("This session")).toBeVisible();
      await expect(panel.getByText("2 active sessions")).toBeVisible();
      expect(
        await panel.evaluate((el) => el.scrollWidth <= el.clientWidth),
      ).toBe(true);
      const end = panel.getByRole("button", {
        name: "Sign out other sessions",
      });
      await end.click();
      await panel.getByRole("button", { name: "Cancel" }).click();
      expect((await returning.request.get(summary)).status()).toBe(200);
      await end.click();
      await panel.getByRole("button", { name: "Confirm sign-out" }).click();
      await expect(panel.getByText("Other sessions signed out.")).toBeVisible();
      await expect(panel.getByRole("listitem")).toHaveCount(1);
      await expect(end).toHaveCount(0);
      expect((await returning.request.get(summary)).status()).toBe(401);
      expect((await guest.request.get(summary)).status()).toBe(200);
      expect((await page.request.get(endpoint)).status()).toBe(200);
      await panel.getByRole("button", { name: "Refresh" }).click();
      await expect(panel.getByText("Only this session")).toBeVisible();
      console.log(
        "Private session summary, cancellation, other sign-out and account isolation passed",
      );
    } finally {
      await returning.close();
    }
    console.log(
      "Keycloak authorization code login and verified email gate passed",
    );
    console.log(
      "Two-session verified invitation, assignment and revocation passed",
    );
  } finally {
    await guest.close();
  }
}
