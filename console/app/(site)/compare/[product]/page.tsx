// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import Link from "next/link";
import { notFound } from "next/navigation";
import { Frame } from "../../frame";
import { comparisons } from "../comparisons";
import { Experiment } from "./experiment";

type Props = { params: Promise<{ product: string }> };
export function generateStaticParams() {
  return comparisons.map(({ slug }) => ({ product: slug }));
}
async function lookup({ params }: Props) {
  const { product } = await params;
  return comparisons.find((c) => c.slug === product) ?? notFound();
}
export async function generateMetadata(props: Props) {
  const c = await lookup(props);
  return {
    title: "PGArbor vs " + c.name + " · " + c.label,
    description: c.intro,
    alternates: { canonical: "/compare/" + c.slug + "/" },
  };
}
export default async function Comparison(props: Props) {
  const c = await lookup(props);
  return (
    <Frame>
      <div className="bound product-page">
        <Link className="kicker" href="/compare/">
          ← Compare databases
        </Link>
        <h1>
          PGArbor <em>vs {c.name}</em>
        </h1>
        <h2 className="mb-3 text-2xl font-semibold tracking-tight">
          {c.heading}
        </h2>
        <p className="lede">{c.intro}</p>
        <div className="my-10 grid gap-5 md:grid-cols-2">
          <section className="rounded-2xl border border-emerald-900/15 p-6">
            <p className="kicker">{c.label}</p>
            <h2 className="my-3 text-2xl font-semibold">{c.name}</h2>
            <p className="leading-relaxed">{c.other}</p>
            <div className="mt-5 flex flex-wrap gap-4 text-sm font-semibold text-emerald-800">
              <a href={c.source}>{c.sourceTitle} ↗</a>
              {c.guide && <a href={c.guide}>{c.guideTitle} ↗</a>}
            </div>
          </section>
          <section className="rounded-2xl bg-emerald-50 p-6">
            <p className="kicker">Local development</p>
            <h2 className="my-3 text-2xl font-semibold">PGArbor</h2>
            <p className="leading-relaxed">{c.local}</p>
            <Link
              className="mt-5 inline-block text-sm font-semibold text-emerald-800"
              href="/compatibility/"
            >
              Check SQL compatibility →
            </Link>
          </section>
        </div>
        <Experiment />
        <section className="chapter-copy">
          <h2>Repeat it on {c.name}</h2>
          <div>
            <p>{c.test}</p>
            <p>
              Use the two SQL downloads above in an empty test database. The
              browser runs PGArbor only. The comparison checks results and
              isolation, not speed.
            </p>
            <Link href="/demo?template=subscriptions" prefetch={false}>
              Edit the full query in the playground →
            </Link>
          </div>
        </section>
        <section className="chapter-copy">
          <h2>Before you deploy</h2>
          <div>
            <p>
              PGArbor Cloud is a development preview for synthetic data. It runs
              short HTTPS batches on files up to 1 MiB. Keep production traffic
              on your current service.
            </p>
            <Link href="/limits/">Review Cloud limits →</Link>
          </div>
        </section>
        <nav aria-label="Other comparisons" className="actions">
          {comparisons
            .filter((item) => c.slug !== item.slug)
            .map((item) => (
              <Link key={item.slug} href={"/compare/" + item.slug + "/"}>
                PGArbor vs {item.name} →
              </Link>
            ))}
        </nav>
      </div>
    </Frame>
  );
}
