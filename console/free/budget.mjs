// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
// An in-flight request from yesterday must never reset today's allowance.
export const reserveSuffix = `ON CONFLICT(owner) DO UPDATE SET day=excluded.day,scope=excluded.scope,trace=excluded.trace,
   used=CASE WHEN day=excluded.day THEN used+1 ELSE 1 END
   WHERE day<excluded.day OR (day=excluded.day AND used<120) RETURNING used,trace`;
export const reserveQuery =
  "INSERT INTO query_budget(owner,day,used,scope,trace) SELECT owner,?,1,?,lower(hex(randomblob(16))) FROM workspace WHERE owner=? AND revision=? " +
  reserveSuffix;
