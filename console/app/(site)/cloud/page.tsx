// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import Link from "next/link";
import { starters } from "@/lib/starters";
import { Frame } from "../frame";
import { ChoicePanel } from "../choice-panel";
export const metadata = {
  title: "PGArbor Cloud",
  description:
    "Start a free SQL development database. Save branches online, test changes in private copies and take the whole file home.",
  alternates: { canonical: "/cloud/" },
};
export default function Cloud() {
  return (
    <Frame>
      <div className="bound product-page">
        <section className="intro-split">
          <div>
            <p className="kicker">PGArbor Cloud · Free preview</p>
            <h1>
              Branch your data.
              <br />
              <em>Keep the file.</em>
            </h1>
            <p className="lede">
              Run SQL in the cloud, send a teammate a change to review and
              download the whole project as a single <code>.pga</code> file.
              Pick up where you left off on your laptop.
            </p>
            <div className="actions">
              <a className="cta" href="/console">
                Start free
              </a>
              <Link href="/pricing/">View limits and pricing →</Link>
            </div>
          </div>
          <ChoicePanel
            title="Choose your first project"
            choices={starters.map((item) => ({
              label: item.name,
              body: (
                <>
                  <strong>{item.question}</strong>
                  <p>
                    Try this change on <code>preview</code>, then check the
                    original rows on <code>main</code>.
                  </p>
                  <code>{item.change}</code>
                  <a href={"/console?template=" + item.id}>
                    Create with {item.name} →
                  </a>
                  <a href={"/demo?template=" + item.id}>
                    Try without an account →
                  </a>
                </>
              ),
            }))}
          />
        </section>
        <section className="chapter-copy">
          <h2>Try a write before you save it.</h2>
          <div>
            <p>
              Run an update and a query in the same batch. Check the rows first.
              Cloud SQL discards the writes when the batch ends. Choose{" "}
              <b>Run &amp; save</b> to repeat the batch and keep the changes.
            </p>
            <p>
              Each save checks the revision you opened. If someone else saved
              first, copy your SQL and reopen the latest version before
              retrying.
            </p>
            <Link href="/docs/platform/#run-sql-in-the-cloud">
              Open the Cloud SQL guide →
            </Link>
          </div>
        </section>
        <section className="chapter-copy">
          <h2>Bring your team into the query.</h2>
          <div>
            <p>
              Give a teammate a{" "}
              <Link href="/teams/">review of one saved revision</Link>. For a
              change that spans the API and frontend, test migrations from both
              repositories together in a{" "}
              <Link href="/previews/">database preview</Link>.
            </p>
            <p>
              Connect an application to one branch and track slow requests,
              errors and remaining capacity in Activity.
            </p>
            <Link href="/docs/cloud-sdks/">Connect your application →</Link>
          </div>
        </section>
        <section className="chapter-copy">
          <h2>What fits today?</h2>
          <div>
            <p>
              Use synthetic development data. The free pre-alpha includes one
              personal project up to 1 MiB, two previous saves and 120 Cloud SQL
              requests per UTC day. Opening the editor uses a request.{" "}
              <Link href="/limits/">Check your workload and file size →</Link>
            </p>
            <p>
              Cloud SQL runs short batches over HTTPS. Keep production workloads
              and applications that need persistent Postgres connections on a
              supported database.
            </p>
            <Link href="/trust/">
              See where data lives and how recovery works →
            </Link>
          </div>
        </section>
      </div>
    </Frame>
  );
}
