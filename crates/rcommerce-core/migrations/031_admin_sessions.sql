-- Admin sessions: server-side sessions for the browser admin app, carried in
-- an HttpOnly cookie (services/admin_session.rs). One row per sign-in. The
-- cookie holds a random 32-byte token; only its SHA-256 is stored here, so a
-- copy of this table cannot be replayed as a cookie.
CREATE TABLE IF NOT EXISTS admin_sessions (
    id UUID PRIMARY KEY,
    customer_id UUID NOT NULL REFERENCES customers(id) ON DELETE CASCADE,
    -- SHA-256 of the cookie token (32 bytes)
    token_hash BYTEA NOT NULL UNIQUE,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    last_seen_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    -- Moved forward by every authenticated request, never past absolute_expires_at
    idle_expires_at TIMESTAMPTZ NOT NULL,
    -- Fixed at sign-in; activity never extends it
    absolute_expires_at TIMESTAMPTZ NOT NULL,
    revoked_at TIMESTAMPTZ,
    revoked_reason VARCHAR(32),
    -- Whether the sign-in passed a second factor (always false until 2FA
    -- exists); selects the longer idle/absolute limits
    second_factor_verified BOOLEAN NOT NULL DEFAULT false,
    -- Client IP (trusted-proxy aware) and user agent at sign-in
    ip_address TEXT,
    user_agent TEXT
);

-- Revoke-all on password or role change; also the FK cascade
CREATE INDEX IF NOT EXISTS idx_admin_sessions_customer
    ON admin_sessions(customer_id);

-- The bounded sweep at sign-in selects long-ended rows
CREATE INDEX IF NOT EXISTS idx_admin_sessions_absolute_expires
    ON admin_sessions(absolute_expires_at);
CREATE INDEX IF NOT EXISTS idx_admin_sessions_idle_expires
    ON admin_sessions(idle_expires_at);
CREATE INDEX IF NOT EXISTS idx_admin_sessions_revoked
    ON admin_sessions(revoked_at) WHERE revoked_at IS NOT NULL;

-- Any change of a customer's role ends all of that customer's sessions: admin
-- sessions and refresh-token sessions alike, so a demotion ends access at once
-- (and a promotion starts from a fresh sign-in). Done in the database because
-- roles are also changed outside the API (SQL consoles, scripts); the request
-- path re-checks the role on every admin request as well.
--
-- When an admin session was ended this way, an 'admin.sessions_revoked' row
-- is appended to admin_audit_log (actor 'system').
CREATE OR REPLACE FUNCTION admin_sessions_revoke_on_role_change()
RETURNS TRIGGER AS $$
DECLARE
    ended_admin INTEGER;
BEGIN
    UPDATE admin_sessions
       SET revoked_at = NOW(), revoked_reason = 'role_change'
     WHERE customer_id = NEW.id AND revoked_at IS NULL;
    GET DIAGNOSTICS ended_admin = ROW_COUNT;

    UPDATE auth_sessions
       SET revoked_at = NOW(), revoked_reason = 'role_change'
     WHERE customer_id = NEW.id AND revoked_at IS NULL;

    IF ended_admin > 0 THEN
        INSERT INTO admin_audit_log (id, actor_kind, action, entity_type, entity_id, changes)
        VALUES (
            gen_random_uuid(), 'system', 'admin.sessions_revoked', 'customer', NEW.id,
            jsonb_build_object(
                'before', jsonb_build_object(
                    'role', OLD.role::text,
                    'live_admin_sessions', ended_admin,
                    'revoked_reason', NULL),
                'after', jsonb_build_object(
                    'role', NEW.role::text,
                    'live_admin_sessions', 0,
                    'revoked_reason', 'role_change')
            )
        );
    END IF;
    RETURN NEW;
END;
$$ LANGUAGE plpgsql;

DROP TRIGGER IF EXISTS customers_role_change_revokes_sessions ON customers;
CREATE TRIGGER customers_role_change_revokes_sessions
    AFTER UPDATE OF role ON customers
    FOR EACH ROW
    WHEN (OLD.role IS DISTINCT FROM NEW.role)
    EXECUTE FUNCTION admin_sessions_revoke_on_role_change();
