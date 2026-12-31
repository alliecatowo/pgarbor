// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { startWorker } from "@/lib/browser-engine";

type Reply = {
  active?: string;
  image?: ArrayBuffer;
  results?: { rows: (string | null)[][] }[];
  error?: string;
};

// Serialize requests because the engine worker has one active branch per session.
async function session<T>(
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
            if (data.error) fail();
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

export async function experiment(count: number, signal: AbortSignal) {
  if (!Number.isInteger(count) || count < 1 || count > 100)
    throw Error("Invalid row count");
  const files = await session(signal, async (send) => {
    async function exportFile() {
      const { image } = await send({ save: true });
      if (!image?.byteLength) throw Error("Missing database");
      return image;
    }
    const values = Array.from(
      { length: 100 },
      (_, i) => "(" + (i + 1) + ", 10, '" + "local fixture ".repeat(48) + "')",
    ).join(",");
    await send({
      start: true,
      blank: true,
      sql:
        "CREATE TABLE stock (id int PRIMARY KEY, units int, note text); INSERT INTO stock VALUES " +
        values,
    });
    const original = (await exportFile()).byteLength;
    const fork = await send({ fork: "restock" });
    if (fork.active !== "restock") throw Error("Wrong branch");
    const branched = (await exportFile()).byteLength;
    await send({
      sql: "UPDATE stock SET units = units + 1 WHERE id <= " + count,
    });
    return { original, branched, image: await exportFile() };
  });
  // Read from a new instance so the display only reports values in the export.
  return session(signal, async (send) => {
    await send({ image: files.image });
    async function total(branch: string) {
      const reply = await send({ branch, sql: "SELECT SUM(units) FROM stock" });
      if (reply.active !== branch) throw Error("Wrong branch");
      return Number(reply.results?.[0]?.rows[0]?.[0]);
    }
    const main = await total("main"),
      restock = await total("restock");
    if (main !== 1000 || restock !== main + count)
      throw Error("Unexpected totals");
    return { ...files, main, restock };
  });
}
