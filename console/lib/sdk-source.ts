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

export function sdkSource(
  language: Language,
  branch: string,
  sql: string,
  params: Bindings,
) {
  const quote = (text: string) => literal(text, language);
  const target = quote(branch),
    statement = quote(sql);
  const list = (none: string, wrap = (s: string) => s) =>
    params?.map((v) => (v === null ? none : wrap(quote(v)))).join(", ");
  switch (language) {
    case "python":
      return `from pgarbor_cloud import Client

db = Client()
reply = db.query(${statement}, branch=${target}${params ? ", params=[" + list("None") + "]" : ""})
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
    reply, err := db.Query(context.Background(), cloud.Query{
        Branch: ${target},
        SQL: ${statement},${params ? "\n        Params: []*string{" + list("nil", (s) => "cloud.Text(" + s + ")") + "}," : ""}
    })
    if err != nil { log.Fatal(err) }
    fmt.Println(reply.Revision, reply.Remaining)
}
`;
    case "rust":
      return `use pgarbor_cloud::{Client, Query};

fn main() -> Result<(), pgarbor_cloud::Error> {
    let db = Client::from_env()?;
    let reply = db.query(Query {
        branch: ${target},
        sql: ${statement},
        params: ${params ? "Some(&[" + list("None", (s) => "Some(" + s + ")") + "])" : "None"},
    })?;
    println!("{} {}", reply.revision, reply.remaining);
    Ok(())
}
`;
    case "node":
    case "vercel":
      const call = `db.query(${statement}, { branch: ${target}${params ? ", params: [" + list("null") + "]" : ""} })`;
      return (
        'import { Client } from "@pgarbor/cloud"\n' +
        (language === "vercel"
          ? `import { getVercelOidcToken } from "@vercel/oidc"

export async function queryBranch() {
  const audience = process.env.PGARBOR_AUDIENCE
  if (!audience) throw new Error("Set PGARBOR_AUDIENCE")
  const db = Client.vercel(audience, getVercelOidcToken)
  return ${call}
}
`
          : `
const db = new Client()
const reply = await ${call}
console.log(reply.revision, reply.remaining)
`)
      );
  }
}
