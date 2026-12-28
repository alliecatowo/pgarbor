// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { expect } from "@playwright/test";
export async function checkApp({ page, api, headers, password, baseURL }) {
  const click = (text) =>
    page.getByRole("button", { name: text, exact: true }).click();
  await click("Connect an app");
  const issue = async (writable) => {
    if (writable) await page.getByLabel(/Allow saves/).check();
    await page.getByLabel("SQL token password").fill(password);
    await click("Create SQL token");
    const value = await page.getByLabel("New SQL token").inputValue();
    expect(value.startsWith("pgas_")).toBe(true);
    expect(
      await page.evaluate(() => document.documentElement.scrollWidth),
    ).toBeLessThanOrEqual(320);
    await click("Done");
    return value;
  };
  const url = baseURL + "/api/free/sql";
  const read = await issue(false);
  const write = await issue(true);
  const sql = "SELECT id FROM cloud_test";
  const call = (token, body = { sql }, extra = {}) =>
    fetch(url, {
      method: "POST",
      redirect: "error",
      headers: {
        authorization: "Bearer " + token,
        "content-type": "application/json",
        ...extra,
      },
      body: JSON.stringify(body),
    });
  const revision = Number(headers["x-revision"]);
  const change = {
    sql: "UPDATE cloud_test SET id=$1::int RETURNING id",
    params: ["76"],
    branch: "review",
    save: true,
    revision,
  };
  expect((await call(read, change)).status).toBe(403);
  expect((await call(read, { sql }, { origin: baseURL })).status).toBe(403);
  expect((await call(read, { sql }, { cookie: "x=1" })).status).toBe(403);
  expect((await call(write, { sql, save: true })).status).toBe(400);
  const rows = async (response, value) => {
    expect(response.status).toBe(200);
    const body = await response.json();
    expect(body.results.at(-1).rows).toEqual([[String(value)]]);
    return body;
  };
  await rows(await call(read, { ...change, save: false }), 76);
  await rows(await call(read, { sql, branch: "review" }), 42);
  expect((await call(write, { ...change, params: [76] })).status).toBe(400);
  expect((await call(write, { ...change, params: [] })).status).toBe(422);
  const spec = await (await fetch(baseURL + "/openapi.json")).json();
  const example =
    spec.paths["/api/free/sql"].post.requestBody.content["application/json"]
      .example;
  await rows(await call(read, example), 42);
  const note = "O'Brien · 🌳";
  const sample = await call(read, {
    sql: "SELECT $1::text, $2::text",
    params: [note, null],
  });
  expect(sample.status).toBe(200);
  expect((await sample.json()).results[0].rows).toEqual([[note, null]]);
  const saved = await rows(await call(write, change), 76);
  expect(saved.revision).toBe(revision + 1);
  expect((await call(write, change)).status).toBe(409);
  await rows(await call(read, { sql, branch: "review" }), 76);
  await rows(await call(read), 41);
  const events = (
    await (await api.get("/api/free/activity", { headers })).json()
  ).events;
  expect(events.length).toBe(8);
  expect(JSON.stringify(events).includes(note)).toBe(false);
  expect(events.every((e) => e.source === "api" && e.client && !e.sql)).toBe(
    true,
  );
  const list = await (
    await api.get("/api/free/sql/access", { headers })
  ).json();
  expect(list.keys.every((k) => k.last_read && !k.token && !k.digest)).toBe(
    true,
  );
  await page
    .getByText("Can save changes", { exact: true })
    .locator("../..")
    .getByRole("button", { name: "Revoke" })
    .click();
  await expect(page.getByText("Can save changes", { exact: true })).toHaveCount(
    0,
  );
  expect((await call(write)).status).toBe(401);
  const removed = await api.delete("/api/free/workspace", {
    headers: { ...headers, "x-revision": String(saved.revision) },
  });
  expect(removed.status()).toBe(204);
  expect((await call(read)).status).toBe(401);
  console.log(
    "Mobile app token issuance, discard, saves, revision, activity, revocation and deletion passed",
  );
}
