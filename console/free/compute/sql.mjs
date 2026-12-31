// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { WorkerEntrypoint } from "cloudflare:workers";
import module from "../.wrangler/engine/engine.wasm";
import { probe, run } from "./run.mjs";

// Emit just one opaque marker before execution, even if the engine fails.
// Only the gateway supplies the correlation value.
function mark(trace) {
  if (typeof trace === "string" && /^[a-f0-9]{32}$/.test(trace))
    console.log("pgarbor:sql:" + trace);
}

// Private service binding only. No credentials, database binding or HTTP route.
export default class Compute extends WorkerEntrypoint {
  probe() {
    return probe(module);
  }
  fetch() {
    return new Response(null, { status: 404 });
  }
  migrate(bytes, branch, files, trace) {
    mark(trace);
    return run(module, bytes, branch, "", true, undefined, files);
  }
  queryParams(bytes, branch, sql, params, save, trace) {
    mark(trace);
    return run(module, bytes, branch, sql, save, undefined, undefined, params);
  }
  query(bytes, branch, sql, save, change, trace) {
    mark(trace);
    return run(module, bytes, branch, sql, save, change);
  }
}
