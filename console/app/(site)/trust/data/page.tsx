// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import Link from "next/link";
import { Frame } from "../../frame";
import { ChoicePanel } from "../../choice-panel";
export const metadata = {
  title: "Data flow and storage",
  description:
    "Follow a query from your editor to storage. See what PGArbor saves, which services handle it and where separate copies can exist.",
  alternates: { canonical: "/trust/data/" },
};
export default function DataFlow() {
  return (
    <Frame>
      <div className="bound product-page">
        <section className="intro-split">
          <div>
            <Link className="kicker" href="/trust/">
              ← Trust center
            </Link>
            <h1>
              Where does my <em>query go?</em>
            </h1>
            <p className="lede">
              A query can run on your laptop, inside a browser tab or in PGArbor
              Cloud. The editor you choose determines who handles the SQL and
              where your changes land.
            </p>
          </div>
          <ChoicePanel
            title="Trace a query"
            choices={[
              {
                label: "CLI",
                body: (
                  <>
                    <strong>Terminal → local file</strong>
                    <p>
                      Open a local database with the CLI. The embedded engine
                      reads and writes the file on your machine. You control
                      file permissions, synced folders and backups.
                    </p>
                    <Link href="/docs/cli/">Open the CLI guide →</Link>
                  </>
                ),
              },
              {
                label: "Playground",
                body: (
                  <>
                    <strong>Browser tab → memory</strong>
                    <p>
                      Your browser downloads the engine and runs SQL locally.
                      Download the file or use Save online to upload the whole
                      database after confirmation. A shared query link includes
                      readable SQL in the URL fragment.
                    </p>
                    <Link href="/docs/playground/">
                      Explore the playground →
                    </Link>
                  </>
                ),
              },
              {
                label: "Cloud SQL",
                body: (
                  <>
                    <strong>Vercel → Cloudflare → browser</strong>
                    <p>
                      Vercel forwards the request to a Cloudflare Worker. A
                      compute Worker runs SQL against a copy of the database.
                      Results return to you. Saving writes a new revision to D1.
                    </p>
                    <Link href="/docs/platform/#run-sql-in-the-cloud">
                      Review cloud saves →
                    </Link>
                  </>
                ),
              },
            ]}
          />
        </section>
        <section className="chapter-copy">
          <h2>What stays in Cloud?</h2>
          <div>
            <p>
              <strong>Project files.</strong> Cloudflare D1 holds the current
              database, up to two previous saves and any protected editor
              checkpoint. A private preview has its own database copy. A
              downloaded project can contain every branch and historical pages.
            </p>
            <p>
              <strong>SQL and results.</strong> Choosing to save a query stores
              its title and SQL separately from the database file. Activity
              keeps up to 240 events with details like timing and row counts. It
              omits statement text and result rows. Exported results live
              wherever you save them.
            </p>
            <p>
              <strong>Account records.</strong> Usage and the last 200 security
              events belong to your account. They survive deleting the project.
              Optional <Link href="/pricing/#pilot">pilot interest</Link> also
              stays with the personal account. We keep one plan, price, term,
              workflow and update time in D1 to assess demand. Withdraw on
              Pricing or delete the account to remove the active record.
              Provider logs and backups can outlast account deletion. The free
              preview is for synthetic development data.
            </p>
            <Link href="/trust/deletion/">Plan an export or deletion →</Link>
          </div>
        </section>
        <section className="chapter-copy">
          <h2>Who handles sign-in?</h2>
          <div>
            <p>
              PGArbor uses a browser cookie to recognize your session. Personal
              accounts use a username, with credentials and sessions stored in
              D1. Adding a passkey registers its public key. If you sign in with
              GitHub, PGArbor uses your numeric GitHub ID. Sign-in requests no
              repository access.
            </p>
            <p>
              For organization sign-in, your identity provider authenticates
              you. PGArbor links a work profile to the organization. Removing
              the profile leaves your external identity intact.
            </p>
            <Link href="/docs/platform/#review-security-history">
              Inspect account activity →
            </Link>
          </div>
        </section>
        <section className="chapter-copy">
          <h2>Where else can copies go?</h2>
          <div>
            <p>
              <strong>GitHub Actions.</strong> Scheduled backups send an
              encrypted database and a manifest to your repository’s artifact
              storage. People with artifact access can see the size, revision,
              timestamp and encrypted file digest. Keep the private recovery key
              separate.
            </p>
            <p>
              <strong>Monitoring and exports.</strong> Connected workflows can
              forward metrics, alerts or usage reports to destinations you
              choose. Check access and retention at each destination, including
              workflow logs.
            </p>
            <p>
              <strong>Team downloads.</strong> Revoking a share ends access
              through that grant. Anyone who already downloaded the file keeps
              their copy.
            </p>
            <Link href="/docs/platform/#connect-monitoring">
              Review monitoring options →
            </Link>
          </div>
        </section>
      </div>
    </Frame>
  );
}
