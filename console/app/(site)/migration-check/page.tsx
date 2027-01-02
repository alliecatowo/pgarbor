// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import Link from "next/link";
import { Frame } from "../frame";
import { Lab } from "./lab";
export const metadata = {
  title: "SQL migration checker",
  description:
    "Run SQL on a disposable PGArbor branch in your browser. Inspect changes to columns, constraints, indexes and sample rows.",
  alternates: { canonical: "/migration-check/" },
};
export default function MigrationCheck() {
  return (
    <Frame>
      <div className="bound product-page">
        <p className="kicker">Migration checker · Runs in your browser</p>
        <h1>
          See what your <em>migration changes.</em>
        </h1>
        <p className="lede">
          Try the example or paste your own SQL. Build a starting database on{" "}
          <code>main</code> and run the change on a new branch. Your SQL stays
          in this tab.
        </p>
        <p className="lede">
          <Link href="/migrate/">Build import commands</Link> for a local
          snapshot. Copy and verify local data from{" "}
          <Link href="/docs/postgres/">PostgreSQL</Link> or{" "}
          <Link href="/docs/sqlite/">SQLite</Link>.
        </p>
        <Lab />
        <section className="chapter-copy">
          <h2>What does this check prove?</h2>
          <div>
            <p>
              Each run starts with an empty PGArbor database. Leave the first
              editor blank to check a standalone schema. Use trusted SQL and
              synthetic data only. Skip shell commands, dump archives and psql
              directives.
            </p>
            <p>
              The report covers public columns, constraints and indexes. Row
              checks cover up to 32 ordinary public tables. Large tables or
              changed columns can limit the comparison to counts. A successful
              run can still hide differences in permissions, functions, query
              plans or results.
            </p>
            <p>
              Verify the migration against your target PostgreSQL server before
              you deploy. Check both the data and the application queries that
              depend on it.
            </p>
            <Link href="/compatibility">
              Explore recorded PostgreSQL tests →
            </Link>
          </div>
        </section>
      </div>
    </Frame>
  );
}
