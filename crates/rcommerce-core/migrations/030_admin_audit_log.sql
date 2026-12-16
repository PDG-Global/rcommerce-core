-- Admin audit log: one row per privileged action (sign-in, viewing a customer's
-- data, changing an order), recording who did it, when and from where. Rows are
-- written by the API (services/admin_audit.rs) and are never changed afterwards.
CREATE TABLE IF NOT EXISTS admin_audit_log (
    id UUID PRIMARY KEY,
    occurred_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    -- The acting account. Deliberately NOT a foreign key: the log must outlive a
    -- deleted account, and ON DELETE SET NULL would both lose who acted and be
    -- an UPDATE, which the append-only trigger below refuses (so deleting the
    -- customer would fail). The id is kept as plain evidence.
    actor_customer_id UUID,
    -- 'admin' (signed-in admin account), 'api_key' or 'system'
    actor_kind VARCHAR(16) NOT NULL,
    -- The API key that acted, when actor_kind = 'api_key'. Plain UUID for the
    -- same reason as actor_customer_id: revoked or deleted keys stay attributable.
    actor_api_key_id UUID,
    -- Dotted action name, e.g. 'admin.sign_in', 'order.cancelled'
    action VARCHAR(64) NOT NULL,
    entity_type VARCHAR(32),
    entity_id UUID,
    -- Client IP as resolved by the trusted-proxy-aware resolver
    ip_address TEXT,
    -- Truncated to 512 characters by the writer
    user_agent TEXT,
    -- Whether the session used a second factor; NULL until 2FA exists
    used_second_factor BOOLEAN,
    -- For write actions: {"before": {...}, "after": {...}} holding only the
    -- fields that changed. Never secrets, tokens, password hashes or card data.
    changes JSONB
);

-- Time-range reads ("what happened yesterday")
CREATE INDEX IF NOT EXISTS idx_admin_audit_log_occurred_at
    ON admin_audit_log(occurred_at);
-- History of one object ("who touched this order")
CREATE INDEX IF NOT EXISTS idx_admin_audit_log_entity
    ON admin_audit_log(entity_type, entity_id);
-- Activity of one account ("what did this admin do")
CREATE INDEX IF NOT EXISTS idx_admin_audit_log_actor
    ON admin_audit_log(actor_customer_id);

-- Append-only at the database level: UPDATE, DELETE and TRUNCATE raise, so an
-- application bug or a stray query cannot rewrite or erase history. (A role that
-- owns the table can still disable the triggers; this guards against mistakes
-- and casual tampering, not against the database owner.)
CREATE OR REPLACE FUNCTION admin_audit_log_append_only()
RETURNS TRIGGER AS $$
BEGIN
    RAISE EXCEPTION 'admin_audit_log is append-only: % is not allowed', TG_OP
        USING ERRCODE = 'insufficient_privilege';
END;
$$ LANGUAGE plpgsql;

DROP TRIGGER IF EXISTS admin_audit_log_no_update_delete ON admin_audit_log;
CREATE TRIGGER admin_audit_log_no_update_delete
    BEFORE UPDATE OR DELETE ON admin_audit_log
    FOR EACH ROW EXECUTE FUNCTION admin_audit_log_append_only();

-- Row triggers do not fire for TRUNCATE; it needs its own statement trigger.
DROP TRIGGER IF EXISTS admin_audit_log_no_truncate ON admin_audit_log;
CREATE TRIGGER admin_audit_log_no_truncate
    BEFORE TRUNCATE ON admin_audit_log
    FOR EACH STATEMENT EXECUTE FUNCTION admin_audit_log_append_only();
