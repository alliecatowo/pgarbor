// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import assert from "node:assert/strict";
import { Client, CloudError } from "@pgarbor/cloud";
const client = new Client();
const options = { branch: "review", params: ["1"] };
const result = await client.query("SELECT id, $1::text FROM cloud_test", {
  branch: "review",
  params: [null],
});
assert.equal(result.results[0].rows[0][1], null);
const sql = "UPDATE cloud_test SET id=id+$1::int RETURNING id";
const next = await client.save(sql, result.revision, options);
assert.equal(next.revision, result.revision + 1);
await assert.rejects(
  client.save(sql, result.revision, options),
  (e) => e instanceof CloudError && e.status === 409,
);
