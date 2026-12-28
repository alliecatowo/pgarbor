// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
import { randomBytes } from "node:crypto";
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
