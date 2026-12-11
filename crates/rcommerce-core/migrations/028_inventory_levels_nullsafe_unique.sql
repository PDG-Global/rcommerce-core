-- Migration 028: NULL-safe unique index for inventory_levels
--
-- The UNIQUE(product_id, variant_id, location_id) constraint from migration
-- 003 treats NULL variant_ids as distinct, so it cannot stop duplicate level
-- rows for variant-less products. Migration 014 consolidated such duplicates
-- once, but write paths that do not serialize on the product row lock could
-- accumulate them again.
--
-- This migration:
--   1. Locks the table against concurrent writes for the whole batch (the
--      migrator runs the file as one implicit transaction): a write that
--      commits between the fold and the index build would otherwise fail the
--      CREATE UNIQUE INDEX. Reads are unaffected.
--   2. Folds any duplicates into the oldest row per key (the same
--      consolidation as 014: sum the quantities, keep the oldest row by
--      created_at, id; idempotent and a no-op on clean databases).
--   3. Drops the old UNIQUE constraint. The new index subsumes it for
--      non-NULL variants, and keeping BOTH breaks upserts: an ON CONFLICT
--      that arbitrates only the new index still raises 23505 when the old
--      constraint catches a non-NULL-variant conflict (a non-arbiter index
--      conflict is an error, not a resolution).
--   4. Adds the NULL-safe unique index using the COALESCE(variant_id,
--      zero-uuid) pattern cart_items has used since migration 001. From here
--      the database itself rejects a second row for the same (product,
--      variant-or-none, location) regardless of caller locking, and upserts
--      on the index resolve every conflict they can hit.
--
-- Note: like 014, the fold sums whatever the duplicate rows hold. Rows written
-- as absolute values by a racing writer can over-count; the store already
-- reads stock as the sum across rows, so the fold preserves what it showed.

LOCK TABLE inventory_levels IN SHARE ROW EXCLUSIVE MODE;

DO $$
BEGIN
  IF EXISTS (
    SELECT 1 FROM (
      SELECT product_id, variant_id, location_id
      FROM inventory_levels
      GROUP BY product_id, variant_id, location_id
      HAVING COUNT(*) > 1
    ) duplicates
  ) THEN
    -- Fold duplicate rows into the oldest row per key, summing quantities.
    WITH ranked AS (
      SELECT
        id,
        ROW_NUMBER() OVER (
          PARTITION BY product_id, variant_id, location_id
          ORDER BY created_at, id
        ) AS rn,
        SUM(available_quantity) OVER (PARTITION BY product_id, variant_id, location_id) AS sum_available,
        SUM(reserved_quantity) OVER (PARTITION BY product_id, variant_id, location_id) AS sum_reserved,
        SUM(incoming_quantity) OVER (PARTITION BY product_id, variant_id, location_id) AS sum_incoming
      FROM inventory_levels
    )
    UPDATE inventory_levels il
    SET available_quantity = r.sum_available,
        reserved_quantity = r.sum_reserved,
        incoming_quantity = r.sum_incoming,
        updated_at = NOW()
    FROM ranked r
    WHERE il.id = r.id AND r.rn = 1;

    -- Remove the remaining duplicate rows.
    WITH ranked AS (
      SELECT
        id,
        ROW_NUMBER() OVER (
          PARTITION BY product_id, variant_id, location_id
          ORDER BY created_at, id
        ) AS rn
      FROM inventory_levels
    )
    DELETE FROM inventory_levels il
    USING ranked r
    WHERE il.id = r.id AND r.rn > 1;
  END IF;
END $$;

-- The live constraint may not carry the original auto-name (drift-fixed
-- databases), so drop ANY unique constraint on exactly this column triple —
-- the 025 pattern. The new index below replaces it.
DO $$
DECLARE
    c RECORD;
BEGIN
    FOR c IN
        SELECT conname
        FROM pg_constraint
        WHERE conrelid = 'inventory_levels'::regclass
          AND contype = 'u'
          AND pg_get_constraintdef(oid) LIKE '%(product_id, variant_id, location_id)%'
    LOOP
        EXECUTE format('ALTER TABLE inventory_levels DROP CONSTRAINT %I', c.conname);
    END LOOP;
END $$;

CREATE UNIQUE INDEX IF NOT EXISTS idx_inventory_levels_unique_nullsafe
    ON inventory_levels (product_id, COALESCE(variant_id, '00000000-0000-0000-0000-000000000000'), location_id);

-- Rollback: there is no down migration. Rolling back only the binary is safe
-- (pre-028 code runs against this schema; verified against the core CI suite
-- list). The manual down — DROP INDEX idx_inventory_levels_unique_nullsafe,
-- restore UNIQUE(product_id, variant_id, location_id), delete version 28 from
-- _migrations, all in one transaction — is written up in
-- docs/deployment/01-docker.md ("Schema migration rollback").
