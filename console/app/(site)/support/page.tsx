// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { Help } from "./help";
import Link from "next/link";
import { Frame, repo } from "../frame";
export const metadata = {
  title: "Help center and support",
  description:
    "Troubleshoot common PGArbor issues, recover access, request a feature or report a bug.",
  alternates: { canonical: "/support/" },
};
export default function Support() {
  return (
    <Frame>
      <div className="bound product-page">
        <p className="kicker">Support · Help center</p>
        <h1>
          Get back to <em>your work.</em>
        </h1>
        <p className="lede">
          Search by symptom or error code. Your search stays in this browser.
          GitHub issues are public. Keep account details, database files and
          credentials private.
        </p>
        <div className="actions">
          <Link href="/status/" className="cta">
            Check service status →
          </Link>
          <Link href="#security">Report a security issue →</Link>
        </div>
        <Help repo={repo} />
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
          <h2 id="security" className="scroll-mt-24">
            Security issues
          </h2>
          <div>
            <p>
              Use the private disclosure channel for suspected vulnerabilities.
              The security policy lists supported versions and an alternate
              contact.
            </p>
            <p>
              <a href={repo + "/security/advisories/new"}>Report privately ↗</a>
            </p>
            <Link href="/security/">Security policy →</Link>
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
