// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import Link from "next/link";
import { notFound } from "next/navigation";
import { Frame, repo } from "../../frame";
import { Snippet } from "../../interactions";
import { monitors } from "../monitors";
import { Inspector } from "../inspector";
type Props = { params: Promise<{ provider: string }> };
export function generateStaticParams() {
  return monitors.map((m) => ({ provider: m.slug }));
}
async function find({ params }: Props) {
  const { provider } = await params;
  return monitors.find((m) => m.slug === provider) ?? notFound();
}
export async function generateMetadata(props: Props) {
  const m = await find(props);
  return {
    title: m.name + " integration",
    description: m.summary,
    alternates: { canonical: "/integrations/" + m.slug + "/" },
  };
}
export default async function Integration(props: Props) {
  const m = await find(props);
  return (
    <Frame>
      <div className="bound product-page">
        <p className="kicker">
          <Link href="/integrations/">Integrations</Link> / {m.name}
        </p>
        <h1>{m.headline}</h1>
        <p className="lede">{m.intro}</p>
        <div className="actions">
          <Link className="cta" href={"/docs/platform/#" + m.anchor}>
            Setup guide →
          </Link>
          <a href={repo + "/blob/main/console/ops/hosted/" + m.asset}>
            View {m.asset} ↗
          </a>
        </div>
        <section className="chapter-copy">
          <h2>Connect {m.name}</h2>
          <div>
            <p>
              Open{" "}
              <Link href="/console">
                Projects → Activity → Connect monitoring
              </Link>{" "}
              on your cloud save. Create a read-only metrics token for each
              collector. Keep secrets outside the checkout.
            </p>
            <p>{m.setup}</p>
            <Snippet language="sh" text={m.command} />
            <p>{m.verify}</p>
          </div>
        </section>
        <Inspector />
        <section className="chapter-copy">
          <h2>Operate the connection</h2>
          <div>
            <details>
              <summary>Missing data or alerts</summary>
              <p>{m.fix}</p>
            </details>
            <details>
              <summary>Rotate credentials</summary>
              <p>
                Monitoring tokens expire after 30 days. Replace the token file,
                restart with the same configuration and verify a new read before
                revoking the old token. A project-wide integration pause blocks
                reads.
              </p>
            </details>
            <details>
              <summary>Disconnect</summary>
              <p>{m.stop}</p>
            </details>
            <Link href="/integrations/">Browse integrations →</Link>
          </div>
        </section>
      </div>
    </Frame>
  );
}
