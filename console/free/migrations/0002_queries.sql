-- SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
CREATE TABLE query_budget (
  owner TEXT PRIMARY KEY REFERENCES user(id) ON DELETE CASCADE,
  day TEXT NOT NULL,
  used INTEGER NOT NULL
);
