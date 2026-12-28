// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import assert from "node:assert/strict";
import { setup } from "./setup-github-login.mjs";
for (const login of ["other", "alliecatowo"]) {
  let conversions = 0,
    saved;
  const { url, server } = await setup(
    async (endpoint, options) => {
      assert.equal(
        endpoint,
        "https://api.github.com/app-manifests/fixture1234/conversions",
      );
      assert.equal(options.method, "POST");
      conversions++;
      return Response.json({
        owner: { login },
        permissions: { metadata: "read" },
        events: [],
        client_id: "fixture",
        client_secret: "secret",
        pem: "unused",
        webhook_secret: "unused",
      });
    },
    (data) => {
      saved = data;
    },
  );
  try {
    const page = await fetch(url);
    const html = await page.text();
    const cookie = page.headers.get("set-cookie").split(";")[0];
    const state = html.match(/state=([a-f0-9]+)/)[1];
    const manifest = JSON.parse(html.match(/value='([^']+)'/)[1]);
    assert.deepEqual(manifest.callback_urls, [
      "https://pgarbor.vercel.app/api/free/callback/github",
    ]);
    assert.equal(manifest.url, "https://pgarbor.vercel.app");
    assert.deepEqual(manifest.hook_attributes, {
      url: "https://pgarbor.vercel.app/api/github/hooks",
      active: false,
    });
    assert.deepEqual(manifest.default_permissions, {});
    const callback = manifest.redirect_url + "?code=fixture1234&state=";
    assert.equal((await fetch(callback + state)).status, 403);
    assert.equal(
      (await fetch(callback + "wrong", { headers: { cookie } })).status,
      403,
    );
    assert.equal(conversions, 0);
    const result = await fetch(callback + state, { headers: { cookie } });
    assert.equal(conversions, 1);
    assert.equal(result.status, login === "other" ? 502 : 200);
    assert.deepEqual(
      saved,
      login === "other"
        ? undefined
        : { GITHUB_CLIENT_ID: "fixture", GITHUB_CLIENT_SECRET: "secret" },
    );
    assert(!(await result.text()).includes("fixture"));
  } finally {
    server.close();
  }
}
console.log(
  "GitHub registration browser binding, state, owner and credential allowlist passed",
);
