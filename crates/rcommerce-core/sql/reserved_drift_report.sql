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
-- Paid orders whose reservations never reached 'committed': the commit found
-- no inventory_levels row and returned false, leaving the claim active (it
-- expires to 'released' after the reservation TTL, so 'active' alone would
-- miss it). A paid order that is not cancelled/refunded should have all its
-- claims committed or fulfilled; any active/expired/released claim on it is
-- stock that was never claimed for a paid order. Investigate each row: seed
-- the missing level row and re-commit, or reconcile by hand.
-- READ ONLY, like the report above.
SELECT
    r.order_id,
    r.id            AS reservation_id,
    r.product_id,
    r.variant_id,
    r.location_id,
    r.quantity,
    r.status        AS reservation_status,
    o.payment_status,
    o.status        AS order_status
FROM stock_reservations r
JOIN orders o ON o.id = r.order_id
WHERE o.payment_status = 'paid'
  AND o.status NOT IN ('cancelled', 'refunded')
  AND r.status IN ('active', 'expired', 'released')
ORDER BY r.order_id, r.id;
