import "./site.css";
import "./public.css";
import { ProductMenu } from "./product-menu";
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
            <ProductMenu />
            <Link href="/install/">Install</Link>
            <Link href="/docs/">Docs</Link>
            <Link prefetch={false} href="/demo/">
              Playground
            </Link>
            <Link href="/pricing/">Pricing</Link>
            <a className="repo-link" href={repo}>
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
      <footer className="bound site-footer">
        <div>
          <Link className="site-brand" href="/">
            <Image src="/icon.svg" width={28} height={28} alt="" />
            PGArbor
          </Link>
          <p>A branchable SQL database in one file.</p>
        </div>
        <div>
          <b>Product</b>
          <Link href="/why/">Why PGArbor?</Link>
          <Link href="/compare/">Compare databases</Link>
          <Link href="/what-is-pgarbor/">What is PGArbor?</Link>
          <Link href="/architecture/">Architecture</Link>
          <Link href="/features/">Features</Link>
          <Link href="/cloud/">Cloud</Link>
          <Link href="/previews/">Database previews</Link>
          <Link href="/teams/">Teams</Link>
          <Link href="/enterprise/">Enterprise</Link>
          <Link href="/templates/">Starter databases</Link>
          <Link href="/use-cases/">Use cases</Link>
          <Link href="/integrations/">Integrations</Link>
          <Link href="/pricing/">Pricing</Link>
        </div>
        <div>
          <b>Developers</b>
          <Link href="/learn/">SQL academy</Link>
          <Link href="/developers/">Developer hub</Link>
          <Link href="/agents/">AI agents &amp; MCP</Link>
          <Link href="/benchmarks/">Benchmarks</Link>
          <Link href="/docs/">Documentation</Link>
          <Link href="/reference/">API reference</Link>
          <Link href="/docs/cloud-sdks/">Cloud SDKs</Link>
          <Link href="/migrate/">Migration planner</Link>
          <Link href="/migration-check/">Migration checker</Link>
          <Link href="/compatibility">Compatibility</Link>
          <Link href="/contribute/">Contribute</Link>
          <Link href="/changelog/">Changelog</Link>
          <a href={repo + "/releases"}>Releases ↗</a>
        </div>
        <div>
          <b>Resources</b>
          <Link href="/trust/">Trust center</Link>
          <Link href="/procurement/">Vendor review</Link>
          <Link href="/privacy/">Privacy &amp; providers</Link>
          <Link href="/security/">Security policy</Link>
          <Link href="/trust/data/">Data flow</Link>
          <Link href="/trust/deletion/">Export and deletion</Link>
          <Link href="/status/">Service status</Link>
          <Link href="/limits/">Cloud limits</Link>
          <Link href="/support/">Support</Link>
          <a href={repo + "/blob/main/LICENSING.md"}>License</a>
          <a href={repo + "/issues"}>Issues</a>
          <Link href="/faq/">FAQ</Link>
        </div>
        <div>
          <b>Project</b>
          <Link href="/about/">About PGArbor</Link>
          <Link href="/blog/">Engineering blog</Link>
          <Link href="/brand/">Press kit</Link>
          <Link href="/roadmap/">Roadmap</Link>
          <a href={repo}>GitHub ↗</a>
        </div>
      </footer>
    </div>
  );
}
