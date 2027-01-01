// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import Link from "next/link";
import { Frame } from "../../frame";
import { ChoicePanel } from "../../choice-panel";
export const metadata = {
  title: "Export and delete your data",
  description:
    "Keep a verified database backup, remove a cloud project, close a personal account or leave an organization using a work profile.",
  alternates: { canonical: "/trust/deletion/" },
};
export default function Deletion() {
  return (
    <Frame>
      <div className="bound product-page">
        <section className="intro-split">
          <div>
            <Link className="kicker" href="/trust/">
              ← Trust center
            </Link>
            <h1>
              Take your data <em>with you.</em>
            </h1>
            <p className="lede">
              Keep a working copy before you leave. Compare the three deletion
              options here, then make the change in Account settings. Deletion
              is permanent.
            </p>
            <div className="actions">
              <a className="cta" href="/console/recovery">
                Check a backup locally
              </a>
              <a href="/console">Open Projects →</a>
            </div>
          </div>
          <ChoicePanel
            title="What would you like to remove?"
            choices={[
              {
                label: "Project",
                body: (
                  <>
                    <strong>Delete cloud copy</strong>
                    <p>
                      Removes the project, its branches, previous saves, editor
                      checkpoint, previews, saved queries, activity and project
                      grants. Active shares of the save end.
                    </p>
                    <p>
                      You keep your account, organization, memberships, usage
                      and security history.
                    </p>
                    <a href="#project">Project instructions ↓</a>
                  </>
                ),
              },
              {
                label: "Account",
                body: (
                  <>
                    <strong>Delete account permanently</strong>
                    <p>
                      Removes your personal account and project, including
                      account security history, memberships and any organization
                      you own. Everyone in that organization loses their work
                      profile.
                    </p>
                    <p>
                      Other people keep their personal accounts and downloaded
                      copies.
                    </p>
                    <a href="#account">Account instructions ↓</a>
                  </>
                ),
              },
              {
                label: "Work profile",
                body: (
                  <>
                    <strong>Delete work profile</strong>
                    <p>
                      Removes your organization profile and its team
                      memberships. The organization keeps its projects and your
                      identity provider keeps your login.
                    </p>
                    <p>You’ll need a new invitation to return.</p>
                    <a href="#profile">Work profile instructions ↓</a>
                  </>
                ),
              },
            ]}
          />
        </section>
        <section className="chapter-copy">
          <h2>Keep a usable copy</h2>
          <div>
            <p>
              In Projects, open <strong>Back up &amp; verify</strong>. Save the
              encrypted backup and keep your private recovery key separately.
              Use <strong>Check backup locally</strong> and query a familiar
              table before relying on the copy.
            </p>
            <p>
              The file includes the branches in that revision. Use{" "}
              <Link href="/docs/platform/#back-up-and-restore-saved-queries">
                Back up or restore queries
              </Link>{" "}
              in Cloud SQL to keep an encrypted copy of your saved SQL. Check
              private previews and older versions for changes you still want. A
              project backup excludes those separate copies.
            </p>
            <p>
              <Link href="/docs/platform/#recover-saved-sql-without-signing-in">
                Recover saved SQL without signing in →
              </Link>
            </p>
            <Link href="/docs/platform/#restore-from-a-downloaded-backup">
              Follow the backup guide →
            </Link>
          </div>
        </section>
        <section className="chapter-copy" id="project">
          <h2>Remove one project</h2>
          <div>
            <p>
              Stop writers and scheduled jobs. Open{" "}
              <strong>Projects → Account settings → Delete cloud copy</strong>.
              Check that you’re signed in to the right account before
              confirming. If another save arrives first, reopen the project and
              review the latest revision before trying again.
            </p>
            <Link href="/docs/platform/#pause-integrations-during-an-incident">
              Pause integrations →
            </Link>
          </div>
        </section>
        <section className="chapter-copy" id="account">
          <h2>Close a personal account</h2>
          <div>
            <p>
              Notify your team first. If you own an organization, deleting the
              account also removes its teams and work profiles. To keep the
              organization, leave the account open.
            </p>
            <p>
              If you joined through GitHub, sign in again and add a password in{" "}
              <strong>Account security</strong> within ten minutes. In{" "}
              <strong>Account settings</strong>, expand{" "}
              <strong>Delete account</strong> and choose{" "}
              <strong>Review deletion</strong>. Check the project revision,
              saved queries, organization, team memberships and work profiles.
              If anything looks unfamiliar, stop and refresh Projects.
            </p>
            <p>
              Before closing the account,{" "}
              <Link href="/docs/platform/#export-account-records">
                export your account records
              </Link>{" "}
              and verify the download. Keep database and saved query backups
              separately.
            </p>
            <p>
              To continue, enter your PGArbor password, choose{" "}
              <strong>Delete account permanently</strong> and confirm.
            </p>
            <Link href="/docs/platform/#recover-a-forgotten-password">
              Recover a password →
            </Link>
          </div>
        </section>
        <section className="chapter-copy" id="profile">
          <h2>Leave a work profile</h2>
          <div>
            <p>
              Sign in through the organization’s identity provider. Within ten
              minutes, choose{" "}
              <strong>Account settings → Delete work profile</strong> and
              confirm. For a personal account that belongs to a team, ask the
              owner to remove your membership.
            </p>
            <Link href="/docs/platform/#remove-someone-from-an-organization">
              Team offboarding guide →
            </Link>
          </div>
        </section>
        <section className="chapter-copy">
          <h2>Check remaining copies</h2>
          <div>
            <p>
              Review downloads, exported results, GitHub Actions artifacts,
              external monitoring destinations and files held by teammates.
              Manage each copy where it lives. Provider backups and logs can
              persist after deletion. PGArbor offers no guaranteed erasure
              deadline for the preview.
            </p>
            <Link href="/trust/data/">Trace the data flow →</Link>
          </div>
        </section>
      </div>
    </Frame>
  );
}
