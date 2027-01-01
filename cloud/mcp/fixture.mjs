// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
// Loaded by the stdio test process only.
import assert from "node:assert/strict";
const mode = process.env.SCENARIO;
const url = "https://pgarbor.vercel.app/api/free/sql";
const token = process.env.PGARBOR_MCP_TOKEN;
let reads = 0;
globalThis.fetch = async (endpoint, options) => {
  assert.equal(options.headers.authorization, "Bearer " + token);
  assert.equal(options.redirect, "error");
  if (options.method === "GET") {
    assert.equal(endpoint, url + "/connection");
    reads++;
    const changed = reads > 1;
    if (changed && mode === "revoked")
      return new Response(token, { status: 401 });
    return Response.json({
      target: "preview",
      id: mode === "wrong" ? crypto.randomUUID() : process.argv[2],
      branch:
        mode === "wide"
          ? null
          : changed && mode === "switch"
            ? "main"
            : "review",
      writable: mode === "write",
      revision: changed && mode === "moved" ? 8 : 7,
      expires: mode === "expired" ? 1 : Math.floor(Date.now() / 1000) + 600,
      privateField: token,
    });
  }
  // Unexpected requests should fail the test, even if server errors are redacted.
  if (!["ok", "large", "stale", "error", "mismatch"].includes(mode))
    process.exit(42);
  assert.equal(endpoint, url);
  assert.equal(reads, 2);
  assert.equal(options.method, "POST");
  assert.deepEqual(JSON.parse(options.body), {
    save: false,
    branch: "review",
    revision: 7,
    sql: "SELECT $1::text",
    params: [null],
  });
  if (mode === "stale") return new Response(token, { status: 409 });
  if (mode === "error") throw Error(token);
  return Response.json({
    revision: mode === "mismatch" ? 8 : 7,
    remaining: 119,
    results: [{ rows: [[mode === "large" ? "x".repeat(32769) : null]] }],
    privateField: token,
  });
};
