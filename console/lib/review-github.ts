// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { createAppAuth } from "@octokit/auth-app";
import { request as octokit } from "@octokit/request";

export type Rule = {
  repository: string;
  repository_id: string;
  repository_owner_id: string;
  installation_id?: string;
};
export type Pin = Rule & {
  number: number;
  sha: string;
  migration?: { path: string; sqlSha256: string };
};

export function numeric(value: unknown): value is string {
  return (
    typeof value === "string" &&
    /^[1-9]\d*$/.test(value) &&
    Number.isSafeInteger(Number(value))
  );
}

async function authorization(
  pin: Rule,
  lookup: typeof fetch,
  settings: Record<string, string | undefined> = process.env,
  permission: "pull_requests" | "contents" = "pull_requests",
): Promise<Record<string, string>> {
  if (!pin.installation_id) return {};
  const appId = settings.PGARBOR_REVIEW_APP_ID;
  const privateKey = settings.PGARBOR_REVIEW_PRIVATE_KEY;
  if (!numeric(appId) || !privateKey) throw Error("Review app unavailable");
  const auth = createAppAuth({
    appId,
    privateKey,
    request: octokit.defaults({
      request: {
        fetch: (url: string, init: RequestInit) =>
          lookup(url, {
            ...init,
            redirect: "error",
            signal: AbortSignal.timeout(3000),
          }),
      },
    }),
  });
  const result = await auth({
    type: "installation",
    installationId: Number(pin.installation_id),
    repositoryIds: [Number(pin.repository_id)],
    permissions:
      permission === "contents"
        ? { contents: "read" }
        : { pull_requests: "read" },
  });
  if (
    !result.token ||
    result.permissions?.[permission] !== "read" ||
    Object.entries(result.permissions).some(
      ([key, level]) =>
        ![permission, "metadata"].includes(key) || level !== "read",
    ) ||
    result.repositoryIds?.length !== 1 ||
    String(result.repositoryIds[0]) !== pin.repository_id
  )
    throw Error("Unexpected installation scope");
  return { Authorization: "Bearer " + result.token };
}
export async function inspectPull(
  pin: Pin,
  request: typeof fetch,
  settings: Record<string, string | undefined> = process.env,
) {
  const res = await request(
    "https://api.github.com/repos/" + pin.repository + "/pulls/" + pin.number,
    {
      redirect: "error",
      cache: "no-store",
      signal: AbortSignal.timeout(4000),
      headers: {
        ...(await authorization(pin, request, settings)),
        "User-Agent": "PGArbor-Reviews",
        Accept: "application/vnd.github+json",
      },
    },
  );
  if (!res.ok) throw Error("GitHub unavailable");
  const pull = await res.json();
  const repo = pull.base?.repo;
  if (
    pull.number !== pin.number ||
    repo?.full_name?.toLowerCase() !== pin.repository ||
    String(repo.id) !== pin.repository_id ||
    String(repo.owner?.id) !== pin.repository_owner_id ||
    pull.head?.repo?.id !== repo.id ||
    typeof pull.head.sha !== "string" ||
    !/^([0-9a-f]{40})$/.test(pull.head.sha) ||
    (pull.state !== "open" && pull.state !== "closed")
  )
    return null;
  return { open: pull.state === "open", sha: pull.head.sha as string };
}

export async function resolve(
  pin: Pin,
  request: typeof fetch,
  settings: Record<string, string | undefined> = process.env,
) {
  const current = await inspectPull(pin, request, settings);
  if (!current) {
    // Only new pins can be rejected as unsupported. Existing reviews must
    // survive ambiguous upstream responses, including webhook redelivery.
    if (pin.sha) throw Error("Cannot confirm pull request identity");
    return null;
  }
  if (!current.open || (pin.sha && pin.sha !== current.sha)) return null;
  return { ...pin, sha: current.sha };
}

// Compare locally. Never forward uploaded SQL to GitHub or return repository
// contents to the requester. Only the configured path and resolved SHA enter the URL.
export async function matchesMigration(
  pin: Pin,
  path: string,
  sql: string,
  lookup: typeof fetch,
  settings: Record<string, string | undefined>,
) {
  const response = await lookup(
    "https://api.github.com/repos/" +
      pin.repository +
      "/contents/" +
      path +
      "?ref=" +
      pin.sha,
    {
      redirect: "error",
      cache: "no-store",
      signal: AbortSignal.timeout(4000),
      headers: {
        ...(await authorization(pin, lookup, settings, "contents")),
        "User-Agent": "PGArbor-Reviews",
        Accept: "application/vnd.github.raw+json",
      },
    },
  );
  if (response.status !== 200 || !response.body) {
    await response.body?.cancel();
    throw Error("GitHub file unavailable");
  }
  const expected = Buffer.from(sql, "utf8");
  const reader = response.body.getReader();
  const bytes = Buffer.alloc(expected.length);
  let size = 0;
  for (;;) {
    const { done, value } = await reader.read();
    if (done) return size === expected.length && bytes.equals(expected);
    if (size + value.length > expected.length) {
      await reader.cancel();
      return false;
    }
    bytes.set(value, size);
    size += value.length;
  }
}
