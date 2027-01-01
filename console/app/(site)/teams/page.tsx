// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import Link from "next/link";
import { Frame } from "../frame";
import { ChoicePanel } from "../choice-panel";
export const metadata = {
  title: "Teams and organizations",
  description:
    "Compare preview reviews, shared saves and editor access. Learn how invitations, organization SSO and offboarding work in PGArbor Cloud.",
  alternates: { canonical: "/teams/" },
};
export default function Teams() {
  return (
    <Frame>
      <div className="bound product-page">
        <section className="intro-split">
          <div>
            <p className="kicker">Organizations &amp; teams</p>
            <h1>
              Share a change.
              <br />
              <em>Choose the access.</em>
            </h1>
            <p className="lede">
              Invite a teammate into your organization, then decide what to
              share. Membership alone keeps your project private.
            </p>
            <div className="actions">
              <a className="cta" href="/console">
                Open console
              </a>
              <Link href="/docs/platform/#share-a-save-with-a-teammate">
                Invite a teammate →
              </Link>
            </div>
          </div>
          <ChoicePanel
            title="What should they be able to do?"
            choices={[
              {
                label: "Review",
                body: (
                  <>
                    <strong>Query a pinned preview</strong>
                    <p>
                      Reviewers can read every branch of one preview revision
                      and copy results. Writes disappear after each batch. They
                      can approve or request changes without downloading the
                      file.
                    </p>
                    <Link href="/docs/platform/#review-a-preview">
                      Request a review →
                    </Link>
                  </>
                ),
              },
              {
                label: "Download",
                body: (
                  <>
                    <strong>Take an independent copy</strong>
                    <p>
                      A shared save includes every branch, snapshot and
                      historical page. Choose 15 minutes, 1 hour, 4 hours or 24
                      hours. Downloaded copies stay with the recipient after you
                      revoke access.
                    </p>
                    <Link href="/docs/platform/#share-a-save-with-a-teammate">
                      Share a save →
                    </Link>
                  </>
                ),
              },
              {
                label: "Edit",
                body: (
                  <>
                    <strong>Write to your project</strong>
                    <p>
                      Editors can read all branches and snapshots and save to
                      unprotected branches for 15 minutes to 24 hours. Branch
                      and snapshot actions save immediately. Only the owner
                      manages grants.
                    </p>
                    <Link href="/docs/platform/#edit-a-shared-project-in-cloud-sql">
                      Grant editor access →
                    </Link>
                  </>
                ),
              },
            ]}
          />
        </section>
        <section className="chapter-copy">
          <h2>Work together on a migration.</h2>
          <div>
            <p>
              Start with a <Link href="/previews/">private preview</Link> of
              synthetic data. Ask a reviewer to query the affected rows. If you
              need to edit together, end their review first and protect the
              branches that only you should update.
            </p>
            <p>
              Save protection still allows reads. Keep sensitive data out of the
              entire file.
            </p>
            <Link href="/docs/platform/#protect-a-branch-from-app-and-team-saves">
              Protect a branch →
            </Link>
          </div>
        </section>
        <section className="chapter-copy">
          <h2>Set one sign-in rule across teams.</h2>
          <div>
            <p>
              Each free owner can create one organization with five teams and
              ten people per team, including pending invitations. When an
              operator has configured an identity provider, test a work profile
              before requiring SSO for teammates.
            </p>
            <p>
              The owner keeps a separate personal login for recovery. App tokens
              and workflow identities have separate controls.
            </p>
            <Link href="/docs/platform/#require-sso-for-teams">
              Plan the switch to SSO →
            </Link>
          </div>
        </section>
        <section className="chapter-copy">
          <h2>When someone leaves</h2>
          <div>
            <p>
              Check People &amp; access for memberships across teams. Preserve
              any feedback you need, then remove the person from all teams in
              the organization. Review independent credentials and rotate any
              they held.
            </p>
            <p>
              Export the access list before offboarding. Afterward, compare the
              two reviews in your browser to see which grants disappeared and
              which changed. The earlier file stays on your device.
            </p>
            <p>
              <Link href="/docs/platform/#compare-access-reviews">
                Compare access reviews →
              </Link>
            </p>
            <Link href="/docs/platform/#remove-someone-from-an-organization">
              Follow the offboarding checklist →
            </Link>
          </div>
        </section>
        <div className="actions">
          <Link href="/enterprise/">Plan an enterprise evaluation →</Link>
        </div>
      </div>
    </Frame>
  );
}
