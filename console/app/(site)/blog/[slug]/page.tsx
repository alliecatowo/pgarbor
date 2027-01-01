// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import Link from "next/link";
import { notFound } from "next/navigation";
import { Frame } from "../../frame";
import { Experiment } from "../../compare/[product]/experiment";
import { posts, dateLabel, feed } from "../posts";

type Props = { params: Promise<{ slug: string }> };
export function generateStaticParams() {
  return posts.map(({ slug }) => ({ slug }));
}
async function article({ params }: Props) {
  const { slug } = await params;
  return posts.find((p) => p.slug === slug) ?? notFound();
}
export async function generateMetadata(props: Props) {
  const p = await article(props);
  return {
    title: p.title,
    description: p.summary,
    alternates: {
      canonical: "/blog/" + p.slug + "/",
      types: { "application/rss+xml": feed },
    },
    openGraph: {
      type: "article",
      title: p.title,
      description: p.summary,
      publishedTime: p.date,
    },
  };
}
export default async function Article(props: Props) {
  const p = await article(props);
  return (
    <Frame>
      <article className="bound product-page">
        <Link href="/blog/" className="kicker">
          ← Engineering blog
        </Link>
        <h1 className="max-w-5xl">{p.title}</h1>
        <p className="lede">{p.summary}</p>
        <p className="mt-6 text-sm font-medium">
          {p.category} · <time dateTime={p.date}>{dateLabel(p)}</time> · PGArbor
          engineering
        </p>
        <figure className="my-10">
          <div className="grid gap-1 overflow-hidden rounded-2xl bg-emerald-900 sm:grid-cols-3">
            {p.cells.map(([name, value, label]) => (
              <div key={name} className="bg-[#103e2c] p-5 text-white sm:p-8">
                <div className="font-mono text-sm text-emerald-200">{name}</div>
                <div className="my-2 text-4xl font-semibold tracking-tight tabular-nums">
                  {value}
                </div>
                <div className="text-sm text-emerald-50">{label}</div>
              </div>
            ))}
          </div>
          <figcaption className="mt-3 text-sm">{p.caption}</figcaption>
        </figure>
        <div className="grid items-start gap-8 lg:grid-cols-[1fr_3fr]">
          <aside className="grid gap-3 text-sm lg:sticky lg:top-24">
            <span className="kicker">In this article</span>
            {p.sections.map(({ heading }, i) => (
              <a
                className="hover:underline"
                key={heading}
                href={"#step-" + (i + 1)}
              >
                {heading}
              </a>
            ))}
            <a className="mt-2 font-semibold text-emerald-800" href={p.test}>
              Read the test on GitHub ↗
            </a>
          </aside>
          <div className="min-w-0">
            {p.sections.map(({ heading, body, code }, i) => (
              <section
                key={heading}
                className="mb-12 scroll-mt-24"
                id={"step-" + (i + 1)}
              >
                <h2 className="text-3xl font-semibold tracking-tight">
                  {heading}
                </h2>
                {body.map((text) => (
                  <p key={text} className="mt-5 max-w-[68ch] text-lg leading-8">
                    {text}
                  </p>
                ))}
                {code && (
                  <pre className="mt-6 rounded-xl bg-emerald-50 p-5 whitespace-pre-wrap break-words">
                    <code>{code}</code>
                  </pre>
                )}
                {p.slug === "reopen-the-file" && i === 1 && (
                  <Experiment initialPrice={15} />
                )}
              </section>
            ))}
            <div className="actions">
              <Link prefetch={false} href={p.href} className="cta">
                {p.action}
              </Link>
              <Link href="/blog/">More articles →</Link>
            </div>
          </div>
        </div>
      </article>
    </Frame>
  );
}
