-- Replace the example catalog, schema, and governed volume. Run as one streaming job.
CREATE OR REFRESH STREAMING TABLE pgarbor_activity
AS SELECT * FROM STREAM read_files(
  '/Volumes/operations/telemetry/pgarbor/',
  format => 'json',
  schema => 'version INT, start BIGINT, end BIGINT, action STRING, outcome STRING, operations BIGINT, total_ms BIGINT'
);
