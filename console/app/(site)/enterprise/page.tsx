// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import Link from "next/link";
import { Frame, repo } from "../frame";
import { Planner } from "./planner";
import "./enterprise.css";
export const metadata = {
  title: "Enterprise evaluation",
  description:
    "Build a PGArbor evaluation for development teams. Check PR environments, workload identity, SSO, recovery and capacity before rollout.",
  alternates: { canonical: "/enterprise/" },
};
export default function Enterprise() {
  return (
    <Frame>
      <div className="bound product-page">
        <p className="kicker">Enterprise evaluation · Pre-alpha</p>
        <h1>
          One pull request.
          <br />
          <em>A database of its own.</em>
        </h1>
        <p className="lede">
          Give reviewers an isolated copy of development data and a precise
          revision to approve. Build a trial around your team’s requirements and
          see what would block a rollout.
        </p>
        <div className="actions">
          <Link href="/procurement/">Download security answers →</Link>
        </div>
        <Planner />
        <section className="chapter-copy">
          <h2>Start with a small pilot.</h2>
          <div>
            <p>
              Use a synthetic <Link href="/templates/">starter database</Link>{" "}
              and a trusted repository. Run a migration in a{" "}
              <Link href="/previews/">PR preview</Link>. Ask a teammate to
              verify the changed rows. Download the result and close the PR to
              check cleanup.
            </p>
            <p>
              Keep sensitive data and production traffic on your existing
              infrastructure. The free pilot supports one personal project, two
              active previews and 120 Cloud SQL requests per UTC day.
            </p>
            <Link href="/trust/">Review data handling and recovery →</Link>
          </div>
        </section>
        <section className="chapter-copy" id="licensing">
          <h2>Software and service terms</h2>
          <div>
            <p>
              New first-party work uses PolyForm Small Business 1.0.0. Check the
              worker and revenue limits, related companies and historical grants
              before adopting the software. A cloud subscription would not
              expand those software rights.
            </p>
            <p>
              Paid hosting is coming soon. The capacity comparison uses proposed
              prices. Check actual pilot limits before starting your evaluation.
            </p>
            <a href={repo + "/blob/main/LICENSING.md"}>
              Review software licensing ↗
            </a>
          </div>
        </section>
      </div>
    </Frame>
  );
}
