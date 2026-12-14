---
title: One-time items are address- and date-scoped
summary: A one-time item is scoped to an address and a date, not to a subscription.
refs: src/api.rs, src/models.rs, src/catalogue.rs, catalogue::onetime_targets, Onetime
---

A one-time item is a product charged once. It is **not attached to a subscription**:
the record carries `address_id` and `next_charge_scheduled_at`, and no subscription id.
`/subscriptions/<id>/onetimes` is a `404`. Recharge folds the item into whatever charge
is queued for that date at that address, and creating one on an empty date **opens a
delivery of its own**, a charge the account did not have before. The flow in
`src/main.rs` therefore picks a delivery rather than a subscription, and its
confirmation says whether it joins a queued box or opens one.

`DELETE /onetimes/<id>` needs `?commit=true`, or the line stays on the queued charge.
`plan_id` is optional; `is_onetime` is accepted and ignored — the endpoint is what makes
the item one-time. `catalogue::onetime_targets` lists what can be added.
