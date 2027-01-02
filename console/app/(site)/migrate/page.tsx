// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import Link from "next/link";
import { Frame } from "../frame";
import { Planner } from "./planner";

export const metadata = {
  title: "Migration planner for PostgreSQL and SQLite",
  description:
    "Select tables and columns, inspect the schema and create a verified local PGArbor development snapshot.",
  alternates: { canonical: "/migrate/" },
};
export default function Migrate() {
  return (
    <Frame>
      <div className="bound product-page">
        <p className="kicker">Migration planner · PostgreSQL & SQLite</p>
        <h1>
          Bring the tables <em>your tests need.</em>
        </h1>
        <p className="lede">
          Take a snapshot of a development database, leave private columns
          behind and give each experiment its own branch. The planner reads
          column metadata in your browser. Your database stays on your machine.
        </p>
        <div className="actions">
          <Link className="cta" href="#plan">
            Build my commands →
          </Link>
          <Link href="/docs/playground/#import-your-own-csv">
            Starting with CSV?
          </Link>
        </div>
        <Planner />
        <section className="chapter-copy">
          <h2>Before you switch</h2>
          <div>
            <p>
              Inspect up to eight tables with 1,000 rows each. Recreate any
              indexes, triggers and defaults you rely on. Compare row counts and
              run your application queries on both databases. Keep your original
              migrations and backups. A snapshot captures a single point in
              time. Changes on the source won’t sync.
            </p>
            <p>
              For a schema change, try the{" "}
              <Link href="/migration-check/">SQL migration checker</Link> with
              synthetic rows. Verify behavior on your target server before
              deploying.
            </p>
            <Link href="/compatibility">Review PostgreSQL compatibility →</Link>
          </div>
        </section>
      </div>
    </Frame>
  );
}
