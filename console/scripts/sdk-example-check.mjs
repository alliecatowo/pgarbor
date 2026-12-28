// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import assert from "node:assert/strict";
import { mkdirSync, writeFileSync } from "node:fs";
import { execFileSync } from "node:child_process";
import { join } from "node:path";
import { examples, sdkSource, parseBindings } from "../lib/sdk-source.ts";
import { validParameters } from "../free/parameters.mjs";

const cwd = process.argv[2];
assert.equal(parseBindings(" "), undefined);
assert.deepEqual(parseBindings("[]"), []);
for (const bad of [null, [1], {}, ["\0"], ["\ud800"], Array(129).fill("")]) {
  assert.throws(() => parseBindings(JSON.stringify(bad)));
  assert.equal(validParameters(bad), false);
}
const values = ['O\'Brien · 🌳\n"quoted" \\backslash \t ${literal}', null];
const sql = 'SELECT $1::text AS "name",\n $2::text AS missing FROM cloud_test';
for (const key of Object.keys(examples)) {
  const source = sdkSource(key, "review", sql, values);
  assert(!source.includes(".save("));
  assert(source.includes('"review"'));
  assert(!source.includes("pgas_"));
  const name = {
    node: "generated.mjs",
    python: "generated.py",
    go: "generated.go",
    rust: "src/bin/generated.rs",
    vercel: "function.mjs",
  }[key];
  if (key === "rust") mkdirSync(join(cwd, "src/bin"), { recursive: true });
  writeFileSync(join(cwd, name), source, { flag: "wx" });
}
const run = (cmd, args) => execFileSync(cmd, args, { cwd, stdio: "inherit" });
run("node", ["--check", "generated.mjs"]);
run("node", ["--check", "function.mjs"]);
run(".venv/bin/python", ["-m", "py_compile", "generated.py"]);
run("go", ["build", "-o", "generated-go", "generated.go"]);
run("cargo", ["build", "--offline", "--bin", "generated"]);
console.log("Cloud SQL generated examples compiled against the installed SDKs");
