-- SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
CREATE TABLE arbor_tickets (
  id integer PRIMARY KEY,
  event_id integer NOT NULL REFERENCES arbor_events(id),
  price_usd integer NOT NULL CHECK (price_usd > 0)
);
INSERT INTO arbor_tickets VALUES (101, 1, 25), (102, 1, 25), (103, 1, 35);
