// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { createHash } from "node:crypto";

// Both clusters order by UUID. Do not put individual file hashes or team IDs in receipts.
export const inventoryQuery = `
  SELECT id,team,generation,octet_length(image) AS bytes,
         encode(sha256(image),'hex') AS digest
    FROM public.pga_projects WHERE status='ready' ORDER BY id`;

export function inventory(rows) {
  const hash = createHash("sha256");
  let bytes = 0;
  for (const row of rows) {
    bytes += row.bytes;
    hash.update(
      JSON.stringify([
        row.id,
        row.team,
        row.generation,
        row.bytes,
        row.digest,
      ]) + "\n",
    );
  }
  return { count: rows.length, bytes, sha256: hash.digest("hex") };
}
