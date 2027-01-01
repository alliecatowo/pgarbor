import "./catalog.mjs";
import { unified } from "unified";
import parse from "remark-parse";
import gfm from "remark-gfm";
import rehype from "remark-rehype";
import slugify from "rehype-slug";
import { toString } from "hast-util-to-string";
import highlight from "highlight.js";
import { randomUUID } from "node:crypto";
import {
  copyFileSync,
  mkdirSync,
  renameSync,
  rmSync,
  readdirSync,
  readFileSync,
  writeFileSync,
} from "node:fs";
// A dev server can still be streaming the previous file during a build.
// Stage beside the destination so each rename stays on one filesystem.
function publish(destination, write) {
  const next = destination + "." + randomUUID() + ".tmp";
  try {
    write(next);
    renameSync(next, destination);
  } finally {
    rmSync(next, { force: true });
  }
}
function publishCopy(source, destination) {
  publish(destination, (next) => copyFileSync(source, next));
}

mkdirSync("public/runtime/demo/pkg", { recursive: true });
publishCopy("../dashboard/console.png", "public/console.png");
for (const file of ["engine.js", "festival.js", "benchmark.js"])
  publishCopy("runtime/" + file, "public/runtime/" + file);
for (const f of ["pgarbor_wasm.js", "pgarbor_wasm_bg.wasm"])
  publishCopy("../demo/web/pkg/" + f, "public/runtime/demo/pkg/" + f);

// Use the same Markdown pipeline as the Next guide renderer. Only the
// highlighter's escaped output is passed to the code block as HTML.
const markdown = unified().use(parse).use(gfm).use(rehype).use(slugify);
highlight.registerLanguage("pgshell", (hljs) => {
  const shell = hljs.getLanguage("bash").rawDefinition();
  shell.keywords.built_in.push(
    "pgarbor",
    "mise",
    "cargo",
    "pnpm",
    "uv",
    "gh",
    "docker",
    "npm",
    "npx",
  );
  shell.contains.unshift({
    scope: "attr",
    match: /(?<!\S)--?[A-Za-z][A-Za-z0-9_-]*/,
  });
  return shell;
});
highlight.registerLanguage("csv", () => ({
  contains: [
    { scope: "string", match: /"(?:[^"]|"")*"/ },
    { scope: "number", match: /(?:^|(?<=,))-?\d+(?:\.\d+)?(?=,|$)/ },
    { scope: "punctuation", match: /,/ },
  ],
}));
function annotate(body) {
  const headings = [],
    snippets = [];
  function visit(node) {
    if (node.type === "element" && /^h[2-6]$/.test(node.tagName))
      headings.push({
        id: node.properties.id,
        title: toString(node),
        level: Number(node.tagName[1]),
      });
    if (node.tagName === "pre") {
      const code = node.children[0];
      const lang =
        code.properties?.className
          ?.find((c) => c.startsWith("language-"))
          ?.slice(9) || "text";
      const language = ["sh", "bash"].includes(lang) ? "pgshell" : lang;
      if (!highlight.getLanguage(language))
        throw Error("Unrecognized documentation language " + lang);
      snippets.push({
        offset: node.position.start.offset,
        festival: lang === "sql" && code.data?.meta === "festival",
        lang,
        html: highlight.highlight(toString(code).trimEnd(), { language }).value,
      });
    }
    node.children?.forEach(visit);
  }
  visit(markdown.runSync(markdown.parse(body)));
  return { headings, snippets };
}
const docs = readdirSync("../site/content/docs")
  .filter((f) => f.endsWith(".md"))
  .map((f) => {
    const raw = readFileSync("../site/content/docs/" + f, "utf8");
    const [, meta, body] = raw.match(/^\+\+\+\n([\s\S]*?)\n\+\+\+\n([\s\S]*)$/);
    const title = meta.match(/^title = "(.+)"$/m)[1];
    const order = Number(meta.match(/^weight = (\d+)/m)?.[1] || 0);
    const slug = f === "_index.md" ? "" : f.slice(0, -3);
    return {
      title,
      order,
      slug,
      path: slug ? "/docs/" + slug + "/" : "/docs/",
      body: body.trim(),
      ...annotate(body.trim()),
    };
  })
  .sort((a, b) => a.order - b.order);
publish("docs.json", (next) => writeFileSync(next, JSON.stringify(docs)));

// Ship the exact workflow templates reviewed alongside this console build.
const workflows = {};
for (const key of [
  "health",
  "backup",
  "preview-event",
  "preview",
  "check",
  "import",
  "cloud",
]) {
  const file =
    key === "health"
      ? "runtime/pgarbor-health.yml"
      : "../.github/workflows/pgarbor-" + key + ".yml";
  const source = readFileSync(file, "utf8");
  if (
    !source.startsWith("# SPDX-License-Identifier:") ||
    !source.endsWith("\n")
  )
    throw Error(file);
  workflows[key] = source;
}
publish("public/runtime/workflows.json", (next) =>
  writeFileSync(next, JSON.stringify(workflows)),
);
