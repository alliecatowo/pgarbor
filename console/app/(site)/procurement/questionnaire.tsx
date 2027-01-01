// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";
import Link from "next/link";
import { useState } from "react";
import { Download } from "lucide-react";

const filters = [
  "All answers",
  "Available",
  "Needs setup",
  "Unconfirmed",
  "Unavailable",
] as const;
type Status = (typeof filters)[number];
const answers: [
  string,
  Exclude<Status, "All answers">,
  string,
  string,
  string,
][] = [
  [
    "Hosting",
    "Available",
    "Who handles a Cloud query?",
    "Vercel forwards web requests. Cloudflare Workers handle authentication and SQL execution. Cloudflare D1 stores account records and database copies. Review optional recipients for each integration.",
    "/privacy/#providers",
  ],
  [
    "Hosting",
    "Unconfirmed",
    "Can we pin a data region?",
    "Free Cloud provides no confirmed residency commitment. If a region is mandatory, keep that dataset outside the trial.",
    "/privacy/",
  ],
  [
    "Contracts",
    "Unconfirmed",
    "Is a DPA and contractual subprocessor list available?",
    "A data processing agreement and contractual list remain unconfirmed. The public provider inventory describes technical flows only. Obtain written terms before sending regulated data.",
    "/privacy/",
  ],
  [
    "Contracts",
    "Unavailable",
    "Is there an uptime SLA or a guaranteed recovery time?",
    "The preview offers no contractual uptime or recovery targets. Check recent service probes and set your own recovery test criteria.",
    "/status/",
  ],
  [
    "Access",
    "Needs setup",
    "Can teams require SSO?",
    "Confirm identity provider availability with the operator. Test an invited work profile before enforcing single sign-on for team members.",
    "/docs/platform/#require-sso-for-teams",
  ],
  [
    "Access",
    "Needs setup",
    "Can a workload connect without a stored SQL token?",
    "Authorize a Vercel workload identity for one preview deployment. Test a second deployment to verify that the grant rejects it.",
    "/docs/platform/#connect-vercel-without-a-stored-token",
  ],
  [
    "Access",
    "Available",
    "Can we restrict an app or agent?",
    "Choose a named branch, leave saves disabled and set a daily request cap. Branch access follows the name across replacements. Keep unrelated customers in separate databases.",
    "/docs/platform/#set-a-daily-connection-limit",
  ],
  [
    "Access",
    "Available",
    "Can a reviewer change a protected branch?",
    "Project owners can restrict saves on a branch to themselves. This still allows reads. Check the scope of download grants separately.",
    "/docs/platform/#protect-a-branch-from-app-and-team-saves",
  ],
  [
    "Retention",
    "Available",
    "Does project activity record SQL text?",
    "Project activity retains up to 240 events with operational details such as timing and outcomes. It excludes SQL text and results. Saved queries are stored separately.",
    "/trust/",
  ],
  [
    "Retention",
    "Unconfirmed",
    "Can we guarantee erasure by a deadline?",
    "Project deletion clears ordinary project history. Provider logs and backups may persist. Arrange removal of downloaded files and exported artifacts separately. No fixed deletion deadline is confirmed.",
    "/trust/deletion/",
  ],
  [
    "Recovery",
    "Needs setup",
    "Can we test an encrypted restore?",
    "Export an encrypted backup and keep the recovery key separate. Compare the manifest, restore into a private preview and check known rows before relying on the copy.",
    "/docs/platform/#restore-a-backup-to-a-private-preview",
  ],
  [
    "Operations",
    "Needs setup",
    "Can we route metrics to our monitoring stack?",
    "Configure a collector and verify a test alert in an isolated channel. Check the retention policy of your own monitoring destinations.",
    "/docs/platform/#connect-monitoring",
  ],
  [
    "Operations",
    "Available",
    "How do we report a vulnerability privately?",
    "Use private vulnerability reporting on GitHub. Remove tokens, customer records and database files from the reproduction.",
    "/security/",
  ],
  [
    "Operations",
    "Unavailable",
    "Can we migrate a production Postgres application?",
    "Free Cloud runs short HTTPS batches against development files up to 1 MiB. It has no persistent PostgreSQL endpoint. Keep production traffic on your current database.",
    "/cloud/",
  ],
];

function csv(rows: typeof answers) {
  return (
    [
      ["Service", "Area", "Status", "Question", "Answer", "Reference"],
      ...rows.map(([area, status, q, a, path]) => [
        "PGArbor Free Cloud (pre-alpha)",
        area,
        status,
        q,
        a,
        "https://pgarbor.vercel.app" + path,
      ]),
    ]
      .map((row) =>
        row.map((cell) => '"' + cell.replaceAll('"', '""') + '"').join(","),
      )
      .join("\r\n") + "\r\n"
  );
}

export function Questionnaire() {
  const [status, setStatus] = useState<Status>("All answers");
  const [query, setQuery] = useState("");
  const terms = query
    .toLowerCase()
    .split(/[^a-z0-9]+/)
    .filter(Boolean);
  const rows = answers.filter(
    ([area, state, q, a]) =>
      (status === "All answers" || status === state) &&
      terms.every((term) =>
        [area, q, a]
          .join(" ")
          .toLowerCase()
          .split(/[^a-z0-9]+/)
          .some((word) => word.startsWith(term)),
      ),
  );
  return (
    <section
      aria-label="Security questionnaire"
      className="mt-12 border-t pt-8"
    >
      <div className="flex flex-wrap items-center justify-between gap-4">
        <h2 className="text-3xl font-semibold tracking-tight">
          Security questionnaire
        </h2>
        <input
          aria-label="Search answers"
          type="search"
          placeholder="Search SSO, recovery, DPA…"
          value={query}
          onChange={(e) => setQuery(e.target.value)}
          className="w-full rounded-lg border bg-transparent px-4 py-3 sm:w-80"
        />
      </div>
      <div
        className="directory-controls mt-5!"
        role="group"
        aria-label="Filter by status"
      >
        {filters.map((f) => (
          <button
            key={f}
            aria-pressed={status === f}
            onClick={() => setStatus(f)}
          >
            {f}
          </button>
        ))}
      </div>
      <div className="my-6 flex flex-wrap items-center justify-between gap-4">
        <span aria-live="polite">
          {rows.length} of {answers.length} answers
        </span>
        {rows.length ? (
          <a
            className="inline-flex items-center gap-2 font-semibold underline underline-offset-4"
            download="pgarbor-vendor-review.csv"
            href={
              "data:text/csv;charset=utf-8," + encodeURIComponent(csv(rows))
            }
          >
            <Download size={16} />
            Download visible answers
          </a>
        ) : (
          <button
            className="underline"
            onClick={() => {
              setStatus("All answers");
              setQuery("");
            }}
          >
            Clear filters
          </button>
        )}
      </div>
      <p className="mb-6 text-sm">
        These answers describe the preview. They provide no certification or
        contractual commitment. Filtering and CSV generation run in this tab.
      </p>
      {rows.map(([area, state, q, a, path]) => (
        <article
          key={q}
          className="grid gap-4 border-t py-6 md:grid-cols-[1fr_3fr]"
        >
          <div>
            <p className="kicker">{area}</p>
            <span
              className={
                "mt-2 inline-block rounded-md px-2 py-1 text-sm font-semibold " +
                (state === "Available"
                  ? "bg-emerald-100 text-emerald-950"
                  : state === "Unavailable"
                    ? "bg-rose-100 text-rose-950"
                    : "bg-amber-100 text-amber-950")
              }
            >
              {state}
            </span>
          </div>
          <div>
            <h3 className="text-xl font-semibold tracking-tight">{q}</h3>
            <p className="mt-2 mb-3 max-w-3xl leading-relaxed">{a}</p>
            <Link
              className="font-medium underline underline-offset-4"
              href={path}
            >
              Review source<span className="sr-only"> for {q}</span> →
            </Link>
          </div>
        </article>
      ))}
    </section>
  );
}
