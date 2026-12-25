// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { createAppAuth } from "@octokit/auth-app";
import { request as octokit } from "@octokit/request";

export type Rule = {
  repository: string;
  repository_id: string;
  repository_owner_id: string;
  installation_id?: string;
};
export type Pin = Rule & { number: number; sha: string };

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
    permissions: { pull_requests: "read" },
  });
  if (
    !result.token ||
    result.permissions?.pull_requests !== "read" ||
    result.repositoryIds?.length !== 1 ||
    String(result.repositoryIds[0]) !== pin.repository_id
  )
    throw Error("Unexpected installation scope");
  return { Authorization: "Bearer " + result.token };
}
export async function resolve(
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
    pull.state !== "open" ||
    repo?.full_name?.toLowerCase() !== pin.repository ||
    String(repo.id) !== pin.repository_id ||
    String(repo.owner?.id) !== pin.repository_owner_id ||
    pull.head?.repo?.id !== repo.id ||
    !/^([0-9a-f]{40})$/.test(pull.head.sha) ||
    (pin.sha && pin.sha !== pull.head.sha)
  )
    return null;
  return { ...pin, sha: pull.head.sha };
}
