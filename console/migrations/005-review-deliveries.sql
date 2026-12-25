-- Only record deliveries that matched an active, approved review.
CREATE TABLE IF NOT EXISTS pga_review_deliveries (
  installation bigint NOT NULL,
  delivery uuid NOT NULL,
  received_at timestamptz NOT NULL DEFAULT now(),
  PRIMARY KEY (installation,delivery)
);
CREATE INDEX IF NOT EXISTS pga_review_deliveries_received ON pga_review_deliveries(received_at);
CREATE INDEX IF NOT EXISTS pga_reviews_pins ON pga_reviews USING gin(pins jsonb_path_ops);
