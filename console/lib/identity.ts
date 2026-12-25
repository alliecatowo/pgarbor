// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { genericOAuth } from "better-auth/plugins/generic-oauth";
import { decodeJwt } from "jose";

type Settings = Record<string, string | undefined>;

export function identityProvider(e: Settings = process.env) {
  const {
    PGARBOR_OIDC_ISSUER: issuer,
    PGARBOR_OIDC_CLIENT_ID: id,
    PGARBOR_OIDC_CLIENT_SECRET: secret,
  } = e;
  if ([issuer, id, secret].every((v) => v === undefined))
    return e.GITHUB_CLIENT_ID && e.GITHUB_CLIENT_SECRET ? "github" : null;
  // Partial workforce configuration must never silently enable GitHub login.
  return id?.trim() && secret?.trim() && validIssuer(issuer)
    ? "workforce"
    : null;
}
export function validIssuer(issuer: string | undefined) {
  if (!issuer || !URL.canParse(issuer)) return false;
  const url = new URL(issuer);
  if (
    url.protocol !== "https:" ||
    url.username ||
    url.password ||
    url.search ||
    url.hash ||
    (issuer !== url.origin && issuer !== url.origin + url.pathname)
  )
    return false;
  return true;
}

export function workforce(e: Settings = process.env) {
  if (identityProvider(e) !== "workforce")
    throw Error("Configure workforce identity first");
  const issuer = e.PGARBOR_OIDC_ISSUER!;
  return genericOAuth({
    config: [
      {
        providerId: "workforce",
        clientId: e.PGARBOR_OIDC_CLIENT_ID!,
        clientSecret: e.PGARBOR_OIDC_CLIENT_SECRET!,
        discoveryUrl:
          issuer.replace(/\/$/, "") + "/.well-known/openid-configuration",
        scopes: ["openid", "email", "profile"],
        pkce: true,
        requireIdTokenVerification: true,
        requireEmailVerification: true,
        disableProviderLogout: true,
        // Better Auth verifies the signature, audience and nonce before resolving
        // the account. Require verified email in that same token on every login.
        accountSubject: ({ tokens, profile }) => {
          if (!tokens.idToken) return "";
          const claims = decodeJwt(tokens.idToken);
          if (
            claims.iss !== issuer ||
            !claims.sub ||
            claims.sub !== profile.sub ||
            claims.email_verified !== true ||
            !claims.email ||
            claims.email !== profile.email
          )
            return "";
          return JSON.stringify([issuer, claims.sub]);
        },
      },
    ],
  });
}
