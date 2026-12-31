// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import Link from "next/link";
import { Frame, repo } from "../frame";
export const metadata = {
  title: "Product roadmap",
  description:
    "Explore shipped PGArbor features, track engineering work and see the remaining steps toward managed hosting.",
  alternates: { canonical: "/roadmap/" },
};

const tracks = [
  [
    "Available today",
    "Try it now",
    [
      [
        "From browser to cloud",
        "Save a playground database to a new project or open it as a separate private preview alongside an existing project.",
        "/docs/playground/#save-a-cloud-copy",
        "Save your work",
      ],
      [
        "Project access review",
        "Inspect people, app grants and automation together. Export a record of who has access before you hand off a project.",
        "/docs/platform/#review-project-access",
        "Review permissions",
      ],
      [
        "Cloud SQL clients",
        "Check a grant and read a specific revision with the Python, JavaScript, Go and Rust alpha SDKs.",
        "/docs/cloud-sdks/",
        "Pick an SDK",
      ],
    ],
  ],
  [
    "Open engineering work",
    "Follow progress",
    [
      [
        "PostgreSQL compatibility",
        "Close gaps that show up when real applications use drivers, frameworks and server tools. Run the same workloads against both engines.",
        189,
        "Driver and framework checks",
      ],
      [
        "Predictable memory use",
        "Let large sorts, aggregates and window queries spill to disk when they exceed their memory budget.",
        238,
        "Memory limits",
      ],
      [
        "Recovery at a chosen time",
        "Extend the choice of starting points beyond named snapshots so a developer can branch from just before a bad write.",
        191,
        "Point-in-time branches",
      ],
    ],
  ],
  [
    "Under consideration",
    "Longer term",
    [
      [
        "Managed production hosting",
        "Before offering paid production plans, we need to demonstrate recovery under failure, enforce tenant limits and publish service commitments. Current prices are proposals.",
        "/pricing/",
        "Explore proposed plans",
      ],
      [
        "PGArbor in ChatGPT",
        "Explore a workspace where you can inspect a schema, review query results and compare branches inside a conversation.",
        240,
        "ChatGPT app proposal",
      ],
    ],
  ],
] as const;

export default function Roadmap() {
  return (
    <Frame>
      <div className="bound product-page">
        <p className="kicker">Product roadmap</p>
        <h1>
          Where PGArbor <em>is going.</em>
        </h1>
        <p className="lede">
          Today you can branch a local database and share a cloud preview.
          Follow the work on compatibility, resource limits and recovery. Open
          issues describe goals. Scope and timing can change.
        </p>
        <div className="actions">
          <Link href="/changelog/" className="cta">
            Read the changelog
          </Link>
          <Link href="/support/#feedback">Suggest a feature →</Link>
        </div>
        {tracks.map(([title, tag, items]) => (
          <section key={title} className="chapter-copy">
            <div>
              <p className="kicker">{tag}</p>
              <h2>{title}</h2>
            </div>
            <div className="grid gap-8">
              {items.map(([name, body, dest, label]) => (
                <div key={name}>
                  <h3 className="text-xl font-semibold">{name}</h3>
                  <p>{body}</p>
                  {typeof dest === "number" ? (
                    <a href={repo + "/issues/" + dest}>
                      {label} · #{dest} ↗
                    </a>
                  ) : (
                    <Link href={dest}>{label} →</Link>
                  )}
                </div>
              ))}
            </div>
          </section>
        ))}
      </div>
    </Frame>
  );
}
