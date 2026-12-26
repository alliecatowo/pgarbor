// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { createHash } from "node:crypto";

// Keep orphaned files visible so a broken ownership chain fails the backup.
export const inventoryQuery = `
  SELECT p.id,p.team,o.id AS organization,p.generation,octet_length(p.image) AS bytes,
         encode(sha256(p.image),'hex') AS digest
    FROM public.pga_projects p
    LEFT JOIN public.team t ON t.id=p.team
    LEFT JOIN public.organization o ON o.id=t."organizationId"
    WHERE p.status='ready' ORDER BY p.id`;

// The original, unversioned format did not cover organization ownership.
// Both clusters order by UUID. Receipts contain only aggregates.
export function inventory(rows, version = 2) {
  if (version !== 1 && version !== 2) throw Error("Unknown inventory version");
  const hash = createHash("sha256");
  let bytes = 0;
  for (const row of rows) {
    bytes += row.bytes;
    const fields = [row.id, row.team, row.generation, row.bytes, row.digest];
    if (version === 2) {
      if (typeof row.organization !== "string" || !row.organization)
        throw Error("Missing project organization");
      fields.push(row.organization);
    }
    hash.update(JSON.stringify(fields) + "\n");
  }
  return {
    ...(version === 2 ? { version } : {}),
    count: rows.length,
    bytes,
    sha256: hash.digest("hex"),
  };
}
