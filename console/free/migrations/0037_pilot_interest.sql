-- SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
-- One revocable signal per personal account. No contacts or project data.
CREATE TABLE pilot_interest (
  owner TEXT PRIMARY KEY NOT NULL REFERENCES user(id) ON DELETE CASCADE,
  version TEXT NOT NULL,
  plan TEXT NOT NULL CHECK(plan IN ('builder','team')),
  term TEXT NOT NULL CHECK(term IN ('month','year')),
  cents INTEGER NOT NULL CHECK(cents>0),
  workflow TEXT NOT NULL CHECK(workflow IN ('previews','agents','recovery','teams')),
  updated INTEGER NOT NULL DEFAULT (unixepoch())
);
