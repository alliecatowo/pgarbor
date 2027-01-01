// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import Link from "next/link";
import { ArrowDownRight, Database, GitBranch, Server } from "lucide-react";
import { comparisons } from "./comparisons";
import { Frame } from "../frame";
import { starters } from "@/lib/starters";

export const metadata = {
  title: "Compare PGArbor with Neon, Supabase, SQLite, Turso and PostgreSQL",
  description:
    "Choose a database for local storage, branch previews or shared workloads. Try the same seat pricing change with a downloadable SQL fixture.",
  alternates: { canonical: "/compare/" },
};
const sample = starters.find((s) => s.id === "subscriptions")!;
const script =
  [sample.seed, sample.query, sample.change, sample.query].join("\n\n") + "\n";

export default function Compare() {
  return (
    <Frame>
      <div className="bound product-page">
        <p className="kicker">Database comparisons</p>
        <h1>
          Which database <em>fits the job?</em>
        </h1>
        <p className="lede">
          Start with what you need to keep. A developer might need two versions
          of the same rows. A desktop app needs a local file. A live service
          needs a shared source of truth.
        </p>
        <nav aria-label="Compare databases" className="directory my-10">
          {(
            [
              [
                GitBranch,
                "PGArbor",
                "Branch a dataset",
                "Keep several versions in one file for local tests and code review.",
                "pgarbor",
              ],
              [
                Database,
                "SQLite",
                "Store app data",
                "Embed a database in an app that owns its local data.",
                "sqlite",
              ],
              [
                Server,
                "PostgreSQL",
                "Share live data",
                "Connect multiple clients to a server and test the exact SQL you deploy.",
                "postgresql",
              ],
            ] as const
          ).map(([Icon, name, title, body, id]) => (
            <a key={id} href={"#" + id}>
              <span>
                <Icon size={17} />
                {name}
                <ArrowDownRight size={16} />
              </span>
              <h2>{title}</h2>
              <p>{body}</p>
            </a>
          ))}
        </nav>
        <nav
          aria-label="Detailed comparisons"
          className="mb-10 grid gap-3 sm:grid-cols-2"
        >
          {comparisons.map(({ name, slug, heading }) => (
            <Link
              key={slug}
              href={"/compare/" + slug + "/"}
              className="rounded-xl border border-emerald-900/15 p-5 hover:bg-emerald-50"
            >
              <strong className="text-lg text-emerald-900">
                PGArbor vs {name} →
              </strong>
              <p className="mt-1">{heading}</p>
            </Link>
          ))}
        </nav>
        <section className="chapter-copy">
          <div>
            <p className="kicker">One experiment</p>
            <h2>What happens if a seat goes from $12 to $16?</h2>
          </div>
          <div>
            <p>
              Two active teams pay for 15 seats between them. A third team has
              paused its eight seats. Raise the Team price and check that
              monthly Team revenue goes from <strong>$180 to $240</strong>. Solo
              should stay at $8.
            </p>
            <p>
              Try the browser example or run the script in an empty disposable
              database. It creates two tables, queries revenue, updates the
              price and runs the query again.
            </p>
            <div className="actions">
              <Link
                className="cta"
                href="/demo?template=subscriptions"
                prefetch={false}
              >
                Try the price change
              </Link>
              <a
                download="compare-seats.sql"
                href={
                  "data:text/plain;charset=utf-8," + encodeURIComponent(script)
                }
              >
                Download SQL ↓
              </a>
            </div>
          </div>
        </section>
        <section className="chapter-copy scroll-mt-24" id="pgarbor">
          <h2>PGArbor keeps both prices in one file.</h2>
          <div>
            <p>
              In the playground, open <strong>Examples</strong> on{" "}
              <code>preview</code>. Choose <strong>{sample.action}</strong> and
              run the SQL once. Switch to <code>main</code>, choose{" "}
              <strong>Baseline query</strong> from Examples and run it to check
              the old price. Locally, you can keep both branches inside a single{" "}
              <code>.pga</code> file.
            </p>
            <p>
              PGArbor implements its own SQL engine. Check the PostgreSQL 18.7
              compatibility results before relying on a particular feature.
              Cloud is still a development preview.
            </p>
            <Link href="/docs/branching/">
              Create and compare local branches →
            </Link>
          </div>
        </section>
        <section className="chapter-copy scroll-mt-24" id="sqlite">
          <h2>SQLite keeps pricing inside the app.</h2>
          <div>
            <p>
              For a desktop quoting tool that works offline, SQLite can store
              plans alongside the rest of the app’s local state. Run the script
              in a scratch database. To keep a reusable baseline, stop before
              the update and use the backup API to make a separate database for
              the experiment.
            </p>
            <p>
              If several machines need to edit the same plans directly, look at
              a client/server database.
            </p>
            <a href="https://sqlite.org/whentouse.html">When to use SQLite ↗</a>
            {" · "}
            <a href="https://www.sqlite.org/backup.html">Backup API ↗</a>
          </div>
        </section>
        <section className="chapter-copy scroll-mt-24" id="postgresql">
          <h2>PostgreSQL tests the actual billing path.</h2>
          <div>
            <p>
              If your billing service runs on PostgreSQL, repeat the experiment
              in a disposable PostgreSQL database with the same version,
              extensions and roles. Run the app’s invoice tests there too. This
              example checks a total. It cannot tell you how your service
              handles two simultaneous price changes.
            </p>
            <a href="https://www.postgresql.org/docs/18/tutorial-arch.html">
              PostgreSQL server architecture ↗
            </a>
          </div>
        </section>
      </div>
    </Frame>
  );
}
