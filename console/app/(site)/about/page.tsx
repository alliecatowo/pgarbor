// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import Link from "next/link";
import { Frame, repo } from "../frame";

export const metadata = {
  title: "About PGArbor",
  description:
    "When a test fails on one laptop and passes on another, the difference might be in the rows. PGArbor puts the database and its branches in a file you can take with you.",
  alternates: { canonical: "/about/" },
};
export default function Page() {
  return (
    <Frame>
      <div className="bound product-page">
        <p className="kicker">About PGArbor</p>
        <h1>
          A database you can <em>pass around.</em>
        </h1>
        <p className="lede">{metadata.description}</p>

        <div className="actions">
          <Link className="cta" href="/templates/">
            Try a starter database
          </Link>
          <Link href="/brand/">Press kit →</Link>
        </div>
        <section className="chapter-copy">
          <h2>Why we build it</h2>
          <div>
            <p>
              A useful bug report should let someone else run the failing query.
              Rebuilding a server, replaying months of migrations and guessing
              which seed data to load makes that surprisingly hard.
            </p>
            <p>
              With PGArbor you can build a small example with synthetic rows,
              preserve the failure on one branch and put a proposed fix on
              another. Close the file, check its history for private data and
              hand both versions to the person reviewing your change.
            </p>
            <Link href="/docs/branching/">See how branches work →</Link>
          </div>
        </section>
        <section className="chapter-copy">
          <h2>How we measure progress</h2>
          <div>
            <p>
              PGArbor has its own SQL engine. We run the same cases against
              PostgreSQL 18.7 and compare the results. That gives us a way to
              show exactly where the two agree and where more work remains.
            </p>
            <Link href="/compatibility">Explore compatibility results →</Link>
          </div>
        </section>
        <section className="chapter-copy">
          <h2>Who builds PGArbor?</h2>
          <div>
            <p>
              PGArbor is an independent, single-maintainer project. Development
              happens on GitHub, where you can read the source, follow reviews
              and suggest what to build next.
            </p>
            <p>
              <a href={repo + "/pulls"}>Follow pull requests ↗</a>
            </p>
            <Link href="/contribute/">Make your first contribution →</Link>
          </div>
        </section>
      </div>
    </Frame>
  );
}
