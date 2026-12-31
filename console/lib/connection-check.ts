// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
// This file runs on the customer's server. Never include the issued token.
export function connectionCheck(
  id: string,
  preview: boolean,
  branch: string | null,
  writable: boolean,
  vercel: boolean,
) {
  const expected = JSON.stringify({
    id,
    target: preview ? "preview" : "project",
    branch,
    writable,
  });
  const variable = vercel ? "PGARBOR_CHECK_OIDC" : "PGARBOR_SQL_TOKEN";
  return `// PGArbor · Node 22+ · node check.mjs [--query]
const expected = ${expected};
const token = process.env.${variable};
const url = "https://pgarbor.vercel.app/api/free/sql";
async function request(path, body) {
  const response = await fetch(url + path, {
    method: body ? "POST" : "GET",
    redirect: "error",
    signal: AbortSignal.timeout(20000),
    headers: {
      authorization: "Bearer " + token,
      ...(body ? {"content-type":"application/json"} : {}),
    },
    body: body && JSON.stringify(body),
  });
  if (!response.ok) {
    console.error("HTTP", response.status, "Check access, expiry and the current revision.");
    process.exit(1);
  }
  return response.json();
}
if (!token) {
  console.error("Set ${variable} on the server first.");
  process.exit(1);
}
try {
  const grant = await request("/connection");
  if (Object.keys(expected).some(key => grant[key] !== expected[key])) {
    console.error("Wrong grant or scope. Check the credential and download a fresh check.");
    process.exit(1);
  }
  const branch = expected.branch ?? "main";
  console.log("Verified", expected.target, expected.id.slice(0,8),
    expected.branch ?? "all branches", expected.writable ? "save grant" : "discard only",
    "revision", grant.revision, "expires", new Date(grant.expires * 1000).toISOString());
  if (process.argv.includes("--query")) {
    const result = await request("", {
      branch, revision: grant.revision, save:false,
      sql:"SELECT $1::int + 1 AS answer", params:["41"],
    });
    if (result.results?.[0]?.rows?.[0]?.[0] !== "42") {
      console.error("Unexpected query result.");
      process.exit(1);
    }
    console.log("Query passed on", branch, "with changes discarded.");
  }
} catch {
  console.error("Connection failed. Check network access and service status.");
  process.exitCode = 1;
}
`;
}
