-- Migration 026: Verified-buyer reviews
--
-- Ties each storefront-submitted review to the order that qualifies it and
-- enforces one review per (product, order). Reviews imported from WooCommerce
-- keep NULL order_id; their approval semantics are unchanged.
--
-- Moderation: new storefront submissions are inserted with status 'pending'
-- (moderation default-on), and the column default flips to 'pending' so a
-- bare SQL insert can never auto-publish. The WooCommerce importer sets its
-- status explicitly and is unaffected. Existing
-- import paths do not silently change behaviour; the application inserts
-- 'pending' explicitly.

ALTER TABLE product_reviews
    ADD COLUMN IF NOT EXISTS order_id UUID REFERENCES orders(id) ON DELETE SET NULL;

-- One review per product per order. Partial: NULL order_id rows (imported
-- reviews, and legacy storefront reviews) are exempt from uniqueness.
CREATE UNIQUE INDEX IF NOT EXISTS product_reviews_order_product_unique
    ON product_reviews (product_id, order_id)
    WHERE order_id IS NOT NULL;

-- Moderation default-on at the schema level: a row inserted without an
-- explicit status is held for moderation, never auto-published
ALTER TABLE product_reviews ALTER COLUMN status SET DEFAULT 'pending';
