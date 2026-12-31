// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import Link from "next/link";
import { Frame, repo } from "../frame";
import { ChoicePanel } from "../choice-panel";
export const metadata = {
  title: "Pull request database previews",
  description:
    "Give a GitHub pull request a private database copy. Review migrations, run checks against a pinned revision and clean up on close.",
  alternates: { canonical: "/previews/" },
};
const workflows = repo + "/blob/main/.github/workflows/";
export default function Previews() {
  return (
    <Frame>
      <div className="bound product-page">
        <section className="intro-split">
          <div>
            <p className="kicker">Database previews · GitHub Actions</p>
            <h1>
              Give each PR
              <br />
              <em>its own data.</em>
            </h1>
            <p className="lede">
              Test a migration on a private copy of your cloud project. Give
              reviewers the exact revision you checked. Close the pull request
              and the cleanup workflow retires the copy.
            </p>
            <div className="actions">
              <Link className="cta" href="/docs/platform/#database-previews">
                Set up previews
              </Link>
              <Link href="/cloud/">Start with Cloud →</Link>
            </div>
          </div>
          <ChoicePanel
            title="Which workflows do I need?"
            choices={[
              {
                label: "Manual",
                body: (
                  <>
                    <strong>Console only</strong>
                    <p>
                      Open Projects → Database previews. Choose a current or
                      previous save and name the copy. Try SQL, download the
                      result or invite a reviewer.
                    </p>
                    <a href="/console">Open Projects →</a>
                  </>
                ),
              },
              ...[false, true].map((check) => ({
                label: check ? "PR + checks" : "PR copies",
                body: (
                  <>
                    <strong>
                      Enable PR previews{check ? " and Preview SQL checks" : ""}
                    </strong>
                    <p>
                      Leave source SQL access off. Install these files on main
                      in <code>.github/workflows/</code> and follow the setup
                      guide to link the repository.
                    </p>
                    {[
                      "preview-event",
                      "preview",
                      ...(check ? ["check"] : []),
                    ].map((name) => (
                      <a
                        key={name}
                        href={workflows + "pgarbor-" + name + ".yml"}
                      >
                        pgarbor-{name}.yml ↗
                      </a>
                    ))}
                    <Link
                      href={
                        check
                          ? "/docs/platform/#test-a-saved-pr-preview-in-github-actions"
                          : "/docs/platform/#connect-github-actions"
                      }
                    >
                      Read setup guide →
                    </Link>
                  </>
                ),
              })),
            ]}
          />
        </section>
        <section className="chapter-copy">
          <h2>One number. Two repositories.</h2>
          <div>
            <p>
              <code>api #42</code> and <code>web #42</code> get separate copies,
              each from the latest save when its job runs. To catch a mismatch
              between services, apply both reviewed SQL batches to one copy.
            </p>
            <p>
              Protect main and the <code>pgarbor-cloud</code> environment. The
              workflows handle same-repository PRs targeting main. They leave
              migration selection to you. A new push preserves the copy and its
              deadline.
            </p>
            <Link href="/docs/platform/#test-migrations-together">
              Test two migrations together →
            </Link>
          </div>
        </section>
        <section className="chapter-copy">
          <h2>Know what passed review.</h2>
          <div>
            <p>
              Import SQL from a single PR commit and save the change on the
              copy’s main branch. Share the receipt with{" "}
              <Link href="/teams/">team reviewers</Link>. Run the approval check
              to verify the commit and decisions alongside your SQL assertion.
            </p>
            <p>
              A changed head or stale revision fails that check. Configure merge
              requirements separately in GitHub.
            </p>
            <Link href="/docs/platform/#check-approved-migrations">
              Verify team approval →
            </Link>
          </div>
        </section>
        <section className="chapter-copy">
          <h2>Keep the work you need.</h2>
          <div>
            <p>
              Download the copy before closing the PR. Preview changes stay
              separate from the source. If cleanup needs environment approval,
              approve the close job too.
            </p>
            <p>
              The free preview supports three repository connections and two
              simultaneous copies, including manual ones. Access expires after
              24 hours. Every copy includes all saved branches and snapshots.
              Use disposable fixtures.
            </p>
            <Link href="/docs/platform/#connect-a-preview-app">
              Connect a staging app →
            </Link>
          </div>
        </section>
      </div>
    </Frame>
  );
}
