import assert from "node:assert/strict";
import { DatabaseSync } from "node:sqlite";
import { randomBytes } from "node:crypto";
import { betterAuth } from "better-auth";
import { getMigrations } from "better-auth/db/migration";
import { directory } from "../lib/directory.mjs";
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
  console.log(
    "Better Auth directory, team creation and separate accounts passed",
  );
} finally {
  database.close();
}
