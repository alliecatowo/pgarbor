// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import Link from "next/link";
import { Frame, repo } from "../frame";
export const metadata = {
  title: "Support",
  description:
    "Troubleshoot common PGArbor issues, recover access, request a feature or report a bug.",
  alternates: { canonical: "/support/" },
};
export default function Support() {
  return (
    <Frame>
      <div className="bound product-page">
        <p className="kicker">Support</p>
        <h1>
          Get back to <em>your work.</em>
        </h1>
        <p className="lede">
          Find a recovery guide or send a reproducible issue to the maintainers.
          GitHub issues are public. Keep account details, database files and
          credentials private.
        </p>
        <div className="actions">
          <Link href="/status/">Check service status →</Link>
        </div>
        <section className="chapter-copy">
          <h2>Common questions</h2>
          <div>
            {(
              [
                [
                  "Why is my file in use?",
                  "Stop the server or other process holding the file before opening it from the CLI or dashboard.",
                  "/docs/quickstart/#open-a-shell-or-serve-it",
                ],
                [
                  "I lost my password. How can I sign in?",
                  "Use the recovery code you saved in Account security. If another sign-in method still works, check the account recovery guide first.",
                  "/docs/platform/#recover-a-forgotten-password",
                ],
                [
                  "A save timed out. Did it work?",
                  "Check Activity and query the saved revision before repeating the write. Unconfirmed requests need verification.",
                  "/docs/platform/#check-cloud-sql-activity",
                ],
                [
                  "Can I recover deleted rows?",
                  "Copy an older save to a preview and inspect the missing data before inserting selected rows.",
                  "/docs/platform/#recover-a-cloud-save",
                ],
                [
                  "Why does this SQL behave differently?",
                  "Look up the relevant PostgreSQL 18.7 test family and check which cases are supported.",
                  "/compatibility",
                ],
                [
                  "Where can I check licensing?",
                  "Read the source-available license and the notes on historical releases before adopting PGArbor.",
                  repo + "/blob/main/LICENSING.md",
                ],
              ] as const
            ).map(([q, a, path]) => (
              <details key={q}>
                <summary>{q}</summary>
                <p>{a}</p>
                <Link href={path}>Read the guide →</Link>
              </details>
            ))}
          </div>
        </section>
        <section className="chapter-copy">
          <h2>Report a bug</h2>
          <div>
            <p>
              Search for an existing issue. For a new report include your
              version, platform, expected result and the smallest synthetic
              example that reproduces the problem.
            </p>
            <p>
              <a href={repo + "/issues"}>Search issues ↗</a>
            </p>
            <a href={repo + "/issues/new?template=bug_report.yml"}>
              File a bug report ↗
            </a>
          </div>
        </section>
        <section className="chapter-copy">
          <h2>Security issues</h2>
          <div>
            <p>
              Use the private disclosure channel for suspected vulnerabilities.
              The security policy lists supported versions and an alternate
              contact.
            </p>
            <p>
              <a href={repo + "/security/advisories/new"}>Report privately ↗</a>
            </p>
            <a href={repo + "/blob/main/SECURITY.md"}>Security policy ↗</a>
          </div>
        </section>
        <section className="chapter-copy">
          <h2 id="feedback" className="scroll-mt-24">
            Suggest a feature
          </h2>
          <div>
            <p>
              Describe the job you are trying to do, where you get stuck and how
              you handle it today.
            </p>
            <a href={repo + "/issues/new?template=feature_request.yml"}>
              Request a feature ↗
            </a>
          </div>
        </section>
      </div>
    </Frame>
  );
}
