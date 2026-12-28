// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { spawnSync } from "node:child_process";

// Run the exact workflow script with disposable inputs and no inherited credentials.
const script = readFileSync(
  new URL("../../.github/workflows/pgarbor-import.yml", import.meta.url),
  "utf8",
)
  .split("<<'JS'\n")[1]
  .split("\n          JS")[0];
const mock = String.raw`
const scenario=process.env.CASE;
let heads=0;
globalThis.fetch=async (url,init)=>{
  if(init.redirect!=="error")throw Error("redirect");
  const path=new URL(url).pathname;
  if(path.endsWith("/pulls/42"))return Response.json({
    base:{ref:"main",repo:{id:30}},state:"open",
    head:{repo:{id:scenario==="fork"?31:30},sha:++heads===2&&scenario==="moved"?"new":process.env.HEAD_SHA}
  });
  if(path.endsWith("/files"))return Response.json([{status:scenario==="removed"?"removed":"added",filename:"test.sql",sha:"blob"}]);
  if(path.endsWith("/contents/test.sql")&&new URL(url).searchParams.get("ref")===process.env.HEAD_SHA)
    return Response.json({path:"test.sql",type:"file",sha:scenario==="different"?"other":"blob",encoding:"base64",content:"U0VMRUNUIDE=",size:8});
  if(path==="/token"&&heads===2)return Response.json({value:"proof"});
  if(path==="/api/free/github/preview"&&init.headers.authorization==="Bearer proof"){
    console.log(init.body);
    return Response.json({id:"test"});
  }
  throw Error("unexpected request");
};
`;
for (const scenario of [
  "valid",
  "fork",
  "moved",
  "removed",
  "different",
  "traversal",
]) {
  const env = {
    CASE: scenario,
    PR_NUMBER: "42",
    HEAD_SHA: "a".repeat(40),
    GITHUB_REPOSITORY: "studio/web",
    GITHUB_REPOSITORY_ID: "30",
    CONNECTION: crypto.randomUUID(),
    SQL_PATHS: scenario === "traversal" ? "../test.sql" : "test.sql",
    ACTIONS_ID_TOKEN_REQUEST_URL: "https://example.invalid/token",
    GITHUB_STEP_SUMMARY: "/dev/null",
  };
  const result = spawnSync(process.execPath, ["--input-type=module"], {
    input: mock + script,
    env,
    encoding: "utf8",
  });
  if (scenario === "valid") {
    assert.equal(result.status, 0, result.stderr);
    assert.deepEqual(JSON.parse(result.stdout), {
      action: "import",
      connection: env.CONNECTION,
      number: 42,
      commit: env.HEAD_SHA,
      files: [{ path: "test.sql", sql: "SELECT 1" }],
    });
  } else {
    assert.equal(result.status, 1);
    assert.equal(result.stdout, "");
  }
}
console.log(
  "Pinned PR reads, fork, moving head, removed path, blob mismatch and traversal checks passed",
);
