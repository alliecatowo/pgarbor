import "./catalog.mjs";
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
for (const file of ["engine.js", "festival.js"])
  publishCopy("runtime/" + file, "public/runtime/" + file);
for (const f of ["pgarbor_wasm.js", "pgarbor_wasm_bg.wasm"])
  publishCopy("../demo/web/pkg/" + f, "public/runtime/demo/pkg/" + f);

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
publish("docs.json", (next) => writeFileSync(next, JSON.stringify(docs)));
