// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { execFileSync } from "node:child_process";
import { writeFile, mkdtemp, rm } from "node:fs/promises";
import { join } from "node:path";

export function revision(event, payload, repository, sha) {
  if (event === "workflow_run") {
    const run = payload.workflow_run;
    if (
      run?.event !== "pull_request" ||
      run.conclusion !== "success" ||
      run.repository?.full_name !== repository ||
      run.head_repository?.full_name !== repository
    )
      throw Error("Expected a successful same-repository pull request run");
    sha = run.head_sha;
  } else if (event !== "workflow_dispatch")
    throw Error("Unsupported workflow event");
  if (!/^[a-f0-9]{40}$/.test(sha)) throw Error("Expected an exact commit");
  return sha;
}

export async function identity(audience) {
  const url = new URL(process.env.ACTIONS_ID_TOKEN_REQUEST_URL);
  url.searchParams.set("audience", audience);
  const response = await fetch(url, {
    headers: {
      authorization: "Bearer " + process.env.ACTIONS_ID_TOKEN_REQUEST_TOKEN,
    },
    redirect: "error",
    signal: AbortSignal.timeout(10000),
  });
  if (!response.ok) throw Error("GitHub identity unavailable");
  const { value } = await response.json();
  if (typeof value !== "string" || !value)
    throw Error("GitHub identity unavailable");
  return value;
}

export async function checkout(
  endpoint,
  sha,
  root,
  token = identity,
  send = fetch,
  cli = "pgarbor",
) {
  const url = new URL(endpoint);
  if (
    url.protocol !== "https:" ||
    url.origin + url.pathname !== endpoint ||
    !/^\/api\/teams\/[a-zA-Z0-9_-]+\/fixtures\/[a-f0-9-]{36}$/.test(
      url.pathname,
    )
  )
    throw Error("Expected a canonical HTTPS fixture endpoint");
  const response = await send(endpoint, {
    method: "POST",
    redirect: "error",
    signal: AbortSignal.timeout(30000),
    headers: { authorization: "Bearer " + (await token(endpoint)) },
  });
  if (
    !response.ok ||
    response.headers.get("content-type") !== "application/octet-stream"
  )
    throw Error("Fixture unavailable (HTTP " + response.status + ")");
  const chunks = [];
  let size = 0;
  for await (const bytes of response.body) {
    size += bytes.length;
    if (size > 4000000) throw Error("Fixture exceeds pilot limit");
    chunks.push(bytes);
  }
  const folder = await mkdtemp(join(root, "pgarbor-ci-"));
  const database = join(folder, "fixture.pga");
  const branch = "ci-" + sha;
  const run = (...args) =>
    execFileSync(cli, args, {
      cwd: folder,
      timeout: 30000,
      stdio: "ignore",
      env: { HOME: folder, PATH: process.env.PATH },
    });
  try {
    await writeFile(database, Buffer.concat(chunks), {
      flag: "wx",
      mode: 0o600,
    });
    run("verify", database);
    run("branch", "create", branch, "--from", "main", "--db", database);
    return { folder, database, branch };
  } catch (error) {
    await rm(folder, { recursive: true, force: true });
    throw error;
  }
}
