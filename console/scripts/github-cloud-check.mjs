// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import assert from "node:assert/strict";
import { generateKeyPair, SignJWT } from "jose";
import { verifyJob } from "../free/github.mjs";
const { privateKey, publicKey } = await generateKeyPair("RS256");
const rule = {
  id: crypto.randomUUID(),
  repository: "studio/api",
  repository_id: "30",
  repository_owner_id: "15",
};
const origin = "https://pgarbor.vercel.app";
const payload = {
  repository: rule.repository,
  repository_id: rule.repository_id,
  repository_owner_id: rule.repository_owner_id,
  environment: "pgarbor-cloud",
  event_name: "workflow_dispatch",
  sub: "repo:studio@15/api@30:environment:pgarbor-cloud",
  iss: "https://token.actions.githubusercontent.com",
  aud: origin + "/api/free/github/query#" + rule.id,
  ref: "refs/heads/main",
  workflow_ref:
    "studio/api/.github/workflows/pgarbor-cloud.yml@refs/heads/main",
  run_id: "55",
  run_attempt: "1",
};
const verify = async (change = {}, expires = "5m") =>
  verifyJob(
    await new SignJWT({ ...payload, ...change })
      .setIssuedAt()
      .setNotBefore("0s")
      .setExpirationTime(expires)
      .setJti("test-job")
      .setProtectedHeader({ alg: "RS256" })
      .sign(privateKey),
    rule,
    origin,
    async () => publicKey,
  );
assert.equal((await verify()).id, "test-job");
assert.equal(
  (await verify({ sub: "repo:studio/api:environment:pgarbor-cloud" })).id,
  "test-job",
);
for (const change of [
  { environment: "other" },
  { event_name: "pull_request" },
  { ref: "refs/heads/feature" },
  { repository_id: "31" },
  { repository_owner_id: "9" },
  { sub: "other" },
  { workflow_ref: "other" },
  { job_workflow_ref: "other" },
  { iss: "https://example.com" },
  { aud: [payload.aud] },
  { aud: origin },
]) {
  assert.equal(await verify(change), undefined);
}
assert.equal(await verify({}, "15m"), undefined);
console.log(
  "GitHub OIDC workflow pins, audience, environment, subject and lifetime passed",
);
