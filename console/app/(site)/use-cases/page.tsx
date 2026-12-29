// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import Link from "next/link";
import { Frame } from "../frame";
export const metadata = {
  title: "Use cases",
  description:
    "Practical database workflows for developers, coding agents, reviewers and incident response.",
  alternates: { canonical: "/use-cases/" },
};
export default function UseCases() {
  return (
    <Frame>
      <div className="bound product-page">
        <p className="kicker">Use cases</p>
        <h1>
          Give every change
          <br />
          <em>its own branch.</em>
        </h1>
        <p className="lede">
          Four ways to put a disposable database to work, from a bug on one
          laptop to a migration across repositories.
        </p>
        {(
          [
            [
              "Local development",
              "Reproduce a bug on another laptop",
              "A checkout test fails only when two sales share a show. Rebuilding the fixture by hand loses the exact mix of rows.",
              "Build a minimal synthetic fixture, branch it and reproduce the failure. Stop the process holding the file, then share the fixture and the failing SQL. Recipients can open the same state in the dashboard. Check every branch and snapshot before sharing.",
              "Open a directory of databases",
              "/docs/dashboard/",
            ],
            [
              "Coding agents",
              "Review what the agent changed",
              "An agent is fixing a stock calculation. Its patch looks right, but you also need to know which rows changed.",
              "Select a disposable file for the plugin. Ask the agent to inspect the baseline through MCP. Use the CLI to try the patch on a branch, compare stock by ID and ask for the changed rows before applying anything.",
              "Set up the agent workflow",
              "/docs/agents/#compare-two-branches",
            ],
            [
              "Pull requests",
              "Test two repositories together",
              "An API migration adds refunds while a reporting change relies on the new column. Both checks need to see the same database.",
              "Connect the repositories, pin the commits and import the SQL into a private database preview. Run the migrations in order. Share the revision and migration receipt so a reviewer can verify the refund totals.",
              "Review two pull requests",
              "/docs/platform/#review-two-pull-requests-together",
            ],
            [
              "Recovery",
              "Recover a deleted order",
              "An accidental delete removed an order. A whole-file rollback would also remove newer changes.",
              "Copy an earlier save to a private preview. Query the missing order and test the insert on a new branch of the current project. Check constraints and totals before saving.",
              "Recover selected rows",
              "/docs/platform/#recover-a-cloud-save",
            ],
          ] as const
        ).map(([tag, title, problem, steps, cta, path]) => (
          <section className="chapter-copy" key={tag}>
            <div>
              <p className="kicker">{tag}</p>
              <h2>{title}</h2>
            </div>
            <div>
              <p>
                <strong>{problem}</strong>
              </p>
              <p>{steps}</p>
              <Link href={path}>{cta} →</Link>
            </div>
          </section>
        ))}
      </div>
    </Frame>
  );
}
