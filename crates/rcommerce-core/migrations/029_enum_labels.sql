-- Migration 029: add the missing order_status / payment_status labels.
--
-- The Rust lifecycle already treats Shipped and Delivered as order
-- statuses (Processing -> Shipped -> Delivered -> Completed), and
-- order::PaymentStatus has PartiallyRefunded, but the Postgres enums
-- created in 001 never had those labels: binding the variants through
-- sqlx::Type failed at runtime with a clean type error (#106). The
-- database lagged the Rust design; this adds the labels rather than
-- removing the variants (removal would be a breaking redesign of the
-- lifecycle). 'shipped'/'delivered' also exist on fulfillment_status
-- (the per-shipment view); the two enums are distinct types and coexist.
--
-- The migrator runs this file as one raw_sql batch, which PostgreSQL
-- executes in a single implicit transaction. ALTER TYPE ... ADD VALUE
-- IF NOT EXISTS is allowed inside a transaction on PostgreSQL 12+ (the
-- project requires 13+), but the new value cannot be USED in that same
-- transaction — nothing here references the new labels, so the batch is
-- safe. An enum value cannot be removed once added: this change is
-- irreversible.
--
-- The values append at the end of each enum's sort order; no query
-- orders by these columns.
ALTER TYPE order_status ADD VALUE IF NOT EXISTS 'shipped';
ALTER TYPE order_status ADD VALUE IF NOT EXISTS 'delivered';
ALTER TYPE payment_status ADD VALUE IF NOT EXISTS 'partially_refunded';
