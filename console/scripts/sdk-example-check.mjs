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
const grant = {
  id: "12345678-1234-1234-1234-123456789012",
  target: "preview",
  branch: "review",
  writable: false,
  vercel: false,
};
assert.throws(() => sdkSource("node", "main", sql, values, grant));
assert.throws(() => sdkSource("vercel", "review", sql, values, grant));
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
  const checked = sdkSource(key, "review", sql, values, {
    ...grant,
    vercel: key === "vercel",
  });
  assert(checked.includes(grant.id) && !checked.includes(".save("));
  if (key === "vercel") assert(checked.includes("/api/free/sql/" + grant.id));
  writeFileSync(
    join(
      cwd,
      name
        .replace("generated", "checked")
        .replace("function", "checked-vercel"),
    ),
    checked,
    { flag: "wx" },
  );
}
const run = (cmd, args) => execFileSync(cmd, args, { cwd, stdio: "inherit" });
run("node", ["--check", "generated.mjs"]);
run("node", ["--check", "function.mjs"]);
run(".venv/bin/python", ["-m", "py_compile", "generated.py"]);
run("go", ["build", "-o", "generated-go", "generated.go"]);
run("cargo", ["build", "--offline", "--bin", "generated"]);
console.log("Cloud SQL generated examples compiled against the installed SDKs");

run("node", ["--check", "checked-vercel.mjs"]);
run(".venv/bin/python", ["-m", "py_compile", "checked.py"]);
run("go", ["build", "-o", "checked-go", "checked.go"]);
run("cargo", ["build", "--offline", "--bin", "checked"]);
writeFileSync(
  join(cwd, "check-grant.mjs"),
  `
import assert from "node:assert/strict";
process.env.PGARBOR_SQL_TOKEN="pgas_"+"a".repeat(64);
const grant=${JSON.stringify(grant)};
let override, calls=0;
globalThis.fetch=async (url,opts)=>{
 if (opts.method==="GET") {
   assert(url.endsWith("/connection"));
   return Response.json({...grant,revision:7,...override});
 }
 calls++;
 assert.deepEqual(JSON.parse(opts.body),${JSON.stringify({ sql, branch: "review", params: values, save: false, revision: 7 })});
 return Response.json({revision:7,remaining:99});
};
for (override of [{id:"different"},{branch:null},{target:"project"},{writable:true}]) {
 await assert.rejects(import("./checked.mjs?"+Object.keys(override)[0]),/Unexpected PGArbor connection/);
}
assert.equal(calls,0);
override={};
await import("./checked.mjs");
assert.equal(calls,1);
`,
  { flag: "wx" },
);
run("node", ["check-grant.mjs"]);
