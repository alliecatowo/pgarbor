// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { DatabaseSync } from "node:sqlite";
import { readFileSync, readdirSync } from "node:fs";
const db = new DatabaseSync(":memory:");
const base = new URL("../free/", import.meta.url);
for (const path of [
  "schema.sql",
  ...readdirSync(new URL("migrations/", base))
    .filter((x) => x.endsWith(".sql"))
    .sort()
    .map((x) => "migrations/" + x),
])
  db.exec(readFileSync(new URL(path, base), "utf8"));
for (const id of ["alice", "bob", "eve"])
  db.prepare(
    "INSERT INTO user(id,name,email,emailVerified,createdAt,updatedAt) VALUES(?,?,?,0,0,0)",
  ).run(id, id, id + "@example.invalid");
const env = {
  LINKS: { limit: () => ({ success: true }) },
  DB: {
    prepare: (query) => ({
      run: () => ({ meta: db.prepare(query).run() }),
      bind: (...params) => {
        const st = db.prepare(query);
        return {
          run: () => ({ meta: st.run(...params) }),
          first: () => st.get(...params),
          all: () => ({ results: st.all(...params) }),
        };
      },
    }),
    batch: (stmts) => stmts.map((stmt) => stmt.all()),
  },
};
export { db, env };
