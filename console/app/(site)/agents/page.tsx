// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import Link from "next/link";
import { Frame } from "../frame";
import { Snippet } from "../interactions";
import { Downloads } from "./downloads";
import { Setup } from "./setup";

export const metadata = {
  title: "AI coding agents and MCP",
  description:
    "Connect Codex, Claude Code, Cursor, VS Code or Windsurf to a local PGArbor file and verify a branch change with read-only MCP tools.",
  alternates: { canonical: "/agents/" },
};
export default function Agents() {
  return (
    <Frame>
      <div className="bound product-page">
        <section className="intro-split">
          <div>
            <p className="kicker">AI agents · Local MCP</p>
            <h1>
              Give your agent <em>two branches.</em>
            </h1>
            <p className="lede">
              Can it spot the one row that changed? Give your coding assistant a
              small database, ask it to compare both branches and check its work
              against the answer below.
            </p>
            <div className="actions">
              <Link className="cta" href="#downloads">
                Get the tools
              </Link>
              <Link href="#connect">Choose your editor ↓</Link>
            </div>
          </div>
          <aside className="price-model choice-panel">
            <h2>review.pga</h2>
            <pre className="text-sm leading-8">{`main   ──────●─────────●
              ╲
trial          ╰───────●`}</pre>
            <hr className="my-5 opacity-30" />
            <p>One local file · Two trees · One update</p>
            <p className="mt-3">
              The CLI speaks Model Context Protocol over standard input and
              output. No database server or Cloud token required.
            </p>
          </aside>
        </section>
        <Downloads />
        <section className="chapter-copy">
          <h2>01 / Plant the test data</h2>
          <div className="min-w-0">
            <p>
              Use a fresh directory in a trusted workspace with the current CLI
              on your path. Run this once in a POSIX shell.
            </p>
            <Snippet
              language="sh"
              text={`pgarbor init review.pga &&
pgarbor exec review.pga -c "CREATE TABLE trees(id int PRIMARY KEY, stock int); INSERT INTO trees VALUES (1,8),(2,12)" &&
pgarbor branch create trial --db review.pga &&
pgarbor exec review.pga --branch trial -c "UPDATE trees SET stock = stock + 1 WHERE id = 1"`}
            />
          </div>
        </section>
        <section id="connect" className="chapter-copy">
          <h2>02 / Connect read-only</h2>
          <Setup />
        </section>
        <section className="chapter-copy">
          <h2>03 / Ask for evidence</h2>
          <div className="min-w-0">
            <p>
              Start a new conversation. Allow only the PGArbor tools for this
              exercise. Your model provider may see the query results.
            </p>
            <Snippet
              language="Prompt"
              text={`Use only PGArbor MCP. List branches with pgarbor_branch_list.
Run SELECT id, stock FROM trees ORDER BY id with pgarbor_query
on main and again on trial. Verify the branch in each response.
Report changed IDs, both values and the total stock per branch.
Stop if a tool fails. Do not use the shell.`}
            />
            <details className="my-6 rounded-xl border p-5">
              <summary className="cursor-pointer font-medium">
                Check your agent’s answer
              </summary>
              <p className="mt-4">
                Tree 1 went from 8 to 9. Tree 2 stayed at 12. Total stock is 20
                on main and 21 on trial.
              </p>
              <p>
                If both totals match, check that both queries named their branch
                explicitly and that the config points to this copy of
                review.pga.
              </p>
            </details>
            <p>
              Read-only mode covers MCP operations. The agent can still use any
              separate file or shell permissions you grant. It can read every
              branch in this file, so keep real data out of the exercise.
            </p>
            <Link href="/docs/agents/">
              Add the Codex and Claude Code skills for keyed row comparisons →
            </Link>
          </div>
        </section>
        <section className="chapter-copy">
          <h2>Review a Cloud branch</h2>
          <div>
            <p>
              Give an assistant a short-lived connection to a single project or
              preview branch. It can check the target and query a disposable
              copy. If a teammate saves a new revision first, the check stops.
            </p>
            <Link href="/docs/agents/#inspect-a-cloud-branch">
              Set up Cloud MCP →
            </Link>
          </div>
        </section>
      </div>
    </Frame>
  );
}
