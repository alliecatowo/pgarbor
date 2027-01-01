// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import Link from "next/link";
import { Frame, repo } from "../frame";
import { Snippet } from "../interactions";

export const metadata = {
  title: "Security reporting and supported releases",
  description:
    "Report a PGArbor vulnerability privately, check which versions receive fixes and find published security advisories.",
  alternates: { canonical: "/security/" },
};
export default function Security() {
  return (
    <Frame>
      <div className="bound product-page">
        <section className="intro-split">
          <div>
            <p className="kicker">Security disclosure</p>
            <h1>
              Report a vulnerability <em>privately.</em>
            </h1>
            <p className="lede">
              If you suspect a security issue, keep the details out of public
              tickets. Use a private GitHub report or email the maintainer at{" "}
              <a href="mailto:me@allisons.dev">me@allisons.dev</a>.
            </p>
            <div className="actions">
              <a className="cta" href={repo + "/security/advisories/new"}>
                Start a private report ↗
              </a>
            </div>
          </div>
          <aside className="price-model choice-panel">
            <h2>Supported releases</h2>
            <p>
              PGArbor is pre-release software. Security support covers the
              latest pre-release and the current main branch.
            </p>
            <p className="my-4">
              Fixes land on main and ship in the next pre-release. There is no
              long-term support branch or backport policy.
            </p>
            <a href={repo + "/security/advisories"}>Published advisories ↗</a>
            <a href={repo + "/releases"}>Check release tags ↗</a>
          </aside>
        </section>
        <section className="chapter-copy">
          <h2>What belongs in a report?</h2>
          <div>
            <p>
              Report suspected access bypasses, memory safety problems, data
              corruption or crashes triggered by crafted files, SQL or wire
              messages. The policy covers the engine, file format, wire server,
              CLI, bindings and WebAssembly build.
            </p>
            <p>
              For ordinary SQL compatibility differences, use{" "}
              <Link href="/support/">developer support</Link>. If the issue may
              expose data, use the private channel.
            </p>
            <Link href="/docs/platform/#pause-integrations-during-an-incident">
              Contain a Cloud incident →
            </Link>
          </div>
        </section>
        <section className="chapter-copy">
          <h2>Send a reproducible example</h2>
          <div className="min-w-0">
            <p>
              Copy this outline into the private report. Use synthetic data and
              remove credentials, personal information and private database
              files.
            </p>
            <Snippet
              language="Report outline"
              text={`Affected component and impact
Release tag or commit SHA
Operating system and architecture
Minimal steps to reproduce
Expected and observed behavior
Known public disclosure or exploitation
Credit preference`}
            />
            <p>
              The maintainer aims to acknowledge reports within a few days. Fix
              timelines depend on severity and complexity. Let the maintainer
              know if you prefer to remain anonymous.
            </p>
            <a href={repo + "/blob/main/SECURITY.md"}>
              Read the repository policy ↗
            </a>
          </div>
        </section>
      </div>
    </Frame>
  );
}
