---
title: One-time pricing and which products can be added
summary: One-time items pay the full unit_price, not the subscription discount, and 25 products are sold one-time only.
refs: src/ui.rs, src/catalogue.rs, Prices::full, catalogue::onetime_targets, price_label
---

A one-time item is charged the variant's `unit_price`, the full price, where a
subscription pays `discounted_price`: 79 of the 510 variants in this store differ
(`20.35` subscribed against `23.94` one time). `Prices::full()` reads it, and the
one-time product menu is priced with `ui::price_label(target, true)` — reusing the
subscription price would underquote every one-time item.

The product's `onetime` plan id is sent along when it has one, because such a plan can
carry a discount: the Batman bars have a 10 % off `onetime` plan. A product without one
still takes the item at full price. Verified live: with the `onetime` plan id, and with
no `plan_id` at all, Recharge stores exactly `unit_price`; with a _subscription_ plan id
it stores `discounted_price`, so the one-time plan is the right one to send.

The one-time menu is not the subscription menu. 25 products are sold one-time only and
have no subscription plan at all — every bar, the shaker, the bottle deposit — so
`catalogue::onetime_targets` requires an `onetime` plan rather than a subscription one,
and offers 100 products where `catalogue::targets` cannot reach those 25 at all.
