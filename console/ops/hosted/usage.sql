-- SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
-- Databricks SQL. Use a dedicated, trusted Unity Catalog volume directory.
-- Replace the sample path and run these statements in one session.
CREATE OR REPLACE TEMPORARY VIEW pgarbor_usage_source AS
SELECT * FROM read_files(
  '/Volumes/main/usage/pgarbor/pgarbor-usage-*.json',
  format => 'json',
  mode => 'FAILFAST',
  schema => 'version INT, account STRING, day_utc DATE, requests BIGINT, project BIGINT, preview BIGINT, migration BIGINT, github BIGINT, editor BIGINT, review BIGINT, unclassified BIGINT, storage_samples BIGINT, mean_image_bytes BIGINT, peak_image_bytes BIGINT, timed_requests BIGINT, sql_cpu_ms BIGINT, sql_wall_ms BIGINT, transfer_full_day INT, sql_response_bytes BIGINT, file_response_bytes BIGINT, backup_response_bytes BIGINT, monitor_response_bytes BIGINT, api_response_bytes BIGINT'
);

-- Exact repeats collapse. Retain conflicting variants for review.
CREATE OR REPLACE TEMPORARY VIEW pgarbor_usage_review AS
WITH unique_days AS (
  SELECT DISTINCT * FROM pgarbor_usage_source
)
SELECT d.*,
  CASE
    WHEN count(*) OVER (PARTITION BY account, day_utc) > 1 THEN 'conflict'
    WHEN version = 1 AND length(account) = 64 AND day_utc IS NOT NULL
      AND requests BETWEEN 0 AND 120 AND timed_requests BETWEEN 0 AND requests
      AND requests = project + preview + migration + github + editor + review + unclassified
      AND storage_samples BETWEEN 0 AND 24 THEN 'single'
    ELSE 'invalid'
  END AS day_status
FROM unique_days d;

-- Resolve these rows and check for missing days before using the summary.
SELECT * FROM pgarbor_usage_review WHERE day_status <> 'single';

-- Coverage is explicit. Never treat partial timing or transfer as a full day.
SELECT account, count(*) AS reported_days, min(day_utc) AS first_day,
  max(day_utc) AS last_day, sum(requests) AS requests,
  sum(timed_requests) AS timed_requests,
  sum(sql_cpu_ms) AS observed_cpu_ms, sum(sql_wall_ms) AS observed_wall_ms,
  sum(storage_samples) AS hourly_samples, max(peak_image_bytes) AS sampled_peak_bytes,
  sum(CASE WHEN transfer_full_day = 1 THEN 1 ELSE 0 END) AS full_transfer_days,
  sum(CASE WHEN transfer_full_day = 1 THEN sql_response_bytes + file_response_bytes
    + backup_response_bytes + monitor_response_bytes + api_response_bytes END) AS full_day_bytes
FROM pgarbor_usage_review WHERE day_status = 'single'
GROUP BY account;
