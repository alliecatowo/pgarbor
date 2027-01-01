// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { validImport, storeImport } from "./imports.mjs";
import { createPreview } from "./previews.mjs";
import { createRemoteJWKSet, jwtVerify } from "jose";
const issuer = "https://token.actions.githubusercontent.com";
const github = createRemoteJWKSet(new URL(issuer + "/.well-known/jwks"), {
  timeoutDuration: 4000,
});
const deny = (status = 403) => new Response(null, { status });
const numeric = (value) =>
  typeof value === "string" && /^[1-9][0-9]{0,19}$/.test(value);
export const uuid = (value) =>
  typeof value === "string" &&
  /^[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}$/.test(value);
export function validRepository(body) {
  return !(
    typeof body?.repository !== "string" ||
    !/^[a-zA-Z0-9-]{1,39}\/[a-zA-Z0-9_.-]{1,100}$/.test(body.repository) ||
    [".", ".."].includes(body.repository.split("/")[1]) ||
    !numeric(body.repository_id) ||
    !numeric(body.repository_owner_id)
  );
}
export async function confirmPassword(request, auth, password) {
  if (typeof password !== "string" || !password || password.length > 128)
    return false;
  try {
    return (
      (
        await auth.api.verifyPassword({
          headers: request.headers,
          body: { password },
        })
      ).status === true
    );
  } catch {
    return false;
  }
}
export const connectionSQL =
  "SELECT id,repository,repository_id,repository_owner_id,expires,previews,queries,preview_checks FROM github_access WHERE owner=? AND expires>unixepoch() ORDER BY expires,id";
export const consumeSQL =
  "INSERT INTO github_delivery(connection,token_id,expires) SELECT id,?,? FROM github_access WHERE id=? AND expires>unixepoch() AND (SELECT count(*) FROM github_delivery WHERE connection=github_access.id)<240 ON CONFLICT DO NOTHING RETURNING connection";
export async function manage(request, db, owner, auth) {
  if (request.method === "GET") {
    const { results } = await db.prepare(connectionSQL).bind(owner).all();
    // Older consoles expect a single connection.
    return Response.json({
      connection: results[0] ?? null,
      connections: results,
    });
  }
  if (request.headers.get("content-type") !== "application/json")
    return deny(415);
  const body = await request.json().catch(() => null);
  if (request.method === "DELETE" && uuid(body?.id)) {
    const result = await db
      .prepare("DELETE FROM github_access WHERE owner=? AND id=?")
      .bind(owner, body.id)
      .run();
    return deny(result.meta.changes ? 204 : 409);
  }
  const previews = body?.previews === true || body?.previews === "on";
  // Support the original query-only form, which sent neither permission field.
  const queries =
    body?.queries === true ||
    (body?.queries === undefined && body?.previews === undefined);
  if (
    request.method !== "POST" ||
    (!queries && !previews) ||
    (body?.preview_checks !== undefined &&
      typeof body.preview_checks !== "boolean") ||
    (body?.preview_checks && !previews) ||
    !body ||
    (body.queries !== undefined && typeof body.queries !== "boolean") ||
    (body.previews !== undefined &&
      body.previews !== "on" &&
      typeof body.previews !== "boolean") ||
    !validRepository(body)
  )
    return deny(400);
  if (!(await confirmPassword(request, auth, body.password))) return deny();
  const revision = Number(request.headers.get("x-revision"));
  if (!Number.isSafeInteger(revision) || revision < 1) return deny(400);
  const [, result] = await db.batch([
    db
      .prepare(
        "DELETE FROM github_access WHERE owner=? AND expires<=unixepoch()",
      )
      .bind(owner),
    db
      .prepare(
        `INSERT INTO github_access(owner,id,repository,repository_id,repository_owner_id,previews,queries,preview_checks)
      SELECT owner,?,?,?,?,?,?,? FROM workspace WHERE owner=? AND revision=?
      AND (SELECT count(*) FROM github_access WHERE owner=workspace.owner)<3
      ON CONFLICT DO NOTHING RETURNING id`,
      )
      .bind(
        crypto.randomUUID(),
        body.repository,
        body.repository_id,
        body.repository_owner_id,
        Number(previews),
        Number(queries),
        Number(body.preview_checks === true),
        owner,
        revision,
      ),
  ]);
  return deny(result.results.length ? 204 : 409);
}
export async function verifyJob(
  token,
  rule,
  origin,
  keys = github,
  {
    preview = false,
    importing = false,
    check,
    mainRevision,
    backup = false,
  } = {},
) {
  const audience =
    origin +
    "/api/free/github/" +
    (backup ? "backup" : check ? "check" : preview ? "preview" : "query") +
    "#" +
    rule.id +
    (mainRevision === undefined ? "" : "/main/" + mainRevision) +
    (backup === "confirm" ? "/confirm" : "") +
    (check
      ? "/" +
        check.number +
        "/" +
        check.preview +
        "/" +
        check.revision +
        (check.approvedHead ? "/approved/" + check.approvedHead : "")
      : "");
  try {
    const { payload: p } = await jwtVerify(token, keys, {
      issuer,
      audience,
      algorithms: ["RS256"],
      maxTokenAge: 600,
      requiredClaims: ["iat", "exp", "nbf", "jti", "sub"],
    });
    const repo = rule.repository;
    const [owner, name] = repo.split("/");
    const workflow =
      repo +
      "/.github/workflows/" +
      (backup
        ? "pgarbor-backup"
        : check
          ? "pgarbor-check"
          : importing
            ? "pgarbor-import"
            : preview
              ? "pgarbor-preview"
              : "pgarbor-cloud") +
      ".yml@refs/heads/main";
    const subjects = [
      "repo:" + repo,
      "repo:" +
        owner +
        "@" +
        rule.repository_owner_id +
        "/" +
        name +
        "@" +
        rule.repository_id,
    ];
    if (
      p.aud !== audience ||
      p.repository !== repo ||
      p.repository_id !== rule.repository_id ||
      p.repository_owner_id !== rule.repository_owner_id ||
      p.environment !== "pgarbor-cloud" ||
      !subjects.some((s) => p.sub === s + ":environment:pgarbor-cloud") ||
      (p.event_name !== "workflow_dispatch" &&
        !(backup && p.event_name === "schedule") &&
        !(preview && !importing && p.event_name === "workflow_run")) ||
      p.ref !== "refs/heads/main" ||
      p.workflow_ref !== workflow ||
      (p.job_workflow_ref !== undefined && p.job_workflow_ref !== workflow) ||
      !numeric(p.run_id) ||
      !numeric(p.run_attempt) ||
      typeof p.jti !== "string" ||
      !p.jti ||
      p.jti.length > 256 ||
      !Number.isSafeInteger(p.exp) ||
      p.exp <= p.iat ||
      p.exp - p.iat > 600
    )
      return;
    return { id: p.jti, expires: p.exp, run: p.run_id, attempt: p.run_attempt };
  } catch {
    return;
  }
}
export async function job(request, env, query, attribute) {
  const path = new URL(request.url).pathname;
  const preview = path === "/api/free/github/preview";
  const check = path === "/api/free/github/check";
  if (!preview && !check && path !== "/api/free/github/query") return deny();
  const bearer = request.headers.get("authorization");
  if (
    request.method !== "POST" ||
    request.headers.has("cookie") ||
    request.headers.has("origin") ||
    !bearer?.startsWith("Bearer ") ||
    bearer.length > 16384 ||
    request.headers.get("content-type") !== "application/json"
  )
    return deny();
  const input = await request.json().catch(() => null);
  const importing = preview && input?.action === "import";
  if (
    !uuid(input?.connection) ||
    (preview
      ? !Number.isSafeInteger(input.number) ||
        input.number < 1 ||
        (importing
          ? !validImport(input)
          : !["open", "close"].includes(input.action)) ||
        Object.keys(input).some(
          (k) =>
            !["connection", "number", "action"].includes(k) &&
            !(importing && ["commit", "files"].includes(k)),
        )
      : typeof input.sql !== "string" ||
        !input.sql.trim() ||
        input.sql.length > 8192 ||
        ((check || input.revision !== undefined) &&
          (!Number.isSafeInteger(input.revision) || input.revision < 1)) ||
        (check &&
          (!uuid(input.preview) ||
            (input.approvedHead !== undefined &&
              (typeof input.approvedHead !== "string" ||
                !/^[0-9a-f]{40}$/.test(input.approvedHead))) ||
            !Number.isSafeInteger(input.number) ||
            input.number < 1)) ||
        Object.keys(input).some(
          (k) =>
            !["connection", "sql", "revision"].includes(k) &&
            !(check && ["number", "preview", "approvedHead"].includes(k)),
        ))
  )
    return deny(400);
  const db = env.DB;
  const rule = await db
    .prepare(
      "SELECT g.*,w.revision FROM enabled_repository g JOIN workspace w ON w.owner=g.owner WHERE g.id=? AND g.expires>unixepoch()",
    )
    .bind(input.connection)
    .first();
  if (
    !rule ||
    !(check
      ? rule.previews && rule.preview_checks
      : preview
        ? rule.previews
        : rule.queries)
  )
    return deny();
  const proof = await verifyJob(bearer.slice(7), rule, env.ORIGIN, github, {
    preview,
    importing,
    check: check ? input : undefined,
    mainRevision: check ? undefined : input.revision,
  });
  if (!proof) return deny();
  const [, receipt] = await db.batch([
    db
      .prepare(
        "DELETE FROM github_delivery WHERE connection=? AND expires<=unixepoch()",
      )
      .bind(rule.id),
    db.prepare(consumeSQL).bind(proof.id, proof.expires, rule.id),
  ]);
  if (!receipt.results.length) return deny();
  attribute?.(rule.owner);
  if (preview) {
    const name = "pr-" + input.number;
    if (importing) return storeImport(db, rule, name, input);
    if (input.action === "close") {
      const [active] = await db.batch([
        db
          .prepare("SELECT 1 FROM enabled_repository WHERE owner=? AND id=?")
          .bind(rule.owner, rule.id),
        db
          .prepare(
            "DELETE FROM cloud_preview WHERE owner=? AND connection=? AND name=? AND connection IN (SELECT id FROM enabled_repository)",
          )
          .bind(rule.owner, rule.id, name),
      ]);
      return deny(active.results.length ? 204 : 403);
    }
    return createPreview(db, rule.owner, rule.revision, name, rule.id);
  }
  return query(
    env,
    rule.owner,
    // The query engine checks this exact revision at image read and admission.
    input.revision ?? rule.revision,
    { sql: input.sql, branch: "main", save: false },
    {
      repository: rule.repository,
      run: proof.run,
      attempt: proof.attempt,
      connection: rule.id,
      check: check ? rule.id : undefined,
      approvedHead: check ? input.approvedHead : undefined,
      number: input.number,
    },
    undefined,
    check ? input.preview : undefined,
  );
}
