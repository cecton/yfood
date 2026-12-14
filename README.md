# yfood

A terminal UI for managing your [yfood](https://yfood.com) subscriptions.

yfood runs its subscriptions on **Recharge**, behind Shopify customer accounts
with passwordless login. This tool signs in the same way the storefront does —
yfood emails and texts you a four-digit code — and talks to the Recharge
storefront API with the resulting one-hour access token.

## What it does

- Sign in with yfood's passwordless flow (4-digit code by email and SMS).
- List all your subscriptions: product, quantity, interval, next delivery, status.
- Start a new subscription: pick the product, its frequency and the first
  delivery date, and it joins a box that is already going out where it can.
- Change how often a subscription is delivered.
- Change the quantity.
- Swap the product of an active subscription for another; the frequency picker starts
  on its current one when the new product offers it.
- Move a subscription to another of your saved addresses; the one it ships to now is
  marked in the list.
- Add a one-time product to a delivery: the bars, the shaker, the bottle deposit and
  anything else the store sells once. It goes onto a box already going out at an
  address, or opens a delivery of its own on the date you pick; afterwards its quantity
  can change, it can move to another delivery, or it can be removed. Adding one is
  reachable from a subscription's menu, which starts on that subscription's own address
  and next date, or as "One-time products…" below the list, where existing items are
  changed, moved or removed.
- Skip a subscription's line on the next queued delivery; the others shipping
  in the same box are left alone.
- Reschedule the next delivery of one or several active subscriptions to a date you
  choose. A box is the subscriptions at an address that share a date, so moving some
  of them apart from the rest splits it; the confirmation shows what stays behind.
  Reachable from the subscription's menu, or as "Reschedule deliveries…" below the list.
- "Send now" in the same flow ships the queued delivery today instead of moving it. It
  charges the whole box immediately, so the confirmation lists what ships together and the
  price; the tool then follows the payment for up to 30 seconds and reports its outcome.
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

Pick a subscription, then pick what to do with it, or pick "New subscription…"
below the list to start one — which is also how the menu works on an account that
has none. Every change is confirmed with the concrete before and after before
anything is sent: there is no dry run in the Recharge API, so the confirmation is
the only guard.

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
        GET  api.rechargeapps.com/onetimes
        GET  api.rechargeapps.com/plans?limit=250                (×3 pages)
        GET  api.rechargeapps.com/product_search?limit=250       (×1 page, 2021-01)
menus:  no requests; the plan catalogue is indexed in memory by product
skip:   POST api.rechargeapps.com/charges/<id>/skip  {"purchase_item_ids":[<sub id>]}
add:    GET  api.rechargeapps.com/addresses                       (first use only)
        POST api.rechargeapps.com/subscriptions?commit=true
swap:   PUT  api.rechargeapps.com/subscriptions/<id>?commit=true  {"plan_id":<id>,"external_variant_id":{"ecommerce":"<id>"}}
move:   POST api.rechargeapps.com/subscriptions/<id>/change_address  {"address_id":<id>}
reschedule: POST api.rechargeapps.com/subscriptions/<id>/set_next_charge_date  {"date":"YYYY-MM-DD"}
one-time: POST api.rechargeapps.com/onetimes     {"address_id":<id>,"next_charge_scheduled_at":"YYYY-MM-DDT00:00:00","quantity":<n>,"external_variant_id":{...},"plan_id":<id>}
        PUT  api.rechargeapps.com/onetimes/<id>?commit=true  {"next_charge_scheduled_at":"YYYY-MM-DD"} or {"quantity":<n>}
        DELETE api.rechargeapps.com/onetimes/<id>?commit=true
send now: POST api.rechargeapps.com/charges/<id>/process          (no body)
        GET  api.rechargeapps.com/charges/<id>                    (every 2 s until it leaves pending)
```

The whole plan catalogue is fetched once and kept in memory, so frequency menus
are instant. Skipping is the one operation that acts on a charge rather than on a
subscription; rescheduling acts on the subscription, one call each, and Recharge rebuilds
the boxes from the new dates. Batches only stay apart while their dates do: after a
delivery each subscription advances by its own interval, so lines with different
frequencies can land on the same day again. Recharge groups the subscriptions shipping in the same box into a charge, and `POST
/subscriptions/<id>/charges/skip` answers `422` once such a charge exists. The tool
therefore skips the subscription's line on the queued charge, which moves it to the
following delivery and leaves the rest of the box untouched.

Creating a subscription needs `/addresses` for the `address_id` the create call
insists on, and moving one picks from the same list; rescheduling reads it to name the addresses
in its summary. It is fetched the first time any of these is used. `/product_search` supplies
the Shopify variant ids; it is fetched at startup, since the menus mark out-of-stock
rows from it. It is the one endpoint that does not answer on the pinned API version:
it needs `X-Recharge-Version: 2021-01`, paginates with `page` and `has_more` instead
of a cursor, and returns nearly a megabyte. The stock flag is a snapshot from
startup. A product is offered when the store publishes
it, Recharge carries it, it is not tagged `hide-in-recharge`, and the plan catalogue
has a subscription plan for it — 90 products for the store this was built against.
A variant's `available` flag marks a row "out of stock" in the product menu and on
an active subscription; it is not a filter. `available_country_codes` is not used at
all: the account this was written against receives products listed as `["DE"]`
only. Titles repeat across kinds and markets, so the menu shows the SKU too.

The create body carries the plan id _and_ the plan's interval. Recharge does not
validate `plan_id`, and an id it does not recognise is dropped without an error,
which leaves a subscription with no delivery interval at all; sending the interval
explicitly means a stale plan id only costs the discount, not the cadence. The
first delivery defaults to the date of the next queued charge _at the chosen
address_ — a charge ships to a single address — so the new line joins a box that is
shipping anyway instead of opening a second one on the same day.

A one-time item is not attached to a subscription. Recharge scopes it to an
`address_id` and a `next_charge_scheduled_at`, and folds it into the charge queued for
that date at that address — so adding one on an empty date opens a delivery of its own,
which the confirmation says, because it is a charge the account did not have before.
There is no subscription id in the record and `/subscriptions/<id>/onetimes` is a `404`;
the whole list comes from `/onetimes`, which is why the flow picks a delivery rather
than a subscription. Three things about the endpoint are worth knowing:

- `POST /onetimes` answers `404 "Not Found"`, not a validation error, to a body without
  `address_id`. The date is required unless `add_to_next_charge` is set, and that flag
  itself fails at an address with nothing queued.
- `PUT /onetimes/<id>` takes `next_charge_scheduled_at`, _not_ the `date` that
  `set_next_charge_date` takes. It answers `200` and changes nothing to the wrong field
  name, so a move would silently do nothing; the body has a unit test for that reason.
- `DELETE` needs `?commit=true` as well, or the item stays on its queued charge.

A one-time item is priced at the variant's `unit_price`, the full price, where a
subscription pays `discounted_price`: 79 of the 510 variants in this store differ
(`20.35` against `23.94`), so the one-time menu is priced separately and shows the
one-time amount. The product's `onetime` plan id goes along when it has one, because
that plan can carry a discount (the Batman bars are 10 % off). Twenty-five products
are sold one-time only and have no subscription plan at all — every bar, the shaker,
the bottle deposit — so the one-time menu is not the subscription one: 100 products,
including those 25 that no subscription screen can reach.

Every other request sends `X-Recharge-Version: 2021-11`, which pins the response
shape (decimal strings for prices, integer frequencies, `YYYY-MM-DD` dates,
lowercase statuses). Pagination uses Recharge's cursor form, which forbids any
parameter other than `limit` alongside `cursor`.

## Development

```sh
nix develop          # toolchain only
cargo test           # no network, no terminal required
```

The tests cover the response shapes, the catalogue index and the products it
offers, the create payloads for both a subscription and a one-time item (including
the date field and the two prices), Recharge's error bodies, token decoding and the
login-page scrape, all against fixtures.

## Licence

MIT
