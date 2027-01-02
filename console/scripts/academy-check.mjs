// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { expect } from "@playwright/test";
export async function checkAcademy(page, layout) {
  const box = page.getByRole("region", { name: "SQL lessons" });
  const check = () => box.getByRole("button", { name: "Check answer" }).click();
  const status = box.getByRole("status");
  const editor = box.locator(".cm-content");
  async function edit(sql) {
    await editor.click();
    await page.keyboard.press("ControlOrMeta+a");
    await page.keyboard.insertText(sql);
  }
  await expect(editor).toBeVisible();
  await check();
  await expect(status).toContainText("Compare", { timeout: 35000 });
  await edit(
    "SELECT artist,sold FROM shows WHERE artist <> 'Echo' ORDER BY sold DESC",
  );
  await check();
  await expect(status).toContainText("Sample passed");
  await expect(
    box.getByRole("table", { name: /Second dataset/ }),
  ).toContainText("Juniper");
  await expect(box.getByRole("table", { name: /Target/ })).toContainText(
    "Echo",
  );
  await edit("SELECT unknown_local_marker FROM shows");
  await check();
  await expect(box.getByRole("alert")).toBeVisible();
  for (let i = 0; i < 4; i++) {
    await box.getByText("Show solution", { exact: true }).click();
    const solution = await box.locator("details[open] pre").innerText();
    await edit(solution);
    await check();
    await expect(status).toContainText("Passed both datasets");
    await layout();
    if (i < 3) await box.getByText("Next lesson →").click();
  }
  await expect(box.getByText("4 of 4 complete")).toBeVisible();
  await expect(box.locator("table").nth(0)).toContainText("35");
  await expect(box.locator("table").nth(1)).toContainText("25");
  await box.getByText("Reset SQL").click();
  await check();
  await expect(status).toContainText("Compare");
  await layout();
  console.log(
    "SQL academy, second dataset, errors, reset and main isolation passed",
  );
}
