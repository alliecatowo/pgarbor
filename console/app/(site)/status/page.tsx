// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { Frame, repo } from "../frame";
import Link from "next/link";
import { Status } from "./status";
import "./status.css";
export const metadata = {
  title: "Service status",
  description:
    "Recent console, gateway and SQL engine checks for PGArbor Cloud, including failures and gaps in monitoring.",
  alternates: {
    canonical: "/status/",
    types: { "application/atom+xml": "/status.atom" },
  },
};
export default function StatusPage() {
  return (
    <Frame>
      <div className="bound product-page">
        <p className="kicker">PGArbor Cloud · Free preview</p>
        <h1>
          Service <em>status</em>
        </h1>
        <p className="lede">
          Every ten minutes, PGArbor checks three parts of the hosted service.
          All times are UTC. <a href="#check-history">See check history ↓</a>
        </p>
        <Status />
        <section className="chapter-copy">
          <h2>Checks from outside PGArbor</h2>
          <div>
            <p>
              GitHub Actions is scheduled to check the public console, sign-in
              options and status page hourly. It also compares the report
              timestamp with the runner’s clock to catch stale results.
            </p>
            <p>
              A separate browser drill is scheduled daily. It creates a
              disposable account, saves a change on one branch and downloads an
              encrypted backup. It removes the test project, restores it and
              compares the full file and SQL results on both branches before
              deleting the account.
            </p>
            <p>
              These checks run separately from the charts above. Schedules can
              slip. Check the run time and open the recovery job for its result.
            </p>
            <a href={repo + "/actions/workflows/public-health.yml"}>
              View external checks on GitHub ↗
            </a>
          </div>
        </section>
        <section className="chapter-copy">
          <h2>Reading the checks</h2>
          <div>
            <p>
              A failed check means one request failed from the monitor. It can
              reflect a network problem or a service issue. A missing sample
              leaves a gap. After 15 minutes without a sample, current results
              become unknown.
            </p>
            <p>
              These checks cover the page, gateway and a fresh SQL engine. They
              skip account login, project saves and recovery. The Atom feed uses
              the same samples and can miss events if your reader stops polling
              for more than seven days. The report shares infrastructure with
              the service and may be unavailable during an outage.
            </p>
            <p>
              If a save times out,{" "}
              <Link href="/docs/platform/#check-cloud-sql-activity">
                check Activity
              </Link>{" "}
              and verify the saved revision before retrying.
            </p>
            <Link href="/support/">Get help →</Link>
          </div>
        </section>
      </div>
    </Frame>
  );
}
