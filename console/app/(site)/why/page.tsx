// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import Link from "next/link";
import { Frame } from "../frame";
import { Fit } from "./fit";
export const metadata = {
  title: "Why PGArbor?",
  description:
    "Choose between a local database file, a browser sandbox and a hosted PR preview. See when to stick with PostgreSQL.",
  alternates: { canonical: "/why/" },
};
export default function Why() {
  return (
    <Frame>
      <div className="bound product-page">
        <section className="intro-split">
          <div>
            <p className="kicker">Why PGArbor?</p>
            <h1>
              Give every change <br />
              <em>its own database.</em>
            </h1>
            <p className="lede">
              Two pull requests change the same table. A coding agent wants to
              try a third approach. Start all three from the same rows and let
              each change run on its own branch.
            </p>
            <div className="actions">
              <Link className="cta" href="/templates/">
                Choose a dataset
              </Link>
              <Link href="/docs/branching/">Branch a file →</Link>
            </div>
          </div>
          <Fit />
        </section>
        <section className="chapter-copy">
          <h2>Reproduce the bug on another laptop.</h2>
          <div>
            <p>
              A failing test depends on a particular mix of orders and refunds.
              Build that case with synthetic data, preserve the failing branch
              and try a fix on another. Both versions travel together in a
              single <code>.pga</code> file.
            </p>
            <p>
              Send a trusted teammate the closed file and the query that failed.
              Check every branch and snapshot first. Sharing the file gives them
              the history too.
            </p>
            <Link href="/trust/data/">See what travels with the file →</Link>
          </div>
        </section>
        <section className="chapter-copy">
          <h2>Review the rows an agent changed.</h2>
          <div>
            <p>
              Give the agent a disposable file. Ask it to change the refund
              logic and report which orders now qualify. Run the same query on
              the original and the candidate, then check the differences by
              order ID.
            </p>
            <p>
              A branch separates writes inside the database. An agent with
              filesystem access can still change other files. Limit its
              workspace and keep credentials out.
            </p>
            <Link href="/docs/agents/">Set up the agent workflow →</Link>
          </div>
        </section>
        <section className="chapter-copy">
          <h2>Keep a final check on PostgreSQL.</h2>
          <div>
            <p>
              PGArbor implements SQL in Rust and tests it against PostgreSQL
              18.7. Run your migrations, extensions and application tests
              against the exact server you deploy. A passing local test cannot
              establish production compatibility.
            </p>
            <p>
              <Link href="/compare/">
                Compare PGArbor, SQLite and PostgreSQL →
              </Link>
            </p>
            <Link href="/roadmap/">See what we’re working toward →</Link>
          </div>
        </section>
      </div>
    </Frame>
  );
}
