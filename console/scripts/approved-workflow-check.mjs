// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { approvalCheck } from "../lib/preview-check.ts";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { spawnSync } from "node:child_process";
const script = readFileSync(
  new URL("../../.github/workflows/pgarbor-check.yml", import.meta.url),
  "utf8",
)
  .split("<<'JS'\n")[1]
  .split("\n          JS")[0];
const mock = String.raw`
const {CASE,APPROVED_HEAD,CONNECTION,PREVIEW}=process.env;
let reads=0,sends=0;
globalThis.fetch=async (input,init)=>{
  const u=new URL(input);
  if(init.redirect!=="error") throw Error("redirect");
  if(u.href==="https://api.github.com/repos/studio/api/pulls/42"){
    reads++;
    return Response.json({state:CASE==="closed"?"closed":"open",base:{ref:"main",repo:{id:30}},
      head:{repo:{id:CASE==="fork"?31:30},sha:CASE==="moved"&&reads===2?"new":APPROVED_HEAD}});
  }
  const endpoint="https://pgarbor.vercel.app/api/free/github/check";
  if(u.pathname==="/token"&&reads===(APPROVED_HEAD?1:0)&&
    u.searchParams.get("audience")===endpoint+"#"+CONNECTION+"/42/"+PREVIEW+"/3"+(APPROVED_HEAD?"/approved/"+APPROVED_HEAD:""))
    return Response.json({value:"proof"});
  if(u.href===endpoint&&init.headers.authorization==="Bearer proof"&&
     JSON.parse(init.body).approvedHead===(APPROVED_HEAD||undefined)){
    if(sends++) return new Response(null,{status:403});
    return Response.json({revision:3,approvedHead:CASE==="missing"?undefined:APPROVED_HEAD||undefined,results:[{rows:[["42"]]}]});
  }
  throw Error("unexpected request");
};
`;
for (const scenario of [
  "plain",
  "approved",
  "missing",
  "fork",
  "closed",
  "moved",
  "short",
]) {
  const result = spawnSync(process.execPath, ["--input-type=module"], {
    input: mock + script,
    env: {
      CASE: scenario,
      NUMBER: "42",
      REVISION: "3",
      CONNECTION: crypto.randomUUID(),
      PREVIEW: crypto.randomUUID(),
      APPROVED_HEAD:
        scenario === "plain"
          ? ""
          : scenario === "short"
            ? "abc"
            : "a".repeat(40),
      GITHUB_REPOSITORY: "studio/api",
      GITHUB_REPOSITORY_ID: "30",
      ACTIONS_ID_TOKEN_REQUEST_URL: "https://example.invalid/token",
    },
    encoding: "utf8",
  });
  if (["plain", "approved"].includes(scenario)) {
    assert.equal(result.status, 0, result.stderr);
    assert.equal(
      result.stdout.includes("Verified team approval"),
      scenario === "approved",
    );
  } else {
    assert.equal(result.status, 1);
    assert.equal(result.stdout, "");
  }
}

const file = { repository: "studio/api", pr: 42, commit: "a".repeat(40) };
const receipt = { branch: "main", files: [file] };
const preview = {
  id: "p",
  name: "pr-42",
  revision: 2,
  repository: file.repository,
  check_connection: "c",
  receipt,
};
const review = { preview: "p", revision: 2, receipt, decision: "approved" };
assert.equal(
  approvalCheck(preview, [review]).command,
  "gh workflow run pgarbor-check.yml --repo studio/api --ref main -f connection=c -f number=42 -f preview=p -f revision=2 -f approved_head=" +
    file.commit,
);
for (const other of [
  { ...review, revision: 1 },
  { ...review, receipt: null },
  { ...review, decision: null },
]) {
  assert.equal(approvalCheck(preview, [other]).command, undefined);
}
assert.equal(
  approvalCheck({ ...preview, receipt: { ...receipt, files: [file, {}] } }, [
    review,
  ]).command,
  undefined,
);
