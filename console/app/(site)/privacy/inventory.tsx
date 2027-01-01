// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";
import { useState } from "react";
import { Download } from "lucide-react";
import Link from "next/link";

const services = [
  {
    feature: "Web console",
    recipient: "Vercel",
    purpose: "Site delivery and API forwarding",
    data: "The browser sends web requests, including its IP address and browser headers. Cloud requests can include session cookies, credentials, SQL, database files and results as they pass through the Next.js gateway.",
    control: "For offline work, use the installed CLI with a local file.",
    href: "/install/",
  },
  {
    feature: "Free Cloud",
    recipient: "Cloudflare",
    purpose: "Authentication, storage and SQL execution",
    data: "Workers receive forwarded requests and client IP information. D1 holds account and session records, database copies, saved queries, grants, activity and usage. A separate compute Worker runs Cloud SQL against a database copy.",
    control: "Download your work before deleting a project or account.",
    href: "/trust/deletion/",
  },
  {
    feature: "GitHub sign-in",
    recipient: "GitHub",
    purpose: "Identity verification",
    data: "GitHub handles the authorization request. PGArbor uses the numeric GitHub user ID to identify the account. This sign-in requests no repository access.",
    control:
      "Review linked identities and keep another sign-in method available.",
    href: "/docs/platform/#review-security-history",
  },
  {
    feature: "GitHub Actions",
    recipient: "GitHub and your workflow runners",
    purpose: "Automated checks and previews",
    data: "PGArbor receives workflow identity claims such as repository and workflow details. Runners can receive query output and preview details. Your workflow determines what appears in logs.",
    control: "Review repository grants, workflow permissions and logs.",
    href: "/docs/platform/#connect-github-actions",
  },
  {
    feature: "GitHub backups",
    recipient: "GitHub Actions artifact storage",
    purpose: "Scheduled encrypted exports",
    data: "A workflow receives an encrypted database and a manifest. Artifact readers can see metadata including the size, revision, timestamp and encrypted file digest.",
    control:
      "Keep the recovery key separate. Review artifact access and expiry.",
    href: "/docs/platform/#check-the-latest-github-backup",
  },
  {
    feature: "App connections",
    recipient: "Your application and its hosting provider",
    purpose: "Remote SQL access",
    data: "Your server sends SQL and credentials and receives results within the grant’s scope. With Vercel workload identity, PGArbor checks deployment claims. Application logs may retain copies.",
    control: "Restrict the branch and save permission. Revoke unused grants.",
    href: "/docs/platform/#review-project-access",
  },
  {
    feature: "Monitoring",
    recipient: "Your collector and monitoring destinations",
    purpose: "Metrics and alerts",
    data: "A configured collector pulls project metrics such as request counts, timing and stored bytes. Exporters and alert rules can forward them to other systems you choose.",
    control: "Check exporter configuration, alert recipients and retention.",
    href: "/docs/platform/#connect-monitoring",
  },
  {
    feature: "Team sharing",
    recipient: "People you authorize",
    purpose: "Review, editing and downloads",
    data: "Access depends on the grant. A downloaded database can contain every branch and historical pages. A teammate may keep an independent copy after access ends.",
    control:
      "Review active grants and arrange removal of downloaded copies separately.",
    href: "/docs/platform/#review-project-access",
  },
];
const scope =
  "Free Cloud technical overview based on selected features. This describes possible transfers. It does not inspect an account or certify contractual terms, regions or retention periods.";

export function Inventory() {
  const [selected, choose] = useState<string[]>([]);
  const rows = services.filter((s, i) => i < 2 || selected.includes(s.feature));
  const report = [
    "# PGArbor · Cloud data flows",
    scope,
    ...rows.map(
      (s) =>
        `## ${s.feature} — ${s.recipient}\n\n${s.purpose}\n\n${s.data}\n\n${s.control}\n\nhttps://pgarbor.vercel.app${s.href}`,
    ),
    "https://pgarbor.vercel.app/privacy/",
  ].join("\n\n");
  return (
    <section className="chapter-copy" id="providers">
      <div>
        <h2>Who handles the data?</h2>
        <p>
          Vercel and Cloudflare handle the core Free Cloud service. Select the
          features you use to see additional recipients. These choices stay in
          this tab and won’t change your account.
        </p>
        <div
          className="directory-controls mt-4!"
          role="group"
          aria-label="Optional features"
        >
          {services.slice(2).map(({ feature }) => (
            <button
              key={feature}
              type="button"
              aria-pressed={selected.includes(feature)}
              onClick={() =>
                choose((prev) =>
                  prev.includes(feature)
                    ? prev.filter((f) => f !== feature)
                    : [...prev, feature],
                )
              }
            >
              {feature}
            </button>
          ))}
        </div>
        <a
          className="inline-flex items-center gap-2"
          download="pgarbor-data-flows.md"
          href={
            "data:text/markdown;charset=utf-8," + encodeURIComponent(report)
          }
        >
          <Download size={16} />
          Download selected flows
        </a>
      </div>
      <div aria-label="Selected data flows" role="region">
        <p aria-live="polite">
          2 core services · {selected.length} optional{" "}
          {selected.length === 1 ? "feature" : "features"}
        </p>
        {rows.map((s) => (
          <article key={s.feature} className="border-t py-5">
            <span className="kicker">{s.feature}</span>
            <h3 className="text-xl font-semibold mt-1">{s.recipient}</h3>
            <p className="mt-2">
              <strong>{s.purpose}.</strong> {s.data}
            </p>
            <p>{s.control}</p>
            <Link href={s.href}>Review {s.feature} →</Link>
          </article>
        ))}
      </div>
    </section>
  );
}
