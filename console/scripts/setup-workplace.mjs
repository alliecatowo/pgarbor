// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { spawnSync } from "node:child_process";
import { registry } from "../free/workplace.mjs";
function wrangler(args, input) {
  const result = spawnSync("wrangler", args, {
    cwd: new URL("../free/", import.meta.url),
    env: {
      ...process.env,
      CLOUDFLARE_ACCOUNT_ID: "b5a5597b0747d132aa369ff7e5739966",
      WRANGLER_LOG_SANITIZE: "true",
    },
    timeout: 45000,
    encoding: "utf8",
    input,
    stdio: "pipe",
  });
  if (result.status !== 0) throw Error();
  return result.stdout;
}
export async function checkRegistry(input) {
  const providers = registry({ WORKPLACE_OIDC: input });
  if (!providers.size || Buffer.byteLength(input) > 5000) throw Error();
  for (const config of providers.values()) {
    const issuer = config.issuer;
    const response = await fetch(
      issuer.replace(/\/$/, "") + "/.well-known/openid-configuration",
      { redirect: "error", signal: AbortSignal.timeout(8000) },
    );
    if (!response.ok) throw Error();
    const data = await response.json();
    if (
      data.issuer !== issuer ||
      !data.id_token_signing_alg_values_supported?.some((alg) =>
        ["RS256", "ES256", "PS256"].includes(alg),
      ) ||
      (data.code_challenge_methods_supported &&
        !data.code_challenge_methods_supported.includes("S256")) ||
      (data.token_endpoint_auth_methods_supported &&
        !data.token_endpoint_auth_methods_supported.includes(
          "client_secret_post",
        ))
    )
      throw Error();
    for (const endpoint of [
      data.authorization_endpoint,
      data.token_endpoint,
      data.jwks_uri,
    ]) {
      const url = new URL(endpoint);
      if (
        url.origin !== new URL(issuer).origin ||
        url.username ||
        url.password ||
        url.hash
      )
        throw Error();
    }
  }
  return providers;
}
if (import.meta.main) {
  let message =
    "Pipe a complete registry from your secret manager. Use --apply for the first install or --replace for an existing registry.";
  try {
    const args = process.argv.slice(2);
    if (
      process.stdin.isTTY ||
      args.length > 1 ||
      (args.length && !["--apply", "--replace"].includes(args[0]))
    )
      throw Error();
    let input = "";
    for await (const chunk of process.stdin.setEncoding("utf8")) {
      input += chunk;
      if (input.length > 20000) throw Error();
    }
    message =
      "Check the provider list, HTTPS discovery, issuer, endpoints, signing algorithms and PKCE support.";
    const providers = await checkRegistry(input.trim());
    for (const { providerId } of providers.values())
      console.log(
        "Callback",
        "https://pgarbor.vercel.app/api/free/callback/" + providerId,
      );
    console.log(
      "Verified provider metadata for",
      providers.size,
      "organization(s).",
    );
    if (args.length) {
      message =
        "Verify Cloudflare access, migration 0008 and each organization ID.";
      const results = JSON.parse(
        wrangler([
          "d1",
          "execute",
          "pgarbor-free",
          "--remote",
          "--json",
          "--command",
          "SELECT id FROM cloud_org WHERE EXISTS (SELECT 1 FROM sqlite_master WHERE type='table' AND name='workplace')",
        ]),
      );
      for (const { org } of providers.values())
        if (!results[0].results.some((row) => row.id === org)) throw Error();
      message =
        "Check the production Worker and use --replace only for a complete replacement registry.";
      const names = JSON.parse(
        wrangler(["secret", "list", "--name", "pgarbor-free"]),
      ).map((key) => key.name);
      if (
        !names.includes("AUTH_SECRET") ||
        !names.includes("GATEWAY") ||
        names.includes("WORKPLACE_OIDC") !== (args[0] === "--replace")
      )
        throw Error();
      message =
        "Installation failed. Inspect the Worker secret names before retrying.";
      wrangler(
        ["secret", "bulk", "--name", "pgarbor-free"],
        JSON.stringify({ WORKPLACE_OIDC: input.trim() }),
      );
      console.log(
        "Installed the workplace registry. Verify each sign-in with an assigned test user.",
      );
    }
  } catch {
    console.error(message);
    process.exitCode = 1;
  }
}
