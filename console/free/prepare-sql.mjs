// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { mkdirSync, readFileSync, writeFileSync, copyFileSync } from "node:fs";
const pkg = new URL("../../demo/web/pkg/", import.meta.url);
const out = new URL("./.wrangler/engine/", import.meta.url);
mkdirSync(out, { recursive: true });
// wasm-bindgen caches its instance in module scope. Give every request a
// separate closure including the cached views, handles and externref table.
const source = readFileSync(new URL("pgarbor_wasm.js", pkg), "utf8");
if (
  !source.includes("function initSync(module)") ||
  !source.includes("wasm.__wbindgen_start()")
)
  throw Error("Review generated engine bindings");
const glue = source
  .slice(0, source.indexOf("async function __wbg_init"))
  .replaceAll("export function ", "function ");
writeFileSync(
  new URL("instance.mjs", out),
  `export function instance(module){
  const console={error(){},warn(){}};
  ${glue}
  initSync({module});
  return {open_image,branch_directory,branch_undo,fork_branch,create_snapshot,fork_snapshot,switch_branch,exec,exec_params,transaction_status,save_image};
}`,
);
copyFileSync(new URL("pgarbor_wasm_bg.wasm", pkg), new URL("engine.wasm", out));
