# rCommerce Admin

An optional browser admin for rCommerce: view orders and customers, and take the common order actions (add a shipment, change status, refund, cancel). The command line stays the default way to run a store.

It is off unless a store deploys it. When deployed, it lives on its own address (`admin.<store>`), separate from the shop, and talks to the same API over the same origin with a session cookie. Nothing is stored in `localStorage` or `sessionStorage`, and no tokens are read in JavaScript.

Deploying it: serve the built `dist/` on the admin host and route `/api/` on that same host to the API, so every call is same-origin. Never serve the admin on the storefront's origin. On the API, set `admin.origin` to the admin host's exact origin (scheme, host and port). The API refuses admin cookie sessions from any other origin, and with it unset admin sign-in is off. A storefront may stay in `allowed_origins` for its own cross-origin calls.

Where the pieces go:

- The build keeps a deployed admin out of search indexes three ways: `public/robots.txt` (disallow all), the `X-Robots-Tag: noindex, nofollow, noarchive` header in `public/_headers`, and a `noindex` meta robots tag in every page. Keep all three if the build is served on something other than Cloudflare Pages.
- `/api/` on the admin host must reach the store's API. `functions/api/[[path]].js` is a Cloudflare Pages function that forwards it (same-origin cookie and request headers pass through, responses are never cached, upstream https only, redirects refused); set `API_ORIGIN` to the store API's origin — scheme and host only — in the Pages project settings for each deployment. On any other host the same job is a proxy rule; the only requirement is that `/api/` answers from the admin origin. `tests/proxy.smoke.mjs` is a plain-node smoke test for the function: `node tests/proxy.smoke.mjs` from this directory.

Deploying on Cloudflare Pages, repeatable from this directory: `cp wrangler.toml.example wrangler.toml` and set the project name, `npm run build`, `npx wrangler pages secret put API_ORIGIN --project-name <name>` with the store API's https origin, `npx wrangler pages deploy --branch main`. That layout uploads `dist/` plus a Functions bundle carrying the `/api/` proxy. `wrangler.toml` is gitignored: it names a real project, and per-store project names and origins belong to the deploying side, not this repository.

Two-step sign-in is optional. Accounts without it see a banner on every page and get shorter sessions. Refunds, cancel-with-refund and "Confirm without payment" ask again for a 6-digit code, or the password if there is no authenticator.

Built with Astro (static output), TypeScript and plain CSS. No React, no Tailwind. Fonts are self-hosted through `@fontsource`.

## Run it with made-up data

Sign-in, sign-out and session keep-alive use the API's `/api/v1/admin/session` endpoints (an HttpOnly cookie). Two-step sign-in, authenticator set-up and the re-confirm before money moves (refunds, paid cancels, confirm without payment) use the API's 2FA endpoints; they need `admin.totp_key` on the API (see `docs/api/admin-sessions.md`), and without it set-up says the store has not turned on authenticators. The QR code is drawn in the browser. A stub mode serves example data from `src/lib/stub.ts`.

```sh
cd admin
npm install
npm run dev        # http://localhost:4322, stub mode is on via .env.development
```

In stub mode you start signed in as an account without 2FA. Add `?stub=2fa`, `?stub=no2fa` or `?stub=out` to any page address to switch the fake account. Add `?idlewarn=1` to see the sign-out warning. Order `BW-10483` (unpaid, not in the list) is at `/order/?id=BW-10483`. Edits made in the demo live in `sessionStorage` for the tab only.

## Build

```sh
npm run build      # astro check && astro build, output in dist/
npm run preview
```

A normal build has stub mode off and talks to the API. To build a demo, run `PUBLIC_ADMIN_STUB=1 npm run build`.

## Settings

| Variable | Meaning | Default |
| --- | --- | --- |
| `PUBLIC_API_BASE` | API origin prefix; empty means same origin | empty |
| `PUBLIC_ADMIN_STUB` | `1` to use made-up data | off |
| `PUBLIC_STORE_NAME` | Name shown under the logo | `Your store` |
| `PUBLIC_STORE_TIMEZONE` | IANA zone used to show dates | `UTC` |
| `PUBLIC_STORE_TZ_LABEL` | Short label after the placed time, such as `SGT` | none |

## Layout

- `src/pages`: one page per screen. Detail and action pages take `?id=` because the output is static.
- `src/layouts/Layout.astro`: header, navigation, no-2FA banner slot.
- `src/components/SignOutWarning.astro`: the idle warning banner.
- `src/lib/api.ts`: all API calls (cookie session, `credentials: 'include'`).
- `src/lib/lifecycle.ts`: client copy of the order status moves in `crates/rcommerce-core/src/order/lifecycle.rs`, without Cancelled and Refunded. Keep the two in step.
- `src/lib/stub.ts`: example data.
