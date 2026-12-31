// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import Link from "next/link";
import { Frame } from "../frame";

export const metadata = {
  title: "FAQ",
  description:
    "Answers about running PGArbor locally, sharing a database, evaluating compatibility and trying Cloud.",
  alternates: { canonical: "/faq/" },
};
export default function Page() {
  return (
    <Frame>
      <div className="bound product-page">
        <p className="kicker">FAQ</p>
        <h1>
          Before you <em>start.</em>
        </h1>
        <p className="lede">{metadata.description}</p>

        <div className="actions">
          <Link href="/support/">Troubleshoot a problem →</Link>
          <Link href="/trust/">Review data handling →</Link>
        </div>
        {(
          [
            [
              "Getting started",
              [
                [
                  "Do I need a Cloud account?",
                  "You can run the CLI and local dashboard or try SQL in the browser without signing up. Sign in when you want a private Cloud project.",
                  "/install/",
                  "Install PGArbor",
                ],
                [
                  "Is PGArbor a PostgreSQL server?",
                  "PGArbor implements its own engine. Check the PostgreSQL 18.7 comparison results, then try the queries your application depends on.",
                  "/compatibility",
                  "Check compatibility",
                ],
                [
                  "Can I test my migration before I install anything?",
                  "Yes. Paste a synthetic starting schema and a proposed migration into the browser checker. Inspect the changed branch and verify the migration on your target server before deployment.",
                  "/migration-check/",
                  "Try a migration",
                ],
              ],
            ],
            [
              "Sharing and storage",
              [
                [
                  "What does a teammate get when I share a file?",
                  "A .pga file can include other branches and snapshots. Closing the file and checking only the current table can miss older data. Build a fresh example with synthetic rows when sharing publicly.",
                  "/trust/data/",
                  "Follow the data",
                ],
                [
                  "How do I keep two pull requests separate?",
                  "Create a private preview for each pull request. Changes stay in the selected preview. Close previews when review ends to free capacity.",
                  "/previews/",
                  "Explore database previews",
                ],
                [
                  "Can I use Cloud for my production database?",
                  "Keep production workloads on your existing infrastructure during the pilot. Evaluate Cloud with disposable development data and test your recovery process.",
                  "/trust/",
                  "Review pilot limits",
                ],
              ],
            ],
            [
              "Cost and licensing",
              [
                [
                  "Can I buy a subscription today?",
                  "The free pilot is available. Paid plans are coming soon. The pricing calculator estimates proposed costs for your workload.",
                  "/pricing/",
                  "Estimate a workload",
                ],
                [
                  "Where can I check software rights?",
                  "Review PolyForm Small Business 1.0.0 for current first-party work and check the historical grants for older releases. Software licensing is separate from hosting.",
                  "/enterprise/#licensing",
                  "Review licensing",
                ],
              ],
            ],
          ] as const
        ).map(([group, items]) => (
          <section key={group} className="chapter-copy">
            <h2>{group}</h2>
            <div>
              {items.map(([question, answer, href, label]) => (
                <details key={question}>
                  <summary>{question}</summary>
                  <p>{answer}</p>
                  <Link href={href}>{label} →</Link>
                </details>
              ))}
            </div>
          </section>
        ))}
      </div>
    </Frame>
  );
}
