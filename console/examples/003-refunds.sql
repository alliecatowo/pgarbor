-- SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
-- One full refund per ticket. Keep the original sale for reconciliation.
CREATE TABLE arbor_refunds (
  ticket_id integer PRIMARY KEY REFERENCES arbor_tickets(id),
  reason text NOT NULL
);
INSERT INTO arbor_refunds VALUES (101, 'Schedule conflict');
