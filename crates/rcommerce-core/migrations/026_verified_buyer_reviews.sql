-- Migration 025: Verified-buyer reviews
--
-- Ties each storefront-submitted review to the order that qualifies it and
-- enforces one review per (product, order). Reviews imported from WooCommerce
-- keep NULL order_id; their approval semantics are unchanged.
--
-- Moderation: new storefront submissions are inserted with status 'pending'
-- (moderation default-on). The table default stays 'approved' so existing
-- import paths do not silently change behaviour; the application inserts
-- 'pending' explicitly.

ALTER TABLE product_reviews
    ADD COLUMN IF NOT EXISTS order_id UUID REFERENCES orders(id) ON DELETE SET NULL;

-- One review per product per order. Partial: NULL order_id rows (imported
-- reviews, and legacy storefront reviews) are exempt from uniqueness.
CREATE UNIQUE INDEX IF NOT EXISTS product_reviews_order_product_unique
    ON product_reviews (product_id, order_id)
    WHERE order_id IS NOT NULL;
