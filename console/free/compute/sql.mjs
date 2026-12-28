// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { WorkerEntrypoint } from "cloudflare:workers";
import module from "../.wrangler/engine/engine.wasm";
import { run } from "./run.mjs";

// Private service binding only. No credentials, database binding or HTTP route.
export default class Compute extends WorkerEntrypoint {
  fetch() {
    return new Response(null, { status: 404 });
  }
  migrate(bytes, branch, files) {
    return run(module, bytes, branch, "", true, undefined, files);
  }
  query(bytes, branch, sql, save, change) {
    return run(module, bytes, branch, sql, save, change);
  }
}
