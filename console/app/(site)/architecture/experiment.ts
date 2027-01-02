// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { session } from "@/lib/browser-session";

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
