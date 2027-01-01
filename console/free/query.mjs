// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { validParameters } from "./parameters.mjs";
import { receipt } from "./receipts.mjs";
import { beginActivity, finishActivity } from "./activity.mjs";
import { reserveQuery, reserveSuffix } from "./budget.mjs";
const reject = (status) => new Response(null, { status });
// Reuse the same predicate for image selection, quota reservation and the
// final access check. The server-generated receipt describes this save only.
const approvedMigration = `
  AND json_extract(receipt,'$.format')='pgarbor-migration-v1'
  AND json_extract(receipt,'$.preview')=live_preview.id
  AND json_extract(receipt,'$.revision')=live_preview.revision
  AND json_extract(receipt,'$.branch')='main'
  AND json_array_length(receipt,'$.files')>0
  AND NOT EXISTS (
    SELECT 1 FROM json_each(live_preview.receipt,'$.files') f
    WHERE json_extract(f.value,'$.repository') IS NOT live_preview.repository
       OR ('pr-' || json_extract(f.value,'$.pr')) IS NOT live_preview.name
       OR json_extract(f.value,'$.commit') IS NOT ?
  )
  AND EXISTS (
    SELECT 1 FROM active_review r JOIN preview_review g ON g.id=r.id
    WHERE r.preview=live_preview.id AND r.decision='approved' AND g.share_receipt=1
  )
  AND NOT EXISTS (
    SELECT 1 FROM active_review r
    WHERE r.preview=live_preview.id AND r.decision IS NOT 'approved'
  )`;
export async function cloudQuery(
  env,
  owner,
  head,
  input,
  source,
  editor,
  preview,
  review,
  files,
  entries,
) {
  if (
    files &&
    (!entries ||
      !preview ||
      editor ||
      review ||
      source !== "console" ||
      input.save ||
      input.change ||
      input.sql)
  )
    return reject(403);
  if (
    review &&
    (!preview || editor || input?.save !== false || input.change !== undefined)
  )
    return reject(403);
  if (!env.COMPUTE) return reject(503);
  if (
    !input ||
    ((editor || review) &&
      !/^[a-zA-Z0-9_][a-zA-Z0-9_.-]{0,63}$/.test(input.branch)) ||
    typeof input.branch !== "string" ||
    typeof input.sql !== "string" ||
    typeof input.save !== "boolean" ||
    input.sql.length > 8192 ||
    (input.save && !input.sql.trim() && !input.change)
  )
    return reject(400);
  const repository = source.repository ?? null;
  const client = source.client;
  if (
    source.check &&
    (!preview ||
      editor ||
      client ||
      files ||
      review ||
      input.save ||
      input.change !== undefined)
  )
    return reject(403);
  if (client && (editor || input.change !== undefined || files || review))
    return reject(403);
  // Owners may test bound values on a disposable project or preview copy.
  // Only the app endpoint supports saving a parameterized statement.
  if (
    input.params !== undefined &&
    (!validParameters(input.params) ||
      !input.sql.trim() ||
      (!client &&
        (source !== "console" ||
          editor ||
          review ||
          files ||
          input.save ||
          input.change !== undefined)))
  )
    return reject(400);
  const rewind = input.change?.kind === "rewind";
  if (rewind && (source !== "console" || editor || preview || review))
    return reject(403);
  const change = rewind
    ? {
        ...input.change,
        name: "before-rewind-" + crypto.randomUUID().slice(0, 12),
      }
    : input.change;
  if (change !== undefined) {
    const valid = (value) =>
      typeof value === "string" &&
      /^[a-zA-Z0-9_][a-zA-Z0-9_.-]{0,63}$/.test(value);
    if (
      !input.save ||
      input.sql ||
      !change ||
      !["fork", "snapshot", "restore", "rewind"].includes(change.kind) ||
      !valid(change.name) ||
      ((change.kind === "restore" || rewind) && !valid(change.label)) ||
      (rewind &&
        (input.branch === "main" ||
          !valid(input.branch) ||
          input.change.name !== undefined ||
          typeof change.sequence !== "string" ||
          !/^[0-9]{1,20}$/.test(change.sequence)))
    )
      return reject(400);
  }
  // Each new grant gets a new ID. Reinviting a user cannot revive an old tab.
  const criteria = source.check
    ? "owner=? AND revision=? AND id=? AND connection=? AND name=? AND EXISTS(SELECT 1 FROM enabled_repository g WHERE g.id=live_preview.connection AND g.preview_checks=1)"
    : client && preview
      ? "owner=? AND revision=? AND id=? AND EXISTS(SELECT 1 FROM metered_sql_key k WHERE k.preview=? AND k.id=? AND k.access_version=? AND k.writable>=? AND (k.branch_name IS NULL OR k.branch_name=?))"
      : client
        ? "owner=? AND revision=? AND EXISTS(SELECT 1 FROM metered_sql_key k WHERE k.preview IS NULL AND k.owner=workspace.owner AND k.id=? AND k.access_version=? AND k.writable>=? AND (k.branch_name IS NULL OR k.branch_name=?))"
        : review
          ? "owner=? AND revision=? AND id=? AND EXISTS(SELECT 1 FROM active_review r WHERE r.id=? AND r.recipient=? AND r.preview=live_preview.id)"
          : preview
            ? "owner=? AND revision=? AND id=?"
            : editor
              ? "owner=? AND revision=? AND EXISTS(SELECT 1 FROM active_editor e WHERE e.owner=workspace.owner AND e.id=? AND e.recipient=?)"
              : "owner=? AND revision=?";
  let match = repository
    ? criteria + " AND owner NOT IN (SELECT owner FROM integration_pause)"
    : criteria;
  const keys = source.check
    ? [owner, head, preview, source.check, "pr-" + source.number]
    : client && preview
      ? [
          owner,
          head,
          preview,
          preview,
          client,
          source.accessVersion ?? 0,
          Number(input.save),
          input.branch,
        ]
      : client
        ? [
            owner,
            head,
            client,
            source.accessVersion ?? 0,
            Number(input.save),
            input.branch,
          ]
        : review
          ? [owner, head, preview, review.id, review.actor]
          : preview
            ? [owner, head, preview]
            : editor
              ? [owner, head, editor.id, editor.actor]
              : [owner, head];
  if (source.approvedHead !== undefined) {
    if (!source.check || input.branch !== "main") return reject(403);
    match += approvedMigration;
    keys.push(source.approvedHead);
  }
  const target = preview ? "live_preview" : "workspace";
  // Fork and restore write a new destination, not the protected source.
  const destination =
    change && change.kind !== "snapshot" ? change.name : input.branch;
  const delegatedSave = !preview && input.save && (editor || client);
  const policy =
    !preview && (source === "console" || delegatedSave)
      ? ",(SELECT json_group_array(json_object('branch',branch,'id',id)) FROM branch_protection WHERE owner=workspace.owner) AS rules"
      : "";
  const row = await env.DB.prepare(
    "SELECT image,date('now') today" +
      policy +
      " FROM " +
      target +
      " WHERE " +
      match,
  )
    .bind(...keys)
    .first();
  if (!row) return reject(409);
  const protections = row.rules ? JSON.parse(row.rules) : [];
  // Repeat the policy check in the admission batch and in the actual write.
  const guard = delegatedSave
    ? " AND NOT EXISTS(SELECT 1 FROM branch_protection WHERE owner=? AND branch=?)"
    : "";
  if (delegatedSave) {
    if (protections.some((rule) => rule.branch === destination))
      return reject(editor ? 423 : 403);
    match += guard;
    keys.push(owner, destination);
  }
  const operation =
    change?.kind ?? (input.save ? "save" : input.sql || files ? "run" : "open");
  // Use one UTC date and revision for both statements even across midnight.
  const day = row.today;
  // Only verified Actions claims can identify a workflow. A console query
  // against a GitHub-created preview has a repository but no workflow.
  const workflow =
    repository && source.run && source.attempt
      ? [source.run, source.attempt, head]
      : [null, null, null];
  // Evaluate the grant cap on both statements in the same D1 transaction.
  // Keep it separate from match: the last allowed request can still save.
  const grantTable = preview ? "preview_sql_key" : "sql_key";
  const admission = client
    ? match +
      ` AND EXISTS (SELECT 1 FROM ${grantTable} k WHERE k.id=? AND
      (k.daily_limit IS NULL OR k.usage_day IS NULL OR k.usage_day<? OR (k.usage_day=? AND k.daily_used<k.daily_limit)))`
    : match;
  const admissionKeys = client ? [...keys, client, day, day] : keys;
  const traceId = crypto.randomUUID().replaceAll("-", "");
  const [events, budgets] = await env.DB.batch([
    client && !preview
      ? env.DB.prepare(
          `INSERT INTO cloud_activity(owner,operation,client_id,branch,request_id)
      SELECT owner,?,?,?,lower(hex(randomblob(16))) FROM workspace WHERE ${admission}
      AND NOT EXISTS(SELECT 1 FROM query_budget b WHERE b.owner=workspace.owner AND (b.day>? OR (b.day=? AND b.used>=120))) RETURNING id,request_id`,
        ).bind(operation, client, input.branch, ...admissionKeys, day, day)
      : preview
        ? env.DB.prepare(
            `INSERT INTO cloud_activity(owner,operation,source,preview,editor,team,branch,repository,client_id,github_run,github_attempt,github_revision,request_id)
       SELECT owner,?,?,name,?,?,?,repository,?,?,?,?,lower(hex(randomblob(16))) FROM live_preview WHERE ${admission}
       AND NOT EXISTS(SELECT 1 FROM query_budget WHERE owner=? AND (day>? OR (day=? AND used>=120))) RETURNING id,request_id`,
          ).bind(
            operation,
            source.check ? "github" : "console",
            review?.reviewer ?? null,
            review?.team ?? null,
            review || files || client || source.check ? input.branch : null,
            client ?? null,
            ...workflow,
            ...admissionKeys,
            review?.actor ?? owner,
            day,
            day,
          )
        : editor
          ? env.DB.prepare(
              `INSERT INTO cloud_activity(owner,operation,source,editor,team,branch,request_id)
      SELECT w.owner,?,'console',e.actor,e.team,?,lower(hex(randomblob(16))) FROM workspace w JOIN active_editor e ON w.owner=e.owner
      WHERE w.owner=? AND w.revision=? AND e.id=? AND e.recipient=? ${guard}
      AND NOT EXISTS(SELECT 1 FROM query_budget b WHERE b.owner=e.recipient AND (b.day>? OR (b.day=? AND b.used>=120)))
      RETURNING id,request_id`,
            ).bind(operation, input.branch, ...admissionKeys, day, day)
          : env.DB.prepare(beginActivity).bind(
              rewind ? "restore" : operation,
              Number(rewind),
              repository ? "github" : "console",
              repository,
              ...workflow,
              owner,
              head,
              day,
              day,
            ),
    client && !preview
      ? env.DB.prepare(
          `INSERT INTO query_budget(owner,day,used,scope,trace)
      SELECT owner,?,1,'project',? FROM workspace WHERE ${admission} ${reserveSuffix}`,
        ).bind(day, traceId, ...admissionKeys)
      : preview
        ? env.DB.prepare(
            `INSERT INTO query_budget(owner,day,used,scope,trace) SELECT ?,?,1,?,? FROM live_preview WHERE ${admission}
       ${reserveSuffix}`,
          ).bind(
            review?.actor ?? owner,
            day,
            review ? "review" : files ? "migration" : "preview",
            traceId,
            ...admissionKeys,
          )
        : editor
          ? env.DB.prepare(
              `INSERT INTO query_budget(owner,day,used,scope,trace) SELECT ?,?,1,?,lower(hex(randomblob(16))) FROM workspace WHERE ${admission}
       ${reserveSuffix}`,
            ).bind(editor.actor, day, "editor", ...admissionKeys)
          : env.DB.prepare(reserveQuery).bind(
              day,
              repository ? "github" : "project",
              owner,
              head,
            ),
    // The fresh trace exists only when this exact request won account quota.
    ...(client
      ? [
          env.DB.prepare(
            `UPDATE ${grantTable} SET daily_used=CASE WHEN usage_day=? THEN daily_used+1 ELSE 1 END,usage_day=?
      WHERE id=? AND EXISTS(SELECT 1 FROM query_budget WHERE owner=? AND trace=?) RETURNING id`,
          ).bind(day, day, client, owner, traceId),
        ]
      : []),
  ]);
  const event = events.results[0],
    budget = budgets.results[0];
  if (!event || !budget) {
    if (
      delegatedSave &&
      (await env.DB.prepare(
        "SELECT 1 FROM branch_protection WHERE owner=? AND branch=?",
      )
        .bind(owner, destination)
        .first())
    )
      return reject(editor ? 423 : 403);
    if (
      review &&
      !(await env.DB.prepare("SELECT 1 FROM live_preview WHERE " + match)
        .bind(...keys)
        .first())
    )
      return reject(403);
    const current = await env.DB.prepare(
      preview
        ? "SELECT revision FROM live_preview WHERE owner=? AND id=?"
        : "SELECT revision FROM workspace WHERE owner=?",
    )
      .bind(...(preview ? [owner, preview] : [owner]))
      .first();
    return reject(current?.revision === head ? 429 : 409);
  }
  const headers = { "x-pgarbor-request-id": event.request_id };
  const failed = (status) => new Response(null, { status, headers });
  const reply = (body, init = {}) => Response.json(body, { ...init, headers });
  // A teammate's metering data belongs to their own account.
  const trace = editor || review ? null : budget.trace;
  const remaining = 120 - budget.used;
  const started = Date.now();
  const finish = (outcome, count = null) =>
    env.DB.prepare(finishActivity).bind(
      outcome,
      Math.max(0, Date.now() - started),
      count,
      trace,
      owner,
      event.id,
    );
  let result;
  try {
    result = files
      ? await env.COMPUTE.migrate(
          new Uint8Array(row.image),
          input.branch,
          files,
          budget.trace,
        )
      : input.params !== undefined
        ? await env.COMPUTE.queryParams(
            new Uint8Array(row.image),
            input.branch,
            input.sql,
            input.params,
            input.save,
            budget.trace,
          )
        : await env.COMPUTE.query(
            new Uint8Array(row.image),
            input.branch,
            input.sql,
            input.save,
            change,
            budget.trace,
          );
  } catch {
    await finish("unavailable").run();
    return failed(503);
  }
  if (
    repository &&
    !(await env.DB.prepare(
      "SELECT 1 FROM enabled_repository WHERE owner=? AND id=?",
    )
      .bind(owner, source.connection)
      .first())
  ) {
    await finish("conflict").run();
    return failed(403);
  }
  if (
    client &&
    !(await env.DB.prepare(
      "SELECT 1 FROM metered_sql_key WHERE owner=? AND id=? AND preview IS ? AND access_version=? AND (branch_name IS NULL OR branch_name=?)",
    )
      .bind(
        owner,
        client,
        preview ?? null,
        source.accessVersion ?? 0,
        input.branch,
      )
      .first())
  ) {
    await finish("conflict").run();
    return failed(401);
  }
  if (
    editor &&
    !(await env.DB.prepare(
      "SELECT 1 FROM active_editor WHERE id=? AND recipient=? AND owner=?",
    )
      .bind(editor.id, editor.actor, owner)
      .first())
  ) {
    await finish("conflict").run();
    return failed(403);
  }
  if (
    preview &&
    !(await env.DB.prepare("SELECT 1 FROM live_preview WHERE " + match)
      .bind(...keys)
      .first())
  ) {
    await finish("conflict").run();
    return failed(review ? 403 : 409);
  }
  if (result.error) {
    await finish("failed").run();
    return reply({ error: result.error, remaining }, { status: 422 });
  }
  const rows =
    result.results?.reduce((sum, entry) => sum + entry.total, 0) ?? null;
  let revision = head;
  if (input.save || files) {
    if (
      !(result.image instanceof Uint8Array) ||
      !result.image.length ||
      result.image.length > 1048576
    ) {
      await finish("unavailable").run();
      return failed(502);
    }
    if (files) {
      const staged = await env.DB.prepare(
        `INSERT INTO preview_plan(owner,id,preview,revision,branch,expires,image,receipt)
        SELECT owner,?,id,revision,?,min(expires,unixepoch()+600),?,? FROM live_preview WHERE ${match}
        ON CONFLICT(owner) DO UPDATE SET id=excluded.id,preview=excluded.preview,revision=excluded.revision,
          branch=excluded.branch,expires=excluded.expires,image=excluded.image,receipt=excluded.receipt RETURNING id,expires`,
      )
        .bind(
          crypto.randomUUID(),
          input.branch,
          result.image,
          receipt(
            preview,
            head,
            input.branch,
            entries,
            row.image,
            result.image,
          ),
          ...keys,
        )
        .first();
      await finish(staged ? "ok" : "conflict").run();
      if (!staged) return failed(409);
      return reply({
        candidate: staged.id,
        expires: staged.expires,
        remaining,
        steps: result.steps,
        before: row.image.byteLength ?? row.image.length,
        after: result.image.byteLength,
      });
    }
    // For editor and preview saves only the write trigger can mark success, so a grant
    // expiring between the statements also records a conflict.
    const stamp = editor ? ",editor_event=?" : "";
    const writeKeys = editor || preview ? [event.id, ...keys] : keys;
    const [, write] = await env.DB.batch([
      editor || preview
        ? finish("conflict", rows)
        : env.DB.prepare(
            `UPDATE cloud_activity SET outcome=CASE WHEN EXISTS(SELECT 1 FROM workspace WHERE ${match}) THEN 'ok' ELSE 'conflict' END,elapsed=?,rows=?,compute_trace=? WHERE owner=? AND id=?`,
          ).bind(
            ...keys,
            Math.max(0, Date.now() - started),
            rows,
            trace,
            owner,
            event.id,
          ),
      env.DB.prepare(
        preview
          ? `UPDATE cloud_preview SET image=?,receipt=NULL,revision=revision+1,save_event=? WHERE ${match} AND id IN (SELECT id FROM live_preview WHERE id=cloud_preview.id) RETURNING revision`
          : `UPDATE workspace SET image=?, revision=revision+1,updated=CURRENT_TIMESTAMP${stamp} WHERE ${match} RETURNING revision`,
      ).bind(result.image, ...writeKeys),
    ]);
    if (!write.results.length) return failed(409);
    revision++;
  } else await finish("ok", rows).run();
  return reply({
    revision,
    remaining,
    backup: rewind ? change.name : undefined,
    protections:
      !preview && source === "console" && result.branches
        ? editor
          ? protections
              .filter((rule) => result.branches?.includes(rule.branch))
              .map(({ branch }) => ({ branch }))
          : protections
        : undefined,
    branches: result.branches,
    directory: result.directory,
    catalog: source === "console" ? result.catalog : undefined,
    results: result.results,
    approvedHead: source.approvedHead,
  });
}
