// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { expect } from "@playwright/test";
import { Decrypter } from "age-encryption";
import { readFile } from "node:fs/promises";

export async function checkArchive(page, click, editor) {
  const dialog = page.getByRole("dialog");
  const download = async (label) => {
    const [file] = await Promise.all([
      page.waitForEvent("download"),
      click(label),
    ]);
    return file.path();
  };
  const draft = "-- café 🌲\nDELETE FROM sales;";
  await editor.fill(draft);
  await click("Saved queries");
  await dialog.getByLabel("Query title").fill("Private draft");
  await click("Save query");
  await expect(dialog.getByText("2 of 20")).toBeVisible();
  await dialog.getByLabel("Search saved queries").fill("Ticket");
  await click("Back up or restore queries");
  const wrong = await download("Download new library key");
  const key = await download("Download new library key");
  const path = await download("Back up all queries");
  const encrypted = await readFile(path);
  expect(encrypted.includes("Private draft")).toBe(false);
  const secret = (await readFile(key, "utf8")).trim().split("\n").at(-1);
  const reader = new Decrypter();
  reader.addIdentity(secret);
  const json = JSON.parse(
    new TextDecoder().decode(await reader.decrypt(encrypted)),
  );
  expect(json.format).toBe("pgarbor-saved-queries-v1");
  expect(json.queries).toHaveLength(2);
  expect(json.queries).toContainEqual({
    title: "Private draft",
    statement: draft,
  });
  expect(json.queries).toContainEqual({
    title: "Ticket changes",
    statement: "SELECT 42",
  });
  const writes = [];
  const observe = (r) => {
    if (r.method() !== "GET")
      writes.push([new URL(r.url()).pathname, r.postData()]);
  };
  page.on("request", observe);
  await dialog.getByLabel("Encrypted query library").setInputFiles(path);
  await dialog.getByLabel("Library recovery key").setInputFiles(wrong);
  await click("Preview queries locally");
  await expect(dialog.getByRole("alert")).toContainText("Cannot unlock");
  await dialog.getByLabel("Library recovery key").setInputFiles(key);
  await click("Preview queries locally");
  await expect(dialog.getByText("Already saved", { exact: false })).toHaveCount(
    2,
  );
  const index = json.queries.findIndex((q) => q.title === "Ticket changes") + 1;
  const add = page.getByRole("button", { name: "Add selected queries" });
  await expect(add).toBeDisabled();
  await dialog.getByLabel("Include query " + index).check();
  await expect(add).toBeDisabled();
  await dialog.getByLabel("Restore title " + index).fill("Recovered draft");
  await expect(add).toBeEnabled();
  expect(
    await dialog.evaluate((el) => el.scrollWidth <= el.clientWidth + 1),
  ).toBe(true);
  expect(writes.length).toBe(0);
  await add.click();
  await expect(dialog.getByText("3 of 20")).toBeVisible();
  page.off("request", observe);
  expect(writes.length).toBe(1);
  expect(writes[0][0]).toBe("/api/free/saved-queries");
  expect(JSON.parse(writes[0][1])).toEqual({
    action: "restore",
    queries: [{ title: "Recovered draft", statement: "SELECT 42" }],
  });
  await click("Close library backup");
  await click("Recovered draft");
  await expect(dialog.locator("pre").first()).toHaveText("SELECT 42");
  for (const [title, count] of [
    ["Recovered draft", 2],
    ["Private draft", 1],
  ]) {
    await click(title);
    page.once("dialog", (d) => d.accept());
    await click("Delete query");
    await expect(dialog.getByText(count + " of 20")).toBeVisible();
  }
  await page.keyboard.press("Escape");
  expect(await readFile(await download("Download SQL"), "utf8")).toBe(draft);
  await editor.fill("SELECT 42");
  await click("Saved queries");
  console.log(
    "Encrypted query archive, wrong key, local preview, collision, selective restore and unchanged editor passed",
  );
}
