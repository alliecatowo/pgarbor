// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { startWorker } from "@/lib/browser-engine";

import type { Result } from "@/components/result-view";
type Reply = {
  txn?: string;
  active?: string;
  image?: ArrayBuffer;
  results?: Result[];
  error?: string;
};

// Serialize requests because the engine worker has one active branch per session.
export async function session<T>(
  signal: AbortSignal,
  run: (send: (job: object) => Promise<Reply>) => Promise<T>,
) {
  signal.throwIfAborted();
  const worker = new Worker("/runtime/engine.js", { type: "module" });
  let first = true;
  try {
    return await run(
      (job) =>
        new Promise<Reply>((resolve, reject) => {
          signal.throwIfAborted();
          const fail = () => reject(Error("Engine stopped"));
          signal.addEventListener("abort", fail, { once: true });
          worker.onerror = worker.onmessageerror = fail;
          worker.onmessage = ({ data }: { data: Reply }) => {
            signal.removeEventListener("abort", fail);
            if (data.error) reject(Error(data.error));
            else resolve(data);
          };
          if (first) startWorker(worker, job);
          else worker.postMessage(job);
          first = false;
        }),
    );
  } finally {
    worker.terminate();
  }
}
