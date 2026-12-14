---
title: The onetimes endpoint's silent failures
summary: A missing address_id is a 404, the date field is not the one set_next_charge_date takes, and DELETE needs commit=true.
refs: src/api.rs, onetime_date_body, set_onetime_date
---

Three details of the `/onetimes` endpoint contradict what the neighbouring endpoints
do, and each one fails silently or misleadingly:

- `POST /onetimes` answers `404 "Not Found"`, not a validation error, to a body without
  `address_id` — easy to misread as a wrong URL. The date is required unless
  `add_to_next_charge` is set, and that flag itself fails (`422 "is not valid since
  there is no future charge date"`) at an address with nothing queued, so sending a date
  is always the better path.
- `PUT /onetimes/<id>` takes `next_charge_scheduled_at`, **not** the `date` that
  `Client::set_next_charge_date` takes. It answers `200` and changes nothing to the
  wrong field name, so a move silently does nothing. `onetime_date_body` exists so the
  body has a unit test pinning the field name.
- `DELETE /onetimes/<id>` needs `?commit=true`, or the line stays on the queued charge.

All three were found by driving the live API, not by reading a spec.
