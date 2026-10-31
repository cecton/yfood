# yfood

A terminal UI for managing your [yfood](https://yfood.com) subscriptions.

yfood runs its subscriptions on **Recharge**, behind Shopify customer accounts
with passwordless login. This tool signs in the same way the storefront does —
yfood emails and texts you a four-digit code — and talks to the Recharge
storefront API with the resulting one-hour access token.

## What it does

- Sign in with yfood's passwordless flow (4-digit code by email and SMS).
- List all your subscriptions: product, quantity, interval, next delivery, status.
- Change how often a subscription is delivered.
- Change the quantity.
- Skip a subscription's line on the next queued delivery; the others shipping
  in the same box are left alone.
- Cancel, or reactivate, a subscription.
- Open the full Recharge customer portal in your browser for everything else.

## What it does not do

It never stores anything. The access token lives in memory for the length of the
process and disappears when you quit; there is no config file, no cache
directory, and no password. When the one-hour token expires the program exits
and asks you to start it again, because signing in needs a new emailed code.

## Install

With Nix:

```sh
nix run github:you/yfood      # or: nix build .#  → ./result/bin/yfood
```

With Cargo:

```sh
cargo install --path .
```

## Use

```sh
yfood
```

Pick a subscription, then pick what to do with it. Every change is confirmed
with the concrete before and after before anything is sent: there is no dry run
in the Recharge API, so the confirmation is the only guard.

### Signing in without an email code

For development, an access token can be supplied directly and the login screen
is skipped:

```sh
YFOOD_TOKEN=$(cat /tmp/yfood-token) cargo run
```

`YFOOD_EMAIL` sets the default address on the login prompt.

## How it works

```
login:  GET  yfood.com/tools/recurring/get-subscription-access   → identifier
        POST …/…check_email_send_four_digit_code_step2/          → code by email+SMS
        POST …/…entercodefrommessage_step3/                      → portal token
        POST admin.rechargeapps.com/customers/<hash>/access      → access token
load:   GET  api.rechargeapps.com/subscriptions?limit=250&include=address
        GET  api.rechargeapps.com/charges?sort_by=scheduled_at-asc
        GET  api.rechargeapps.com/plans?limit=250                (×3 pages)
menus:  no requests; the plan catalogue is indexed in memory by product
skip:   POST api.rechargeapps.com/charges/<id>/skip  {"purchase_item_ids":[<sub id>]}
```

The whole plan catalogue is fetched once and kept in memory, so frequency menus
are instant and a future "add a subscription" screen needs no extra round trip.
Skipping is the one operation that does not act on a subscription. Recharge groups
the subscriptions shipping in the same box into a charge, and `POST
/subscriptions/<id>/charges/skip` answers `422` once such a charge exists. The tool
therefore skips the subscription's line on the queued charge, which moves it to the
following delivery and leaves the rest of the box untouched.

Every request sends `X-Recharge-Version: 2021-11`, which pins the response shape
(decimal strings for prices, integer frequencies, `YYYY-MM-DD` dates, lowercase
statuses). Pagination uses Recharge's cursor form, which forbids any parameter
other than `limit` alongside `cursor`.

## Development

```sh
nix develop          # toolchain only
cargo test           # no network, no terminal required
```

The tests cover the response shapes, the catalogue index, token decoding and the
login-page scrape, all against fixtures.

## Licence

MIT
