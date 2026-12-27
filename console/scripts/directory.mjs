import assert from "node:assert/strict";
import { DatabaseSync } from "node:sqlite";
import { randomBytes } from "node:crypto";
import { betterAuth } from "better-auth";
import { getMigrations } from "better-auth/db/migration";
import { directory } from "../lib/directory.mjs";
import { identityProvider, socialProviders } from "../lib/identity.ts";
const github = { GITHUB_CLIENT_ID: "id", GITHUB_CLIENT_SECRET: "secret" };
assert.equal(identityProvider({}), null);
assert.equal(identityProvider(github), "github");
const vercel = {
  ...github,
  PGARBOR_VERCEL_CLIENT_ID: "studio",
  PGARBOR_VERCEL_CLIENT_SECRET: "test-fixture",
};
assert.equal(identityProvider(vercel), "vercel");
assert.equal(
  identityProvider({ ...vercel, PGARBOR_VERCEL_CLIENT_SECRET: " " }),
  null,
);
assert.deepEqual(
  socialProviders({ ...vercel, PGARBOR_VERCEL_CLIENT_ID: undefined }),
  {},
);
const federated = {
  VERCEL_ENV: "production",
  PGARBOR_VERCEL_CLIENT_AUTH: "oidc_token",
  PGARBOR_VERCEL_CLIENT_ID: "studio",
};
assert.equal(identityProvider(federated), "vercel");
for (const overrides of [
  { VERCEL_ENV: undefined },
  { VERCEL_ENV: "preview" },
  { PGARBOR_VERCEL_CLIENT_SECRET: "conflict" },
  { PGARBOR_VERCEL_CLIENT_AUTH: "invalid" },
  { PGARBOR_VERCEL_CLIENT_ID: undefined },
])
  assert.equal(
    identityProvider({ ...github, ...federated, ...overrides }),
    null,
  );
assert.equal(identityProvider({ ...vercel, VERCEL_ENV: "preview" }), null);
let calls = 0;
const app = socialProviders(federated, async () => "fixture-" + ++calls).vercel;
assert.equal(calls, 0);
assert.equal(app.clientSecret, undefined);
const exchange = app.tokenEndpointAuth.customizeRequest;
const tokenEndpoint = "https://api.vercel.com/login/oauth/token";
await assert.rejects(
  exchange({
    body: new URLSearchParams(),
    tokenEndpoint: "https://other.invalid",
  }),
);
for (let i = 1; i <= 2; i++) {
  const body = new URLSearchParams("grant_type=authorization_code");
  await exchange({ body, tokenEndpoint });
  assert.deepEqual(Object.fromEntries(body), {
    grant_type: "authorization_code",
    client_id: "studio",
    client_assertion: "fixture-" + i,
    client_assertion_type:
      "urn:vercel:params:oauth:client-assertion-type:oidc-bearer",
  });
}
await assert.rejects(
  socialProviders(
    federated,
    async () => "",
  ).vercel.tokenEndpointAuth.customizeRequest({
    body: new URLSearchParams(),
    tokenEndpoint,
  }),
);
console.log(
  "Production-only Vercel workload authentication and per-exchange credentials passed",
);
const oidc = {
  ...github,
  PGARBOR_OIDC_CLIENT_ID: "id",
  PGARBOR_OIDC_CLIENT_SECRET: "secret",
  PGARBOR_OIDC_ISSUER: "https://id.example.org/realms/studio",
};
assert.deepEqual(socialProviders({ ...vercel, ...oidc }), {});
assert.equal(
  identityProvider({
    ...vercel,
    ...oidc,
    PGARBOR_OIDC_CLIENT_SECRET: undefined,
  }),
  null,
);
assert.equal(identityProvider(oidc), "workforce");
assert.equal(
  identityProvider({ ...oidc, PGARBOR_OIDC_CLIENT_SECRET: undefined }),
  null,
);
for (const issuer of [
  "",
  "http://example.org",
  "https://id.example.org?q=1",
  "https://id.example.org/#foo",
  "https://user@id.example.org",
]) {
  assert.equal(
    identityProvider({ ...oidc, PGARBOR_OIDC_ISSUER: issuer }),
    null,
  );
}
import { directoryForHosts, singleTenantFor } from "../lib/tenants.ts";
const single = {
  ...federated,
  BETTER_AUTH_URL: "https://console.example.org",
  BETTER_AUTH_SECRET: randomBytes(32).toString("hex"),
  DATABASE_URL: "postgres://pgarbor_web@localhost/directory",
};
assert.equal(
  singleTenantFor("Console.example.org", single)?.provider,
  "vercel",
);
for (const host of [null, "preview.example.org", "console.example.org:8443"])
  assert.equal(singleTenantFor(host, single), null);
assert.equal(
  singleTenantFor("console.example.org", {
    ...single,
    BETTER_AUTH_URL: single.BETTER_AUTH_URL + "/path",
  }),
  null,
);
assert.equal(identityProvider({ ...vercel, VERCEL_ENV: "" }), null);
import { canCreate, canRegister, creators } from "../lib/admission.ts";
const person = { email: "lee@example.org", emailVerified: true };
const restricted = creators(
  "Lee@example.org, data+pilot@example.org",
  "workforce",
);
assert.equal(canCreate(restricted, person), true);
assert.equal(canCreate(restricted, { ...person, emailVerified: false }), false);
assert.equal(
  canCreate(restricted, { ...person, email: "data@example.org" }),
  false,
);
assert.equal(canCreate(creators("", "github"), person), false);
assert.equal(canCreate(creators(undefined, "github"), person), true);
assert.equal(
  canCreate(singleTenantFor("console.example.org", single).creators, person),
  false,
);
assert.equal(
  await canRegister(restricted, { ...person, emailVerified: false }, null),
  false,
);
for (const raw of [
  "*@example.org",
  "lee@example.org,",
  "lee",
  "x@y.z,".repeat(100) + "a@b.c",
]) {
  assert.equal(
    singleTenantFor("console.example.org", {
      ...single,
      PGARBOR_ORGANIZATION_CREATORS: raw,
    }),
    null,
  );
}
const hosted = (name) => ({
  BETTER_AUTH_URL: "https://" + name + ".example.org",
  BETTER_AUTH_SECRET: randomBytes(32).toString("hex"),
  DATABASE_URL:
    "postgres://pgarbor_web@db.example.org/" + name + "?sslmode=verify-full",
  PGARBOR_OIDC_CLIENT_ID: "console",
  PGARBOR_OIDC_CLIENT_SECRET: randomBytes(32).toString("hex"),
  PGARBOR_OIDC_ISSUER: "https://issuer.example.org/" + name,
});
const maple = hosted("maple"),
  forest = hosted("forest");
const hosts = (second) => directoryForHosts(JSON.stringify([maple, second]));
assert.equal(hosts(forest).size, 2);
const isolated = hosts({ ...forest, PGARBOR_ORGANIZATION_CREATORS: "" });
assert.equal(isolated.get("maple.example.org").creators, null);
assert.equal(isolated.get("forest.example.org").creators.size, 0);
assert.throws(() => hosts({ ...forest, PGARBOR_ORGANIZATION_CREATORS: "*" }));
console.log(
  "Verified organization creators, closed enrollment and per-directory defaults passed",
);
for (const key of [
  "BETTER_AUTH_URL",
  "BETTER_AUTH_SECRET",
  "PGARBOR_OIDC_ISSUER",
  "DATABASE_URL",
]) {
  assert.throws(() => hosts({ ...forest, [key]: maple[key] }));
}
assert.throws(() =>
  hosts({
    ...forest,
    DATABASE_URL: maple.DATABASE_URL + "&application_name=other",
  }),
);
assert.throws(() =>
  hosts({
    ...forest,
    DATABASE_URL: forest.DATABASE_URL.replace("verify-full", "disable"),
  }),
);
assert.throws(() =>
  hosts({ ...forest, PGARBOR_OIDC_CLIENT_SECRET: undefined }),
);
assert.throws(() =>
  hosts({ ...forest, BETTER_AUTH_URL: forest.BETTER_AUTH_URL + "/other" }),
);
assert.throws(() => directoryForHosts("[]"));
assert.throws(() => directoryForHosts("{"));
console.log("Independent tenant settings and malformed configurations passed");
const database = new DatabaseSync(":memory:");
const opts = {
  database,
  secret: randomBytes(32).toString("hex"),
  baseURL: "http://localhost:3000",
  emailAndPassword: { enabled: true },
  plugins: [directory()],
};
try {
  await (await getMigrations(opts)).runMigrations();
  const login = betterAuth({
    ...opts,
    socialProviders: socialProviders(vercel),
  });
  const { url } = await login.api.signInSocial({
    body: {
      provider: "vercel",
      callbackURL: "/console?teams=open",
      disableRedirect: true,
    },
  });
  const authorization = new URL(url);
  assert.equal(
    authorization.origin + authorization.pathname,
    "https://vercel.com/oauth/authorize",
  );
  assert.equal(
    authorization.searchParams.get("redirect_uri"),
    opts.baseURL + "/api/auth/callback/vercel",
  );
  assert.equal(authorization.searchParams.get("code_challenge_method"), "S256");
  assert.ok(authorization.searchParams.get("state"));
  assert.deepEqual(authorization.searchParams.get("scope").split(" ").sort(), [
    "email",
    "openid",
    "profile",
  ]);
  console.log("Vercel sign-in redirect, scopes, callback and PKCE passed");
  const appLogin = betterAuth({
    ...opts,
    socialProviders: socialProviders(federated, async () => "fixture-workload"),
  });
  const start = await appLogin.api.signInSocial({
    body: {
      provider: "vercel",
      callbackURL: "/console?teams=open",
      disableRedirect: true,
    },
    asResponse: true,
  });
  const redirect = new URL((await start.json()).url);
  const mockCallback = new URL(redirect.searchParams.get("redirect_uri"));
  mockCallback.searchParams.set("state", redirect.searchParams.get("state"));
  mockCallback.searchParams.set("code", "test-fixture");
  const realFetch = globalThis.fetch;
  const visited = [];
  try {
    // Exercise the installed provider end to end against synthetic responses.
    globalThis.fetch = async (input, init) => {
      const request = new Request(input, init);
      visited.push(request.url);
      if (request.url === tokenEndpoint) {
        const body = new URLSearchParams(await request.text());
        assert.equal(body.get("client_assertion"), "fixture-workload");
        assert.equal(body.has("client_secret"), false);
        assert.equal(body.get("client_id"), "studio");
        assert.ok(body.get("code_verifier"));
        return Response.json({
          access_token: "fixture-access",
          token_type: "Bearer",
          expires_in: 300,
        });
      }
      assert.equal(request.url, "https://api.vercel.com/login/oauth/userinfo");
      return Response.json({
        sub: "local-id",
        name: "Test user",
        email: "fixture@example.org",
        email_verified: true,
      });
    };
    const callback = await appLogin.handler(
      new Request(mockCallback, {
        headers: {
          cookie: start.headers
            .getSetCookie()
            .map((c) => c.split(";")[0])
            .join("; "),
        },
      }),
    );
    assert.deepEqual(visited, [
      tokenEndpoint,
      "https://api.vercel.com/login/oauth/userinfo",
    ]);
    assert.equal(callback.headers.get("location"), "/console?teams=open");
    const signedIn = await appLogin.api.getSession({
      headers: new Headers({
        cookie: callback.headers
          .getSetCookie()
          .map((c) => c.split(";")[0])
          .join("; "),
      }),
    });
    assert.equal(signedIn.user.email, "fixture@example.org");
    assert.equal(signedIn.user.emailVerified, true);
    assert.ok(!signedIn.session.activeOrganizationId);
    console.log(
      "Vercel fixture callback, verified identity and console return passed",
    );
  } finally {
    globalThis.fetch = realFetch;
  }
  const { api } = betterAuth(opts);
  async function fixture(name) {
    const res = await api.signUpEmail({
      body: {
        email: name + "@example.org",
        name,
        password: randomBytes(20).toString("hex"),
      },
      asResponse: true,
    });
    assert.equal(res.status, 200);
    return new Headers({
      cookie: res.headers
        .getSetCookie()
        .map((c) => c.split(";")[0])
        .join("; "),
    });
  }
  const headers = await fixture("owner");
  const second = await fixture("second");
  const org = await api.createOrganization({
    body: { name: "Maple", slug: "maple" },
    headers,
  });
  const team = await api.createTeam({
    body: { organizationId: org.id, name: "Data" },
    headers,
  });
  const query = { organizationId: org.id };
  assert.ok(
    (await api.listOrganizationTeams({ query, headers })).some(
      (t) => t.id === team.id,
    ),
  );
  assert.deepEqual(await api.listOrganizations({ headers: second }), []);
  assert.deepEqual(
    (await api.listOrganizations({ headers })).map((o) => o.name),
    ["Maple"],
  );
  const invite = () =>
    api.createInvitation({
      headers,
      body: {
        organizationId: org.id,
        email: "second@example.org",
        role: "member",
        teamId: team.id,
      },
    });
  const invitation = await invite();
  const body = { invitationId: invitation.id };
  const accept = () => api.acceptInvitation({ headers: second, body });
  const forbidden = (e) => e.statusCode === 403 || e.status === "FORBIDDEN";
  await assert.rejects(accept, forbidden);
  await assert.rejects(api.listUserInvitations({ headers: second }), forbidden);
  database
    .prepare("UPDATE user SET emailVerified=1 WHERE email=?")
    .run("second@example.org");
  assert.equal(
    (await api.listUserInvitations({ headers: second }))[0].organizationName,
    "Maple",
  );
  const third = await fixture("third");
  database
    .prepare("UPDATE user SET emailVerified=1 WHERE email=?")
    .run("third@example.org");
  await assert.rejects(
    api.acceptInvitation({ headers: third, body }),
    forbidden,
  );
  await api.rejectInvitation({ headers: second, body });
  assert.deepEqual(await api.listUserInvitations({ headers: second }), []);
  await assert.rejects(accept);
  const fresh = await invite();
  await api.acceptInvitation({
    headers: second,
    body: { invitationId: fresh.id },
  });
  assert.ok(
    (await api.listUserTeams({ headers: second })).some(
      (t) => t.id === team.id,
    ),
  );
  await assert.rejects(
    api.createInvitation({
      headers: second,
      body: {
        organizationId: org.id,
        email: "third@example.org",
        role: "member",
      },
    }),
  );
  console.log(
    "Verified recipient, decline, team enrollment and member permissions passed",
  );
  console.log(
    "Better Auth directory, team creation and separate accounts passed",
  );
} finally {
  database.close();
}
