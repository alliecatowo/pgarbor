// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import assert from "node:assert/strict";
import { fileURLToPath } from "node:url";
import { Client } from "@modelcontextprotocol/sdk/client/index.js";
import { StdioClientTransport } from "@modelcontextprotocol/sdk/client/stdio.js";
const token = "pgas_" + "1".repeat(64);
for (const mode of [
  "ok",
  "wide",
  "write",
  "wrong",
  "expired",
  "switch",
  "moved",
  "revoked",
  "stale",
  "error",
  "large",
  "mismatch",
]) {
  const id = crypto.randomUUID();
  const client = new Client({ name: "test", version: "1" });
  const transport = new StdioClientTransport({
    command: process.execPath,
    args: [
      "--import",
      new URL("./fixture.mjs", import.meta.url).href,
      fileURLToPath(new URL("./server.mjs", import.meta.url)),
      id,
    ],
    env: { SCENARIO: mode, PGARBOR_MCP_TOKEN: token },
  });
  try {
    await client.connect(transport);
    const tools = await client.listTools();
    assert.deepEqual(
      tools.tools.map((t) => t.name),
      ["pgarbor_cloud_connection", "pgarbor_cloud_query"],
    );
    const call = async (action, args = {}) => {
      const result = await client.callTool({
        name: "pgarbor_cloud_" + action,
        arguments: args,
      });
      assert(!JSON.stringify(result).includes(token));
      return result;
    };
    const args = { sql: "SELECT $1::text", params: [null], revision: 7 };
    assert.ok((await call("query", args)).isError);
    const scope = await call("connection");
    if (["wide", "write", "wrong", "expired"].includes(mode)) {
      assert.ok(scope.isError, mode);
      continue;
    }
    assert.equal(JSON.parse(scope.content[0].text).id, id);
    if (mode === "ok") {
      for (const extra of [
        { save: true },
        { branch: "main" },
        { revision: 6 },
        { token: "other" },
        { params: [42] },
      ])
        assert.ok((await call("query", { ...args, ...extra })).isError);
    }
    const reply = await call("query", args);
    if (mode === "ok") {
      assert(!reply.isError, reply.content[0].text);
      assert.deepEqual(JSON.parse(reply.content[0].text), {
        target: "preview",
        branch: "review",
        revision: 7,
        remaining: 119,
        results: [{ rows: [[null]] }],
      });
    } else {
      assert.ok(reply.isError, mode);
      assert.match(
        reply.content[0].text,
        {
          large: /32 KiB/,
          error: /request failed/,
          stale: /Revision/,
          moved: /Revision/,
          mismatch: /Revision/,
        }[mode] ?? /grant ID/,
      );
    }
  } finally {
    await client.close();
  }
}
console.log(
  "Cloud MCP stdio, scope checks, pinned queries, revocation, output limits and redaction passed",
);

const { execFileSync } = await import("node:child_process");
const id = crypto.randomUUID();
const config = (host) =>
  execFileSync(process.execPath, ["config.mjs", host, id], {
    encoding: "utf8",
    env: { PGARBOR_MCP_TOKEN: token },
  });
const claude = JSON.parse(config("claude")).mcpServers.pgarbor_cloud;
assert.equal(claude.env.PGARBOR_MCP_TOKEN, "${PGARBOR_MCP_TOKEN}");
assert.equal(claude.args[1], id);
const codex = config("codex");
assert(codex.includes(JSON.stringify(claude.args)));
assert(!codex.includes(token));
