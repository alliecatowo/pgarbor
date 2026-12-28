// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { resolveFiles } from "./receipts.mjs";
import { cloudQuery } from "./query.mjs";

export async function plan(env, owner, head, input) {
  const invalid = () => new Response(null, { status: 400 });
  if (
    typeof input.branch !== "string" ||
    !/^[a-zA-Z0-9_][a-zA-Z0-9_.-]{0,63}$/.test(input.branch)
  )
    return invalid();
  const { preview, branch, files, candidate } = input;
  if (candidate !== undefined) {
    if (
      typeof candidate !== "string" ||
      !/^[0-9a-f-]{36}$/.test(candidate) ||
      files !== undefined
    )
      return invalid();
    // Promotion copies the tested image, even for volatile SQL. The revision
    // trigger consumes the candidate and retires review grants atomically.
    const saved = await env.DB.prepare(
      `UPDATE cloud_preview SET image=p.image,receipt=p.receipt,revision=cloud_preview.revision+1,save_event=NULL
      FROM preview_plan p WHERE p.id=? AND p.owner=? AND p.preview=? AND p.revision=? AND p.branch=?
      AND p.expires>unixepoch() AND cloud_preview.id=p.preview AND cloud_preview.owner=p.owner
      AND cloud_preview.revision=p.revision AND p.preview IN (SELECT id FROM live_preview)
      RETURNING revision`,
    )
      .bind(candidate, owner, preview, head, branch)
      .first();
    return saved ? Response.json(saved) : new Response(null, { status: 409 });
  }
  if (
    !Array.isArray(files) ||
    !files.length ||
    files.length > 8 ||
    files.some(
      (sql) =>
        typeof sql !== "string" ||
        !sql.trim() ||
        !sql.isWellFormed() ||
        sql.includes("\0"),
    ) ||
    files.join("").length > 8192
  )
    return invalid();
  const entries = await resolveFiles(env.DB, owner, files, input.sources);
  if (!entries) return new Response(null, { status: 412 });
  return cloudQuery(
    env,
    owner,
    head,
    { sql: "", save: false, branch },
    "console",
    undefined,
    preview,
    undefined,
    files,
    entries,
  );
}
