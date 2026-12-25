import "./catalog.mjs";
import { copyFileSync, mkdirSync } from "node:fs";
mkdirSync("public/runtime/demo/pkg", { recursive: true });
copyFileSync("../site/static/engine.js", "public/runtime/engine.js");
for (const f of ["pgarbor_wasm.js", "pgarbor_wasm_bg.wasm"])
  copyFileSync("../demo/web/pkg/" + f, "public/runtime/demo/pkg/" + f);
