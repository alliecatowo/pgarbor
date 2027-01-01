// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { posts } from "../posts";
export const dynamic = "force-static";
const home = "https://pgarbor.vercel.app/blog/";
const xml = (text: string) =>
  text.replaceAll("&", "&amp;").replaceAll("<", "&lt;").replaceAll(">", "&gt;");
export function GET() {
  const items = posts
    .map((p) => {
      const link = home + p.slug + "/";
      return `<item><title>${xml(p.title)}</title><link>${link}</link><guid>${link}</guid><description>${xml(p.summary)}</description><category>${xml(p.category)}</category><pubDate>${new Date(p.date).toUTCString()}</pubDate></item>`;
    })
    .join("\n");
  return new Response(
    `<?xml version="1.0" encoding="utf-8"?>
<rss version="2.0" xmlns:atom="http://www.w3.org/2005/Atom"><channel>
<title>PGArbor engineering</title><link>${home}</link>
<atom:link href="${home}feed.xml" rel="self" type="application/rss+xml"/>
<description>Database experiments and implementation notes from PGArbor.</description>
${items}
</channel></rss>`,
    { headers: { "Content-Type": "application/rss+xml; charset=utf-8" } },
  );
}
