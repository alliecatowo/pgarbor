// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import Link from "next/link";
import { Frame, repo } from "../frame";

export const metadata = {
  title: "Contribute",
  description:
    "A tiny SQL example that gives a surprising result can help as much as a patch. Pick a way to get involved.",
  alternates: { canonical: "/contribute/" },
};
export default function Page() {
  return (
    <Frame>
      <div className="bound product-page">
        <p className="kicker">Contribute</p>
        <h1>
          Start with <em>one query.</em>
        </h1>
        <p className="lede">{metadata.description}</p>

        <div className="actions">
          <a className="cta" href={repo + "/issues"}>
            Browse open issues ↗
          </a>
          <Link href="/roadmap/">See the roadmap →</Link>
        </div>
        <section className="chapter-copy">
          <h2>Report a difference</h2>
          <div>
            <p>
              Reduce the problem to a few statements that run on an empty
              database. Include the PGArbor version, platform, expected output
              and actual result. If you tried the query on PostgreSQL, include
              its version too.
            </p>
            <p>
              Issues are public. Replace private data with invented examples and
              leave out tokens, connection strings and database files.
            </p>
            <p>
              <a href={repo + "/issues/new?template=bug_report.yml"}>
                Open a bug report ↗
              </a>
            </p>
            <a href={repo + "/blob/main/SECURITY.md"}>
              Report a vulnerability privately ↗
            </a>
          </div>
        </section>
        <section className="chapter-copy">
          <h2>Improve a guide</h2>
          <div>
            <p>
              Follow the quickstart from a fresh directory. If a step leaves you
              guessing, open the Markdown source and propose the command or
              example you needed. Include the output you verified.
            </p>
            <a href={repo + "/tree/main/site/content/docs"}>
              Browse documentation sources ↗
            </a>
          </div>
        </section>
        <section className="chapter-copy">
          <h2>Send a patch</h2>
          <div>
            <p>
              Read the{" "}
              <a href={repo + "/blob/main/CODE_OF_CONDUCT.md"}>
                code of conduct
              </a>{" "}
              and <a href={repo + "/blob/main/LICENSING.md"}>licensing notes</a>
              . Discuss larger changes in an issue first. Fork the project,
              branch from main and run <code>mise install</code> in your
              checkout.
            </p>
            <p>
              Keep changes focused, include tests and update the relevant
              guides. Run <code>mise run test</code> before opening a pull
              request. Only the pinned PostgreSQL reference run can generate
              expected results.
            </p>
            <a href={repo + "/blob/main/CONTRIBUTING.md"}>
              Read the contributor guide ↗
            </a>
          </div>
        </section>
      </div>
    </Frame>
  );
}
