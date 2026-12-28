// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { spawnSync } from "node:child_process";
import { randomBytes } from "node:crypto";
import { createServer } from "node:http";
import { once } from "node:events";
import { setTimeout as delay } from "node:timers/promises";

const site = "https://pgarbor.vercel.app";
const token = () => randomBytes(32).toString("hex");
function wrangler(command, input) {
  const result = spawnSync(
    "wrangler",
    ["secret", command, "--name", "pgarbor-free"],
    {
      cwd: new URL("../free/", import.meta.url),
      env: {
        ...process.env,
        CLOUDFLARE_ACCOUNT_ID: "b5a5597b0747d132aa369ff7e5739966",
        WRANGLER_LOG_SANITIZE: "true",
      },
      encoding: "utf8",
      input,
      timeout: 45000,
      stdio: "pipe",
    },
  );
  if (result.status !== 0) throw Error("Worker secret operation failed");
  return result.stdout;
}
function preflight() {
  const names = JSON.parse(wrangler("list")).map((entry) => entry.name);
  if (
    !names.includes("GATEWAY") ||
    !names.includes("AUTH_SECRET") ||
    names.includes("GITHUB_CLIENT_ID") ||
    names.includes("GITHUB_CLIENT_SECRET")
  )
    throw Error("Unexpected Worker configuration");
}
async function save(secrets) {
  preflight();
  for (let attempt = 0; ; attempt++) {
    try {
      wrangler("bulk", JSON.stringify(secrets));
      return;
    } catch {
      if (attempt === 2) throw Error("Upload failed");
      await delay(3000);
    }
  }
}
export async function setup(exchange = fetch, install = save) {
  const state = token(),
    browser = token(),
    entry = "/" + token(),
    nonce = token();
  let consumed = false;
  const server = createServer(async (req, res) => {
    res.setHeader("Cache-Control", "no-store");
    res.setHeader("Referrer-Policy", "no-referrer");
    res.setHeader(
      "Content-Security-Policy",
      `default-src 'none'; base-uri 'none'; frame-ancestors 'none'; form-action https://github.com 'self'; script-src 'nonce-${nonce}'`,
    );
    const reply = (status, message) => {
      res.writeHead(status, { "Content-Type": "text/plain; charset=utf-8" });
      res.end(message);
    };
    if (consumed || req.method !== "GET" || req.headers.host !== host)
      return reply(403, "Invalid request.");
    if (req.url === entry) {
      const manifest = {
        name: "PGArbor Login",
        url: site,
        public: true,
        redirect_url: origin + "/complete",
        callback_urls: [site + "/api/free/callback/github"],
        hook_attributes: { url: site + "/api/github/hooks", active: false },
        default_permissions: {},
        default_events: [],
      };
      res.writeHead(200, {
        "Content-Type": "text/html; charset=utf-8",
        "Set-Cookie": `registration=${browser}; Path=/complete; HttpOnly; SameSite=Lax; Max-Age=3600`,
      });
      return res.end(
        `<!doctype html><title>PGArbor Login</title><form method="post" action="https://github.com/settings/apps/new?state=${state}"><input type="hidden" name="manifest" value='${JSON.stringify(manifest)}'><button>Continue to GitHub</button></form><script nonce="${nonce}">document.forms[0].submit()</script>`,
      );
    }
    if (!req.url.startsWith("/complete?")) return reply(404, "Unknown path.");
    const params = new URL(req.url, origin).searchParams;
    const code = params.get("code");
    if (
      !req.headers.cookie?.split(/;\s*/).includes("registration=" + browser) ||
      params.get("state") !== state ||
      !code ||
      !/^[A-Za-z0-9_-]{10,256}$/.test(code)
    )
      return reply(403, "Check the registration browser and state.");
    consumed = true;
    res.setHeader(
      "Set-Cookie",
      "registration=; Path=/complete; HttpOnly; Max-Age=0",
    );
    try {
      const response = await exchange(
        "https://api.github.com/app-manifests/" + code + "/conversions",
        {
          method: "POST",
          redirect: "error",
          signal: AbortSignal.timeout(15000),
          headers: {
            accept: "application/vnd.github+json",
            "user-agent": "PGArbor Login setup",
          },
        },
      );
      if (!response.ok) throw Error();
      const { owner, client_id, client_secret, permissions, events } =
        await response.json();
      if (
        owner?.login !== "alliecatowo" ||
        !client_id ||
        !client_secret ||
        !permissions ||
        Object.entries(permissions).some(
          ([k, v]) => k !== "metadata" || v !== "read",
        ) ||
        events?.length
      )
        throw Error();
      await install({
        GITHUB_CLIENT_ID: client_id,
        GITHUB_CLIENT_SECRET: client_secret,
      });
      reply(
        200,
        "PGArbor Login configured. You can close this window and sign in at https://pgarbor.vercel.app/console.",
      );
    } catch {
      reply(
        502,
        "Setup failed. Check GitHub App ownership and permissions and Worker secret names before retrying.",
      );
    } finally {
      server.close();
    }
  });
  server.listen(0, "127.0.0.1");
  await once(server, "listening");
  const host = "127.0.0.1:" + server.address().port,
    origin = "http://" + host;
  const timer = setTimeout(() => server.close(), 3600000);
  timer.unref();
  server.once("close", () => clearTimeout(timer));
  return { url: origin + entry, server };
}
if (import.meta.main) {
  try {
    preflight();
    const { url, server } = await setup();
    console.log("Confirm PGArbor Login as alliecatowo within one hour", url);
    spawnSync(process.platform === "darwin" ? "open" : "xdg-open", [url], {
      timeout: 5000,
    });
    server.on("request", (_, res) =>
      res.on("finish", () => {
        if (
          res.statusCode === 502 ||
          res.getHeader("set-cookie")?.includes("Max-Age=0")
        ) {
          process.exitCode = res.statusCode === 200 ? 0 : 1;
          console.log(
            process.exitCode
              ? "Registration failed. Check app and Worker settings."
              : "Installed GitHub credentials.",
          );
        }
      }),
    );
    process.exitCode = 1;
  } catch {
    console.error(
      "Cannot start setup. Check Wrangler access and confirm the Worker has no GitHub login secrets.",
    );
    process.exitCode = 1;
  }
}
