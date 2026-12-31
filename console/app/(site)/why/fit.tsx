// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
"use client";
import Link from "next/link";
import { useState } from "react";

const needs = [
  "Stay offline",
  "Share a PR preview",
  "Match PostgreSQL exactly",
  "Serve production traffic",
] as const;
type Need = (typeof needs)[number];

function recommendation(selected: Need[]) {
  const has = (need: Need) => selected.includes(need);
  if (has("Serve production traffic"))
    return [
      "Keep production on your existing database",
      "PGArbor Cloud is a development preview. Use synthetic rows to test a migration here, then verify it on your production engine before rollout.",
      "/trust/",
      "Review the limits",
    ];
  if (has("Match PostgreSQL exactly"))
    return [
      "Test against PostgreSQL",
      "Use your target PostgreSQL version for the final check. PGArbor has its own engine and some queries, extensions and server features behave differently.",
      "/compatibility",
      "Search the test results",
    ];
  if (has("Stay offline") && has("Share a PR preview"))
    return [
      "Keep the data local",
      "Hosted PR previews require a network connection and a cloud copy. Run both branches locally and share a reviewed SQL patch when you reconnect.",
      "/docs/branching/",
      "Compare branches locally",
    ];
  if (has("Share a PR preview"))
    return [
      "Start with a private preview",
      "Use a small synthetic project. Run the migration in its own copy, check the changed rows with a teammate and remove the preview when the PR closes.",
      "/previews/",
      "Explore database previews",
    ];
  if (has("Stay offline"))
    return [
      "Use the local CLI",
      "Install once and run SQL against a file on your machine. You can create branches and reopen them without a cloud account.",
      "/install/",
      "Choose a local build",
    ];
  return [
    "Try the browser playground",
    "Start with sample data. Run a query, fork a branch and download your database before leaving the tab.",
    "/demo/",
    "Open the playground",
  ];
}

export function Fit() {
  const [selected, setSelected] = useState<Need[]>([]);
  const [title, body, href, label] = recommendation(selected);
  return (
    <section className="price-model choice-panel">
      <h2>What do you need?</h2>
      <div role="group" aria-label="Select all requirements that apply">
        {needs.map((need) => (
          <button
            type="button"
            key={need}
            aria-pressed={selected.includes(need)}
            onClick={() =>
              setSelected((prev) =>
                prev.includes(need)
                  ? prev.filter((n) => n !== need)
                  : [...prev, need],
              )
            }
          >
            {need}
          </button>
        ))}
      </div>
      <div aria-live="polite" aria-atomic="true">
        <strong>{title}</strong>
        <p className="mt-2">{body}</p>
        <Link href={href} prefetch={false}>
          {label} →
        </Link>
      </div>
    </section>
  );
}
