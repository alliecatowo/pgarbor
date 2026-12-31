// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import assert from "node:assert/strict";
import { Client, CloudError } from "./index.js";
const token = "pgas_" + "a".repeat(64);
const db = new Client(token);
let calls = 0;
globalThis.fetch = async (url, options) => {
  assert.equal(url, "https://pgarbor.vercel.app/api/free/sql");
  assert.equal(options.redirect, "error");
  assert.equal(options.headers.authorization, "Bearer " + token);
  const input = JSON.parse(options.body);
  assert.deepEqual(input.params, ["a", null]);
  assert.equal(input.save, Boolean(calls++));
  if (input.save) {
    assert.equal(input.revision, 8);
    return new Response(null, { status: 409 });
  }
  return Response.json({ revision: 8 });
};
const options = { params: ["a", null], save: true };
const { revision } = await db.query("SELECT $1,$2", options);
await assert.rejects(
  db.save("SELECT $1,$2", revision, options),
  (e) => e instanceof CloudError && e.status === 409,
);
assert.equal(calls, 2);

const audience =
  "https://pgarbor.vercel.app/api/free/sql/12345678-1234-4321-8123-123456789abc";
const jwt = (aud, n) =>
  "test." +
  Buffer.from(JSON.stringify({ aud })).toString("base64url") +
  "." +
  n;
let requests = 0,
  issued = 0;
globalThis.fetch = async (url, init) => {
  assert.equal(
    init.headers.authorization,
    "Bearer " + jwt(audience, ++requests),
  );
  return new Response(null, { status: 401 });
};
const rotating = Client.vercel(audience, async ({ audience: aud }) =>
  jwt(aud, ++issued),
);
for (const call of [
  () => rotating.query("SELECT 1"),
  () => rotating.save("SELECT 2", 2),
]) {
  await assert.rejects(
    call,
    (e) => e instanceof CloudError && e.status === 401,
  );
}
assert.equal(issued, 2);
for (const invalid of [
  () => jwt("other", 1),
  () => jwt([audience], 1),
  () => token,
  () => jwt(audience, 1) + "\r\n",
  () => {
    throw Error("sensitive");
  },
])
  await assert.rejects(
    Client.vercel(audience, invalid).query("SELECT 1"),
    /identity unavailable/,
  );
assert.throws(() => Client.vercel("https://example.invalid", () => token));
assert.equal(requests, 2);

globalThis.fetch = async (url, init) => {
  assert.equal(init.headers.authorization, "Bearer " + token);
  assert.equal(init.redirect, "error");
  if (init.method === "GET") {
    assert.equal(url, "https://pgarbor.vercel.app/api/free/sql/connection");
    assert.equal(init.body, undefined);
    return Response.json({ revision: 9, branch: null });
  }
  assert.deepEqual(JSON.parse(init.body), {
    branch: "test",
    sql: "SELECT 1",
    save: false,
    revision: 9,
  });
  return new Response(null, { status: 409 });
};
const grant = await db.connection();
assert.equal(grant.branch, null);
assert.throws(() => db.queryAt("SELECT 1", undefined));
await assert.rejects(
  db.queryAt("SELECT 1", grant.revision, { branch: "test" }),
  (e) => e.status === 409,
);
