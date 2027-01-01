// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import highlight from "highlight.js/lib/core";
import bash from "highlight.js/lib/languages/bash";
import Link from "next/link";
import { Frame, repo } from "../frame";
import { Snippet } from "../interactions";
import { BranchLab } from "./lab";

highlight.registerLanguage("bash", bash);
const commands = `pgarbor exec restock.pga -b main -c "SELECT SUM(units) FROM stock"
pgarbor exec restock.pga -b restock -c "SELECT SUM(units) FROM stock"`;

export const metadata = {
  title: "How PGArbor works",
  description:
    "Fork a database in your browser, measure the file as rows change and verify both branches locally. Explore copy-on-write storage, commits and cloud revisions.",
  alternates: { canonical: "/architecture/" },
};
export default function Architecture() {
  return (
    <Frame>
      <div className="bound product-page">
        <section className="intro-split">
          <div>
            <p className="kicker">Architecture</p>
            <h1>
              One file.
              <br />
              <em>Two futures.</em>
            </h1>
            <p className="lede">
              A PGArbor branch starts with a pointer to the same data as its
              parent. Change a row and the engine writes new pages for that
              branch. The original stays readable.
            </p>
            <p className="lede mt-4">
              Measure a fork in your browser. The Rust engine runs as
              WebAssembly and reopens the result in a fresh worker. No account
              or upload required.
            </p>
          </div>
          <BranchLab />
        </section>
        <section className="chapter-copy">
          <h2>What takes up space?</h2>
          <div>
            <p>
              <strong>Original.</strong> The file holds 100 stock records, a
              primary key index and a directory that maps branch names to the
              roots of their data trees.
            </p>
            <p>
              <strong>After fork.</strong> PGArbor adds a directory entry for{" "}
              <code>restock</code>. Both branches can read the same tree.
              Writing the entry and commit metadata can grow the file even
              before any rows change.
            </p>
            <p>
              <strong>After update.</strong> Copy-on-write replaces affected
              pages and the path back to the root. Unchanged parts of the tree
              can stay shared. Try one product, then all 100. File growth
              depends on which pages changed. The bars measure whole exports,
              including metadata and old pages.
            </p>
            <Link href="/docs/branching/">
              Explore snapshots and branch operations →
            </Link>
          </div>
        </section>
        <section className="chapter-copy">
          <h2>Take both branches home.</h2>
          <div className="min-w-0">
            <p>
              Download the experiment above, then run these commands in the
              folder containing <code>restock.pga</code>. The first total should
              be 1,000. The second includes the extra units you chose.
            </p>
            <Snippet
              language="sh"
              text={commands}
              highlighted={
                highlight.highlight(commands, { language: "bash" }).value
              }
            />
            <p>
              Anyone who receives the file gets both branches. Use synthetic
              data when sharing an example.
            </p>
            <Link href="/install/">Install the CLI →</Link>
          </div>
        </section>
        <section className="chapter-copy">
          <h2>How does a file survive a partial write?</h2>
          <div>
            <p>
              The file has two header slots called superblocks. Each records a
              commit sequence and a directory root. In full sync mode the
              storage engine orders new page writes before publishing the next
              header, then syncs the file before acknowledging the commit.
            </p>
            <p>
              On reopen, the engine checks both slots and chooses the newest
              valid one. If a sync fails, reopen the database and check the
              affected rows before repeating a write. Both slots live on the
              same device, so keep a separate backup.
            </p>
            <a
              href={
                repo +
                "/blob/main/crates/pgarbor-storage/src/container/write.rs"
              }
            >
              Read the commit implementation ↗
            </a>
          </div>
        </section>
        <section className="chapter-copy">
          <h2>Why can a save on another branch conflict?</h2>
          <div>
            <p>
              Cloud SQL sends a copy of the project to a compute worker.{" "}
              <strong>Run</strong> returns results and discards writes.{" "}
              <strong>Run &amp; save</strong> replaces the stored file only if
              the expected project revision and access checks still match.
            </p>
            <p>
              Suppose two tabs open revision 7. Saving <code>restock</code>{" "}
              advances the entire project to revision 8. A second save from
              revision 7 can now fail even on <code>main</code>. Keep your
              draft, reload the latest project and review the change before
              running it again. A separate database preview has its own copy and
              revision.
            </p>
            <p>
              If you lose the response, check Activity and read the affected
              rows first. Retrying an increment could add stock twice.
            </p>
            <Link href="/docs/platform/#check-cloud-sql-activity">
              Investigate a cloud save →
            </Link>
          </div>
        </section>
        <section className="chapter-copy">
          <h2>What does this experiment prove?</h2>
          <div>
            <p>
              It tests branch isolation and a file round trip on this device. It
              cannot measure disk durability, concurrent traffic or PostgreSQL
              compatibility. Use the free cloud preview for development data and
              run production checks on the database you deploy.
            </p>
            <p>
              <Link href="/benchmarks/">
                Measure query latency in this browser →
              </Link>
            </p>
            <Link href="/trust/data/">
              Follow a query through the platform →
            </Link>
          </div>
        </section>
      </div>
    </Frame>
  );
}
