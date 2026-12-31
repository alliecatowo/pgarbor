// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import Link from "next/link";
import { Frame } from "../frame";
import { Prices } from "./prices";
export const metadata = {
  title: "What is PGArbor?",
  description:
    "A SQL database you can branch, query and carry in one file. Try a pricing change on a festival database.",
  alternates: { canonical: "/what-is-pgarbor/" },
};
export default function Overview() {
  return (
    <Frame>
      <div className="bound product-page">
        <section className="intro-split">
          <div>
            <p className="kicker">What is PGArbor?</p>
            <h1>
              One database.
              <br />
              <em>Room to try things.</em>
            </h1>
            <p className="lede">
              PGArbor is a relational database that keeps your tables, branches
              and snapshots together in one <code>.pga</code> file. Fork a
              branch, change the data and compare both versions on your laptop.
            </p>
            <div className="actions">
              <Link prefetch={false} href="/demo/" className="cta">
                Try live SQL
              </Link>
              <Link href="/docs/quickstart/">Quickstart →</Link>
            </div>
          </div>
          <Prices />
        </section>
        <section className="chapter-copy">
          <h2>What happens when you branch a database?</h2>
          <div>
            <p>
              Suppose a festival sells tickets for two shows at the Canopy
              stage. The afternoon show costs $35 and the evening show costs
              $45. Would raising both prices by $5 bring in enough to pay for a
              second sound engineer?
            </p>
            <p>
              Keep the original prices on <code>main</code>. Create a branch
              named <code>preview</code> and change the two prices there. Both
              branches start with the same data. PGArbor shares unchanged
              storage pages and writes changes separately, a technique called
              copy-on-write.
            </p>
            <p>
              With ticket counts held constant, the preview adds $8,875. Move
              the slider above to test another price, then open its query in the
              playground. You can inspect every sale behind the estimate.
            </p>
            <Link href="/docs/playground/">Walk through the example →</Link>
          </div>
        </section>
        <section className="chapter-copy">
          <h2>Where does it run?</h2>
          <div>
            <p>
              The engine is written in Rust. Embed it in your application, run
              the CLI, or serve a local branch to a PostgreSQL client. The
              browser playground runs a WebAssembly build on your device.
            </p>
            <p>
              For collaboration, upload a disposable fixture to a private cloud
              project. You can share a review, run SQL over HTTPS and download
              the database to continue locally.
            </p>
            <p>
              <Link href="/architecture/">Run the branch experiment →</Link>
            </p>
            <Link href="/features/">Compare the tools →</Link>
          </div>
        </section>
        <section className="chapter-copy">
          <h2>Is it PostgreSQL?</h2>
          <div>
            <p>
              PGArbor has its own storage engine and SQL implementation. We test
              behavior against PostgreSQL 18.7. Compatibility is incomplete.
              Start with test data and keep production workloads on an
              established database.
            </p>
            <Link href="/compatibility">
              Inspect the compatibility report →
            </Link>
          </div>
        </section>
      </div>
    </Frame>
  );
}
