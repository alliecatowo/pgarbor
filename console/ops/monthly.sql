-- SPDX-License-Identifier: PolyForm-Small-Business-1.0.0
-- Run in a private Databricks SQL schema. Replace the volume path.
CREATE OR REFRESH STREAMING TABLE pgarbor_monthly_raw
AS SELECT * FROM STREAM read_files(
  '/Volumes/operations/finance/pgarbor_monthly/*.json',
  format => 'json',
  allowOverwrites => false,
  mode => 'FAILFAST',
  schema => 'version INT, account STRING, utc_month STRING, billable BOOLEAN, currency STRING, lookup_key STRING, byte_seconds STRING, prepared_bytes STRING, build_ms STRING, sql_ms STRING, monthly_revenue_cents STRING, estimated_fee_cents STRING, gross_cost_cents STRING, cloudflare_gross_cents STRING, cloudflare_credit_cents STRING, net_cost_cents STRING, contribution_cents STRING, margin_bps STRING, double_cost_margin_bps STRING, meets_target BOOLEAN, double_cost_meets_target BOOLEAN'
);

-- Keep every duplicate visible for investigation. Never select a winner by arrival order.
CREATE OR REPLACE VIEW pgarbor_monthly_review AS
SELECT r.*,
  CASE
    WHEN count(*) OVER (PARTITION BY account, utc_month) > 1 THEN 'duplicate'
    WHEN version = 1 AND billable = false AND currency = 'USD'
      AND length(account) = 64 AND length(utc_month) = 7
      AND lookup_key IS NOT NULL AND gross_cost_cents IS NOT NULL
      AND net_cost_cents IS NOT NULL AND margin_bps IS NOT NULL
      AND meets_target IS NOT NULL AND double_cost_meets_target IS NOT NULL
    THEN 'single'
    ELSE 'invalid'
  END AS window_status
FROM pgarbor_monthly_raw r;

-- Check this result is empty before reporting. Also reconcile expected windows.
SELECT account, utc_month, window_status
FROM pgarbor_monthly_review WHERE window_status <> 'single';

-- Projected economics only. A duplicate contributes nothing until resolved.
SELECT utc_month, lookup_key, count(*) AS accounts,
  sum(CAST(gross_cost_cents AS DECIMAL(38,0))) AS gross_cost_cents,
  sum(CAST(net_cost_cents AS DECIMAL(38,0))) AS net_cost_cents,
  sum(CAST(contribution_cents AS DECIMAL(38,0))) AS contribution_cents,
  sum(CASE WHEN meets_target AND double_cost_meets_target THEN 1 ELSE 0 END) AS passing
FROM pgarbor_monthly_review WHERE window_status = 'single'
GROUP BY utc_month, lookup_key;
