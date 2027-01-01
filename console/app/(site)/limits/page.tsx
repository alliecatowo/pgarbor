// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import Link from "next/link";
import { Frame } from "../frame";
import { FileSize, Planner } from "./planner";

export const metadata = {
  title: "Free Cloud limits and usage",
  description:
    "Plan daily Cloud SQL requests, check a PGArbor file size locally and understand storage, previews, batch limits and retries.",
  alternates: { canonical: "/limits/" },
};

export default function Limits() {
  return (
    <Frame>
      <div className="bound product-page">
        <section className="intro-split">
          <div>
            <p className="kicker">Free Cloud · Developer preview</p>
            <h1>
              How much can you <em>run for free?</em>
            </h1>
            <p className="lede">
              Start with one private project and 120 Cloud SQL requests per UTC
              day. No overage charges. Try a day’s workload here or open
              Projects → Usage to see your actual allowance.
            </p>
            <div className="actions">
              <Link className="cta" href="/console">
                Open console
              </Link>
              <Link href="/pricing/">Compare plans →</Link>
            </div>
          </div>
          <Planner />
        </section>
        <section className="chapter-copy">
          <h2>What uses a request?</h2>
          <div>
            <p>
              Opening Cloud SQL loads branches and uses one request. Each
              admitted batch uses one more, even if SQL fails or you discard the
              changes. App and CI SQL runs draw from the project owner’s
              allowance. Shared editors and preview reviewers use their own.
              Include migration tests, snapshot changes and retries in your
              estimate.
            </p>
            <p>
              The counter resets at 00:00 UTC. Deleting a project won’t reset
              it. Checking usage, organizing saved queries and executing SQL in
              the browser use no Cloud SQL requests.
            </p>
            <Link href="/docs/platform/#track-account-usage">
              Read your usage report →
            </Link>
          </div>
        </section>
        <section className="chapter-copy" id="size">
          <h2>Will your database fit?</h2>
          <FileSize />
        </section>
        <section className="chapter-copy">
          <h2>What fits in one project?</h2>
          <div>
            {[
              [
                "1 MiB per database file",
                "The current file includes all branches and snapshots. The two previous project saves are separate copies. Retained storage can exceed 1 MiB even when every individual file fits.",
              ],
              [
                "2 previews at a time",
                "Each preview gets its own file for up to 24 hours. A linked grant can expire sooner. Download any changes you want to keep before expiry.",
              ],
              [
                "20 saved queries",
                "The owner’s library spans the project’s branches. Each query can contain up to 8,192 UTF-16 code units.",
              ],
              [
                "16 statements per batch",
                "Send up to 8,192 UTF-16 code units of SQL. Finish transactions in the same request. A migration test can split that budget across up to eight files.",
              ],
              [
                "100 rows per result",
                "Check total for the full row count. Large results can fail before truncation. Select fewer columns and use LIMIT. Cloud SQL has a 500 ms CPU budget per invocation.",
              ],
            ].map(([term, detail]) => (
              <div key={term}>
                <strong>{term}</strong>
                <p>{detail}</p>
              </div>
            ))}
            <Link href="/reference/">Explore the Cloud SQL API →</Link>
          </div>
        </section>
        <section className="chapter-copy" id="retry">
          <h2>What if a request fails?</h2>
          <div>
            <p>
              <strong>429 · Too many requests.</strong> Check Usage first. If
              the daily allowance is gone, switch to the browser editor until
              midnight UTC. If requests remain, check the{" "}
              <Link
                className="underline"
                href="/docs/platform/#set-a-daily-connection-limit"
              >
                daily limit for this connection
              </Link>{" "}
              before retrying more slowly. The gateway also limits bursts to 90
              requests per minute per IP, with tighter limits on actions such as
              creating previews.
            </p>
            <p>
              <strong>409 · Revision changed.</strong> Refresh the project and
              review the latest revision before resubmitting. If a connection
              dropped during a write, check Activity and the data before
              retrying.
            </p>
            <p>
              The free preview is capped at 100 accounts. Use disposable test
              data. If registration is full or you need a larger database, run
              the CLI locally.
            </p>
            <Link href="/support/">Get help →</Link>
          </div>
        </section>
      </div>
    </Frame>
  );
}
