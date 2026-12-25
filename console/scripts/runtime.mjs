import "./catalog.mjs";
import {
  copyFileSync,
  mkdirSync,
  readdirSync,
  readFileSync,
  writeFileSync,
} from "node:fs";
mkdirSync("public/runtime/demo/pkg", { recursive: true });
copyFileSync("../dashboard/console.png", "public/console.png");
for (const file of ["engine.js", "festival.js"])
  copyFileSync("runtime/" + file, "public/runtime/" + file);
for (const f of ["pgarbor_wasm.js", "pgarbor_wasm_bg.wasm"])
  copyFileSync("../demo/web/pkg/" + f, "public/runtime/demo/pkg/" + f);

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
    };
  })
  .sort((a, b) => a.order - b.order);
writeFileSync("docs.json", JSON.stringify(docs));
