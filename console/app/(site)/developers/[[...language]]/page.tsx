// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import Link from "next/link";
import { notFound } from "next/navigation";
import docs from "@/docs.json";
import { Frame, repo } from "../../frame";
import { Snippet } from "../../interactions";
import Directory from "../../directory";
import "./hub.css";

const paths = [
  {
    slug: "",
    name: "Node.js",
    lang: "js",
    file: "query.mjs",
    setup:
      "Start in a Node.js 20+ project. The package includes TypeScript declarations.",
    run: "node query.mjs",
  },
  {
    slug: "python",
    name: "Python",
    lang: "python",
    file: "query.py",
    setup: "Activate a Python 3.10+ virtual environment in your project.",
    run: "python query.py",
  },
  {
    slug: "go",
    name: "Go",
    lang: "go",
    file: "main.go",
    setup:
      "Start in a fresh Go 1.22+ module. Go fetches the tagged SDK directly.",
    run: "go run main.go",
  },
  {
    slug: "rust",
    name: "Rust",
    lang: "rust",
    file: "main.rs",
    setup:
      "Start in a fresh Cargo binary project. Save the file in src/. This client uses blocking HTTP.",
    run: "cargo run",
  },
].map((p) => ({
  ...p,
  url: p.slug ? "/developers/" + p.slug + "/" : "/developers/",
}));

type Props = { params: Promise<{ language?: string[] }> };
async function selected({ params }: Props) {
  const slug = (await params).language?.join("/") ?? "";
  return paths.find((p) => p.slug === slug) ?? notFound();
}
export function generateStaticParams() {
  return paths.map((p) => ({ language: p.slug ? [p.slug] : [] }));
}
export async function generateMetadata(props: Props) {
  const path = await selected(props);
  return {
    title: "Developers · " + path.name + " quickstart",
    description:
      "Run a parameterized Cloud SQL query with " +
      path.name +
      " or explore local databases, agents and automation.",
    alternates: { canonical: path.url },
  };
}

// Take both source and highlighted markup from the same fenced block in the SDK guide.
function quickstart(lang: string) {
  const guide = docs.find((d) => d.slug === "cloud-sdks")!;
  const start = guide.body.indexOf("\n## Install from GitHub\n");
  const end = guide.body.indexOf("\n## Vercel identity\n", start);
  const blocks = guide.snippets.filter(
    (s) => s.offset > start && s.offset < end,
  );
  const index = blocks.findIndex((s) => s.lang === lang);
  if (
    start < 0 ||
    index < 2 ||
    blocks[0].lang !== "bash" ||
    blocks[index - 1].lang !== "bash"
  )
    throw Error("Missing Cloud SDK setup for " + lang);
  function extract(block: (typeof blocks)[number]) {
    const match = /^`{3}[^\n]*\n([\s\S]*?)\n`{3}/.exec(
      guide.body.slice(block.offset),
    );
    if (!match) throw Error("Expected fenced SDK example");
    return { text: match[1], language: block.lang, highlighted: block.html };
  }
  return {
    download: extract(blocks[0]),
    install: extract(blocks[index - 1]),
    source: extract(blocks[index]),
  };
}

export default async function Developers(props: Props) {
  const current = await selected(props);
  const { download, install, source } = quickstart(current.lang);
  return (
    <Frame>
      <div className="bound product-page dev-hub">
        <p className="kicker">Developer hub</p>
        <h1>
          From a query to <em>your app.</em>
        </h1>
        <p className="lede">
          Run SQL in the{" "}
          <Link href="/reference/">interactive API reference</Link> without an
          account, or connect a backend to your first cloud branch. Prefer a
          local file? <a href="#tools">Explore local tools ↓</a>
        </p>
        <section className="chapter-copy" id="quickstart">
          <div>
            <p className="kicker">Cloud SQL · Prerelease</p>
            <h2>Ask main for the answer.</h2>
            <p>
              Pass 41 as a parameter and add one in SQL. An empty database
              works. Look for 42 followed by the current project revision.
            </p>
            <nav aria-label="SDK language">
              {paths.map((p) => (
                <Link
                  key={p.name}
                  href={p.url + "#quickstart"}
                  aria-current={p === current ? "page" : undefined}
                >
                  {p.name}
                </Link>
              ))}
            </nav>
            <p>{current.setup}</p>
            <p>
              <Link href="/docs/cloud-sdks/">SDK guide</Link> ·{" "}
              <a href={repo + "/blob/main/LICENSING.md"}>License ↗</a>
            </p>
          </div>
          <div>
            <h3>1. Install the {current.name} SDK</h3>
            {current.lang !== "go" && (
              <>
                <p>
                  Download and verify the release with GitHub CLI and shasum.
                  Stop if any check fails.
                </p>
                <Snippet {...download} />
              </>
            )}
            <Snippet {...install} />
            <h3>2. Connect a disposable project</h3>
            <p>
              In <Link href="/console">Projects</Link>, choose{" "}
              <strong>Connect an app</strong>. Limit access to <code>main</code>{" "}
              and leave saves off. Set <code>PGARBOR_SQL_TOKEN</code> in the{" "}
              <Link href="/docs/cloud-sdks/#get-a-token">
                server environment
              </Link>
              . Keep it out of browser code and source files.
            </p>
            <h3>3. Run your query</h3>
            <Snippet {...source} />
            <a
              download={current.file}
              href={
                "data:text/plain;charset=utf-8," +
                encodeURIComponent(source.text + "\n")
              }
            >
              Download {current.file} ↓
            </a>
            <Snippet text={current.run} language="bash" />
            <p>
              Ready for your schema?{" "}
              <Link href="/docs/cloud-sdks/#generate-code-from-cloud-sql">
                Generate code from a saved branch
              </Link>{" "}
              with checks for the expected connection and revision.
            </p>
          </div>
        </section>
        <section id="tools">
          <p className="kicker">Developer tools</p>
          <Directory
            label="Filter developer tools"
            items={[
              [
                "Local",
                "Database",
                "Import from PostgreSQL",
                "Inspect a read-only snapshot and verify selected tables in a local file.",
                "/docs/postgres/",
              ],
              [
                "Local",
                "Database",
                "Import from SQLite",
                "Copy selected tables into a new file and verify every row locally.",
                "/docs/sqlite/",
              ],
              [
                "Local",
                "ChartLine",
                "Browser benchmarks",
                "Compare three queries across two table sizes and export the timings.",
                "/benchmarks/",
              ],
              [
                "Local",
                "Terminal",
                "CLI & dashboard",
                "Install the CLI, open a file and inspect branches in a local dashboard.",
                "/install/",
              ],
              [
                "Local",
                "Boxes",
                "Embedded databases",
                "Link the engine into a native app or run it in WebAssembly.",
                "/docs/embedding/",
              ],
              [
                "Local",
                "GitBranch",
                "PostgreSQL clients",
                "Connect psql to a single branch through the local wire server.",
                "/docs/branching/#point-a-client-at-a-branch",
              ],
              [
                "Agents",
                "Code",
                "Codex & Claude Code",
                "Set up MCP and CLI skills to inspect data and compare branches.",
                "/docs/agents/",
              ],
              [
                "Agents",
                "Database",
                "Migration checker",
                "Review the rows a proposed SQL change would affect on a disposable copy.",
                "/migration-check/",
              ],
              [
                "Delivery",
                "Workflow",
                "Preview databases",
                "Give each pull request its own copy and clean it up after review.",
                "/previews/",
              ],
              [
                "Delivery",
                "Cloud",
                "Vercel identity",
                "Use a deployment identity instead of a stored SQL token.",
                "/docs/cloud-sdks/#vercel-identity",
              ],
              [
                "Delivery",
                "Activity",
                "Project metrics",
                "Connect Prometheus, Grafana or an OpenTelemetry collector.",
                "/docs/platform/#connect-monitoring",
              ],
              [
                "Delivery",
                "ShieldCheck",
                "Backup checks",
                "Verify a GitHub archive and query recovered branches on your machine.",
                "/docs/platform/#check-the-latest-github-backup",
              ],
            ]}
          />
        </section>
      </div>
    </Frame>
  );
}
