// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
export const reserveQuery =
  "INSERT INTO query_budget(owner,day,used) VALUES(?,date('now'),1) ON CONFLICT(owner) DO UPDATE SET day=excluded.day, used=CASE WHEN day=excluded.day THEN used+1 ELSE 1 END WHERE day<>excluded.day OR used<120 RETURNING used";
