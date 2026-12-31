// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import assert from "node:assert/strict";
import { Client, CloudError } from "@pgarbor/cloud";
const client = new Client();
const options = { branch: "review", params: ["1"] };
const grant = await client.connection();
assert.equal(grant.target, "project");
assert.equal(grant.branch, "review");
assert.equal(grant.writable, true);
assert.equal(grant.id, process.env.PGARBOR_GRANT_ID);
const result = await client.queryAt(
  "SELECT id, $1::text FROM cloud_test",
  grant.revision,
  {
    branch: "review",
    params: [null],
  },
);
assert.equal(result.results[0].rows[0][1], null);
const sql = "UPDATE cloud_test SET id=id+$1::int RETURNING id";
const next = await client.save(sql, result.revision, options);
assert.equal(next.revision, result.revision + 1);
await assert.rejects(
  client.queryAt("SELECT 1", grant.revision, { branch: "review" }),
  (e) => e instanceof CloudError && e.status === 409,
);
await assert.rejects(
  client.save(sql, result.revision, options),
  (e) => e instanceof CloudError && e.status === 409,
);
