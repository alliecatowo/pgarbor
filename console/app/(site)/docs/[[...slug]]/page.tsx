import { notFound } from "next/navigation";
import Link from "next/link";
import Markdown from "react-markdown";
import gfm from "remark-gfm";
import slugify from "rehype-slug";
import docs from "@/docs.json";
import { Frame, repo } from "../../frame";
import { sqlPath } from "@/lib/sql-link";
import { Snippet } from "../../interactions";

type Props = { params: Promise<{ slug?: string[] }> };
async function guide({ params }: Props) {
  const slug = (await params).slug?.join("/") ?? "";
  return docs.find((d) => d.slug === slug) ?? notFound();
}
export async function generateMetadata(props: Props) {
  const doc = await guide(props);
  return { title: doc.title, alternates: { canonical: doc.path } };
}
export default async function Guide(props: Props) {
  const doc = await guide(props);
  const index = docs.indexOf(doc);
  return (
    <Frame>
      <div className="bound guides">
        <div className="toc">
          <p className="kicker">Documentation</p>
          <div>
            {docs.map((d) => (
              <Link
                key={d.path}
                href={d.path}
                aria-current={d === doc ? "page" : undefined}
              >
                {d.title}
              </Link>
            ))}
          </div>
        </div>
        <article className="prose">
          <p className="kicker">PGArbor / Guides</p>
          <h1>{doc.title}</h1>
          <Markdown
            remarkPlugins={[gfm]}
            rehypePlugins={[slugify]}
            components={{
              pre({ node }) {
                const code = node?.children[0];
                const child =
                  code?.type === "element" ? code.children[0] : code;
                const text =
                  child?.type === "text" ? child.value.trimEnd() : "";
                const festival =
                  doc.slug === "playground" &&
                  code?.type === "element" &&
                  Array.isArray(code.properties.className) &&
                  code.properties.className.includes("language-sql");
                return (
                  <Snippet
                    text={text}
                    demo={festival ? sqlPath(text) : undefined}
                  />
                );
              },
              table({ children }) {
                return (
                  <div className="table-scroll">
                    <table>{children}</table>
                  </div>
                );
              },
            }}
          >
            {doc.body}
          </Markdown>
          <div className="turn">
            {[docs[index - 1], docs[index + 1]].map((d, i) =>
              d ? (
                <Link key={d.path} href={d.path}>
                  {i ? "Next · " : "← "}
                  {d.title}
                  {i ? " →" : ""}
                </Link>
              ) : (
                <span key={i} />
              ),
            )}
          </div>
          <a
            className="edit"
            href={
              repo +
              "/edit/main/site/content/docs/" +
              (doc.slug || "_index") +
              ".md"
            }
          >
            Edit on GitHub ↗
          </a>
        </article>
      </div>
    </Frame>
  );
}
