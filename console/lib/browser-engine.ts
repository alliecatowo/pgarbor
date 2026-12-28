// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
// Only compiled code is shared. Each worker instantiates its own memory and
// database. Keep the promise in this document, never in persistent storage.
let pending: Promise<WebAssembly.Module | null> | undefined;

async function compile() {
  const response = await fetch("/runtime/demo/pkg/pgarbor_wasm_bg.wasm", {
    signal: AbortSignal.timeout(20000),
  });
  if (!response.ok) throw Error("Could not load SQL engine");
  return WebAssembly.compileStreaming(response);
}

export function startWorker(
  worker: Worker,
  job: object,
  transfer: Transferable[] = [],
) {
  // Transfer the job immediately so a cancelled load never retains the
  // customer's file in a callback waiting for the network.
  const { port1, port2 } = new MessageChannel();
  worker.postMessage({ ...job, modulePort: port2 }, [...transfer, port2]);
  pending ??= compile().catch(() => {
    pending = undefined;
    return null;
  });
  void pending.then((module) => {
    try {
      port1.postMessage(module);
    } catch {
      // Older browsers can reject a module clone. Let the worker load it.
      port1.postMessage(null);
    } finally {
      port1.close();
    }
  });
}
