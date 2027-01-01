import { notFound } from "next/navigation";
import Link from "next/link";
import Markdown from "react-markdown";
import gfm from "remark-gfm";
import slugify from "rehype-slug";
import docs from "@/docs.json";
import { Frame, repo } from "../../frame";
import { sqlPath } from "@/lib/sql-link";
import ColumnPicker from "../column-picker";
import Navigation from "../navigation";
import "../guides.css";
import { Snippet } from "../../interactions";

const sections = [
  ["Get started", ["", "quickstart", "playground"]],
  ["Development", ["dashboard", "postgres", "sqlite", "branching", "agents"]],
  ["Cloud & teams", ["platform", "cloud-sdks", "team-sql"]],
] as const;
const groups = [
  ...sections,
  [
    "Reference",
    docs
      .map((d) => d.slug)
      .filter(
        (slug) => !sections.some(([, keys]) => keys.some((k) => k === slug)),
      ),
  ] as const,
].map(([name, keys]) => ({
  name,
  pages: keys.map((key) => {
    const { title, slug, path, headings } = docs.find((d) => d.slug === key)!;
    return { title, slug, path, headings };
  }),
}));
const pages = groups.flatMap((g) => g.pages);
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
  const index = pages.findIndex((p) => p.slug === doc.slug);
  return (
    <Frame>
      <div className="guides" id="guide-top">
        <Navigation key={doc.slug} groups={groups} slug={doc.slug} />
        <article className="prose">
          <div className="guide-crumb">
            <Link href="/docs/">Docs</Link> /{" "}
            {groups.find((g) => g.pages.some((p) => p.slug === doc.slug))?.name}
          </div>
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
                const snippet = doc.snippets.find(
                  (s) => s.offset === node?.position?.start.offset,
                );
                const festival = doc.slug === "playground" && snippet?.festival;
                return (
                  <>
                    <Snippet
                      text={text}
                      language={snippet?.lang}
                      highlighted={snippet?.html}
                      demo={festival ? sqlPath(text) : undefined}
                    />
                    {(doc.slug === "postgres" || doc.slug === "sqlite") &&
                      text.includes("--list-columns") && (
                        <ColumnPicker key={doc.slug} />
                      )}
                  </>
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
            {[pages[index - 1], pages[index + 1]].map((d, i) =>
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
