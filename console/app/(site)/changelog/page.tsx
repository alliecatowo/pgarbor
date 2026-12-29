// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import Link from "next/link";
import { Frame, repo } from "../frame";
export const metadata = {
  title: "Changelog",
  description:
    "Recent improvements to the PGArbor console, database workflows and developer tools.",
  alternates: { canonical: "/changelog/" },
};
export default function Changelog() {
  return (
    <Frame>
      <div className="bound product-page">
        <p className="kicker">Changelog</p>
        <h1>
          What’s new in <em>PGArbor.</em>
        </h1>
        <p className="lede">
          Selected changes from the project and hosted console. For downloadable
          builds and version-specific notes, visit{" "}
          <a href={repo + "/releases"}>GitHub Releases ↗</a>
        </p>
        {(
          [
            [
              "Recovery",
              "Rewind a development branch",
              "Return a branch to a named snapshot while preserving the previous data on a new backup branch.",
              "/docs/platform/#rewind-one-development-branch",
              [458],
            ],
            [
              "Access",
              "Set team and branch policies",
              "Require work profiles across teams, protect branches against delegated writes and limit app grants to one branch.",
              "/docs/platform/#require-sso-for-teams",
              [457, 456, 455],
            ],
            [
              "Monitoring",
              "Check project health in GitHub Actions",
              "Install an opt-in workflow to catch missed backups, failing SQL and capacity pressure.",
              "/docs/platform/#monitor-with-github-actions",
              [452],
            ],
            [
              "Teams",
              "Remove access across an organization",
              "Review granted access and pending invitations together. Remove a teammate across all teams in a single step.",
              "/docs/platform/#remove-someone-from-an-organization",
              [450],
            ],
            [
              "Backup",
              "Verify encrypted backups in a preview",
              "Open a recovered copy in a private SQL preview before deciding whether to replace the active project.",
              "/docs/platform/#restore-a-backup-to-a-private-preview",
              [448],
            ],
            [
              "SQL editor",
              "Carry your work across sessions",
              "Save private queries, sort results and export the rows you need from the playground or Cloud SQL.",
              "/docs/platform/#save-and-reuse-sql",
              [436, 435],
            ],
          ] as const
        ).map(([tag, title, body, link, prs]) => (
          <section className="chapter-copy" key={tag}>
            <div>
              <p className="kicker">{tag}</p>
              <time dateTime="2026-12-28">December 28, 2026</time>
            </div>
            <div>
              <h2>{title}</h2>
              <p>{body}</p>
              <Link href={link}>Read the guide →</Link>
              {prs.map((pr) => (
                <a className="change-pr" key={pr} href={repo + "/pull/" + pr}>
                  #{pr}
                </a>
              ))}
            </div>
          </section>
        ))}
      </div>
    </Frame>
  );
}
