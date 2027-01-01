// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import assert from "node:assert/strict";
import { browser, db } from "./email-login-fixture.mjs";
const call = browser();
assert.equal(
  (
    await call("sign-up/email", {
      username: "interest",
      password: crypto.randomUUID(),
    })
  ).status,
  200,
);
const { owner } = await (await call("me")).json();
const path = "pilot-interest";
const send = (body) => call(path, body, owner);
const sample = {
  action: "save",
  version: null,
  plan: "builder",
  term: "month",
  cents: 1200,
  workflow: "agents",
};
assert.equal((await browser()(path, sample, owner)).status, 401);
assert.equal((await call(path, sample, "alice")).status, 409);
for (const patch of [
  { plan: "constructor" },
  { workflow: "other" },
  { email: "private" },
  { version: 42 },
  { term: "weekly" },
])
  assert.equal((await send({ ...sample, ...patch })).status, 400);
assert.equal((await send({ ...sample, cents: 1 })).status, 409);
assert.deepEqual(await (await send(null)).json(), { interest: null });
const { interest } = await (await send(sample)).json();
assert.equal(interest.cents, 1200);
assert.equal((await send(sample)).status, 409);
const updated = await (
  await send({
    ...sample,
    version: interest.version,
    plan: "team",
    term: "year",
    cents: 29000,
  })
).json();
assert.equal(updated.interest.cents, 29000);
assert.notEqual(interest.version, updated.interest.version);
assert.equal(
  (await send({ action: "withdraw", version: interest.version })).status,
  409,
);
assert.equal(
  (await send({ ...sample, version: interest.version })).status,
  409,
);
const read = await send(null);
assert.match(read.headers.get("cache-control"), /no-store/);
assert.deepEqual(await read.json(), updated);
assert.deepEqual(
  await (
    await send({ action: "withdraw", version: updated.interest.version })
  ).json(),
  { interest: null },
);
assert.equal((await send(sample)).status, 200);
assert.equal(
  (await send({ action: "withdraw", version: updated.interest.version }))
    .status,
  409,
);
db.prepare("DELETE FROM user WHERE id=?").run(owner);
assert.equal(db.prepare("SELECT count(*) n FROM pilot_interest").get().n, 0);
console.log(
  "Pilot interest scope, price, stale tabs, withdrawal and account cascade passed",
);
