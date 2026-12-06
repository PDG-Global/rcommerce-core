-- Migration 025: add 'fulfilled' to reservation_status.
--
-- Fulfillment ends a committed reservation's claim on stock: the goods leave,
-- so reserved_quantity drops (available_quantity is unchanged — it was already
-- decremented at commit). The reservation transitions to 'fulfilled' rather
-- than staying 'committed', keeping reserved_quantity equal to the sum of
-- committed reservation quantities for shipped orders too.
--
-- The migrator runs this file as one raw_sql batch, which PostgreSQL executes
-- in a single implicit transaction. ALTER TYPE ... ADD VALUE IF NOT EXISTS is
-- allowed inside a transaction on PostgreSQL 12+ (the project requires 13+),
-- but the new value cannot be USED in that same transaction — nothing here
-- references 'fulfilled', so the batch is safe. An enum value cannot be removed
-- once added: this change is irreversible.
ALTER TYPE reservation_status ADD VALUE IF NOT EXISTS 'fulfilled';

-- Migration 003 created status as VARCHAR with a CHECK listing the four old
-- values; migration 013 changed the column to the reservation_status enum but
-- left a status CHECK behind that would reject 'fulfilled'. The live CHECK may
-- not carry the original name, so drop ANY check constraint on this table whose
-- definition references status (the quantity > 0 check is left intact). The
-- enum itself now governs the valid values.
DO $$
DECLARE
    c RECORD;
BEGIN
    FOR c IN
        SELECT conname
        FROM pg_constraint
        WHERE conrelid = 'stock_reservations'::regclass
          AND contype = 'c'
          AND pg_get_constraintdef(oid) LIKE '%status%'
    LOOP
        EXECUTE format('ALTER TABLE stock_reservations DROP CONSTRAINT %I', c.conname);
    END LOOP;
END $$;
