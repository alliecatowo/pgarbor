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
