# Changelog

## Unreleased

- Admin app: the build keeps a deployed admin host out of search indexes —
  `robots.txt` disallowing all crawlers, `X-Robots-Tag: noindex, nofollow,
  noarchive` on every response, and the existing meta robots tag on every
  page. `admin/functions/api/[[path]].js` is a Cloudflare Pages function that
  forwards `/api/` on the admin host to the store's API (`API_ORIGIN`, https
  only, redirects refused), so the session cookie and every call stay
  same-origin. A plain-node smoke test for the function lives in
  `admin/tests/proxy.smoke.mjs`.

## 0.2.5 — 2026-12-17

- Fix the x86_64 FreeBSD build, broken in 0.2.4: the `text_layout` feature
  pulls rust-fontconfig → mmapio 0.9.1 into the tree, and mmapio uses
  `libc::MAP_LOCKED`, which libc does not define on FreeBSD. mmapio is now
  vendored under `[patch.crates-io]` with `target_os = "freebsd"` dropped
  from the two MAP_LOCKED cfg blocks, so it falls through to 0 (no flag) —
  no runtime change anywhere: nothing ever requests locked mappings. The
  vendored tree is the published crate minus exactly those two lines.

## 0.2.4 — 2026-12-16

- Two-factor sign-in for browser admin sessions (TOTP, RFC 6238: 6 digits,
  30 s, ±1 step; replayed codes refused). New `[admin]` settings:
  `totp_key` (base64 32-byte key sealing authenticator secrets with
  AES-256-GCM; or `RCOMMERCE_ADMIN_TOTP_KEY`) and `require_2fa`
  (startup fails if set without a key). Migration 032.
  - `POST /api/v1/admin/2fa/enrol/start` and `/enrol/confirm`: set up an
    authenticator; confirming returns ten single-use recovery codes once
    (only hashes are stored), rotates the session token and ends the
    account's other sessions. Without a key: 503 `two_factor_unavailable`.
  - Sign-in of an enrolled admin answers `{"state": "code_required"}` with
    a 5-minute session that can only `POST /api/v1/admin/session/code` or
    sign out (other routes: 401 `code_required`); the right code (or an
    unused recovery code) rotates the token and gives the 30 min / 8 h
    limits; the 5th wrong code ends the pending session. Sign-in without a
    second factor adds `offer_enrol`; with `require_2fa` such admins get
    `{"state": "enrol_required"}` and every other route answers 403
    `two_factor_required` until they enrol. `GET /admin/session` reports
    `state` and the real `has_second_factor`.
  - Per-account lockout at `POST /admin/session`: 10 attempts in 15 min
    lock the e-mail for 15 min (generic 429), for every e-mail alike,
    known or not; second-factor codes and re-confirmations count too.
    Bearer login and API keys are never locked.
  - Re-confirmation before money moves: `POST /api/v1/admin/session/reconfirm`
    (`{"kind": "code"|"password", "value"}`, code for enrolled admins,
    password otherwise) allows ONE money-moving action within 2 minutes.
    Through a cookie session, `POST /orders/{id}/refund`,
    `POST /payments/{id}/refund`, cancelling a paid order and
    `PUT /orders/{id}/status` pending → confirmed now answer 403
    `reconfirm_required` without it. Bearer-token and API-key callers are
    unchanged.
  - CLI: `rcommerce admin promote|demote|reset-2fa <email>`, audited with
    actor kind `cli`.
  - New audit actions: `admin.two_factor_enrolled`,
    `admin.sign_in_code_required`, `admin.sign_in_code_failed`,
    `admin.recovery_code_used`, `admin.reconfirmed`,
    `admin.reconfirm_failed`, `admin.locked_out`, `admin.two_factor_reset`,
    `admin.promoted`, `admin.demoted`.
- Browser admin sessions are bound to the admin app's origin: new
  `admin.origin` setting (`scheme://host[:port]`, validated at startup).
  Every cookie-authenticated request, GET included, and sign-in must carry
  `Origin` equal to `admin.origin`; without `Origin`, `Sec-Fetch-Site` must
  be `same-origin` or `none`; with neither, only GET/HEAD are accepted.
  Anything else is 403 `origin_not_allowed`, before the session is looked
  up. With `admin.origin` unset (the default) cookie sessions are off:
  sign-in and cookie requests answer 403 `admin_sessions_disabled` and the
  server logs a warning at startup. Set `admin.origin` to keep using the
  admin app; bearer-token and API-key callers are unchanged.
- Browser admin sessions: `POST/GET/DELETE /api/v1/admin/session` and
  `POST /api/v1/admin/session/keepalive` sign an admin in with a
  server-side session in the HttpOnly `__Host-rc_admin` cookie (15 min idle
  / 4 h absolute by default, `[admin]`). Admin routes and the admin checks
  on order, customer and payment routes accept the cookie when no
  `Authorization` header is sent; non-GET cookie requests need
  `X-Requested-With: rcommerce-admin`. Password change/reset and any role
  change end the account's admin sessions (role changes also end its
  refresh sessions). Bearer-token and API-key callers are unchanged.
- `PUT /api/v1/orders/{id}/status` now refuses `cancelled` and `refunded`
  (400): those only flipped the label without releasing stock or moving
  money. Use `POST /orders/{id}/cancel` and `POST /orders/{id}/refund`.

- WooCommerce-compatible API: an on-hold order now reports `on-hold`
  instead of `pending` (#137, the Woo site of the status-spelling fix).
  `map_order` fed the status mapper `Debug`-lowercase (`onhold`), which
  missed the `on_hold` arm; it now uses the same `as_label()` database
  label as the admin surfaces. Single-order and list responses share the
  builder, so both change. Only on-hold orders are affected; every other
  status is single-word and identical under both serializations. ERP
  consumers that treated those orders as `pending` will now see `on-hold`.
  Pinned over HTTP on both surfaces with a pending control, plus a
  label-to-Woo mapping pin for every variant. The `shipped`/`delivered`
  -> `pending` mapping and the accounting payment-status gap remain open
  under #137 (separate decisions).

- Enum-label round-trip pins now cover `fulfillment_status` on both enum
  surfaces (#137 follow-up): every lifecycle and models FulfillmentStatus
  variant binds through the real update path / typed bind, decodes back,
  and its `as_label()` equals the database label — including the two
  `cancelled` arms whose drift mutants previously survived. A lifecycle
  `Canceled` write is also pinned to decode as models `Cancelled`
  cross-surface. This makes the #137 entry's "every variant" claim true.

- API order statuses now serialize as their database labels (#137):
  `on_hold` and `partially_refunded` keep their underscores on the order
  list/detail, checkout order-detail and invoice surfaces. They were
  `Debug`-lowercased (`onhold`, `partiallyrefunded`), which no client
  matching the real value could match — the storefront admin badge keys
  on `on_hold`. New `as_label()` on the models and lifecycle status enums
  returns the exact sqlx label, pinned against the database for every
  variant and over HTTP for the underscore values. Client-visible
  correction: any consumer that had adapted to the collapsed spelling
  must use the real label. Checkout's order-detail `status` and
  `fulfillment_status` also align from the American `canceled` to the
  database's `cancelled`; every other surface already emitted `cancelled`.

- Invoice PDFs are now ~10x smaller (#70): printpdf's `text_layout` feature
  is enabled, so saving subsets the embedded Helvetica fonts to the glyphs
  the invoice actually uses instead of embedding both full TTFs (~436 KB ->
  ~41 KB for a standard invoice). Pinned: a size ceiling, the PDF subset tag
  on both embedded fonts with no subsetting-fallback save warning, and a
  parse-back round trip proving the text survives the glyph-id remap.

- The order/payment status enums now cover every database label (#106):
  migration 029 adds `shipped` and `delivered` to `order_status` (the
  lifecycle state machine already transitions through them) and
  `partially_refunded` to `payment_status`, which previously failed to bind
  through `sqlx::Type` with a clean type error. The models enums gain the
  same variants, and `order::PaymentStatus` gains `Cancelled` (the API
  payment-cancellation route already writes that label), so a row written
  through any surface decodes through every other. The payment-status sync
  no longer maps a `partially_refunded` payment to `pending`. Pinned per
  variant against a real database, in both directions across the two Order
  structs. Adding enum values is irreversible.

- `count_orders` now applies the same filters as `list_orders` (#104): both
  queries build their WHERE clauses and binds from one shared filter plan,
  so payment status, fulfillment status and date bounds can no longer apply
  to the list but not the count (a paginated caller's total was too high).
  The previously dead `search` filter is wired in both: a case-insensitive
  substring match on order number or customer email, with `%`, `_` and `\`
  matched literally (escaped ILIKE, no explicit ESCAPE clause so it also
  works under standard_conforming_strings = off); an empty or
  whitespace-only term is no filter, not a match-all pattern. Pinned per
  filter and combination
  against a real database, including the search semantics and inclusive
  date bounds.

- Order-list search edge cases and tie-break hardening (#134): NUL bytes in
  a search term are stripped (PostgreSQL text cannot contain 0x00; the bind
  failed with `invalid byte sequence 0x00`), and a term left empty afterwards
  is no filter; `list_orders` breaks equal-`created_at` ties by `id DESC`
  (previously unstable physical order across runs); the `OrderFilter.search`
  doc notes that non-ASCII case-insensitivity follows the database collation
  (`en_US.UTF-8`/ICU match `ÉMILE@` to `émile@`, `LC_CTYPE=C` does not) and
  that surrounding whitespace in a non-empty term stays literal. Pinned: a
  NUL-carrying term searches its printable remainder in both queries, a
  NUL-only term is no filter, and 20 consecutive lists of equal-timestamp
  rows agree on id-descending order.

- Inventory writers now serialize on the product row (#124): the shared level
  helper (admin stock writes and Woo re-import), the refund restock, and stock
  receipts all lock the product BEFORE any level write, removing the
  lock-order cycles that could deadlock an import or refund against an admin
  stock edit on a missing level row (one writer failed with 40P01 or 23505).
  Multi-key writers take level rows in one global order: every reservation
  SELECT that feeds level writes is sorted, the refund walks reservation and
  legacy-fallback keys in ONE sorted pass (two sorted phases could still
  oppose a fulfilment), and the three single-transaction fulfilment routes
  (admin, Woo status, Woo tracking) share the same order — two orders sharing
  products in opposite line order no longer deadlock on shipment. The
  helper's first insert is `DO NOTHING` + a bounded re-read under the row
  lock, so a racing reservation commit can no longer fail it with 23505;
  concurrent first imports queue on the product row and the loser derives
  from the winner's committed row. The retry bound makes pathological data
  (a hand-made level row with a literal nil-UUID variant) fail fast instead
  of spinning while holding the product lock. A receipt's level add and
  movement record are now one transaction. The api importer-shape pin calls
  the real shared helper instead of a hand-written copy of its SQL (#125).
  New pins cover concurrent first imports, refund-vs-set, refund-vs-refund
  and refund-vs-fulfilment races (legacy, reservation-backed and mixed
  orders), opposite-line-order fulfilment through all three routes,
  per-location committed sums, active holds, SET-vs-commit convergence,
  receipt-vs-import first inserts, receipt atomicity, the nil-UUID retry
  bound, and the migration's write lock; the migration rollback procedure
  is documented in `docs/deployment/01-docker.md`.
  Known limits: the pre-existing product-DELETE vs reservation-commit
  deadlock under forced overlap is unchanged; direct-SQL writers outside
  this codebase are not serialized (the 028 index remains the last line of
  defense against duplicate rows). The checkout FK wait listed here
  originally is removed by the FOR NO KEY UPDATE change below (#128).

- Product-row serialization locks are now `FOR NO KEY UPDATE` (#128):
  checkout's reservation INSERT (FK `KEY SHARE` on products) no longer
  queues behind an import, refund or admin stock write holding the product
  lock — under a concurrent Woo re-import, reservation latency and
  throughput return to base instead of degrading ~69%. Writers remain
  mutually exclusive (NO KEY UPDATE conflicts with itself and with
  FOR UPDATE). The refund now also releases ACTIVE reservations (the walk
  only runs for a fully-refunded order), closing the commit-during-refund
  race where a unit stayed reserved forever on a refunded order: the
  release re-reads the claim under its row lock, so a commit either
  precedes the refund snapshot (restocked) or follows the flip to released
  (its `status='active'` guard no-ops). New pins: a reservation INSERT
  completing while the product lock is held, the helper's retry resolving
  a normal first-insert race on attempt 2, the commit-during-refund
  restock, and a same-product NULL+variant refund-vs-fulfilment race
  (within-product sort order was previously unpinned). The walk pre-locks
  each level-key group's reservation rows (id order) before the group's
  first level write: without that, a refund holding the level row from one
  reservation's restock while acquiring a second reservation on the same
  key deadlocked a concurrent commit of that reservation (review probe,
  40P01); commits and expiry releases now queue on a reservation row before
  holding anything the walk wants. A staged pin covers the two-reservations-
  one-key refund-vs-commit race. Staging gates now panic at their deadline
  instead of silently racing unforced and are scoped to the current database
  (a shared cluster's other-database waiters can no longer fire them), and
  the receipt-atomicity pin's CHECK constraint is scoped to its own product
  so it cannot collide with the shared scratch database's movement history.

- `inventory_levels` is now unique per (product, variant-or-none, location)
  at the database level: migration 028 locks the table against concurrent
  writes, folds any duplicate variant-less level rows into the oldest row
  per key (summing available, reserved and incoming quantities, the same
  consolidation as migration 014), drops the original
  `UNIQUE(product_id, variant_id, location_id)` constraint — the new index
  subsumes it, and keeping both would make upserts fail with 23505 on
  non-NULL-variant conflicts — and adds a NULL-safe unique index on
  `(product_id, COALESCE(variant_id, zero-uuid), location_id)`, the pattern
  `cart_items` has used since migration 001. Stock receipts and the legacy
  refund restock now use a single upsert on that index, so two concurrent
  first writes add to one row instead of creating a second level row or
  aborting, for NULL and non-NULL variants alike; a duplicate
  `create_inventory_level` answers a validation error instead of an
  internal one.

- Optional Cloudflare Turnstile bot check on the public sign-up and contact
  forms: new `[turnstile]` config section, off by default (`enabled`,
  `secret`, `allowed_hostnames`). When enabled, `POST /auth/register` and
  `POST /contact` verify the form's `turnstile_token` server-side against
  Cloudflare siteverify (5 s timeout) before any write or e-mail, and fail
  closed — an unset secret, a missing/empty token, a Cloudflare refusal, a
  hostname off `allowed_hostnames`, or any siteverify error/timeout answers
  `400` with "Please complete the bot check and try again" and stores/sends
  nothing. The refusal keeps each route's native error shape: register uses
  the API's `{error:{message}}` envelope (the message carries the standard
  "Validation error: " prefix), contact a plain `{error:"..."}` string — both
  saying "Please complete the bot check and try again". Enabling it with an
  empty secret refuses startup (config validation). Generic (no store names or
  hosts built in); one widget can cover
  several storefront domains via `allowed_hostnames`. Cloudflare's test
  secret always returns hostname `example.com`, so for test-key runs leave
  `allowed_hostnames` empty (or add `example.com`); never keep `example.com`
  in production. The secret is
  server-side only and redacted from `Debug`. Login, reviews, checkout and
  the newsletter form are unchanged. **Release order:** deploy the storefront
  build carrying `PUBLIC_TURNSTILE_SITE_KEY` **before** adding the API
  `[turnstile]` secret, one store at a time. Reversing it (the API secret on
  while the storefront build has no site key) refuses every sign-up and
  contact with "Please complete the bot check and try again" and leaves no
  widget on the page to complete. Keep a store's API check off until its
  storefront build carries the key and any native app that posts to
  `/auth/register` or `/contact` sends a token.

- Refuse disposable / temporary-inbox e-mail domains for new customer
  addresses: `POST /auth/register`, `POST /checkout/complete`
  (`customer_email`), `POST /newsletter/subscribe` and `POST /contact`
  answer `400` with "Please use a permanent email address" and store
  nothing. The built-in list is the CC0 disposable-email-domains project
  list (10,829 domains, embedded; `scripts/update-disposable-email-blocklist.sh`
  refreshes it). Domains are lowercased, stripped of trailing dots and
  IDNA-mapped to ASCII before matching, and a listed domain covers its
  subdomains. New `[disposable_email]` config section: `enabled` (default
  true), `blocked_domains` and `allowed_domains` (the allowlist wins).
  Existing customers and orders are untouched: login, password reset and
  resend-verification are not checked (their answers are unchanged), a
  signed-in customer may check out with the address already on their
  account, and admin callers may use any address.

- Download and webhook hardening follow-ups from the #33 redo review:
  a status-only refund (the admin status route writes `status` alone,
  leaving `payment_status = 'paid'`) is now pinned to block both the
  download list and the atomic download UPDATE; the webhook address
  refuse list adds deprecated site-local `fec0::/10`, discard-only
  `100::/64`, and the 6to4 relay anycast block `192.88.99.0/24`.

- Mount the digital-download and webhook-management routes with their auth
  (redo of tranKILL's #33): the handlers existed but were never mounted.
  Downloads: `GET /downloads/{token}` and `GET /downloads/{token}/info` stay
  public (the 256-bit random token is the credential);
  `GET /orders/{id}/downloads` requires the order's customer (or an admin)
  and a paid, unrefunded order — every other case answers 404, so a guessed
  id reveals nothing about whether it exists or who owns it;
  `POST /admin/orders/{id}/items/{item_id}/downloads` is admin-only and now
  records the order's customer on the download (it was left NULL).
  Webhook management moves under `/admin/webhooks` behind admin auth
  (`/webhooks/{gateway}` still receives payment-provider webhooks).
  Two security fixes land with the mounting:
  - Download-limit race: the count was read, checked in Rust and written
    back, so parallel requests all passed the limit. One atomic UPDATE now
    increments only while under the limit, unexpired, and on a paid,
    unrefunded order — before any bytes or a signed URL are served. Pinned
    with 8 parallel requests at limit 3: exactly 3 served, 5 refused.
  - Test-webhook SSRF: the test delivery fetched any stored URL (plain http
    included), followed redirects, and echoed the response body to the
    caller. It now requires https (http only when `payment.test_mode` is on),
    resolves the host itself and refuses loopback, private, link-local
    (including the cloud metadata address), CGNAT, ULA, multicast,
    unspecified, reserved 240/4, 192.0.0/24, 198.18/15, the documentation
    ranges, and IPv4-mapped addresses; transition mechanisms (NAT64, 6to4,
    Teredo) are judged by their embedded IPv4. IP literals — IPv6 included —
    are checked directly. The same gate runs at webhook create and update,
    so an internal target can never be stored for a future dispatcher.
    Delivery connects only to an address it checked (a second DNS answer
    cannot swap the target), follows no redirects, uses short timeouts,
    reads at most 64 KiB of the response, and never stores or echoes the
    body — the answer is the status code and latency only.
  Also fixed while wiring the routes: local-storage downloads fed the signed
  URL into the filesystem reader, so every file download answered 500; the
  route now streams the stored file, confined to the upload directory
  (admin-supplied `file_url` text can no longer traverse out with `..`, an
  absolute path, or a symlink — refused with 400). The download response no
  longer carries an unverified "signed" URL: its `download_url` is the token
  route itself and `expires_at` is the link's own expiry (or null). The
  `Content-Disposition` filename is sanitized to safe ASCII and the full
  title is carried percent-encoded as `filename*=UTF-8''…` — a quote can no
  longer break out of the quoted filename and CR/LF in a title can no
  longer panic the handler. All
  handlers in both files answer via `Error` (their real status, generic 5xx
  messages, details logged), and webhook update failures are no longer
  swallowed.

- Admin bundle-component and license-key routes answer failures with their
  real status (redo of tranKILL's #28): all six handlers answered 200 with
  {"error": "..."} for every failure, including database errors with their
  text. They now return Result<Json, Error>, so invalid input is 400, a
  missing product or component 404, and server failures 5xx with a generic
  message (details logged). Also enforced: component quantity >= 1 on create
  and update (the declared validation was never called), license-key count
  bounded to 1..=1000, and a failed product lookup is no longer reported as
  "Product not found". The error_leak_guard exemption for admin/products.rs
  is removed — the scan now covers every route.
  Note: the error BODY SHAPE on these admin routes changed from the flat
  {"error": "text"} to the structured Error::into_response body
  {"error": {"message", "code", "category"}}. These routes were not mounted
  before, so no live client parses the old shape; any admin tooling written
  against the flat form must read the structured one.

- Hide server error details in every hand-built error response (redo of
  tranKILL's #23): checkout (initiate, shipping, complete, confirm, cart
  access) and saved-card consents answered `{"error": e.to_string()}` for
  every failure, leaking SQL, constraint names and upstream hosts. All 16
  sites now use one shared rule (`routes::error_json` + `Error::public_message`):
  client errors keep their message and their own status (401/403/404/409/422
  are never flattened to 400); server failures answer their real 5xx status
  with a generic message, details logged with the category. A source-scan
  guard test fails if a route reintroduces the `e.to_string()` error-text
  forms (admin/products.rs is exempted pending the #28 redo; the exemption
  self-invalidates when fixed).
  Note: payment-gateway HTTP rejections (`Error::Payment`, a 4xx) still carry
  the gateway's own message — Airwallex includes the raw upstream body — as
  before; only server failures (5xx, e.g. network errors) are hidden. Whether
  customers should see gateway text on payment failures is a separate
  maintainer decision; #23 does not close that question.

- CORS configuration fixes (redo of the CORS half of tranKILL's #34; the
  cost_price half already landed): a `[server.cors]` section that sets
  `allowed_origins` but omits `allowed_methods` or `allowed_headers` now keeps
  the documented defaults instead of empty lists that failed every preflight;
  and `enabled = false` is actually read — it sends no CORS headers, so
  browsers refuse every cross-origin request (same-origin and non-browser
  clients are unaffected). Pinned by a config test and real preflight tests
  through the layer.

- Sessions for refresh tokens: each login opens a session, every refresh
  token works once and is rotated, and presenting a used token ends the
  session (a copied token and the original both stop working). Pre-upgrade
  tokens with no session are exchanged exactly once (recorded in
  `legacy_refresh_used`); a replay is refused and the upgraded device keeps
  working. New `POST /auth/logout` ends a session;
  `POST /customers/me/password` (signed-in) changes the password under the
  login throttle, ends every session and returns fresh tokens. A password
  reset also ends every session and is single-use. Both change and reset
  stamp `password_changed_at`: refresh refuses any token issued before it,
  including pre-upgrade tokens with no session. Upgrading a legacy password
  hash at login is not a change and ends nothing. Passwords are capped at
  128 bytes everywhere. Access tokens stay stateless; their default lifetime
  is now 30 minutes (`security.jwt.expiry_minutes`; a configured
  `expiry_hours` still overrides and warns at startup above 1 h). Expired
  and revoked sessions are cleaned up at the next login plus a bounded
  global sweep. The storefront keeps the rotated refresh token and
  serialises refreshes across tabs.
  **Release order: the storefront build that stores the rotated refresh
  token must be live on every store BEFORE the API with rotation** —
  otherwise logged-in customers are bounced at their first refresh. At the
  same release, remove `expiry_hours` from store configs so the 30-minute
  default applies.

- Enum binds go through `sqlx::Type` (database labels) in the order and
  inventory repositories and order service: order list/count filters,
  create/update/update_status, update_payment_status,
  update_fulfillment_status, service list_orders/process_payment, inventory
  create_reservation/update_reservation_status/record_movement via
  adjust_stock. The UNWIRED methods bound `format!("{:?}").to_lowercase()`
  strings, which Postgres refuses as text against enum columns — those
  calls would have failed at runtime. The wired `update_order_status` path
  was already correct via the `status_db_label` helper + cast; it now binds
  the enum directly and the helper is gone (labels include `cancelled` for
  the lifecycle enum's `Canceled`). New `enum_binds` DB suite (9 pins, each
  mutation-verified red) runs in CI.

- The customer order list pages for real: `GET /orders?page&per_page`
  (defaults 1 and 10, per_page capped at 50, invalid values refused) slices
  newest-first in SQL, scoped to the signed-in customer. `meta.total` is
  the full count for that scope (with `total_pages`), so a storefront can
  render "Showing 11–20 of 47"; a page past the end returns an empty list
  with the real meta. Each order carries `item_count` — visible lines only,
  bundle components left out — and items expose `is_bundle_component`.

- Saving an address as the default (shipping or billing) now clears the
  flag on the customer's other addresses in the SAME transaction, so there
  is never more than one default per kind — the storefront no longer needs
  two calls that can race or half-fail. Concurrent "make this my default"
  writes are serialised per customer; setting a flag to false simply
  un-defaults that address (no other row is promoted).

- Customers can update their own profile: `PUT /customers/me` accepts
  first/last name (trimmed, 1–100 chars), phone (empty clears it) and
  marketing consent. Unknown fields are refused — e-mail, role,
  verification state and tax exemption are not self-service. The shared
  customer update now actually writes phone, marketing consent and tax
  exemption when given (admin paths); previously they were accepted and
  dropped.

- Products and variants created or updated through the API, CLI or an
  importer now write their stock into `inventory_levels` in the same
  transaction — the source the cart gate reads. Before, a product created
  with stock could never be added to a cart ("out of stock" on a product
  showing stock). An update treats the quantity as on-hand at the default
  location: available becomes on-hand minus the COMMITTED reservations
  (derived from `stock_reservations`, healing a drifted reserved counter
  in the same write); other locations' rows are untouched. A count below
  the committed claim stores negative available — an honest oversold state
  the cart refuses — never a silent clamp.

- Storefront account page: Orders, Addresses and Profile tabs. Orders
  show 10 per page, newest first, with the tab and page kept in the URL
  so Back from an order returns to the same page. Addresses are cards,
  and the address form opens only to add or edit one; making an address
  the default is one request (the API clears the previous default).
  Profile edits name, phone and the offers opt-in (`PUT /customers/me`),
  and sends a password link through the existing reset email.
- Sign-ups racing for one e-mail no longer end in a server error: the
  customer repository matches the e-mail unique constraint by name and
  returns the same "Email already exists" client error (400) the service's
  existence check gives. Other unique violations stay database errors.

- Storefront: a signed-in customer's order page loads again. Its browser
  script used the API address and the bundle-line filter without having
  them in scope, so the page stayed on the loading placeholder and the
  invoice could not be downloaded.
- Storefront: `npm run build` runs `astro check` first, so a client
  script that uses a name it can't see fails the build.
- Public product responses no longer expose exact stock counts: the list,
  detail, variant and pack-option JSON carry an `in_stock` flag derived
  from `inventory_levels` — the same source the cart gate uses — instead
  of `inventory_quantity`. Bundles follow their components' levels, so
  the flag can never disagree with what the cart will allow. Staff
  (admin) detail responses keep the exact counts, and the authenticated
  WooCommerce feed is unchanged.
- Customer-facing stock errors no longer reveal on-hand numbers
  ("Not enough stock for '…'").
- The storefront shows only "In stock" / "Out of stock"; the Google
  shopping feed's availability follows the same flag.
- Cart lines are capped at 50 ordered units per product (packs count as
  packs, bundles as bundles ordered — component units are exempt), on add
  and update, before any stock lookup: "You can order up to 50 of '…' at
  a time". The accept/refuse boundary is a fixed policy number, so
  binary-search probing can no longer recover exact stock above the cap.
  Bundle stock refusals name what was ordered, never the short component.
- Cart add/update share a per-IP budget of 30 requests/minute (429 beyond
  it), independent of the cart — fresh guest carts do not reset it.
- Cart merge (on login) combines matching lines clamped at the same cap —
  no duplicate lines, and repeated merges can never accumulate past 50;
  bundle children regenerate from the merged parent so parent and
  children stay consistent. Checkout refuses any line forced over the cap
  before an order or stock reservation is created.
- The admin product listing keeps exact counts (like the admin detail);
  the public listing's in-stock flag for simple products now reads only
  the no-variant inventory rows, matching the cart gate.
- The storefront cart page and drawer show the API's refusal message on
  the row when a quantity update fails, instead of failing silently.
  Error messages render without the API's category prefix ("Validation
  error:", "HTTP 429 … error:") — customers see the message itself.
- HTTP stack moved to axum 0.8 (route paths use the `{id}` syntax),
  axum-server 0.9, tower 0.5, tower-http 0.7, reqwest 0.13 and
  tokio-tungstenite 0.30. Outbound TLS now verifies certificates against
  the system store (rustls-platform-verifier) instead of bundled roots —
  runtime images need `ca-certificates` (docs/deployment already installs
  it). The HTTP→HTTPS redirect reads only the request's `Host` header (or
  URI authority), never `X-Forwarded-Host`, so a client cannot choose
  where it is redirected. Guest cart creation keeps accepting no body,
  an empty body, `null` or unreadable JSON (store currency), which
  axum 0.8's `Option<Json<_>>` alone would reject.

## 0.2.3 — 2026-12-06

- Reserved stock now stays consistent when a paid order is cancelled,
  refunded or fulfilled. Migration 025 adds the `fulfilled` reservation
  status; the read-only report
  `crates/rcommerce-core/sql/reserved_drift_report.sql` lists reservations
  that disagree with their orders.
- The WooCommerce-compatible authentication middleware no longer writes
  consumer credentials to the logs.
- Removed unused legacy write endpoints: `POST /api/v1/orders`,
  `POST /api/v1/payments`, `POST /api/v1/payments/:id/complete`,
  `POST /api/v1/payments/methods`, and the saved-card routes
  (`POST /api/v1/payment-methods`, `GET /api/v1/customers/:id/payment-methods`,
  `DELETE /api/v1/payment-methods/:token`). Orders and payments are created
  through `/api/v1/checkout/*`; payment status, admin refunds, order actions
  and the WooCommerce-compatible API are unchanged.
- The mock payment gateway is compiled only behind the new `mock-gateway`
  cargo feature (enabled by the test suites). Release builds no longer
  contain it and refuse to start with `payment.test_mode = true` or
  `default_gateway = "mock"`.

## 0.2.2 — 2026-11-15

- Contact forms hardened; order list responses now include their items.
- Fresh installs seed a default inventory location, so order creation
  works out of the box.
- New `default_currency` configuration option.
- Demo CLI short-flag conflict resolved.
- CI: a gitleaks secret scan runs on every pull request and push to
  main.
