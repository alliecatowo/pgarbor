// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { chromium, expect } from "@playwright/test";
import { randomBytes } from "node:crypto";
import { readFileSync } from "node:fs";
import { Decrypter } from "age-encryption";
import { cleanup } from "./cloud-test-cleanup.mjs";

const baseURL = process.argv[2];
if (!["http://localhost:8149", "https://pgarbor.vercel.app"].includes(baseURL))
  throw Error("Expected loopback or the public PGArbor site");
const origin = { origin: baseURL };
const browser = await chromium.launch({
  channel: process.env.CHROME_CHANNEL || "chrome",
});
const clients = [];
const password = randomBytes(24).toString("hex");
let step = "register disposable account";
try {
  const ctx = await browser.newContext({ baseURL });
  const api = ctx.request;
  const response = await api.post("/api/free/sign-up/email", {
    headers: origin,
    data: { username: "drill" + randomBytes(7).toString("hex"), password },
    maxRedirects: 0,
  });
  if (!response.ok()) throw Error();
  clients.push(ctx);
  const me = async () => {
    const result = await api.get("/api/free/me");
    if (!result.ok()) throw Error();
    return result.json();
  };
  const { owner, project: initial } = await me();
  if (!owner || initial) throw Error();
  const page = await ctx.newPage();
  page.setDefaultTimeout(25000);
  const click = (name) => page.getByText(name, { exact: true }).click();
  step = "create starter and save on preview";
  await page.goto("/console?template=subscriptions");
  await expect(page.getByLabel("Start with")).toHaveValue("subscriptions");
  await click("Create project");
  await expect(page.getByLabel("Cloud branch")).toHaveValue("preview", {
    timeout: 45000,
  });
  await click("Query 2 · preview");
  page.once("dialog", (dialog) => dialog.accept());
  await click("Run & save");
  await expect(page.locator("td").filter({ hasText: /^240$/ })).toBeVisible();
  await click("Projects");
  step = "export and independently decrypt backup";
  await click("Back up & verify");
  async function download(label) {
    const event = page.waitForEvent("download");
    await click(label);
    return readFileSync(await (await event).path());
  }
  const key = await download("Download new recovery key");
  const backup = await download("Download encrypted backup");
  const reader = new Decrypter();
  reader.addIdentity(key.toString().trim().split("\n").at(-1));
  const image = await reader.decrypt(backup);
  const before = await me();
  if (before.owner !== owner || before.project?.name !== "Subscriptions")
    throw Error();
  const getImage = async (revision) => {
    const response = await api.get("/api/free/workspace", {
      headers: { "x-workspace-owner": owner, "x-revision": String(revision) },
    });
    if (!response.ok() || !(await response.body()).equals(image)) throw Error();
  };
  await getImage(before.project.revision);
  step = "remove synthetic project";
  page.once("dialog", (dialog) =>
    dialog.message().startsWith("Delete your cloud database")
      ? dialog.accept()
      : dialog.dismiss(),
  );
  await click("Delete cloud copy");
  await click("Restore from backup");
  if ((await me()).project) throw Error();
  const start = Date.now();
  step = "restore encrypted backup";
  await page.getByLabel("Check backup locally").setInputFiles({
    name: "check.pga.age",
    mimeType: "application/octet-stream",
    buffer: backup,
  });
  await page
    .getByLabel(/Recovery key for/)
    .setInputFiles({ name: "key.txt", mimeType: "text/plain", buffer: key });
  await expect(page.getByText("Ready to restore")).toBeVisible();
  await click("Upload and restore");
  await expect(
    page.getByText("Restored and verified against your backup."),
  ).toBeVisible();
  step = "compare restored bytes and execute SQL on both branches";
  const restored = await me();
  if (
    restored.owner !== owner ||
    restored.project.revision === before.project.revision
  )
    throw Error();
  await getImage(restored.project.revision);
  for (const [branch, price] of [
    ["main", "12"],
    ["preview", "16"],
  ]) {
    const result = await api.post("/api/free/workspace/query", {
      headers: {
        ...origin,
        "x-workspace-owner": owner,
        "x-revision": String(restored.project.revision),
      },
      data: {
        branch,
        sql: "SELECT monthly_usd FROM plans WHERE id=2",
        save: false,
      },
    });
    expect((await result.json()).results[0].rows).toEqual([[price]]);
  }
  console.log(
    "Encrypted restore, exact bytes and both branch queries passed in",
    Date.now() - start,
    "ms after project removal.",
  );
} catch {
  // Public logs must never include browser traces, credentials or API bodies.
  throw Error("Recovery drill failed during " + step);
} finally {
  try {
    await cleanup(clients, origin, password);
  } catch {
    throw Error("Could not confirm disposable account cleanup");
  } finally {
    await browser.close();
  }
}
