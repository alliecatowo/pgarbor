import assert from "node:assert/strict";
import { DatabaseSync } from "node:sqlite";
import { randomBytes } from "node:crypto";
import { betterAuth } from "better-auth";
import { getMigrations } from "better-auth/db/migration";
import { directory } from "../lib/directory.mjs";
import { identityProvider } from "../lib/identity.ts";
const github = { GITHUB_CLIENT_ID: "id", GITHUB_CLIENT_SECRET: "secret" };
assert.equal(identityProvider({}), null);
assert.equal(identityProvider(github), "github");
const oidc = {
  ...github,
  PGARBOR_OIDC_CLIENT_ID: "id",
  PGARBOR_OIDC_CLIENT_SECRET: "secret",
  PGARBOR_OIDC_ISSUER: "https://id.example.org/realms/studio",
};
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
import { directoryForHosts } from "../lib/tenants.ts";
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
