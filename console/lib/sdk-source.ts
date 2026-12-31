// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
export const examples = {
  node: ["Node.js", "query.mjs"],
  vercel: ["Node.js · Vercel identity", "query.mjs"],
  python: ["Python", "query.py"],
  go: ["Go", "main.go"],
  rust: ["Rust", "main.rs"],
} as const;
export type Language = keyof typeof examples;
export type Bindings = (string | null)[] | undefined;

export function parseBindings(text: string): Bindings {
  if (!text.trim()) return;
  const values: unknown = JSON.parse(text);
  if (
    !Array.isArray(values) ||
    values.length > 128 ||
    values.some(
      (v) =>
        v !== null &&
        (typeof v !== "string" || v.includes("\0") || !v.isWellFormed()),
    )
  )
    throw Error("Invalid parameters");
  return values;
}

// Build only double-quoted literals. Preserve Unicode without interpolation,
// source control characters, literal line separators or language-specific escapes.
function literal(text: string, language: Language) {
  if (!text.isWellFormed() || text.includes("\0")) throw Error("Invalid text");
  return (
    '"' +
    text.replace(/["\\\x00-\x1f\x7f-\uffff]/gu, (c) => {
      if (c === '"' || c === "\\") return "\\" + c;
      if (c === "\n") return "\\n";
      if (c === "\r") return "\\r";
      if (c === "\t") return "\\t";
      const hex = c.charCodeAt(0).toString(16);
      return language === "rust"
        ? "\\u{" + hex + "}"
        : "\\u" + hex.padStart(4, "0");
    }) +
    '"'
  );
}

export type ExpectedGrant = {
  id: string;
  target: "project" | "preview";
  branch: string | null;
  writable: boolean;
  vercel: boolean;
};

export function sdkSource(
  language: Language,
  branch: string,
  sql: string,
  params: Bindings,
  grant?: ExpectedGrant,
) {
  const quote = (text: string) => literal(text, language);
  if (
    grant &&
    (!/^[a-f0-9]{8}(-[a-f0-9]{4}){3}-[a-f0-9]{12}$/.test(grant.id) ||
      (grant.branch !== null && grant.branch !== branch) ||
      (language === "vercel") !== grant.vercel)
  )
    throw Error("Choose an app connection for this SDK and branch.");
  const scope = grant?.branch == null ? null : quote(grant.branch);
  const target = quote(branch),
    statement = quote(sql);
  const list = (none: string, wrap = (s: string) => s) =>
    params?.map((v) => (v === null ? none : wrap(quote(v)))).join(", ");
  switch (language) {
    case "python":
      return `from pgarbor_cloud import Client

db = Client()
${
  grant
    ? `grant = db.connection()
if (grant["id"] != ${quote(grant.id)} or grant["target"] != ${quote(grant.target)}
        or grant["branch"] ${scope === null ? "is not None" : "!= " + scope} or grant["writable"] is not ${grant.writable ? "True" : "False"}):
    raise RuntimeError("Unexpected PGArbor connection")
`
    : ""
}reply = db.${grant ? "query_at" : "query"}(${statement}, ${grant ? 'grant["revision"], ' : ""}branch=${target}${params ? ", params=[" + list("None") + "]" : ""})
print(reply["revision"], reply["remaining"])
`;
    case "go":
      return `package main

import (
    "context"
    "fmt"
    "log"
    cloud "github.com/alliecatowo/pgarbor/cloud/sdk/go"
)

func main() {
    db, err := cloud.FromEnv()
    if err != nil { log.Fatal(err) }
    ${
      grant
        ? `grant, err := db.Connection(context.Background())
    if err != nil { log.Fatal(err) }
    if grant.ID != ${quote(grant.id)} || grant.Target != ${quote(grant.target)} ||
        ${scope === null ? "grant.Branch != nil" : `grant.Branch == nil || *grant.Branch != ${scope}`} || grant.Writable != ${grant.writable} {
        log.Fatal("Unexpected PGArbor connection")
    }
    `
        : ""
    }reply, err := db.${grant ? "QueryAt" : "Query"}(context.Background(), cloud.Query{
        Branch: ${target},
        SQL: ${statement},${params ? "\n        Params: []*string{" + list("nil", (s) => "cloud.Text(" + s + ")") + "}," : ""}
    }${grant ? ", grant.Revision" : ""})
    if err != nil { log.Fatal(err) }
    fmt.Println(reply.Revision, reply.Remaining)
}
`;
    case "rust":
      return `use pgarbor_cloud::{Client, Query};

fn main() -> Result<(), ${grant ? "Box<dyn std::error::Error>" : "pgarbor_cloud::Error"}> {
    let db = Client::from_env()?;
    ${
      grant
        ? `let grant = db.connection()?;
    if grant.id != ${quote(grant.id)} || grant.target != ${quote(grant.target)}
        || grant.branch.as_deref() != ${scope === null ? "None" : `Some(${scope})`} || grant.writable != ${grant.writable} {
        return Err("Unexpected PGArbor connection".into());
    }
    `
        : ""
    }let reply = db.${grant ? "query_at" : "query"}(Query {
        branch: ${target},
        sql: ${statement},
        params: ${params ? "Some(&[" + list("None", (s) => "Some(" + s + ")") + "])" : "None"},
    }${grant ? ", grant.revision" : ""})?;
    println!("{} {}", reply.revision, reply.remaining);
    Ok(())
}
`;
    case "node":
    case "vercel":
      const verify = grant
        ? `const grant = await db.connection()
if (grant.id !== ${quote(grant.id)} || grant.target !== ${quote(grant.target)} ||
    grant.branch !== ${scope ?? "null"} || grant.writable !== ${grant.writable}) {
  throw new Error("Unexpected PGArbor connection")
}
`
        : "";
      const call = `db.${grant ? "queryAt" : "query"}(${statement}, ${grant ? "grant.revision, " : ""}{ branch: ${target}${params ? ", params: [" + list("null") + "]" : ""} })`;
      return (
        'import { Client } from "@pgarbor/cloud"\n' +
        (language === "vercel"
          ? `import { getVercelOidcToken } from "@vercel/oidc"

export async function queryBranch() {
  const audience = ${grant ? quote("https://pgarbor.vercel.app/api/free/sql/" + grant.id) : "process.env.PGARBOR_AUDIENCE"}
${grant ? "" : '  if (!audience) throw new Error("Set PGARBOR_AUDIENCE")\n'}  const db = Client.vercel(audience, getVercelOidcToken)
  ${verify.replaceAll("\n", "\n  ")}return ${call}
}
`
          : `
const db = new Client()
${verify}const reply = await ${call}
console.log(reply.revision, reply.remaining)
`)
      );
  }
}
