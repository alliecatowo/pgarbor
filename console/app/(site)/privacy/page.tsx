// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import Link from "next/link";
import { Frame } from "../frame";
import { Inventory } from "./inventory";

export const metadata = {
  title: "Privacy and service providers",
  description:
    "See which PGArbor data stays on your device, which services handle hosted requests and how to review or remove copies.",
  alternates: { canonical: "/privacy/" },
};

export default function Privacy() {
  return (
    <Frame>
      <div className="bound product-page">
        <p className="kicker">Privacy · Free Cloud preview</p>
        <h1>
          What leaves <em>your device?</em>
        </h1>
        <p className="lede">
          In the playground, SQL runs in your browser. Save online and you send
          a whole database, including its branches. Run Cloud SQL and you also
          send the statements you want the service to execute.
        </p>
        <div className="actions">
          <Link className="cta" href="#providers">
            Map your providers
          </Link>
          <Link href="/trust/deletion/">Export or delete data →</Link>
        </div>
        <Inventory />
        <section className="chapter-copy">
          <h2>Before you sign in</h2>
          <div>
            <p>
              Personal accounts use a username. PGArbor creates an internal
              placeholder address for password sign-in. Session cookies identify
              signed-in requests. Session records can include IP address,
              browser information and expiry. Registering a passkey stores its
              public key and credential details.
            </p>
            <p>
              When offered, email links use a login address and mail delivery
              service. Workplace sign-in involves your organization’s identity
              provider and a separate work profile. The console shows which
              options are available.
            </p>
            <p>
              The browser can use session storage to carry a starter choice or
              review link through sign-in. Shared playground links include
              readable SQL in the URL fragment. Only share synthetic examples.
            </p>
            <p>
              <Link href="/docs/platform/#export-account-records">
                Export encrypted account records →
              </Link>
            </p>
            <Link href="/docs/platform/#review-security-history">
              Review recent security events →
            </Link>
          </div>
        </section>
        <section className="chapter-copy">
          <h2>What stays after deletion?</h2>
          <div>
            <p>
              Deleting a project leaves your account, usage and security history
              in place. If you registered interest in a paid pilot, the account
              also holds your plan, term, quoted price, workflow and update
              time. You can withdraw on{" "}
              <Link href="/pricing/#pilot">Pricing</Link>.
            </p>
            <p>
              Provider logs and backups can persist. Downloaded files,
              monitoring exports and workflow artifacts have their own
              lifetimes. Review those copies separately.
            </p>
            <Link href="/trust/data/">
              See stored records and history limits →
            </Link>
          </div>
        </section>
        <section className="chapter-copy">
          <h2>Evaluating Cloud for work?</h2>
          <div>
            <p>
              This technical guide covers the developer preview. Use synthetic
              data only. Data residency, contractual subprocessors, retention
              guarantees and a data processing agreement remain unconfirmed.
              Keep workloads that require those commitments on an approved
              service.
            </p>
            <Link href="/enterprise/">Prepare your requirements →</Link>
          </div>
        </section>
      </div>
    </Frame>
  );
}
