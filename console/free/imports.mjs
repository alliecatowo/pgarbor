// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
export function validImport({ commit, files }) {
  const paths = new Set();
  let length = 0;
  if (
    typeof commit !== "string" ||
    !/^[a-f0-9]{40}$/.test(commit) ||
    !Array.isArray(files) ||
    !files.length ||
    files.length > 8
  )
    return false;
  for (const file of files) {
    if (
      typeof file?.path !== "string" ||
      typeof file.sql !== "string" ||
      Object.keys(file).length !== 2 ||
      !/^[a-z0-9_.-][a-z0-9_. /-]{0,250}\.sql$/i.test(file.path) ||
      file.path.split("/").some((x) => !x || x === "." || x === "..") ||
      paths.has(file.path) ||
      !file.sql.trim() ||
      file.sql.includes("\0") ||
      /[\u202a-\u202e\u2066-\u2069]/u.test(file.sql) ||
      !file.sql.isWellFormed()
    )
      return false;
    paths.add(file.path);
    length += file.sql.length;
  }
  return (
    length <= 8192 &&
    new TextEncoder().encode(JSON.stringify(files)).length <= 32768
  );
}
export async function storeImport(db, rule, name, input) {
  const row = await db
    .prepare(
      `INSERT INTO preview_import(preview,head,files)
    SELECT id,?,? FROM live_preview WHERE owner=? AND connection=? AND name=? AND connection IN (SELECT id FROM enabled_repository)
    ON CONFLICT(preview) DO UPDATE SET head=excluded.head,files=excluded.files RETURNING preview AS id`,
    )
    .bind(input.commit, JSON.stringify(input.files), rule.owner, rule.id, name)
    .first();
  return row ? Response.json(row) : new Response(null, { status: 409 });
}
export async function imports(db, owner) {
  const { results } = await db
    .prepare(
      `SELECT p.repository,p.name,i.head,i.files FROM live_preview p
    JOIN preview_import i ON p.id=i.preview WHERE p.owner=? ORDER BY p.repository,p.name`,
    )
    .bind(owner)
    .all();
  return Response.json({
    imports: results.map((row) => ({ ...row, files: JSON.parse(row.files) })),
  });
}
