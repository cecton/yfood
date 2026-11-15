mod api;
mod catalogue;
mod jwt;
mod login;
mod models;
mod ui;

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use chrono::{Days, NaiveDate};

use api::{Client, SessionEnd};
use catalogue::{Catalogue, Target, targets, title_groups};
use login::Session;
use models::{Address, Charge, Plan, Product, Subscription};
use ui::{Action, Choice, DateOffer, Nav, RescheduleMode};

fn main() -> Result<()> {
    match run() {
        Ok(()) => Ok(()),
        Err(err) => {
            // A dead session is not a bug: say so plainly and stop. Signing in again
            // needs an emailed code, so the only way forward is a fresh start.
            if let Some(end) = err.downcast_ref::<SessionEnd>() {
                ui::error(&end.to_string());
                std::process::exit(1);
            }
            Err(err)
        }
    }
}

fn run() -> Result<()> {
    let session = establish_session()?;
    let client = Client::new(session.token.clone());
    // A failed request is the only way to learn a token was revoked, so verify once
    // up front rather than after the user has picked a subscription.
    client.check_alive()?;

    // The live subscription list, then the queued deliveries and the plan catalogue.
    // The catalogue is fetched whole — including the one-time plans a new
    // subscription can offer — and lives in memory from here on. The products are
    // fetched once as well: the menus mark out-of-stock rows from them, and that
    // snapshot lasts the session. Addresses are only needed to create, move or
    // reschedule a subscription (the reschedule summary names them), so they are
    // fetched the first time one of those is asked for.
    let mut subs = client.subscriptions()?;
    // Queued deliveries, needed to skip one: Recharge skips a line on a charge,
    // not a date on a subscription.
    let mut charges = client.charges()?;
    let catalogue = Catalogue::new(client.plans()?);
    let products = client.products()?;
    let stock = catalogue::stock_by_variant(&products);
    let mut addresses: Option<Vec<Address>> = None;

    loop {
        ensure_session(&session)?;
        ui::banner(
            &session.email,
            session.minutes_left(),
            subs.len(),
            catalogue.total(),
        );

        let index = match ui::choose_subscription(&mut subs, &stock)? {
            Choice::Quit => return Ok(()),
            Choice::NewSubscription => {
                add_subscription(
                    &client,
                    &catalogue,
                    &subs,
                    &charges,
                    cached_addresses(&client, &mut addresses)?,
                    &products,
                )?;
                // A creation adds a line to a queued delivery as well as a
                // subscription; both lists have to be refetched.
                subs = client.subscriptions()?;
                charges = client.charges()?;
                continue;
            }
            Choice::Reschedule => {
                reschedule_deliveries(
                    &client,
                    &charges,
                    &subs,
                    cached_addresses(&client, &mut addresses)?,
                    None,
                )?;
                subs = client.subscriptions()?;
                charges = client.charges()?;
                continue;
            }
            Choice::Subscription(index) => index,
        };
        let sub = subs[index].clone();

        match ui::choose_action(&sub)? {
            Action::Back => {}
            Action::Frequency => change_frequency(&client, &catalogue, &sub)?,
            Action::Quantity => change_quantity(&client, &sub)?,
            Action::Address => {
                change_address(&client, cached_addresses(&client, &mut addresses)?, &sub)?
            }
            Action::Skip => skip_delivery(&client, &charges, &subs, &sub)?,
            Action::Reschedule => reschedule_deliveries(
                &client,
                &charges,
                &subs,
                cached_addresses(&client, &mut addresses)?,
                Some(sub.id),
            )?,
            Action::Swap => swap_product(&client, &catalogue, &products, &sub)?,
            Action::Cancel => cancel(&client, &sub)?,
            Action::Activate => activate(&client, &sub)?,
            Action::Portal => open_portal(&client)?,
        }

        // Both lists can have changed (a skip moves the queued delivery, a cancel
        // drops a line); the catalogue cannot.
        subs = client.subscriptions()?;
        charges = client.charges()?;
    }
}

/// `YFOOD_TOKEN` is the development escape hatch: it skips the emailed code.
fn establish_session() -> Result<Session> {
    if let Ok(token) = std::env::var("YFOOD_TOKEN") {
        let token = token.trim().to_string();
        if !token.is_empty() {
            let email =
                std::env::var("YFOOD_EMAIL").unwrap_or_else(|_| "(from YFOOD_TOKEN)".into());
            let session = Session::new(token, email)?;
            ensure_session(&session)?;
            return Ok(session);
        }
    }
    ui::info("Signing in to yfood — a 4-digit code will arrive by email and SMS.");
    login::sign_in()
}

fn ensure_session(session: &Session) -> Result<()> {
    if session.is_expired() {
        return Err(SessionEnd::Expired.into());
    }
    Ok(())
}

/// The session's addresses, fetched the first time anything needs them.
fn cached_addresses<'a>(
    client: &Client,
    cache: &'a mut Option<Vec<Address>>,
) -> Result<&'a [Address]> {
    if cache.is_none() {
        *cache = Some(client.addresses()?);
    }
    Ok(cache.as_deref().unwrap_or_default())
}

/// The steps of the new-subscription and swap screens, in the order they are passed
/// through. A swap only passes through the product, market and plan steps.
#[derive(Clone, Copy)]
enum Step {
    Address,
    Product,
    Market,
    Plan,
    Quantity,
    FirstDelivery,
}

/// Walks the new-subscription screen and sends nothing until the user confirms. Back
/// on a step returns to the one shown before it; Back on the first step returns to the
/// subscription menu.
fn add_subscription(
    client: &Client,
    catalogue: &Catalogue,
    subs: &[Subscription],
    charges: &[Charge],
    addresses: &[Address],
    products: &[Product],
) -> Result<()> {
    if addresses.is_empty() {
        ui::info("No shipping address to deliver to — add one in the portal.");
        return Ok(());
    }
    let targets = targets(products, catalogue);
    let groups = title_groups(&targets);
    if groups.is_empty() {
        ui::info("No product on this store can be subscribed to.");
        return Ok(());
    }

    // The answers so far. Going back and picking again overwrites an answer.
    let mut address = 0;
    let mut group = 0;
    let mut market = 0;
    let mut plan = 0;
    let mut quantity = 1;
    let mut history: Vec<Step> = Vec::new();
    let mut step = if addresses.len() > 1 {
        Step::Address
    } else {
        Step::Product
    };

    // `next` is the step to move to, or `None` for Back.
    let first_delivery = loop {
        let next = match step {
            Step::Address => match ui::choose_address(addresses, None)? {
                Nav::Pick(i) => {
                    address = i;
                    Some(Step::Product)
                }
                Nav::Back => None,
            },
            Step::Product => match ui::choose_group(&groups)? {
                Nav::Pick(g) => {
                    group = g;
                    // A market the customer already gets is the one to use; a title
                    // sold in one market has nothing to choose.
                    match subscribed_market(groups[g], subs).or((groups[g].len() == 1).then_some(0))
                    {
                        Some(m) => {
                            market = m;
                            Some(Step::Plan)
                        }
                        None => Some(Step::Market),
                    }
                }
                Nav::Back => None,
            },
            Step::Market => match ui::choose_market(groups[group])? {
                Nav::Pick(m) => {
                    market = m;
                    Some(Step::Plan)
                }
                Nav::Back => None,
            },
            Step::Plan => {
                let target = &groups[group][market];
                let plans = catalogue.subscription_plans_for(Some(&target.product.product_id()));
                match ui::choose_new_plan(&target.product.title, &plans, 0)? {
                    Nav::Pick(p) => {
                        plan = p;
                        Some(Step::Quantity)
                    }
                    Nav::Back => None,
                }
            }
            Step::Quantity => match ui::ask_new_quantity()? {
                Nav::Pick(q) => {
                    quantity = q;
                    Some(Step::FirstDelivery)
                }
                Nav::Back => None,
            },
            // Default the first delivery to the next one queued *for this address*, so
            // the new line rides in a box that is going out anyway. A charge ships to a
            // single address: picking the account's earliest date instead would open a
            // second box on the same day for the other address.
            Step::FirstDelivery => {
                let offers: Vec<DateOffer> = next_delivery(charges, addresses[address].id)
                    .map(|date| DateOffer {
                        date: date.to_string(),
                        reason: "next queued delivery".to_string(),
                    })
                    .into_iter()
                    .collect();
                match ui::ask_date("First delivery", &offers)? {
                    Nav::Pick(date) => break date,
                    Nav::Back => None,
                }
            }
        };
        match next {
            Some(next) => {
                history.push(step);
                step = next;
            }
            None => match history.pop() {
                Some(previous) => step = previous,
                None => return Ok(()),
            },
        }
    };

    let address = &addresses[address];
    let target = &groups[group][market];
    let plan = catalogue.subscription_plans_for(Some(&target.product.product_id()))[plan];
    let after = format!(
        "{}× {} ({}) · {} · first delivery {} · to {}",
        quantity,
        target.product.title,
        target.variant.sku().unwrap_or("-"),
        plan.short_interval(),
        first_delivery,
        address.label()
    );
    if !ui::confirm_change("no subscription", &after)? {
        ui::info("Nothing changed.");
        return Ok(());
    }

    let subscription = client.create_subscription(&subscription_body(
        address,
        target,
        plan,
        quantity,
        &first_delivery,
    ))?;
    ui::info(&format!(
        "{} is now {} ({}× / {}), next {}.",
        subscription.title(),
        subscription.status,
        subscription.quantity,
        subscription.interval(),
        subscription
            .next_charge_scheduled_at
            .as_deref()
            .unwrap_or("-")
    ));
    Ok(())
}

/// The market of a title the customer already receives, if any: one with an active
/// subscription. That is the market they get, so it is used without asking. A
/// cancelled subscription delivers nothing and must not pin the title to its market.
fn subscribed_market(group: &[Target], subs: &[Subscription]) -> Option<usize> {
    group.iter().position(|t| {
        let product_id = t.product.product_id();
        subs.iter()
            .any(|s| s.is_active() && s.product_id() == Some(product_id.as_str()))
    })
}

/// The date the next queued delivery at `address_id` is scheduled for, if any — the
/// default first delivery for a new subscription.
fn next_delivery(charges: &[Charge], address_id: u64) -> Option<&str> {
    charges
        .iter()
        .filter(|c| c.is_queued())
        .filter(|c| c.address_id == Some(address_id))
        .filter_map(|c| c.scheduled_at.as_deref())
        // A charge without a date must not win: `None` sorts before every date.
        .min()
}

/// The create call's body.
///
/// `plan_id` alone is not enough. Recharge does not check it, and an id it does not
/// know is dropped without an error, which leaves a subscription with no interval at
/// all — so the interval is sent explicitly as well, from the plan that was picked,
/// and a stale plan id degrades to the right cadence instead of an inert
/// subscription. `plan_id` still goes along: it pins the discount the plan carries.
fn subscription_body(
    address: &Address,
    target: &Target,
    plan: &Plan,
    quantity: u32,
    first_delivery: &str,
) -> serde_json::Value {
    let mut body = serde_json::json!({
        "address_id": address.id,
        "external_product_id": { "ecommerce": target.product.product_id() },
        "external_variant_id": { "ecommerce": target.variant.id.to_string() },
        "plan_id": plan.id,
        "quantity": quantity,
        "next_charge_scheduled_at": first_delivery,
    });
    if let Some((frequency, unit)) = plan.interval() {
        body["order_interval_frequency"] = frequency.into();
        body["order_interval_unit"] = unit.into();
        body["charge_interval_frequency"] = frequency.into();
    }
    body
}

/// The targets a subscription can be swapped to: all but the variant it already has.
fn swap_targets<'a>(targets: Vec<Target<'a>>, current_variant: Option<&str>) -> Vec<Target<'a>> {
    targets
        .into_iter()
        .filter(|t| Some(t.variant.id.to_string().as_str()) != current_variant)
        .collect()
}

/// The plan to start on in a swap: the one with the subscription's current interval,
/// or the first when the target does not offer it.
fn default_plan(plans: &[&Plan], frequency: i64, unit: &str) -> usize {
    plans
        .iter()
        .position(|p| p.interval() == Some((frequency, unit)))
        .unwrap_or(0)
}

/// Swaps the product a subscription delivers. The plan comes from the target product,
/// never from the subscription: the old plan belongs to the old product.
fn swap_product(
    client: &Client,
    catalogue: &Catalogue,
    products: &[Product],
    sub: &Subscription,
) -> Result<()> {
    let targets = swap_targets(targets(products, catalogue), sub.variant_id());
    let groups = title_groups(&targets);
    if groups.is_empty() {
        ui::info("No other product on this store can be subscribed to.");
        return Ok(());
    }

    let mut group = 0;
    let mut market = 0;
    let mut history: Vec<Step> = Vec::new();
    let mut step = Step::Product;
    let plan = loop {
        let next = match step {
            Step::Product => match ui::choose_group(&groups)? {
                Nav::Pick(g) => {
                    group = g;
                    if groups[g].len() == 1 {
                        market = 0;
                        Some(Step::Plan)
                    } else {
                        Some(Step::Market)
                    }
                }
                Nav::Back => None,
            },
            Step::Market => match ui::choose_market(groups[group])? {
                Nav::Pick(m) => {
                    market = m;
                    Some(Step::Plan)
                }
                Nav::Back => None,
            },
            Step::Plan => {
                let target = &groups[group][market];
                let plans = catalogue.subscription_plans_for(Some(&target.product.product_id()));
                let default = default_plan(
                    &plans,
                    sub.order_interval_frequency,
                    &sub.order_interval_unit,
                );
                match ui::choose_new_plan(&target.product.title, &plans, default)? {
                    Nav::Pick(p) => break p,
                    Nav::Back => None,
                }
            }
            _ => unreachable!("a swap has no other step"),
        };
        match next {
            Some(next) => {
                history.push(step);
                step = next;
            }
            None => match history.pop() {
                Some(previous) => step = previous,
                None => return Ok(()),
            },
        }
    };

    let target = &groups[group][market];
    let plan = catalogue.subscription_plans_for(Some(&target.product.product_id()))[plan];
    let before = format!("{} · {}", sub.label(), sub.interval());
    let after = format!(
        "{} ({}) · {}",
        target.product.title,
        target.variant.sku().unwrap_or("-"),
        plan.short_interval()
    );
    if !ui::confirm_change(&before, &after)? {
        ui::info("Nothing changed.");
        return Ok(());
    }
    client.swap_subscription(sub.id, &target.variant.id.to_string(), plan.id)?;
    ui::info(&format!(
        "Now delivering {} ({}), {}.",
        target.product.title,
        target.variant.sku().unwrap_or("-"),
        plan.short_interval()
    ));
    Ok(())
}

fn change_frequency(client: &Client, catalogue: &Catalogue, sub: &Subscription) -> Result<()> {
    let Some(plan) = ui::choose_plan(catalogue, sub)? else {
        return Ok(());
    };
    let before = sub.interval();
    let after = plan
        .interval()
        .map(|(n, unit)| format!("{n} {unit}"))
        .unwrap_or_else(|| plan.title.clone());
    if before == after {
        ui::info("That is already the current frequency.");
        return Ok(());
    }
    if !ui::confirm_change(&before, &after)? {
        ui::info("Nothing changed.");
        return Ok(());
    }
    let updated = client.set_plan_and_quantity(sub.id, Some(plan.id), None)?;
    ui::info(&format!(
        "{} is now delivered every {}.",
        updated.title(),
        updated.interval()
    ));
    Ok(())
}

fn change_quantity(client: &Client, sub: &Subscription) -> Result<()> {
    let Some(qty) = ui::ask_quantity(sub.quantity)? else {
        ui::info("Nothing changed.");
        return Ok(());
    };
    if !ui::confirm_change(
        &format!("{}× {}", sub.quantity, sub.title()),
        &format!("{qty}× {}", sub.title()),
    )? {
        ui::info("Nothing changed.");
        return Ok(());
    }
    let updated = client.set_plan_and_quantity(sub.id, None, Some(qty))?;
    ui::info(&format!(
        "{} is now {}×.",
        updated.title(),
        updated.quantity
    ));
    Ok(())
}

fn change_address(client: &Client, addresses: &[Address], sub: &Subscription) -> Result<()> {
    let Nav::Pick(index) = ui::choose_address(addresses, sub.address_id)? else {
        return Ok(());
    };
    let new = &addresses[index];
    if sub.address_id == Some(new.id) {
        ui::info("That is already the delivery address.");
        return Ok(());
    }
    let before = addresses
        .iter()
        .find(|a| Some(a.id) == sub.address_id)
        .map(Address::label)
        .unwrap_or_else(|| "(unknown address)".to_string());
    if !ui::confirm_change(&before, &new.label())? {
        ui::info("Nothing changed.");
        return Ok(());
    }
    let updated = client.change_subscription_address(sub.id, new.id)?;
    ui::info(&format!(
        "{} now ships to {}.",
        updated.title(),
        new.label()
    ));
    Ok(())
}

/// The dates worth offering for a move: the deliveries already queued at the
/// subscriptions' addresses (moving into one avoids opening a second box), then one and
/// two weeks from `today`. Dates before `today` are left out.
fn reschedule_offers(charges: &[Charge], address_ids: &[u64], today: NaiveDate) -> Vec<DateOffer> {
    let mut offers: Vec<DateOffer> = Vec::new();
    let mut queued: Vec<&str> = charges
        .iter()
        .filter(|c| c.is_queued())
        .filter(|c| c.address_id.is_some_and(|a| address_ids.contains(&a)))
        .filter_map(|c| c.scheduled_at.as_deref())
        .filter(|d| NaiveDate::parse_from_str(d, "%Y-%m-%d").is_ok_and(|d| d >= today))
        .collect();
    queued.sort_unstable();
    queued.dedup();
    for date in queued {
        offers.push(DateOffer {
            date: date.to_string(),
            reason: "a delivery is already queued then".to_string(),
        });
    }
    for (weeks, reason) in [(1, "in 1 week"), (2, "in 2 weeks")] {
        if let Some(date) = today.checked_add_days(Days::new(weeks * 7)) {
            let date = date.format("%Y-%m-%d").to_string();
            if !offers.iter().any(|o| o.date == date) {
                offers.push(DateOffer {
                    date,
                    reason: reason.to_string(),
                });
            }
        }
    }
    offers
}

/// Whether moving `sub` to `date` lands it in a box that is already queued that day at
/// its address (other than the one it is in now).
fn joins_existing_box(charges: &[Charge], sub: &Subscription, date: &str) -> bool {
    let own = next_queued(charges, sub.id).map(|c| c.id);
    charges
        .iter()
        .filter(|c| c.is_queued())
        .filter(|c| Some(c.id) != own)
        .filter(|c| c.address_id.is_some() && c.address_id == sub.address_id)
        .any(|c| c.scheduled_at.as_deref() == Some(date))
}

/// What stays behind when the `moved` subscriptions leave their queued delivery: one
/// line per delivery that keeps other lines, naming the ones `subs` can name and
/// counting the rest.
fn left_behind(charges: &[Charge], subs: &[Subscription], moved: &[u64]) -> Vec<String> {
    let mut lines = Vec::new();
    let mut seen: Vec<u64> = Vec::new();
    for id in moved {
        let Some(charge) = next_queued(charges, *id) else {
            continue;
        };
        if seen.contains(&charge.id) {
            continue;
        }
        seen.push(charge.id);
        let (mut named, mut unnamed) = (Vec::new(), 0);
        for item in &charge.line_items {
            let sub_id = item.subscription_id();
            if sub_id.is_some_and(|i| moved.contains(&i)) {
                continue;
            }
            match sub_id.and_then(|i| subs.iter().find(|s| s.id == i)) {
                Some(sub) => named.push(sub.title()),
                None => unnamed += 1,
            }
        }
        if named.is_empty() && unnamed == 0 {
            continue;
        }
        let mut stays = named.join(", ");
        if unnamed > 0 {
            if stays.is_empty() {
                stays = format!("{unnamed} other item(s)");
            } else {
                stays.push_str(&format!(" plus {unnamed} other item(s)"));
            }
        }
        lines.push(format!(
            "Staying on the {} delivery: {stays}.",
            charge.scheduled_at.as_deref().unwrap_or("next")
        ));
    }
    lines
}

/// The active subscriptions with a next date, one line per delivery: the date, the
/// address when the account has several, and what ships.
fn deliveries_by_date(subs: &[Subscription], addresses: &[Address]) -> Vec<String> {
    let mut groups: BTreeMap<(&str, Option<u64>), Vec<&str>> = BTreeMap::new();
    for sub in subs.iter().filter(|s| s.is_active()) {
        if let Some(date) = sub.next_charge_scheduled_at.as_deref() {
            groups
                .entry((date, sub.address_id))
                .or_default()
                .push(sub.title());
        }
    }
    groups
        .into_iter()
        .map(|((date, address_id), titles)| {
            let place = match addresses.len() {
                0 | 1 => String::new(),
                _ => format!(
                    " · {}",
                    addresses
                        .iter()
                        .find(|a| Some(a.id) == address_id)
                        .map_or_else(|| "(unknown address)".to_string(), Address::label)
                ),
            };
            format!("{date}{place}: {}", titles.join(", "))
        })
        .collect()
}

/// Moves the next delivery of several subscriptions to one date, or sends it now. A box
/// is the subscriptions at an address that share a date, so moving some of them apart
/// from the rest is how it is split. `preselected` is the subscription ticked to start
/// with. Each subscription is its own call: a failure is reported and the others still go.
fn reschedule_deliveries(
    client: &Client,
    charges: &[Charge],
    subs: &[Subscription],
    addresses: &[Address],
    preselected: Option<u64>,
) -> Result<()> {
    let active: Vec<&Subscription> = subs.iter().filter(|s| s.is_active()).collect();
    if active.is_empty() {
        ui::info("No active subscription to reschedule.");
        return Ok(());
    }
    let rows: Vec<String> = active
        .iter()
        .map(|s| {
            format!(
                "{} · {} · next {}",
                s.label(),
                s.interval(),
                s.next_charge_scheduled_at.as_deref().unwrap_or("—")
            )
        })
        .collect();
    let preselected = preselected.and_then(|id| active.iter().position(|s| s.id == id));
    let Some(ticked) = ui::choose_reschedule(&rows, preselected)? else {
        return Ok(());
    };
    if ticked.is_empty() {
        ui::info("Nothing changed.");
        return Ok(());
    }
    let chosen: Vec<&Subscription> = ticked.iter().map(|&i| active[i]).collect();

    let Some(mode) = ui::choose_reschedule_mode()? else {
        return Ok(());
    };
    if matches!(mode, RescheduleMode::SendNow) {
        send_now(client, charges, subs, &chosen)?;
        return show_deliveries(client, addresses);
    }

    let address_ids: Vec<u64> = chosen.iter().filter_map(|s| s.address_id).collect();
    let today = chrono::Local::now().date_naive();
    let offers = reschedule_offers(charges, &address_ids, today);
    let Nav::Pick(date) = ui::ask_date("Move the next delivery to", &offers)? else {
        return Ok(());
    };

    let mut prompt = String::from("Reschedule:");
    for sub in &chosen {
        let from = sub.next_charge_scheduled_at.as_deref().unwrap_or("—");
        prompt.push_str(&format!("\n  {}: {from} → {date}", sub.label()));
        if joins_existing_box(charges, sub, &date) {
            prompt.push_str(" (joins the box already scheduled that day)");
        }
    }
    let moved: Vec<u64> = chosen.iter().map(|s| s.id).collect();
    for line in left_behind(charges, subs, &moved) {
        prompt.push_str(&format!("\n{line}"));
    }
    prompt.push_str(
        "\nFollowing deliveries continue from the new date at each one's own frequency.\nGo ahead?",
    );
    if !ui::confirm_destructive(&prompt)? {
        ui::info("Nothing changed.");
        return Ok(());
    }

    let mut failed = 0;
    for sub in &chosen {
        match client.set_next_charge_date(sub.id, &date) {
            Ok(updated) => ui::info(&format!(
                "{} now ships on {}.",
                updated.title(),
                updated.next_charge_scheduled_at.as_deref().unwrap_or(&date)
            )),
            // A dead session fails every call after it as well.
            Err(err) if err.downcast_ref::<SessionEnd>().is_some() => return Err(err),
            Err(err) => {
                failed += 1;
                ui::error(&format!("{} was not moved: {err:#}", sub.label()));
            }
        }
    }
    if failed > 0 {
        ui::error(&format!(
            "{failed} of {} subscription(s) were not moved.",
            chosen.len()
        ));
    }

    show_deliveries(client, addresses)
}

/// Shows where everything ships now, so the result can be checked at a glance.
fn show_deliveries(client: &Client, addresses: &[Address]) -> Result<()> {
    let now = client.subscriptions()?;
    ui::info("Deliveries now:");
    for line in deliveries_by_date(&now, addresses) {
        ui::info(&format!("  {line}"));
    }
    Ok(())
}

/// How often, and for how long, a sent charge is followed until it leaves `pending`.
const POLL_EVERY: Duration = Duration::from_secs(2);
const POLL_FOR: Duration = Duration::from_secs(30);

/// The queued charges that carry the chosen subscriptions, each once however many
/// of the subscriptions ride on it, in the order they are first met; and the chosen
/// subscriptions with no queued charge.
fn charges_to_send<'a, 'b>(
    charges: &'a [Charge],
    chosen: &[&'b Subscription],
) -> (Vec<&'a Charge>, Vec<&'b Subscription>) {
    let mut to_send: Vec<&Charge> = Vec::new();
    let mut without = Vec::new();
    for sub in chosen {
        match next_queued(charges, sub.id) {
            Some(charge) if to_send.iter().any(|c| c.id == charge.id) => {}
            Some(charge) => to_send.push(charge),
            None => without.push(*sub),
        }
    }
    (to_send, without)
}

/// The lines of a charge, named as far as `subs` can: titles of the known
/// subscriptions, plus a count of the lines it cannot name.
fn box_contents(charge: &Charge, subs: &[Subscription]) -> String {
    let (named, unnamed) = siblings(charge, subs, 0);
    match (named.is_empty(), unnamed) {
        (_, 0) => named.join(", "),
        (true, n) => format!("{n} item(s)"),
        (false, n) => format!("{} plus {n} other item(s)", named.join(", ")),
    }
}

/// "Send now": charges the delivery holding each chosen subscription right away.
/// Recharge acts on the whole charge, so everything in the box ships and is paid for,
/// which the confirmation says. Each charge is its own call, and is followed until
/// it succeeds, fails or the wait runs out, because the call itself only starts it.
fn send_now(
    client: &Client,
    charges: &[Charge],
    subs: &[Subscription],
    chosen: &[&Subscription],
) -> Result<()> {
    let (to_send, without) = charges_to_send(charges, chosen);
    for sub in &without {
        ui::info(&format!("{} has no queued delivery to send.", sub.label()));
    }
    if to_send.is_empty() {
        ui::info("Nothing changed.");
        return Ok(());
    }

    let mut prompt = String::from("Send now, charged immediately:");
    for charge in &to_send {
        let price = match (&charge.total_price, &charge.currency) {
            (Some(p), Some(c)) => format!("{p} {c}"),
            (Some(p), None) => p.clone(),
            _ => "an unknown amount".to_string(),
        };
        let when = charge.scheduled_at.as_deref().unwrap_or("—");
        prompt.push_str(&format!(
            "\n  Delivery of {when}: {}\n  Charged now: {price}",
            box_contents(charge, subs)
        ));
    }
    prompt.push_str("\nThe whole box ships, not only the ticked subscriptions.\nGo ahead?");
    if !ui::confirm_destructive(&prompt)? {
        ui::info("Nothing changed.");
        return Ok(());
    }

    for charge in to_send {
        let sent = match client.process_charge(charge.id) {
            Ok(sent) => sent,
            // A dead session fails every call after it as well.
            Err(err) if err.downcast_ref::<SessionEnd>().is_some() => return Err(err),
            Err(err) => {
                ui::error(&format!("The delivery was not sent: {err:#}"));
                continue;
            }
        };
        let started = Instant::now();
        let mut current = sent;
        let mut lost = None;
        while current.status.as_deref() == Some("pending") && started.elapsed() < POLL_FOR {
            std::thread::sleep(POLL_EVERY);
            match client.charge(charge.id) {
                Ok(next) => current = next,
                // A dead session fails every call after it as well.
                Err(err) if err.downcast_ref::<SessionEnd>().is_some() => return Err(err),
                Err(err) => {
                    lost = Some(err);
                    break;
                }
            }
        }
        if let Some(err) = lost {
            // The charge was already sent, so the rest of the deliveries still go out.
            ui::error(&format!(
                "Could not check the delivery, it may still be processing: {err:#}"
            ));
            continue;
        }
        match current.status.as_deref() {
            Some("success") => ui::info("Sent: the charge went through."),
            Some("error") => ui::error(&format!(
                "The charge failed: {}",
                current.error.as_deref().unwrap_or("no reason given")
            )),
            Some("pending") | None => ui::info("Still processing; check again in a moment."),
            Some(other) => ui::error(&format!("The charge ended as {other}.")),
        }
    }
    Ok(())
}

/// The queued delivery holding this subscription, if any.
fn next_queued(charges: &[Charge], subscription_id: u64) -> Option<&Charge> {
    charges
        .iter()
        .filter(|c| c.is_queued())
        .filter(|c| c.subscription_ids().any(|id| id == subscription_id))
        // A charge without a date must not win: `None` sorts before every date.
        .min_by_key(|c| (c.scheduled_at.is_none(), c.scheduled_at.clone()))
}

/// The other lines on the same delivery: their titles when `subs` can name them,
/// plus a count of the lines it cannot (already-cancelled subscriptions and
/// one-time items, which are not in `subs`). Naming none of them while the box has
/// company would tell the user the skip is theirs alone.
fn siblings<'a>(charge: &Charge, subs: &'a [Subscription], skipped: u64) -> (Vec<&'a str>, usize) {
    let mut named = Vec::new();
    let mut unnamed = 0;
    for item in charge
        .line_items
        .iter()
        .filter(|li| li.subscription_id() != Some(skipped))
    {
        match item
            .subscription_id()
            .and_then(|id| subs.iter().find(|s| s.id == id))
        {
            Some(sub) => named.push(sub.title()),
            None => unnamed += 1,
        }
    }
    (named, unnamed)
}

/// Skipping removes a subscription's line from a delivery that is already queued;
/// Recharge does not accept a new date here (see [`crate::api::Client::skip_charge_item`]).
fn skip_delivery(
    client: &Client,
    charges: &[Charge],
    subs: &[Subscription],
    sub: &Subscription,
) -> Result<()> {
    let Some(charge) = next_queued(charges, sub.id) else {
        ui::info(&format!(
            "{} has no queued delivery to skip yet.",
            sub.title()
        ));
        return Ok(());
    };
    let when = charge.scheduled_at.as_deref();
    let (others, unknown) = siblings(charge, subs, sub.id);

    let mut prompt = match when {
        Some(when) => format!("Skip the {when} delivery of {}?", sub.title()),
        None => format!("Skip the next delivery of {}?", sub.title()),
    };
    if !others.is_empty() || unknown > 0 {
        let named = others.join(", ");
        let together = match (named.is_empty(), unknown) {
            (_, 0) => named,
            (true, n) => format!("{n} other item(s)"),
            (false, n) => format!("{named} plus {n} other item(s)"),
        };
        prompt.push_str(&format!(
            "\nIt ships together with: {together}. Those are not affected."
        ));
    }
    if !ui::confirm_destructive(&prompt)? {
        ui::info("Nothing changed.");
        return Ok(());
    }
    client.skip_charge_item(charge.id, sub.id)?;
    ui::info(&match when {
        Some(when) => format!(
            "Skipped the {when} delivery of {}. It resumes on the following one.",
            sub.title()
        ),
        None => format!(
            "Skipped the next delivery of {}. It resumes on the following one.",
            sub.title()
        ),
    });
    Ok(())
}

fn cancel(client: &Client, sub: &Subscription) -> Result<()> {
    if !ui::confirm_destructive(&format!(
        "Cancel the {} subscription ({}× / {})? This cannot be undone from here.",
        sub.title(),
        sub.quantity,
        sub.interval()
    ))? {
        ui::info("Nothing changed.");
        return Ok(());
    }
    let Some(reason) = ui::ask_cancel_reason()? else {
        ui::info("Nothing changed.");
        return Ok(());
    };
    let updated = client.cancel(sub.id, &reason)?;
    ui::info(&format!("{} is now {}.", updated.title(), updated.status));
    Ok(())
}

fn activate(client: &Client, sub: &Subscription) -> Result<()> {
    if !ui::confirm_destructive(&format!("Reactivate the {} subscription?", sub.title()))? {
        ui::info("Nothing changed.");
        return Ok(());
    }
    let updated = client.activate(sub.id)?;
    ui::info(&format!("{} is now {}.", updated.title(), updated.status));
    Ok(())
}

fn open_portal(client: &Client) -> Result<()> {
    let Some(url) = client.portal_url()? else {
        bail!("Recharge did not return a portal link");
    };
    ui::info(&url);
    let opener = if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    match std::process::Command::new(opener).arg(&url).status() {
        Ok(_) => {}
        Err(_) => ui::error("Could not open a browser; the link is above."),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    fn charge(id: u64, status: &str, at: &str, subs: &[u64]) -> Charge {
        let items: Vec<String> = subs
            .iter()
            .map(|s| format!(r#"{{"purchase_item_id":{s},"purchase_item_type":"subscription"}}"#))
            .collect();
        serde_json::from_str(&format!(
            r#"{{"id":{id},"status":"{status}","scheduled_at":"{at}","line_items":[{}]}}"#,
            items.join(",")
        ))
        .unwrap()
    }

    #[test]
    fn picks_the_earliest_queued_charge_holding_the_subscription() {
        let charges = vec![
            charge(1, "success", "2026-10-23", &[7]),
            charge(2, "queued", "2026-12-12", &[7]),
            charge(3, "queued", "2026-11-02", &[7]),
        ];
        assert_eq!(next_queued(&charges, 7).map(|c| c.id), Some(3));
    }

    #[test]
    fn never_picks_a_charge_that_was_already_skipped() {
        // A skipped charge still lists the subscription; picking it again would
        // mean "skipping" a delivery that is already gone.
        let charges = vec![
            charge(1, "skipped", "2026-11-02", &[7]),
            charge(2, "queued", "2026-12-12", &[7]),
        ];
        assert_eq!(next_queued(&charges, 7).map(|c| c.id), Some(2));
    }

    #[test]
    fn reports_nothing_when_the_subscription_is_not_queued() {
        let charges = vec![charge(1, "queued", "2026-11-02", &[9])];
        assert!(next_queued(&charges, 7).is_none());
        assert!(next_queued(&[], 7).is_none());
    }

    #[test]
    fn an_undated_charge_does_not_win_over_a_dated_one() {
        let undated: Charge = serde_json::from_str(
            r#"{"id":1,"status":"queued","scheduled_at":null,
                 "line_items":[{"purchase_item_id":7,"purchase_item_type":"subscription"}]}"#,
        )
        .unwrap();
        let charges = vec![undated, charge(2, "queued", "2026-11-02", &[7])];
        assert_eq!(next_queued(&charges, 7).map(|c| c.id), Some(2));
    }

    fn sub_for(id: u64) -> Subscription {
        sub_at(id, "Box", "2026-11-16", 1)
    }

    #[test]
    fn send_now_processes_each_queued_charge_once() {
        let charges = [
            charge(1, "queued", "2026-11-16", &[10, 11]),
            charge(2, "queued", "2026-11-23", &[12]),
        ];
        let (a, b, c) = (sub_for(10), sub_for(11), sub_for(12));
        let (send, without) = charges_to_send(&charges, &[&a, &b, &c]);
        assert_eq!(send.iter().map(|c| c.id).collect::<Vec<_>>(), [1, 2]);
        assert!(without.is_empty());
    }

    #[test]
    fn send_now_reports_subscriptions_without_a_queued_charge() {
        let charges = [
            charge(1, "queued", "2026-11-16", &[10]),
            charge(2, "success", "2026-11-01", &[11]),
        ];
        let (a, b, c) = (sub_for(10), sub_for(11), sub_for(12));
        let (send, without) = charges_to_send(&charges, &[&a, &b, &c]);
        assert_eq!(send.iter().map(|c| c.id).collect::<Vec<_>>(), [1]);
        assert_eq!(without.iter().map(|s| s.id).collect::<Vec<_>>(), [11, 12]);
    }

    #[test]
    fn names_the_siblings_it_knows_and_counts_the_rest() {
        let c = charge(1, "queued", "2026-11-02", &[7, 8]);
        let subs: Vec<Subscription> = serde_json::from_str(
            r#"[{"id":8,"status":"active","product_title":"Vanilla",
                 "order_interval_frequency":4,"order_interval_unit":"weeks"}]"#,
        )
        .unwrap();
        assert_eq!(siblings(&c, &subs, 7), (vec!["Vanilla"], 0));
        assert_eq!(siblings(&c, &[], 7), (vec![], 1));
    }

    #[test]
    fn a_one_time_item_is_not_named_as_a_subscription_sibling() {
        let mut c = charge(1, "queued", "2026-11-02", &[7, 8]);
        // A one-time item whose id happens to equal the id of subscription 8.
        c.line_items.push(
            serde_json::from_value(serde_json::json!({
                "purchase_item_id": 8, "purchase_item_type": "onetime"
            }))
            .unwrap(),
        );
        let subs: Vec<Subscription> = serde_json::from_str(
            r#"[{"id":8,"status":"active","product_title":"Vanilla",
                 "order_interval_frequency":4,"order_interval_unit":"weeks"}]"#,
        )
        .unwrap();
        assert_eq!(siblings(&c, &subs, 7), (vec!["Vanilla"], 1));
    }

    #[test]
    fn a_charge_exposes_only_its_subscription_lines() {
        let c: Charge = serde_json::from_str(
            r#"{"id":1,"status":"queued","scheduled_at":"2026-11-02","line_items":[
                 {"purchase_item_id":11,"purchase_item_type":"subscription"},
                 {"purchase_item_id":22,"purchase_item_type":"onetime"}]}"#,
        )
        .unwrap();
        assert_eq!(c.subscription_ids().collect::<Vec<_>>(), vec![11]);
    }

    fn address() -> Address {
        serde_json::from_value(serde_json::json!({
            "id": 174179223, "address1": "rue de Mont 17", "zip": "5330",
            "city": "Maillen", "country_code": "BE"
        }))
        .unwrap()
    }

    fn product() -> Product {
        serde_json::from_str(
            r#"{
                "external_product_id": 9047084663096,
                "title": "Happy Banana",
                "type": "Drink",
                "variants": [{ "id": 47997693198648, "sku": "006_NL" }]
            }"#,
        )
        .unwrap()
    }

    fn plan() -> Plan {
        serde_json::from_value(serde_json::json!({
            "id": 20111876,
            "type": "subscription",
            "title": "Delivery every 6 weeks with 15% discount",
            "external_product_id": { "ecommerce": "9047084663096" },
            "subscription_preferences": {
                "order_interval_frequency": 6,
                "interval_unit": "week",
            }
        }))
        .unwrap()
    }

    #[test]
    fn the_create_payload_carries_the_ids_and_the_interval() {
        let product = product();
        let target = Target {
            product: &product,
            variant: product.variant().unwrap(),
        };
        let body = subscription_body(&address(), &target, &plan(), 2, "2026-11-02");
        assert_eq!(body["address_id"], 174179223);
        assert_eq!(body["external_product_id"]["ecommerce"], "9047084663096");
        assert_eq!(body["external_variant_id"]["ecommerce"], "47997693198648");
        assert_eq!(body["plan_id"], 20111876);
        assert_eq!(body["quantity"], 2);
        assert_eq!(body["next_charge_scheduled_at"], "2026-11-02");
        // Recharge drops an unknown `plan_id` without an error, which leaves a
        // subscription with no interval; sending these alongside is what keeps the
        // cadence when that happens.
        assert_eq!(body["order_interval_frequency"], 6);
        assert_eq!(body["order_interval_unit"], "week");
        assert_eq!(body["charge_interval_frequency"], 6);
    }

    #[test]
    fn a_plan_without_an_interval_sends_no_interval_fields() {
        let product = product();
        let target = Target {
            product: &product,
            variant: product.variant().unwrap(),
        };
        let onetime: Plan = serde_json::from_value(serde_json::json!({
            "id": 7, "type": "onetime", "title": "Onetime",
            "external_product_id": { "ecommerce": "9047084663096" },
        }))
        .unwrap();
        let body = subscription_body(&address(), &target, &onetime, 1, "2026-11-02");
        assert!(body.get("order_interval_frequency").is_none());
        assert!(body.get("order_interval_unit").is_none());
        assert!(body.get("charge_interval_frequency").is_none());
        assert_eq!(body["plan_id"], 7);
    }

    fn queued(id: u64, at: &str, address_id: u64) -> Charge {
        serde_json::from_value(serde_json::json!({
            "id": id, "status": "queued", "scheduled_at": at, "address_id": address_id
        }))
        .unwrap()
    }

    #[test]
    fn the_default_first_delivery_comes_from_a_charge_at_the_chosen_address() {
        // A charge ships to one address; two subscriptions on different addresses
        // never share a box, so another address's date must not be offered as the
        // default — it would silently open a second delivery on the same day.
        let charges = vec![
            Charge {
                status: Some("success".into()),
                ..queued(1, "2026-10-01", 174179223)
            },
            queued(2, "2026-11-02", 174179223),
            queued(3, "2026-11-09", 174179223),
            queued(4, "2026-11-05", 232129195),
        ];
        assert_eq!(next_delivery(&charges, 174179223), Some("2026-11-02"));
        assert_eq!(next_delivery(&charges, 232129195), Some("2026-11-05"));
        assert_eq!(next_delivery(&charges, 999), None);
    }

    #[test]
    fn a_charge_without_a_date_or_address_is_never_the_default() {
        let undated: Charge = serde_json::from_value(serde_json::json!({
            "id": 1, "status": "queued", "scheduled_at": null, "address_id": 7
        }))
        .unwrap();
        let no_address: Charge = serde_json::from_value(serde_json::json!({
            "id": 2, "status": "queued", "scheduled_at": "2026-11-02"
        }))
        .unwrap();
        assert_eq!(next_delivery(&[undated, no_address], 7), None);
    }

    #[test]
    fn a_subscribed_market_is_the_one_used_for_its_title() {
        let mut nl = product();
        nl.external_product_id = 1;
        let mut de = product();
        de.external_product_id = 2;
        let group = [
            Target {
                product: &nl,
                variant: nl.variant().unwrap(),
            },
            Target {
                product: &de,
                variant: de.variant().unwrap(),
            },
        ];
        let on_de: Vec<Subscription> = serde_json::from_value(serde_json::json!([
            {"id": 1, "status": "active", "order_interval_frequency": 6,
             "order_interval_unit": "week", "external_product_id": {"ecommerce": "2"}}
        ]))
        .unwrap();
        assert_eq!(subscribed_market(&group, &on_de), Some(1));
        assert_eq!(subscribed_market(&group, &[]), None);
        let cancelled_on_de: Vec<Subscription> = serde_json::from_value(serde_json::json!([
            {"id": 1, "status": "cancelled", "order_interval_frequency": 6,
             "order_interval_unit": "week", "external_product_id": {"ecommerce": "2"}}
        ]))
        .unwrap();
        assert_eq!(
            subscribed_market(&group, &cancelled_on_de),
            None,
            "a cancelled subscription does not pin the title to its market"
        );
    }

    fn sub_at(id: u64, title: &str, date: &str, address: u64) -> Subscription {
        serde_json::from_value(serde_json::json!({
            "id": id, "status": "active", "product_title": title,
            "order_interval_frequency": 2, "order_interval_unit": "weeks",
            "next_charge_scheduled_at": date, "address_id": address
        }))
        .unwrap()
    }

    #[test]
    fn offers_list_queued_dates_at_the_address_then_the_week_shortcuts() {
        let today = NaiveDate::from_ymd_opt(2026, 10, 31).unwrap();
        let charges = vec![
            queued(1, "2026-11-07", 5),
            queued(2, "2026-11-07", 5),
            queued(3, "2026-10-01", 5),
            queued(4, "2026-11-20", 6),
        ];
        let dates: Vec<String> = reschedule_offers(&charges, &[5], today)
            .into_iter()
            .map(|o| o.date)
            .collect();
        // The 7th is both queued and one week out, so it is offered once.
        assert_eq!(dates, ["2026-11-07", "2026-11-14"]);
    }

    #[test]
    fn a_move_into_a_box_already_queued_is_flagged() {
        let charges = vec![
            charge_at(1, "2026-11-02", 5, &[7]),
            charge_at(2, "2026-11-09", 5, &[8]),
            charge_at(3, "2026-11-16", 6, &[9]),
        ];
        let sub = sub_at(7, "Vanilla", "2026-11-02", 5);
        assert!(joins_existing_box(&charges, &sub, "2026-11-09"));
        assert!(!joins_existing_box(&charges, &sub, "2026-11-02"), "own box");
        assert!(
            !joins_existing_box(&charges, &sub, "2026-11-16"),
            "other address"
        );
    }

    fn charge_at(id: u64, at: &str, address: u64, subs: &[u64]) -> Charge {
        Charge {
            address_id: Some(address),
            ..charge(id, "queued", at, subs)
        }
    }

    #[test]
    fn what_stays_on_the_old_delivery_is_named_and_counted() {
        let charges = vec![charge_at(1, "2026-11-02", 5, &[7, 8, 9, 10])];
        let subs = vec![
            sub_at(7, "A", "2026-11-02", 5),
            sub_at(8, "B", "2026-11-02", 5),
            sub_at(9, "C", "2026-11-02", 5),
        ];
        assert_eq!(
            left_behind(&charges, &subs, &[7, 8]),
            ["Staying on the 2026-11-02 delivery: C plus 1 other item(s)."]
        );
        let all = left_behind(&charges, &subs, &[7, 8, 9, 10]);
        assert!(all.is_empty(), "nothing stays when the whole box moves");
    }

    #[test]
    fn a_one_time_item_is_not_mistaken_for_a_subscription() {
        let mut charge = charge_at(1, "2026-11-02", 5, &[7, 8]);
        // A one-time item whose id happens to equal the id of subscription 9.
        charge.line_items.push(
            serde_json::from_value(serde_json::json!({
                "purchase_item_id": 9, "purchase_item_type": "onetime"
            }))
            .unwrap(),
        );
        let subs = vec![
            sub_at(7, "A", "2026-11-02", 5),
            sub_at(8, "B", "2026-11-02", 5),
            sub_at(9, "C", "2026-11-02", 5),
        ];
        assert_eq!(
            left_behind(&[charge], &subs, &[7]),
            ["Staying on the 2026-11-02 delivery: B plus 1 other item(s)."]
        );
    }

    #[test]
    fn the_result_is_grouped_by_date_and_address() {
        let subs = vec![
            sub_at(1, "A", "2026-11-09", 5),
            sub_at(2, "B", "2026-11-09", 5),
            sub_at(3, "C", "2026-11-16", 5),
            sub_at(4, "D", "2026-11-09", 6),
            Subscription {
                status: "cancelled".into(),
                ..sub_at(5, "E", "2026-11-09", 5)
            },
        ];
        let addr = |id: u64, city: &str| -> Address {
            serde_json::from_value(serde_json::json!({"id": id, "city": city})).unwrap()
        };
        assert_eq!(
            deliveries_by_date(&subs, &[addr(5, "Maillen"), addr(6, "Namur")]),
            [
                "2026-11-09 · Maillen: A, B",
                "2026-11-09 · Namur: D",
                "2026-11-16 · Maillen: C"
            ]
        );
        assert_eq!(
            deliveries_by_date(&subs, &[addr(5, "Maillen")])[0],
            "2026-11-09: A, B",
            "one address needs no label"
        );
    }

    fn subscription(status: &str) -> Subscription {
        serde_json::from_value(serde_json::json!({
            "id": 1, "status": status, "order_interval_frequency": 6,
            "order_interval_unit": "week"
        }))
        .unwrap()
    }

    #[test]
    fn swap_is_offered_only_on_an_active_subscription() {
        let actions = |status| -> Vec<Action> {
            ui::action_menu(&subscription(status))
                .into_iter()
                .map(|(_, a)| a)
                .collect()
        };
        assert!(actions("active").contains(&Action::Swap));
        assert!(!actions("cancelled").contains(&Action::Swap));
    }

    #[test]
    fn the_current_variant_is_not_a_swap_target() {
        let product = product();
        let targets = vec![Target {
            product: &product,
            variant: product.variant().unwrap(),
        }];
        assert_eq!(
            swap_targets(targets.clone(), Some("47997693198648")).len(),
            0
        );
        assert_eq!(swap_targets(targets.clone(), Some("1")).len(), 1);
        assert_eq!(swap_targets(targets, None).len(), 1);
    }

    #[test]
    fn a_swap_starts_on_the_current_interval_or_the_first_plan() {
        let with = |weeks: i64| -> Plan {
            let mut p = plan();
            p.subscription_preferences.order_interval_frequency = Some(weeks);
            p
        };
        let (two, four, six) = (with(2), with(4), with(6));
        let plans = [&two, &four, &six];
        assert_eq!(default_plan(&plans, 4, "week"), 1);
        assert_eq!(
            default_plan(&plans, 8, "week"),
            0,
            "no match falls back to the first"
        );
        assert_eq!(default_plan(&plans, 4, "month"), 0, "the unit counts too");
    }

    #[test]
    fn the_menu_offers_a_new_subscription_and_a_way_out_with_nothing_to_list() {
        // The old code returned early on an empty account, which made "start your
        // first subscription" unreachable exactly where it was needed most. The two
        // rows after the (empty) list are the entry and Quit.
        let mut subs: Vec<Subscription> = Vec::new();
        let (rows, new_at) = ui::subscription_menu(&mut subs, &HashMap::new());
        assert_eq!(new_at, 0, "no subscriptions, so the entry comes first");
        assert_eq!(rows.len(), 2, "the entry, then Quit");
        assert!(rows[new_at].contains("New subscription"));

        let mut subs: Vec<Subscription> = serde_json::from_value(serde_json::json!([
            {"id": 1, "status": "active", "order_interval_frequency": 6,
             "order_interval_unit": "week"}
        ]))
        .unwrap();
        let (rows, new_at) = ui::subscription_menu(&mut subs, &HashMap::new());
        assert_eq!(new_at, 1, "the entry sits directly below the list");
        assert_eq!(rows.len(), 4);
        assert!(rows[2].contains("Reschedule"), "below New subscription");
        assert!(rows[3].contains("Quit"));
    }
}
