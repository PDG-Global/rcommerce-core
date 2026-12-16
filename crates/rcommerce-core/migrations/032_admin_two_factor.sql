-- Admin two-factor sign-in (services/admin_two_factor.rs, admin_lockout.rs,
-- admin_session.rs): TOTP enrolments, recovery codes, the second sign-in
-- step and re-confirmation on admin sessions, and per-account lockout at the
-- admin sign-in surface.

-- One TOTP enrolment per admin account. The secret is sealed with
-- AES-256-GCM under the server key admin.totp_key (never stored in clear):
-- version byte || 96-bit nonce || ciphertext || tag, with the customer id
-- as associated data.
CREATE TABLE IF NOT EXISTS admin_two_factor (
    customer_id UUID PRIMARY KEY REFERENCES customers(id) ON DELETE CASCADE,
    secret_sealed BYTEA NOT NULL,
    -- When the current secret was issued (enrolment start)
    enrolled_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    -- NULL until the admin proved the authenticator holds the secret; only a
    -- confirmed enrolment makes sign-in ask for a code
    confirmed_at TIMESTAMPTZ,
    -- TOTP time step (unix time / 30) of the last accepted code. A code for
    -- this step or an earlier one is refused (replay protection).
    last_used_step BIGINT
);

-- Single-use recovery codes. Only SHA-256(customer id || code) is stored.
CREATE TABLE IF NOT EXISTS admin_recovery_codes (
    id UUID PRIMARY KEY,
    customer_id UUID NOT NULL REFERENCES customers(id) ON DELETE CASCADE,
    code_hash BYTEA NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    -- Set (once) when the code is spent
    used_at TIMESTAMPTZ,
    UNIQUE (customer_id, code_hash)
);

-- Session state:
--   'active'         a normal session
--   'code_required'  password accepted, second factor not yet given: may only
--                    submit a code or sign out; lives 5 minutes
--   'enrol_required' admin.require_2fa is on and the account has no second
--                    factor: may only read the session, enrol, or sign out
ALTER TABLE admin_sessions
    ADD COLUMN IF NOT EXISTS state VARCHAR(16) NOT NULL DEFAULT 'active';
ALTER TABLE admin_sessions DROP CONSTRAINT IF EXISTS admin_sessions_state_check;
ALTER TABLE admin_sessions ADD CONSTRAINT admin_sessions_state_check
    CHECK (state IN ('active', 'code_required', 'enrol_required'));
-- Wrong second-factor codes at sign-in plus failed re-confirmations; the
-- session is revoked at 5
ALTER TABLE admin_sessions
    ADD COLUMN IF NOT EXISTS failed_attempts INTEGER NOT NULL DEFAULT 0;
-- A fresh re-confirmation (code or password) lets ONE money-moving action
-- through until this time (2 minutes); consumed by that action
ALTER TABLE admin_sessions
    ADD COLUMN IF NOT EXISTS reconfirmed_until TIMESTAMPTZ;

-- Per-account lockout at POST /admin/session, keyed by SHA-256 of the
-- normalised e-mail for EVERY e-mail tried (known or not, admin or not).
CREATE TABLE IF NOT EXISTS admin_sign_in_lockouts (
    email_hash BYTEA PRIMARY KEY,
    -- Attempts not yet cleared by a completed sign-in, in the current window
    attempts INTEGER NOT NULL,
    window_started_at TIMESTAMPTZ NOT NULL,
    locked_until TIMESTAMPTZ
);
CREATE INDEX IF NOT EXISTS idx_admin_sign_in_lockouts_window
    ON admin_sign_in_lockouts(window_started_at);

-- admin_audit_log.actor_kind gains 'cli' (an operator running `rcommerce
-- admin promote|demote|reset-2fa`; no account attached). The column is free
-- text (VARCHAR(16)), so no schema change is needed.
