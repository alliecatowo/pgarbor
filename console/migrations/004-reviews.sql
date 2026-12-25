-- Temporary links are deliberately excluded from snapshot recovery.
CREATE TABLE IF NOT EXISTS pga_reviews (
  id uuid PRIMARY KEY,
  team text NOT NULL,
  project uuid NOT NULL,
  creator text NOT NULL,
  pins jsonb NOT NULL CHECK (jsonb_array_length(pins) BETWEEN 1 AND 5),
  expires timestamptz NOT NULL DEFAULT (now() + interval '24 hours'),
  FOREIGN KEY(team,project) REFERENCES pga_projects(team,id)
);
CREATE INDEX IF NOT EXISTS pga_reviews_team ON pga_reviews(team,expires);
