// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import Link from "next/link";
import { Frame } from "../frame";
import Directory from "../directory";
export const metadata = {
  title: "Features",
  description:
    "Explore local branching, hosted SQL, review workflows, access controls and database recovery.",
  alternates: { canonical: "/features/" },
};
export default function Features() {
  return (
    <Frame>
      <div className="bound product-page">
        <p className="kicker">Features</p>
        <h1>
          From the first query
          <br />
          to the <em>pull request.</em>
        </h1>
        <p className="lede">
          Keep a clean starting point, test the change and give reviewers a
          database they can query. Pick a capability to open its guide.
        </p>
        <Directory
          label="Filter features"
          items={[
            [
              "Local",
              "Database",
              "One portable file",
              "Embed a database in your application or download a project with all of its branches and snapshots.",
              "/docs/embedding/",
            ],
            [
              "Local",
              "GitBranch",
              "Copy-on-write branches",
              "Create a branch, inspect its schema diff and preview an apply before changing its parent.",
              "/docs/branching/",
            ],
            [
              "Local",
              "Terminal",
              "Local dashboard",
              "Browse files in a directory, inspect tables and query branches from a local web interface.",
              "/docs/dashboard/",
            ],
            [
              "Cloud",
              "Cloud",
              "Hosted SQL",
              "Run a disposable query or save a change. Bind parameters and generate client code in four languages.",
              "/docs/cloud-sdks/",
            ],
            [
              "Cloud",
              "Boxes",
              "Database previews",
              "Give a staging app a separate copy for up to 24 hours. Connect it with its own expiring credentials.",
              "/docs/platform/#database-previews",
            ],
            [
              "Cloud",
              "Activity",
              "Query activity",
              "Review compute duration and outcomes. Export the most recent 240 project events without query text.",
              "/docs/platform/#check-cloud-sql-activity",
            ],
            [
              "Collaboration",
              "Users",
              "Organizations and teams",
              "Give a teammate a review copy or a time-limited editing grant. Require work profiles on teams with SSO.",
              "/docs/platform/#share-a-save-with-a-teammate",
            ],
            [
              "Collaboration",
              "Workflow",
              "Migration reviews",
              "Combine changes from connected repositories and give reviewers an exact revision to inspect.",
              "/docs/platform/#test-migrations-together",
            ],
            [
              "Collaboration",
              "ShieldCheck",
              "Owner-only saves",
              "Protect individual branches against writes by team editors and connected apps while keeping forks available.",
              "/docs/platform/#protect-a-branch-from-app-and-team-saves",
            ],
            [
              "Recovery",
              "GitBranch",
              "Branch rewind",
              "Return a development branch to a named snapshot. Keep its previous data on an automatic backup branch.",
              "/docs/platform/#rewind-one-development-branch",
            ],
            [
              "Recovery",
              "Database",
              "Selective recovery",
              "Copy a previous save into a preview and recover selected rows without replacing the entire project.",
              "/docs/platform/#recover-a-cloud-save",
            ],
            [
              "Recovery",
              "ShieldCheck",
              "Scheduled backups",
              "Configure a daily GitHub workflow and test an encrypted backup in a private preview.",
              "/docs/platform/#schedule-daily-backups",
            ],
          ]}
        />
        <section className="chapter-copy">
          <h2>What can I use today?</h2>
          <div>
            <p>
              PGArbor is pre-alpha. Use disposable development data. The free
              cloud preview includes one private project up to 1 MiB and 120
              Cloud SQL requests per UTC day. Paid plans are coming soon.
            </p>
            <Link href="/pricing/">Review plans and limits →</Link>
          </div>
        </section>
      </div>
    </Frame>
  );
}
