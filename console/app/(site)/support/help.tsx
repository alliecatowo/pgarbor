// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";
import { useState } from "react";
import Link from "next/link";
import { Search } from "lucide-react";

const topics = [
  "All",
  "Account",
  "Cloud SQL",
  "Recovery",
  "Local development",
  "Teams",
] as const;
type Topic = (typeof topics)[number];
const platform = "/docs/platform/#";
const guides: [Exclude<Topic, "All">, string, string, string][] = [
  [
    "Account",
    "I lost my password. How can I sign in?",
    "Use the recovery code you saved in Account security. If another sign-in method still works, review the recovery steps before signing out.",
    platform + "recover-a-forgotten-password",
  ],
  [
    "Account",
    "Sign-up stalled. Should I start over?",
    "Select Check my session first. If the account exists but the session is missing, enable cookies and sign in with the same username.",
    platform + "if-registration-stalls",
  ],
  [
    "Cloud SQL",
    "401 · Why did my app stop connecting?",
    "Check the grant ID, expiration and pause state in Integrations. Review project-wide access before resuming a single connection. Revoke any credential that may have leaked.",
    platform + "pause-one-sql-connection",
  ],
  [
    "Cloud SQL",
    "403 · Why can’t my app use this branch?",
    "Check the exact branch spelling and case. For saves, check write access and branch protection before changing permissions.",
    platform + "connect-an-app",
  ],
  [
    "Cloud SQL",
    "409 · Which revision should I save?",
    "Reload the project and compare your changes with the latest revision. Review the new data before retrying a write.",
    platform + "run-sql-in-the-cloud",
  ],
  [
    "Cloud SQL",
    "429 · Did one app use up my quota?",
    "Compare the connection’s daily limit with shared account usage. Stop automatic retries while you check which requests consumed the allowance.",
    platform + "find-a-noisy-app",
  ],
  [
    "Recovery",
    "A save timed out. Did it work?",
    "Check Activity and query the saved revision before repeating the write. Unconfirmed requests need verification.",
    platform + "check-cloud-sql-activity",
  ],
  [
    "Recovery",
    "Can I recover deleted rows?",
    "Copy an older save to a preview and inspect the missing data before inserting selected rows.",
    platform + "recover-a-cloud-save",
  ],
  [
    "Recovery",
    "How do I verify a downloaded backup?",
    "Restore the file separately and check the branches and rows you need. Keep the original database until you verify the copy.",
    platform + "restore-from-a-downloaded-backup",
  ],
  [
    "Local development",
    "Why is my file in use?",
    "Stop the server or other process holding the file before opening it from the CLI or dashboard.",
    "/docs/quickstart/#open-a-shell-or-serve-it",
  ],
  [
    "Local development",
    "Why does this SQL behave differently?",
    "Look up the relevant PostgreSQL 18.7 test family and check which cases are supported.",
    "/compatibility",
  ],
  [
    "Local development",
    "How do I bring a local database into Cloud?",
    "Check the file size and contents before uploading. A save includes every branch in the database.",
    platform + "import-a-local-database",
  ],
  [
    "Teams",
    "How do I check who has access?",
    "Review team memberships and active grants together. Check expiration times before removing access.",
    platform + "review-project-access",
  ],
  [
    "Teams",
    "Why does my team require SSO?",
    "Check the organization’s sign-in policy. Use the configured identity provider and confirm your team membership with the owner.",
    platform + "require-sso-for-teams",
  ],
  [
    "Account",
    "Where can I check licensing?",
    "Read the source-available license and the notes on historical releases before adopting PGArbor.",
    "/blob/main/LICENSING.md",
  ],
];
export function Help({ repo }: { repo: string }) {
  const [topic, choose] = useState<Topic>("All");
  const [query, search] = useState("");
  const terms = query.trim().toLowerCase().split(/\s+/);
  const results = guides.filter(
    ([group, q, a]) =>
      (topic === "All" || topic === group) &&
      terms.every((term) =>
        [group, q, a].join(" ").toLowerCase().includes(term),
      ),
  );
  return (
    <section className="chapter-copy" aria-label="Help center">
      <div>
        <h2>Common questions</h2>
        <label className="flex items-center gap-2 rounded-xl border border-emerald-900/20 px-4 py-3 focus-within:ring-2 focus-within:ring-emerald-700">
          <Search aria-hidden size={18} />
          <input
            className="w-full min-w-0 outline-none"
            aria-label="Search help"
            type="search"
            autoComplete="off"
            placeholder="Try 429, backup or SSO"
            value={query}
            onChange={(e) => search(e.target.value)}
          />
        </label>
        <div
          className="directory-controls"
          role="group"
          aria-label="Help topics"
        >
          {topics.map((t) => (
            <button
              key={t}
              aria-pressed={topic === t}
              onClick={() => choose(t)}
            >
              {t}
            </button>
          ))}
        </div>
      </div>
      <div>
        <div className="mb-6 flex items-center justify-between gap-3 text-sm">
          <span role="status">
            {results.length} {results.length === 1 ? "guide" : "guides"}
          </span>
          {(topic !== "All" || query) && (
            <button
              className="underline"
              onClick={() => {
                choose("All");
                search("");
              }}
            >
              Clear filters
            </button>
          )}
        </div>
        {results.map(([, q, a, path]) => (
          <details key={q}>
            <summary>{q}</summary>
            <p>{a}</p>
            <Link href={path.startsWith("/blob/") ? repo + path : path}>
              Read the guide →
            </Link>
          </details>
        ))}
        {!results.length && (
          <p>
            Try a shorter search or clear the topic filter. You can also{" "}
            <Link href="/docs/">browse the documentation</Link> or{" "}
            <a href={repo + "/issues"}>search reported issues</a>.
          </p>
        )}
      </div>
    </section>
  );
}
