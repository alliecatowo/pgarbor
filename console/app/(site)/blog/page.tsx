// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import Link from "next/link";
import { ArrowUpRight, Rss } from "lucide-react";
import { Frame } from "../frame";
import { posts, dateLabel, feed } from "./posts";
export const metadata = {
  title: "Engineering blog",
  description:
    "Field notes and reproducible database experiments from PGArbor engineering.",
  alternates: { canonical: "/blog/", types: { "application/rss+xml": feed } },
};
export default function Blog() {
  return (
    <Frame>
      <div className="bound product-page">
        <p className="kicker">PGArbor engineering</p>
        <h1>
          Inside <em>PGArbor.</em>
        </h1>
        <p className="lede">
          How we test the promises a database makes. Follow the experiment,
          inspect the results and read the test that keeps us honest.
        </p>
        <div className="actions">
          <a href={feed}>
            <Rss size={17} /> Subscribe via RSS
          </a>
          <Link href="/changelog/">Release notes →</Link>
        </div>
        <div className="mt-12">
          {posts.map((post) => (
            <Link
              className="group grid gap-5 border-t py-9 md:grid-cols-[1fr_3fr_auto]"
              key={post.slug}
              href={"/blog/" + post.slug + "/"}
            >
              <div>
                <p className="kicker">{post.category}</p>
                <time
                  className="mt-2 block text-sm text-emerald-900/75"
                  dateTime={post.date}
                >
                  {dateLabel(post)}
                </time>
              </div>
              <div>
                <h2 className="text-3xl font-semibold tracking-tight group-hover:underline">
                  {post.title}
                </h2>
                <p className="mt-3 max-w-2xl leading-relaxed">{post.summary}</p>
              </div>
              <ArrowUpRight className="hidden md:block" size={28} />
            </Link>
          ))}
        </div>
      </div>
    </Frame>
  );
}
