// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import assert from "node:assert/strict";
import { createServer } from "node:http";
import { once } from "node:events";
import { join } from "node:path";
import { serverSql } from "../lib/server-sql.ts";
import { activity } from "../lib/activity.ts";

export async function checkRunnerOutcomes({
  web,
  team,
  actor,
  project,
  origin,
  dir,
}) {
  const previous = process.env.PGARBOR_COMPUTE_SOCKET;
  const socket = join(dir, "outcomes.sock");
  process.env.PGARBOR_COMPUTE_SOCKET = socket;
  const call = () =>
    serverSql(
      web,
      team,
      actor,
      new Request(origin + "?project=" + project, {
        method: "POST",
        headers: { origin, "content-type": "text/plain;charset=UTF-8" },
        body: "SELECT 'private_fixture'",
      }),
      origin,
    );
  const replies = [503, 200];
  const server = createServer((req, res) => {
    req.resume();
    req.once("end", () =>
      res.writeHead(replies.shift()).end("private_fixture"),
    );
  });
  try {
    // Missing socket, explicit stop and unusable output all have the same public status.
    for (const expected of ["unavailable", "stopped", "unavailable"]) {
      if (expected === "stopped") {
        server.listen(socket);
        await once(server, "listening");
      }
      const response = await call();
      assert.equal(response.status, 503);
      assert.ok(!(await response.text()).includes("private_fixture"));
      const report = await activity(
        web,
        team,
        actor,
        new Request(origin + "?category=failures&project=" + project),
        origin,
      );
      assert.equal(report.status, 200);
      const { events } = await report.json();
      assert.equal(events[0].failure, expected);
      assert.equal(events[0].action, "query-failed");
      assert.ok(!JSON.stringify(events).includes("private_fixture"));
    }
    assert.equal(replies.length, 0);
    console.log(
      "Socket loss, explicit runner stop, malformed response and redacted activity passed",
    );
  } finally {
    if (previous === undefined) delete process.env.PGARBOR_COMPUTE_SOCKET;
    else process.env.PGARBOR_COMPUTE_SOCKET = previous;
    if (server.listening) await new Promise((resolve) => server.close(resolve));
  }
}
