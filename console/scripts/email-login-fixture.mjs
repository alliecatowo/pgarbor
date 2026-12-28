// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { randomBytes } from "node:crypto";
import worker from "../free/worker.mjs";
import { db, env } from "./cloud-test-db.mjs";
export { db, env };
env.DB.exec = (sql) => db.exec(sql);
const prepare = env.DB.prepare;
env.DB.prepare = (sql) => ({
  ...prepare(sql),
  bind: (...args) => {
    const bound = prepare(sql).bind(...args);
    return {
      ...bound,
      all: () => ({
        ...bound.all(),
        meta: db
          .prepare(
            "SELECT changes() AS changes,last_insert_rowid() AS last_row_id",
          )
          .get(),
      }),
    };
  },
});
Object.assign(env, {
  ORIGIN: "https://pgarbor.vercel.app",
  GATEWAY: "local",
  AUTH_SECRET: randomBytes(32).toString("hex"),
});

export function browser() {
  const cookies = new Map();
  return async (path, body, owner, revision) => {
    const headers = new Headers({
      "content-type": "application/json",
      origin: env.ORIGIN,
      "x-pgarbor-gateway": env.GATEWAY,
      "x-pgarbor-client": "127.0.0.1",
    });
    if (revision !== undefined) headers.set("x-revision", String(revision));
    if (owner) headers.set("x-workspace-owner", owner);
    if (cookies.size) headers.set("cookie", [...cookies.values()].join("; "));
    const res = await worker.fetch(
      new Request(env.ORIGIN + "/api/free/" + path, {
        method: body ? "POST" : "GET",
        headers,
        body: body && JSON.stringify(body),
      }),
      env,
    );
    for (const line of res.headers.getSetCookie()) {
      const first = line.split(";")[0],
        name = first.split("=")[0];
      if (first.endsWith("=")) cookies.delete(name);
      else cookies.set(name, first);
    }
    return res;
  };
}
