# Admin sessions and two-factor sign-in

The browser admin app signs in with a server-side session carried in the
HttpOnly `__Host-rc_admin` cookie. Every request below must come from
`admin.origin` (`Origin` header, else `Sec-Fetch-Site: same-origin|none`),
and every non-GET request needs `X-Requested-With: rcommerce-admin`. Answers
that describe the session carry `Cache-Control: no-store`.

Errors have the shape `{"error": {"code": "...", "message": "..."}}`.

Bearer-token and API-key callers do not use any of this, and none of it
(code step, lockout, re-confirmation) applies to them.

## Configuration (`[admin]`)

| Key | Meaning |
|-----|---------|
| `origin` | The admin app's origin. Unset: cookie sessions are off. |
| `totp_key` | Base64 32-byte key sealing authenticator secrets (AES-256-GCM). Falls back to `RCOMMERCE_ADMIN_TOTP_KEY`. Unset: enrolment answers 503 `two_factor_unavailable`. |
| `require_2fa` | Admins without a second factor may only enrol. Needs `totp_key`. |

## Session object

```json
{
  "admin": {"id": "uuid", "email": "owner@example.com", "name": "Store Owner"},
  "state": "signed_in",
  "has_second_factor": true,
  "second_factor_verified": true,
  "idle_expires_at": "2026-01-01T12:30:00Z",
  "absolute_expires_at": "2026-01-01T20:00:00Z"
}
```

`state` is `signed_in` or `enrol_required`. Sessions that passed a second
factor last 30 min idle / 8 h absolute by default; others 15 min / 4 h.

## Endpoints

### `POST /api/v1/admin/session` — sign in

Request: `{"email": "...", "password": "..."}`

| Answer | Meaning |
|--------|---------|
| 200 `{"state": "code_required"}` + cookie | Password accepted; the account has an authenticator. The cookie names a 5-minute session that can only submit the code or sign out. |
| 200 `{"state": "signed_in", "session": {...}, "offer_enrol": true\|false}` + cookie | Signed in without a second factor. `offer_enrol` is true when the server has a TOTP key (and the account has no authenticator): offer set-up. |
| 200 `{"state": "enrol_required", "session": {...}}` + cookie | `require_2fa` is on and the account has no authenticator: the session may only read `GET /admin/session`, enrol, and sign out. Other routes: 403 `two_factor_required`. |
| 401 `invalid_credentials` | Wrong e-mail/password, not an admin, unverified e-mail — always the same body. |
| 429 `too_many_requests` (+ `Retry-After`) | Login budget spent or the e-mail is locked (10 attempts in 15 min lock it for 15 min, for every e-mail alike). |

### `POST /api/v1/admin/session/code` — second step (pending session only)

Request: `{"code": "123456"}` (TOTP) or `{"code": "ABCDE-23456"}` (recovery
code; case, spaces and the dash are ignored; each works once).

| Answer | Meaning |
|--------|---------|
| 200 `{"state": "signed_in", "session": {...}, "offer_enrol": false}` + NEW cookie | Signed in with the second factor. The pending token stops working. |
| 401 `invalid_credentials` | Wrong or reused code. The 5th wrong code ends the pending session (cookie cleared). |
| 401 `admin_session_required` | The pending session expired or was ended. |
| 409 `no_code_pending` | The session is not waiting for a code. |
| 429 `too_many_requests` | The account is locked; the pending session is ended. |

While a code is pending, every other cookie route answers 401
`code_required` (cookie kept).

### `GET /api/v1/admin/session`

200 with the session object (`signed_in` or `enrol_required` sessions), 401
otherwise.

### `POST /api/v1/admin/session/keepalive`

200 with the session object; fully signed-in sessions only.

### `DELETE /api/v1/admin/session`

204, cookie cleared. Works for every live session, pending ones included.

### `POST /api/v1/admin/2fa/enrol/start`

No body. Allowed for `signed_in` and `enrol_required` sessions.

| Answer | Meaning |
|--------|---------|
| 200 `{"secret": "BASE32SECRET", "otpauth_uri": "otpauth://totp/Issuer:email?secret=...&issuer=...&algorithm=SHA1&digits=6&period=30"}` | A new unconfirmed secret (replaces an earlier unconfirmed one). The issuer is `accounting.store_name`, else `rCommerce`. No QR image is returned; render `otpauth_uri` client-side. |
| 409 `two_factor_already_enrolled` | Already set up; only an operator can reset it (`rcommerce admin reset-2fa <email>`). |
| 503 `two_factor_unavailable` | No `admin.totp_key` on the server. |

### `POST /api/v1/admin/2fa/enrol/confirm`

Request: `{"code": "123456"}`

| Answer | Meaning |
|--------|---------|
| 200 `{"state": "signed_in", "recovery_codes": ["ABCDE-23456", ...10], "session": {...}}` + NEW cookie | Confirmed. The recovery codes are shown only now. Every other session of the account is ended; this one now counts as signed in with the second factor. |
| 400 `invalid_code` | The code does not match. |
| 409 `no_enrolment_pending` | Nothing to confirm. |
| 503 `two_factor_unavailable` | No key. |

### `POST /api/v1/admin/session/reconfirm` — before money moves

Request: `{"kind": "code", "value": "123456"}` for accounts with an
authenticator (TOTP only; recovery codes are for sign-in), `{"kind":
"password", "value": "..."}` for accounts without one.

| Answer | Meaning |
|--------|---------|
| 200 `{"reconfirmed_until": "2026-01-01T12:02:00Z"}` | ONE money-moving action may run until then. |
| 400 `reconfirm_kind_not_allowed` | Wrong kind for this account. |
| 403 `reconfirm_failed` | Wrong code or password. Failures count toward the account lockout. |
| 401 `admin_session_required` | The 5th failure (wrong codes and re-confirmations together) ended the session; cookie cleared. |
| 429 `too_many_requests` | The account is locked. |

Through a cookie session these answer 403 `reconfirm_required` unless a
re-confirmation is pending, and use it up (one action per re-confirmation):

- `POST /api/v1/orders/{id}/refund`
- `POST /api/v1/payments/{id}/refund`
- `POST /api/v1/orders/{id}/cancel` when the order is paid (the cancel
  refunds it)
- `PUT /api/v1/orders/{id}/status` from `pending` to `confirmed` ("confirm
  without payment")

## Operator commands

- `rcommerce admin promote <email>` — give the account the admin role
- `rcommerce admin demote <email>` — admin → customer
- `rcommerce admin reset-2fa <email>` — remove the authenticator and
  recovery codes, end every admin session of the account

Each writes an `admin_audit_log` row with `actor_kind = 'cli'`; role changes
also end the account's sessions (database trigger, migration 031).
