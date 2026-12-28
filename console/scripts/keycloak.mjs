// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { execFileSync } from "node:child_process";
import { randomBytes } from "node:crypto";
import { readFile, writeFile, chmod } from "node:fs/promises";
import { setTimeout as delay } from "node:timers/promises";
import { getCACertificates, setDefaultCACertificates } from "node:tls";
import { expect } from "@playwright/test";

// Keycloak 26.8.4. Isolated test realm, no host-mounted directories or admin login.
const image =
  "quay.io/keycloak/keycloak@sha256:d6fa62cdbf02f731d58ecc23d26dc90d3696a7bd839d6452189ad19b454bb165";
export async function keycloak(file, origin, secondOrigin, cloud = false) {
  const docker = (...args) =>
    execFileSync("docker", args, { encoding: "utf8", timeout: 180000 }).trim();
  const secret = randomBytes(32).toString("hex");
  const password = randomBytes(24).toString("hex");
  const clientId = "pgarbor-console";
  const realm = {
    realm: "studio",
    enabled: true,
    registrationAllowed: false,
    clients: [
      {
        clientId,
        secret,
        enabled: true,
        protocol: "openid-connect",
        publicClient: false,
        standardFlowEnabled: true,
        directAccessGrantsEnabled: false,
        redirectUris: [
          origin +
            (cloud
              ? "/api/free/callback/sso-studio"
              : "/api/auth/callback/workforce"),
        ],
        attributes: { "pkce.code.challenge.method": "S256" },
      },
    ],
    users: ["lee", "guest", "cancel"].map((username) => ({
      username,
      email: username + "@example.org",
      firstName: "Lee",
      lastName: "River",
      enabled: true,
      emailVerified: username !== "guest",
      credentials: [{ type: "password", value: password, temporary: false }],
    })),
  };
  await writeFile(file("studio-realm.json"), JSON.stringify(realm));
  const secondSecret = randomBytes(32).toString("hex");
  await writeFile(
    file("forest-realm.json"),
    JSON.stringify({
      ...realm,
      realm: "forest",
      clients: [
        {
          ...realm.clients[0],
          secret: secondSecret,
          redirectUris: [
            secondOrigin +
              (cloud
                ? "/api/free/callback/sso-forest"
                : "/api/auth/callback/workforce"),
          ],
        },
      ],
    }),
  );
  execFileSync(
    "openssl",
    [
      "req",
      "-newkey",
      "rsa:2048",
      "-nodes",
      "-x509",
      "-days",
      "1",
      "-subj",
      "/CN=localhost",
      "-addext",
      "subjectAltName=IP:127.0.0.1",
      "-keyout",
      file("kc.key"),
      "-out",
      file("kc.pem"),
    ],
    { stdio: "ignore" },
  );
  const roots = getCACertificates();
  const container = docker(
    "create",
    "--rm",
    "-p",
    "127.0.0.1::8443",
    "--entrypoint",
    "/bin/bash",
    image,
    "-ec",
    'mkdir -p /opt/keycloak/data/import && cp /tmp/*-realm.json /opt/keycloak/data/import/ && exec /opt/keycloak/bin/kc.sh "$@"',
    "kc",
    "start-dev",
    "--import-realm",
    "--https-certificate-file=/tmp/kc.pem",
    "--https-certificate-key-file=/tmp/kc.key",
    "--http-enabled=false",
    "--hostname-strict=false",
  );
  const stop = () => {
    setDefaultCACertificates(roots);
    docker("rm", "-f", container);
  };
  try {
    for (const name of [
      "kc.pem",
      "kc.key",
      "studio-realm.json",
      "forest-realm.json",
    ]) {
      // Files live inside a private mkdtemp directory. The container reads them as uid 1000.
      await chmod(file(name), 0o644);
      docker("cp", file(name), container + ":/tmp/" + name);
    }
    setDefaultCACertificates([
      ...roots,
      await readFile(file("kc.pem"), "utf8"),
    ]);
    docker("start", container);
    const issuer =
      "https://" + docker("port", container, "8443/tcp") + "/realms/studio";
    for (let i = 0; i < 120; i++) {
      const res = await fetch(issuer + "/.well-known/openid-configuration", {
        signal: AbortSignal.timeout(2000),
      }).catch(() => null);
      if (res?.ok && (await res.json()).issuer === issuer) break;
      if (i === 119) throw Error("Keycloak discovery unavailable");
      await delay(1000);
    }
    const login = async (view, user, host = origin, separate = false) => {
      const original = view;
      await view.goto(host + "/console");
      const sql = "SELECT 39431 AS kept_in_editor";
      if (separate) {
        await view.locator(".cm-content").first().click();
        await view.keyboard.press("ControlOrMeta+a");
        await view.keyboard.insertText(sql);
        await view.getByRole("button", { name: "Run SQL" }).click();
        await expect(
          view.getByText("39431", { exact: true }).last(),
        ).toBeVisible();
      }
      await view.getByRole("button", { name: "Teams" }).click();
      await expect(
        view.getByText(new URL(host).host, { exact: true }),
      ).toBeVisible();
      await view
        .getByRole("button", { name: "Continue with your organization" })
        .click();
      if (separate) {
        const next = view.context().waitForEvent("page");
        await view.getByRole("button", { name: "Sign in separately" }).click();
        view = await next;
      } else {
        await view.getByRole("button", { name: "Leave and sign in" }).click();
      }
      await view.locator("#username").fill(user);
      expect(new URL(view.url()).origin).toBe(new URL(issuer).origin);
      expect(new URL(view.url()).pathname).toContain(
        host === origin ? "/realms/studio/" : "/realms/forest/",
      );
      await view.locator("#password").fill(password);
      await view.locator("#kc-login").click();
      await view.waitForURL((url) => url.origin === host, { timeout: 20000 });
      if (user === "guest" || user === "cancel")
        await expect(view.getByText(/Sign-in didn’t finish/)).toBeVisible();
      else
        await expect(
          view.getByRole("button", { name: "Sign out" }),
        ).toBeVisible();
      expect(new URL(view.url()).pathname).toBe("/console");
      if (separate) {
        expect(await view.evaluate(() => window.opener === null)).toBe(true);
        await view.close();
        await original.bringToFront();
        const check = original.getByRole("button", { name: "Check sign-in" });
        if (await check.isVisible())
          await check.click({ timeout: 1500 }).catch(() => {});
        await expect(
          original.getByRole("button", { name: "Sign out" }),
        ).toBeVisible();
        await original.getByRole("button", { name: "SQL editor" }).click();
        await expect(original.locator(".cm-content").first()).toHaveText(sql);
        await expect(
          original.getByText("39431", { exact: true }).last(),
        ).toBeVisible();
        await original.getByRole("button", { name: "Teams" }).click();
        console.log(
          "Separate sign-in preserved the original editor and results",
        );
      }
      return (
        await original.request.get(host + "/api/auth/get-session")
      ).json();
    };
    return {
      stop,
      login,
      ...(cloud ? { password } : {}),
      second: {
        PGARBOR_OIDC_ISSUER: issuer.replace(/studio$/, "forest"),
        PGARBOR_OIDC_CLIENT_ID: clientId,
        PGARBOR_OIDC_CLIENT_SECRET: secondSecret,
      },
      env: {
        PGARBOR_OIDC_ISSUER: issuer,
        PGARBOR_OIDC_CLIENT_ID: clientId,
        PGARBOR_OIDC_CLIENT_SECRET: secret,
      },
    };
  } catch (error) {
    stop();
    throw error;
  }
}
