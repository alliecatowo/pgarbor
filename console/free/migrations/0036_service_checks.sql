-- SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
CREATE TABLE service_check (
  checked INTEGER PRIMARY KEY,
  console INTEGER NOT NULL CHECK(console IN (0,1)),
  gateway INTEGER NOT NULL CHECK(gateway IN (0,1)),
  compute INTEGER NOT NULL CHECK(compute IN (0,1))
);
CREATE TABLE service_report (
  id INTEGER PRIMARY KEY CHECK(id=1),
  samples TEXT NOT NULL
);
