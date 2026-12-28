-- SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
CREATE TABLE preview_import (
  preview TEXT PRIMARY KEY REFERENCES cloud_preview(id) ON DELETE CASCADE,
  head TEXT NOT NULL CHECK(length(head)=40),
  files TEXT NOT NULL CHECK(length(CAST(files AS BLOB))<=32768)
);
