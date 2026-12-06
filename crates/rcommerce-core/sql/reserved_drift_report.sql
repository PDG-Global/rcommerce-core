-- Read-only reserved-stock consistency report.
--
-- Reports, per (product, location, variant), the recorded reserved_quantity
-- against the sum of COMMITTED reservation quantities. The invariant is
-- reserved_quantity == SUM(committed quantity); any non-zero drift row marks
-- a mismatch to investigate.
--
-- READ ONLY: this query changes nothing. Run it against a copy of the database
-- first. Correcting data is a separate operational decision, not part of this
-- tool.
--
-- psql "$DATABASE_URL" -f reserved_drift_report.sql
SELECT
    COALESCE(l.product_id, r.product_id)   AS product_id,
    COALESCE(l.location_id, r.location_id) AS location_id,
    COALESCE(l.variant_id, r.variant_id)   AS variant_id,
    COALESCE(l.reserved_quantity, 0)       AS reserved_quantity,
    COALESCE(r.committed_units, 0)         AS committed_units,
    COALESCE(l.reserved_quantity, 0) - COALESCE(r.committed_units, 0) AS drift
FROM inventory_levels l
FULL OUTER JOIN (
    SELECT product_id, location_id, variant_id, SUM(quantity) AS committed_units
    FROM stock_reservations
    WHERE status = 'committed'
    GROUP BY product_id, location_id, variant_id
) r
    ON  r.product_id  = l.product_id
    AND r.location_id = l.location_id
    AND r.variant_id IS NOT DISTINCT FROM l.variant_id
WHERE COALESCE(l.reserved_quantity, 0) <> COALESCE(r.committed_units, 0)
ORDER BY drift DESC, product_id;