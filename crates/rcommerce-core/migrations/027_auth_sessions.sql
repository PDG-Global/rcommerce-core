-- Refresh-token sessions: one row per login. A refresh token names its session and the
-- one token id the session accepts next; each refresh replaces that id, and presenting
-- an older token revokes the session (see services/auth_session.rs).
CREATE TABLE IF NOT EXISTS auth_sessions (
    id UUID PRIMARY KEY,
    customer_id UUID NOT NULL REFERENCES customers(id) ON DELETE CASCADE,
    current_token_id UUID NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    last_used_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    expires_at TIMESTAMPTZ NOT NULL,
    revoked_at TIMESTAMPTZ,
    revoked_reason VARCHAR(32)
);

CREATE INDEX IF NOT EXISTS idx_auth_sessions_live_by_customer
    ON auth_sessions(customer_id)
    WHERE revoked_at IS NULL;

-- Plain customer index: the per-login cleanup also matches revoked rows
-- (outside the partial index above), and the customer FK cascade needs it.
CREATE INDEX IF NOT EXISTS idx_auth_sessions_customer
    ON auth_sessions(customer_id);

-- The bounded global sweep selects expired/revoked rows; without these it
-- would seq-scan the table on every login.
CREATE INDEX IF NOT EXISTS idx_auth_sessions_expires
    ON auth_sessions(expires_at);
CREATE INDEX IF NOT EXISTS idx_auth_sessions_revoked
    ON auth_sessions(id) WHERE revoked_at IS NOT NULL;

-- When the password last changed (change OR reset). Refresh refuses any token
-- issued before this, including legacy tokens that carry no session.
ALTER TABLE customers ADD COLUMN IF NOT EXISTS password_changed_at TIMESTAMPTZ;

-- Pre-upgrade refresh tokens carry no session, so nothing in auth_sessions marks
-- them used. Each one is exchanged exactly once: the exchange records its hash
-- here in the same transaction as the session it opens; a conflict means the
-- token was already used (401). Rows are deleted once older than the longest
-- refresh lifetime, at the customer's next login (services/auth_session.rs).
CREATE TABLE IF NOT EXISTS legacy_refresh_used (
    token_hash VARCHAR(64) PRIMARY KEY,
    customer_id UUID NOT NULL REFERENCES customers(id) ON DELETE CASCADE,
    used_at TIMESTAMPTZ NOT NULL
);
