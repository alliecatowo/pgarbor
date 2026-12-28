// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import assert from "node:assert/strict";
import { EventEmitter } from "node:events";
import { observe, controlResult } from "./stack-output.mjs";

const records = [];
const child = new EventEmitter();
child.stderr = new EventEmitter();
let serving = false;
observe(
  "worker",
  child,
  () => false,
  () => serving,
  (line) => records.push(JSON.parse(line)),
);
child.emit("spawn");
const secret = "sensitive fixture";
child.stderr.emit("data", secret);
child.stderr.emit("data", secret);
serving = true;
child.stderr.emit("data", Buffer.alloc(1024 * 1024, secret));
child.stderr.emit("data", "\n" + secret);
child.stderr.emit("error", Error(secret));
child.emit("exit", 17, null);
assert.deepEqual(
  records.map((e) => e.event),
  [
    "started",
    "startup_output",
    "diagnostic",
    "stream_error",
    "unexpected_exit",
  ],
);
assert.ok(
  records.every(
    (e) => e.component === "worker" && Number.isFinite(Date.parse(e.time)),
  ),
);
assert.equal(records.at(-1).code, 17);
assert.ok(!JSON.stringify(records).includes(secret));

const messages = [];
const log = (line) => messages.push(line);
const output = { log, error: log };
controlResult(
  {
    status: 0,
    stdout:
      secret +
      "\nTeam slots in use 1 / 2\nTenant binding verified " +
      secret +
      "\n",
    stderr: secret,
  },
  output,
);
assert.throws(() =>
  controlResult(
    {
      status: 1,
      stderr: secret + "\nControl database: Unknown organization\n" + secret,
    },
    output,
  ),
);
assert.throws(() =>
  controlResult({ status: null, error: Error(secret) }, output),
);
assert.deepEqual(messages, [
  "Team slots in use 1 / 2",
  "Control database: Unknown organization",
]);
for (const source of ["owner", "operator", "owner and operator"]) {
  const line = "Organization project access export-only (" + source + ")";
  const accepted = [];
  controlResult(
    { status: 0, stdout: line + "\n" + line + secret + "\n" },
    { log: (message) => accepted.push(message) },
  );
  assert.deepEqual(accepted, [line]);
}
console.log("Private process events and operator output filtering passed");
