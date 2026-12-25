-- Private pilot. Install after Better Auth and Graphile Worker.
BEGIN;
CREATE TABLE IF NOT EXISTS pga_projects (
  id uuid PRIMARY KEY,
  team text NOT NULL REFERENCES "team"(id) ON DELETE RESTRICT,
  name text NOT NULL CHECK (length(name) BETWEEN 1 AND 60),
  creator text NOT NULL,
  template text NOT NULL CHECK (template IN ('blank','orchard','copy')),
  source uuid,
  status text NOT NULL DEFAULT 'queued' CHECK (status IN ('queued','ready','failed')),
  created_at timestamptz NOT NULL DEFAULT now(),
  finished_at timestamptz,
  image bytea,
  UNIQUE(team,name),
  UNIQUE(team,id),
  FOREIGN KEY(team,source) REFERENCES pga_projects(team,id),
  CHECK ((template='copy')=(source IS NOT NULL)),
  CHECK ((status='ready')=(image IS NOT NULL)),
  CHECK (octet_length(image) BETWEEN 1 AND 4000000)
);
CREATE TABLE IF NOT EXISTS pga_events (
  team text NOT NULL,
  project uuid NOT NULL,
  actor text NOT NULL,
  action text NOT NULL,
  at timestamptz NOT NULL DEFAULT now(),
  FOREIGN KEY(team,project) REFERENCES pga_projects(team,id)
);
CREATE INDEX IF NOT EXISTS pga_recent ON pga_events(team,at DESC);
COMMIT;
