// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { createHash } from "node:crypto";
const digest = (bytes) => createHash("sha256").update(bytes).digest("hex");

// Client references are hints. Only attribute SQL that matches the exact
// reviewed text in a current import belonging to this owner.
export async function resolveFiles(db, owner, files, sources) {
  if (
    sources !== undefined &&
    (!Array.isArray(sources) || sources.length !== files.length)
  )
    return;
  const batches = sources?.some((s) => s !== null)
    ? (
        await db
          .prepare(
            `SELECT p.repository,p.name,i.head,i.files FROM live_preview p
    JOIN preview_import i ON p.id=i.preview WHERE p.owner=?`,
          )
          .bind(owner)
          .all()
      ).results
    : [];
  const entries = [];
  for (const [index, sql] of files.entries()) {
    const sha256 = digest(sql);
    const ref = sources?.[index];
    if (ref == null) {
      entries.push({ sha256 });
      continue;
    }
    const batch = batches.find(
      (b) =>
        b.repository === ref.repository &&
        b.name === ref.name &&
        b.head === ref.head,
    );
    const file =
      batch &&
      JSON.parse(batch.files).find((f) => f.path === ref.path && f.sql === sql);
    if (!file) return;
    entries.push({
      sha256,
      repository: batch.repository,
      pr: Number(batch.name.slice(3)),
      commit: batch.head,
      path: file.path,
    });
  }
  return entries;
}

export function receipt(preview, revision, branch, files, before, after) {
  return JSON.stringify({
    format: "pgarbor-migration-v1",
    preview,
    revision: revision + 1,
    branch,
    files,
    inputSha256: digest(new Uint8Array(before)),
    imageSha256: digest(after),
    bytes: after.byteLength,
  });
}
