import "./site.css";
import Link from "next/link";
import Image from "next/image";
import { ArrowUpRight } from "lucide-react";
import { SearchDocs } from "./interactions";
export const repo = "https://github.com/alliecatowo/pgarbor";
export function Frame({ children }: { children: React.ReactNode }) {
  return (
    <div className="product">
      <header>
        <div className="bound mast">
          <Link className="site-brand" href="/">
            <Image src="/icon.svg" width={31} height={31} alt="" />
            PGArbor
          </Link>
          <div className="links">
            <Link href="/install/">Install</Link>
            <Link href="/docs/">Docs</Link>
            <Link prefetch={false} href="/demo/">
              Playground
            </Link>
            <Link href="/pricing/">Pricing</Link>
            <a href={repo}>
              GitHub <ArrowUpRight size={14} />
            </a>
          </div>
          <SearchDocs />
          <a className="cta" href="/console">
            Console <ArrowUpRight size={16} />
          </a>
        </div>
      </header>
      <main>{children}</main>
      <footer className="bound">
        <b>PGArbor</b>
        <Link href="/compatibility">Compatibility</Link>
        <a href={repo + "/blob/main/LICENSING.md"}>License</a>
        <a href={repo + "/issues"}>Issues</a>
        <a href={repo + "/releases"}>Releases ↗</a>
      </footer>
    </div>
  );
}
