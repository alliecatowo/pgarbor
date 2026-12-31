// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import Link from "next/link";
import { Frame, repo } from "../frame";
import Image from "next/image";
export const metadata = {
  title: "Press kit",
  description:
    "Use these descriptions, links and artwork when writing about PGArbor or listing it in a developer directory.",
  alternates: { canonical: "/brand/" },
};
export default function Page() {
  return (
    <Frame>
      <div className="bound product-page">
        <p className="kicker">Press kit</p>
        <h1>
          PGArbor <em>in print.</em>
        </h1>
        <p className="lede">{metadata.description}</p>

        <section className="chapter-copy">
          <h2>Project description</h2>
          <div>
            <p className="kicker">One line</p>
            <p>PGArbor is a branchable SQL database in a single file.</p>
            <p className="kicker">Short introduction</p>
            <p>
              PGArbor lets developers test SQL changes against separate copies
              of the same data. A single .pga file holds the database and its
              branches. Developers can work locally, try queries in a browser or
              use PGArbor Cloud to create private previews for pull requests.
            </p>
            <p>
              Write the name as <strong>PGArbor</strong>, with a capital P, G
              and A. The project is source-available and in pre-release.
            </p>
            <a href={repo + "/blob/main/LICENSING.md"}>
              Read the licensing notes ↗
            </a>
          </div>
        </section>
        <section className="chapter-copy">
          <h2>Artwork</h2>
          <div className="press-assets">
            <a href="/icon.svg" download="pgarbor.svg">
              <Image
                src="/icon.svg"
                alt="PGArbor tree mark"
                width={96}
                height={96}
                unoptimized
              />
              Download logo · SVG ↓
            </a>
            <a href="/arbor.png" download="pgarbor-artwork.png">
              <Image
                src="/arbor.png"
                alt="PGArbor homepage illustration"
                width={240}
                height={160}
                unoptimized
              />
              Download artwork · PNG ↓
            </a>
          </div>
        </section>
        <section className="chapter-copy">
          <h2>Fact check</h2>
          <div>
            <p>
              Check the <Link href="/changelog/">changelog</Link> for shipped
              features and the <Link href="/roadmap/">roadmap</Link> for work in
              progress. PGArbor runs its own engine and tests compatibility
              against PostgreSQL 18.7.
            </p>
            <Link href="/about/">Read the project story →</Link>
          </div>
        </section>
      </div>
    </Frame>
  );
}
