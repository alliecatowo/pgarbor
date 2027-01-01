// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import Link from "next/link";
import { Frame } from "../frame";
import { Questionnaire } from "./questionnaire";

export const metadata = {
  title: "Vendor security questionnaire",
  description:
    "Review PGArbor Free Cloud providers, identity controls, retention, recovery and open procurement questions. Download answers with evidence links.",
  alternates: { canonical: "/procurement/" },
};

export default function Procurement() {
  return (
    <Frame>
      <div className="bound product-page">
        <p className="kicker">Vendor review · Free Cloud · Pre-alpha</p>
        <h1>
          What can your team
          <br />
          <em>approve today?</em>
        </h1>
        <p className="lede">
          Start with a trial using synthetic data. Check each requirement
          against the service, then send the open questions to your security
          reviewer. Keep production and sensitive data on an approved service.
        </p>
        <div className="actions">
          <Link href="/enterprise/">Plan a trial →</Link>
          <Link href="/privacy/#providers">Map your providers →</Link>
          <Link href="/trust/deletion/">Export and deletion →</Link>
        </div>
        <Questionnaire />
      </div>
    </Frame>
  );
}
