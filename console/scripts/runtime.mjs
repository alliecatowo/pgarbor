import "./catalog.mjs";
import { copyFileSync, mkdirSync } from "node:fs";
mkdirSync("public/runtime/demo/pkg", { recursive: true });
for (const file of ["engine.js", "festival.js"])
  copyFileSync("../site/static/" + file, "public/runtime/" + file);
for (const f of ["pgarbor_wasm.js", "pgarbor_wasm_bg.wasm"])
  copyFileSync("../demo/web/pkg/" + f, "public/runtime/demo/pkg/" + f);
