// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { createRemoteJWKSet, decodeJwt, jwtVerify } from "jose";
const keys = new Map();
const field = (v, pattern) => typeof v === "string" && pattern.test(v);
const deployment = /^dpl_[a-zA-Z0-9]{8,64}$/;
export function validVercel(rule, preview) {
  return (
    field(rule?.team, /^[a-z0-9][a-z0-9-]{0,62}$/) &&
    field(rule.team_id, /^team_[a-zA-Z0-9]{8,64}$/) &&
    field(rule.project_id, /^prj_[a-zA-Z0-9]{8,64}$/) &&
    (preview
      ? field(rule.deployment_id, deployment)
      : rule.deployment_id === undefined) &&
    Object.keys(rule).every((k) =>
      ["team", "team_id", "project_id", "deployment_id"].includes(k),
    )
  );
}
// Parse the audience solely as a lookup hint. Only a saved grant selects
// the issuer, and the signed audience must match the grant exactly.
export function lookupVercel(token, origin) {
  try {
    const { aud } = decodeJwt(token);
    const prefix = origin + "/api/free/sql/";
    if (
      typeof aud === "string" &&
      aud.startsWith(prefix) &&
      /^[0-9a-f-]{36}$/.test(aud.slice(prefix.length))
    )
      return "vercel:" + aud.slice(prefix.length);
  } catch {
    return;
  }
}
export async function verifyVercel(token, origin, key) {
  try {
    const rule = JSON.parse(key.vercel);
    if (!validVercel(rule, key.preview)) return false;
    const issuer = "https://oidc.vercel.com/" + rule.team;
    const audience = origin + "/api/free/sql/" + key.id;
    const environment = key.preview ? "preview" : "production";
    if (!keys.has(issuer)) {
      if (keys.size >= 64) keys.delete(keys.keys().next().value);
      keys.set(
        issuer,
        createRemoteJWKSet(new URL(issuer + "/.well-known/jwks"), {
          timeoutDuration: 4000,
        }),
      );
    }
    const { payload: p } = await jwtVerify(token, keys.get(issuer), {
      issuer,
      audience,
      algorithms: ["RS256"],
      maxTokenAge: 7200,
      requiredClaims: ["iat", "exp", "sub"],
    });
    return (
      p.aud === audience &&
      p.owner === rule.team &&
      p.owner_id === rule.team_id &&
      p.project_id === rule.project_id &&
      field(p.project, /^[a-zA-Z0-9_.-]{1,100}$/) &&
      p.environment === environment &&
      p.custom_environment_id === undefined &&
      p.sub ===
        "owner:" +
          rule.team +
          ":project:" +
          p.project +
          ":environment:" +
          environment &&
      field(p.deployment_id, deployment) &&
      (!key.preview || p.deployment_id === rule.deployment_id) &&
      Number.isSafeInteger(p.exp) &&
      p.exp > p.iat &&
      p.exp - p.iat <= 7200
    );
  } catch {
    return false;
  }
}
