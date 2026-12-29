// SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
// Only these bundled fixtures may run during playground initialization.
export const starters = [
  {
    id: "subscriptions",
    name: "Subscriptions",
    question: "What would a seat price change earn?",
    description:
      "Three workspaces pay by the seat. Count active seats by plan and leave paused accounts out of monthly revenue.",
    action: "Raise Team to $16",
    tables: ["plans", "workspaces"],
    seed: `CREATE TABLE plans (
  id int PRIMARY KEY, name text, monthly_usd int
);
CREATE TABLE workspaces (
  name text PRIMARY KEY, plan_id int REFERENCES plans(id),
  seats int, active boolean
);
INSERT INTO plans VALUES (1,'Solo',8),(2,'Team',12);
INSERT INTO workspaces VALUES
  ('Orbit',2,10,true), ('Ember',2,5,true),
  ('Atlas',1,1,true), ('Moss',2,8,false);`,
    query: `SELECT p.name, SUM(w.seats) AS seats,
       SUM(w.seats * p.monthly_usd) AS monthly_usd
FROM workspaces w JOIN plans p ON p.id = w.plan_id
WHERE w.active
GROUP BY p.name
ORDER BY monthly_usd DESC;`,
    change: "UPDATE plans SET monthly_usd = 16 WHERE name = 'Team';",
  },
  {
    id: "deployments",
    name: "Deployments",
    question: "Which services block the release?",
    description:
      "A release spans three services. Pick the latest build for each service so an old green run can’t hide a new failure.",
    action: "Retry the API build",
    tables: ["builds"],
    seed: `CREATE TABLE builds (
  id int PRIMARY KEY, service text, outcome text
);
INSERT INTO builds VALUES
  (1,'api','passed'), (2,'web','failed'),
  (3,'api','failed'), (4,'web','passed'),
  (5,'worker','passed');`,
    query: `WITH ranked AS (
  SELECT service, outcome,
         ROW_NUMBER() OVER (
           PARTITION BY service ORDER BY id DESC
         ) AS position
  FROM builds
)
SELECT service, outcome FROM ranked
WHERE position = 1
ORDER BY service;`,
    change: "INSERT INTO builds VALUES (6,'api','passed');",
  },
  {
    id: "fulfillment",
    name: "Fulfillment",
    question: "Can every order ship today?",
    description:
      "A bike shop has three products and four reservations. Check how many units are left after packing, including items with no orders.",
    action: "Receive 10 lights",
    tables: ["stock", "reservations"],
    seed: `CREATE TABLE stock (
  sku text PRIMARY KEY, on_hand int
);
CREATE TABLE reservations (
  id int PRIMARY KEY, sku text REFERENCES stock(sku),
  units int
);
INSERT INTO stock VALUES
  ('light',8), ('bell',15), ('lock',6);
INSERT INTO reservations VALUES
  (1,'light',5), (2,'light',7),
  (3,'bell',9), (4,'bell',2);`,
    query: `SELECT s.sku,
       s.on_hand - COALESCE(SUM(r.units), 0) AS remaining
FROM stock s LEFT JOIN reservations r ON s.sku = r.sku
GROUP BY s.sku, s.on_hand
ORDER BY s.sku;`,
    change: "UPDATE stock SET on_hand = 18 WHERE sku = 'light';",
  },
];
export type Starter = (typeof starters)[number];
