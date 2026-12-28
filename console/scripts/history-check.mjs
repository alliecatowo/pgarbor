// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { expect } from "@playwright/test";
import {
  exec,
  create_snapshot,
  fork_branch,
  switch_branch,
  save_image,
} from "../../demo/web/pkg/pgarbor_wasm.js";

export async function checkHistory({ page, api, headers }) {
  const workspace = "/api/free/workspace";
  const put = async () => {
    const bytes = Buffer.from(save_image());
    const response = await api.put(workspace, { headers, data: bytes });
    expect(response.status()).toBe(204);
    headers["x-revision"] = response.headers()["x-revision"];
    return bytes;
  };
  const ok = (result) => expect(JSON.parse(result).ok).toBe(true);
  ok(exec("INSERT INTO cloud_test VALUES (42),(42)"));
  ok(switch_branch("main"));
  ok(exec("ALTER TABLE cloud_test ADD COLUMN note text"));
  ok(create_snapshot("main", "recent"));
  ok(fork_branch("newer", "main"));
  const current = await put();
  const requests = [];
  page.on("request", (r) => {
    if (r.url().includes("/api/free/workspace")) requests.push(r.method());
  });
  await page.goto("/console");
  await page.getByText("Save history (1)").click();
  await page.getByRole("button", { name: "Compare", exact: true }).click();
  const dialog = page.getByRole("dialog");
  await expect(dialog.getByText("Removed · newer")).toBeVisible({
    timeout: 20000,
  });
  await expect(dialog.getByText(/Removed .*recent/)).toBeVisible();
  await expect(dialog.getByText("Column · cloud_test.note")).toBeVisible();
  await expect(dialog.getByText("Counts only", { exact: true })).toBeVisible();
  await dialog.getByLabel("Compare a shared branch").selectOption("review");
  await expect(dialog.getByText("−2 removed")).toBeVisible();
  await expect(dialog.getByText("3 → 1")).toBeVisible();
  expect(await dialog.evaluate((el) => el.scrollWidth <= el.clientWidth)).toBe(
    true,
  );
  expect(requests).toEqual(["GET", "GET"]);
  const read = async () =>
    Buffer.from(await (await api.get(workspace, { headers })).body());
  expect((await read()).equals(current)).toBe(true);
  ok(exec("INSERT INTO cloud_test(id) VALUES (99)"));
  const newer = await put();
  await page.keyboard.press("Escape");
  await page.getByRole("button", { name: "Restore", exact: true }).click();
  await expect(page.getByText(/Could not access that save/)).toBeVisible();
  expect((await read()).equals(newer)).toBe(true);
  console.log(
    "Restore preview checked schema, duplicate rows, snapshots, lost branches, isolation and stale revision rejection",
  );
}
