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
  const source = Number(headers["x-revision"]);
  const original = Buffer.from(
    await (await api.get(workspace, { headers })).body(),
  );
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
  await page.keyboard.press("Escape");
  await page.getByRole("button", { name: "Copy to preview" }).click();
  await expect(dialog.getByLabel("Source save")).toHaveValue(String(source));
  const previews = "/api/free/previews";
  const created = page.waitForResponse((r) =>
    r.url().endsWith(previews + "/history"),
  );
  await dialog.getByRole("button", { name: "Create preview" }).click();
  const result = await created;
  expect(result.status()).toBe(200);
  const { id } = await result.json();
  await expect(
    dialog.getByText("recovery-" + source, { exact: true }),
  ).toBeVisible();
  await expect(
    dialog.getByText("From save " + source, { exact: false }),
  ).toBeVisible();
  expect(await dialog.evaluate((el) => el.scrollWidth <= el.clientWidth)).toBe(
    true,
  );
  const previewHeaders = { ...headers, "x-revision": "1" };
  const image = await api.get(previews + "?id=" + id, {
    headers: previewHeaders,
  });
  expect((await image.body()).equals(original)).toBe(true);
  const query = async (sql, save = false) => {
    const response = await api.post(previews + "/query", {
      headers: previewHeaders,
      data: { preview: id, branch: "review", sql, save },
    });
    expect(response.status()).toBe(200);
    const data = await response.json();
    previewHeaders["x-revision"] = String(data.revision);
    return data.results.at(-1).rows;
  };
  expect(await query("SELECT id FROM cloud_test")).toEqual([["42"]]);
  await query("UPDATE cloud_test SET id=77", true);
  expect(await query("SELECT id FROM cloud_test")).toEqual([["77"]]);
  expect((await read()).equals(current)).toBe(true);
  const stale = { ...headers };
  ok(exec("INSERT INTO cloud_test(id) VALUES (99)"));
  const newer = await put();
  await page.keyboard.press("Escape");
  await page.getByRole("button", { name: "Restore", exact: true }).click();
  await expect(page.getByText(/Could not access that save/)).toBeVisible();
  expect((await read()).equals(newer)).toBe(true);
  const copy = (h) =>
    api.post(previews + "/history", {
      headers: h,
      data: { source, name: "again" },
    });
  expect((await copy(stale)).status()).toBe(409);
  ok(exec("INSERT INTO cloud_test(id) VALUES (100)"));
  await put();
  expect((await copy(headers)).status()).toBe(409);
  expect(await query("SELECT id FROM cloud_test")).toEqual([["77"]]);
  expect(
    (
      await api.delete(previews, { headers: previewHeaders, data: { id } })
    ).status(),
  ).toBe(204);
  console.log(
    "Historical preview preserved original bytes, private edits and source isolation through history pruning",
  );
  console.log(
    "Restore preview checked schema, duplicate rows, snapshots, lost branches, isolation and stale revision rejection",
  );
}
