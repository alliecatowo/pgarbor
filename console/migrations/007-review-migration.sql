-- Optional UTF-8 script, removed with the review. Never executed by a service.
ALTER TABLE public.pga_reviews ADD COLUMN IF NOT EXISTS migration_sql text
  CHECK (octet_length(migration_sql) BETWEEN 1 AND 32768);
