// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import Link from "next/link";
import { Frame, repo } from "../frame";
export const metadata = {
  title: "Trust center",
  description:
    "Where PGArbor runs, how project access works, what can be restored and how to report a vulnerability.",
  alternates: { canonical: "/trust/" },
};
export default function Trust() {
  return (
    <Frame>
      <div className="bound product-page">
        <p className="kicker">Trust center</p>
        <h1>
          Know where your
          <br />
          <em>data goes.</em>
        </h1>
        <p className="lede">
          PGArbor is pre-alpha. Use synthetic fixtures and disposable
          development data. Keep sensitive records and production workloads on
          an established service.
        </p>
        <div className="actions">
          <Link className="cta" href="/trust/data/">
            Trace a query
          </Link>
          <Link href="/procurement/">Vendor questionnaire →</Link>
          <Link href="/privacy/">Privacy &amp; providers →</Link>
          <Link href="/trust/deletion/">Export or delete your data →</Link>
        </div>
        <section className="chapter-copy">
          <h2>Storage and execution</h2>
          <div>
            <p>
              <strong>On your machine.</strong> The CLI and local dashboard work
              with files you control. Keep the wire server on a trusted network.
              Only open database images from trusted sources.
            </p>
            <p>
              <strong>In the playground.</strong> SQL runs in your browser.
              Download a copy before refreshing, or use{" "}
              <Link href="/docs/playground/#save-a-cloud-copy">
                Save online
              </Link>{" "}
              to confirm an upload of the whole database. A shared query link
              contains the SQL in the URL fragment, so anyone with the link can
              read it.
            </p>
            <p>
              <strong>In the free cloud preview.</strong> Requests pass through
              Vercel to a Cloudflare Worker. D1 stores accounts, project files
              and retained versions. Hosted queries run in a separate compute
              Worker. Downloaded backups can be encrypted with a key you keep.
            </p>
            <Link href="/docs/platform/#restore-from-a-downloaded-backup">
              How backup keys work →
            </Link>
          </div>
        </section>
        <section className="chapter-copy">
          <h2>Who can see a branch?</h2>
          <div>
            <p>
              A branch separates changes. A copy of the whole file includes
              other branches, snapshots and historical pages. Review its
              contents before sharing.
            </p>
            <p>
              Team owners can require SSO for members once a provider is
              configured. Project owners can limit application credentials to
              one branch and restrict saves to themselves. Save protection still
              allows reads.
            </p>
            <Link href="/docs/platform/#protect-a-branch-from-app-and-team-saves">
              Review access controls →
            </Link>
          </div>
        </section>
        <section className="chapter-copy">
          <h2>Logs and retention</h2>
          <div>
            <p>
              Activity keeps up to 240 project events. It records timings,
              outcomes and row counts. Depending on the request it can include a
              teammate, branch, preview or repository name. Query text and
              results stay out of this log. Saved queries are stored separately.
            </p>
            <p>
              The cloud project retains two previous saves. A team editor
              checkpoint can preserve another copy. Deleting a cloud project
              clears its ordinary history. Provider backups, logs and copies
              already downloaded can outlive deletion.
            </p>
            <Link href="/docs/platform/#recover-a-cloud-save">
              Review recovery limits →
            </Link>
          </div>
        </section>
        <section className="chapter-copy">
          <h2>Respond to an incident</h2>
          <div>
            <p>
              Pause project integrations, revoke affected grants and check
              active sessions. Remove departed teammates across all teams.
              Inspect the saved revision before retrying a write.
            </p>
            <p>
              <Link href="/docs/platform/#pause-integrations-during-an-incident">
                Incident checklist →
              </Link>
            </p>
            <p>
              Send suspected vulnerabilities privately. Include the affected
              version, operating system and steps to reproduce with synthetic
              data.
            </p>
            <a href={repo + "/security/advisories/new"}>
              Report a vulnerability privately ↗
            </a>
          </div>
        </section>
      </div>
    </Frame>
  );
}
