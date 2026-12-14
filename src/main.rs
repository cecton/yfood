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
use catalogue::{Catalogue, Target, onetime_targets, targets, title_groups};
use login::Session;
use models::{Address, Charge, Onetime, Plan, Product, Subscription};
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
    // The one-time items already queued. Each belongs to an address and a date rather
    // than to a subscription, so they are listed and edited on their own.
    let mut onetimes = client.onetimes()?;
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
            Choice::Onetime => {
                manage_onetimes(
                    &client,
                    &catalogue,
                    &charges,
                    &products,
                    cached_addresses(&client, &mut addresses)?,
                    &onetimes,
                    None,
                )?;
                onetimes = client.onetimes()?;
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
            Action::Onetime => {
                manage_onetimes(
                    &client,
                    &catalogue,
                    &charges,
                    &products,
                    cached_addresses(&client, &mut addresses)?,
                    &onetimes,
                    Some(&sub),
                )?;
                // A one-time item joins or opens a delivery, so the charges are as
                // stale as the item list; the subscriptions are not.
                onetimes = client.onetimes()?;
                charges = client.charges()?;
                continue;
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

        // All three lists can have changed: a skip moves the queued delivery, a cancel
        // drops a line, and a sent delivery consumes the one-time items that rode on
        // it. The catalogue cannot change.
        subs = client.subscriptions()?;
        charges = client.charges()?;
        onetimes = client.onetimes()?;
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

/// Adds and manages one-time items.
///
/// A one-time item is not attached to a subscription: Recharge scopes it to an
/// `address_id` and a `next_charge_scheduled_at`, and folds it into the charge queued
/// for that date at that address. `from` is the subscription whose menu was used — its
/// address and next date become the defaults, which is what makes "add a bar to my next
/// box" one answer away. Without it the flow starts from the account's addresses.
fn manage_onetimes(
    client: &Client,
    catalogue: &Catalogue,
    charges: &[Charge],
    products: &[Product],
    addresses: &[Address],
    onetimes: &[Onetime],
    from: Option<&Subscription>,
) -> Result<()> {
    if addresses.is_empty() {
        ui::info("No shipping address to deliver to — add one in the portal.");
        return Ok(());
    }
    // From a subscription the row promised an add, so go straight to it.
    if from.is_some() {
        let targets = onetime_targets(products, catalogue);
        return add_onetime(client, catalogue, charges, &targets, addresses, from);
    }
    let live: Vec<&Onetime> = onetimes.iter().filter(|o| !o.is_cancelled).collect();
    let rows: Vec<String> = live
        .iter()
        .map(|item| {
            // One address needs no label, as in `deliveries_by_date`.
            let address = match addresses {
                [_] => None,
                many => many.iter().find(|a| Some(a.id) == item.address_id),
            };
            ui::onetime_line(item, address)
        })
        .collect();
    match ui::choose_onetime(&rows)? {
        ui::OnetimeChoice::Edit(index) => edit_onetime(client, charges, live[index]),
        ui::OnetimeChoice::Add => {
            let targets = onetime_targets(products, catalogue);
            add_onetime(client, catalogue, charges, &targets, addresses, from)
        }
        ui::OnetimeChoice::Back => Ok(()),
    }
}

fn edit_onetime(client: &Client, charges: &[Charge], item: &Onetime) -> Result<()> {
    let Some(edit) = ui::choose_onetime_edit(item)? else {
        return Ok(());
    };
    match edit {
        ui::OnetimeEdit::Quantity => {
            let Some(qty) = ui::ask_onetime_quantity(item.quantity)? else {
                ui::info("Nothing changed.");
                return Ok(());
            };
            if !ui::confirm_change(
                &format!("{}× {}", item.quantity, item.title()),
                &format!("{qty}× {}", item.title()),
            )? {
                ui::info("Nothing changed.");
                return Ok(());
            }
            let updated = client.set_onetime_quantity(item.id, qty)?;
            ui::info(&format!(
                "{} is now {}×.",
                updated.title(),
                updated.quantity
            ));
            Ok(())
        }
        ui::OnetimeEdit::Move => {
            // Without an address the item's own queued dates cannot be found, and the
            // menu would offer nothing but the week shortcuts. That is a payload this
            // store does not send, so say so rather than pretend the dates are gone.
            let Some(address_id) = item.address_id else {
                ui::error("Recharge returned no address for this item, so it cannot be moved.");
                return Ok(());
            };
            let today = chrono::Local::now().date_naive();
            // The item's own date is not a place to move it to: picking it would send a
            // PUT that changes nothing and confirm a move from a date to itself. The
            // offers are otherwise the add flow's — the boxes queued at the address,
            // then the week shortcuts.
            let current = item.next_charge_scheduled_at.as_deref();
            let offers = onetime_move_offers(charges, address_id, current, today);
            let Nav::Pick(date) = ui::ask_date("Move it to", &offers)? else {
                return Ok(());
            };
            if current == Some(date.as_str()) {
                ui::info("Nothing changed.");
                return Ok(());
            }
            let from = current.unwrap_or("—");
            // The same fact the add confirmation states: a date with no box queued is a
            // charge the account did not have before.
            let to = if joins_delivery(charges, address_id, &date) {
                format!("{date} (joins the box already queued that day)")
            } else {
                format!("{date} (opens a new delivery)")
            };
            if !ui::confirm_change(from, &to)? {
                ui::info("Nothing changed.");
                return Ok(());
            }
            client.set_onetime_date(item.id, &date)?;
            ui::info(&format!("{} now ships on {date}.", item.title()));
            Ok(())
        }
        ui::OnetimeEdit::Remove => {
            if !ui::confirm_destructive(&format!(
                "Remove the {} one-time item ({}×) from the {} delivery?",
                item.title(),
                item.quantity,
                item.next_charge_scheduled_at.as_deref().unwrap_or("next")
            ))? {
                ui::info("Nothing changed.");
                return Ok(());
            }
            client.delete_onetime(item.id)?;
            ui::info(&format!("{} was removed.", item.title()));
            Ok(())
        }
    }
}

/// Walks the add-a-one-time-item screen: address, product, market, quantity, delivery.
/// Nothing is sent until the user confirms.
fn add_onetime(
    client: &Client,
    catalogue: &Catalogue,
    charges: &[Charge],
    targets: &[Target],
    addresses: &[Address],
    from: Option<&Subscription>,
) -> Result<()> {
    let groups = title_groups(targets);
    if groups.is_empty() {
        ui::info("No product on this store can be added as a one-time item.");
        return Ok(());
    }

    // A subscription's own address and next date are the defaults; without a resolvable
    // one the account picks a delivery itself, rather than silently landing on the first
    // address in the list.
    let own_address = from
        .and_then(|s| s.address_id)
        .and_then(|id| addresses.iter().position(|a| a.id == id));
    let mut address = own_address.unwrap_or(0);
    let preferred = from.and_then(|s| s.next_charge_scheduled_at.clone());
    let mut group = 0;
    let mut market = 0;
    let mut quantity = 1;
    let mut history: Vec<Step> = Vec::new();
    let mut step = if addresses.len() > 1 && own_address.is_none() {
        Step::Address
    } else {
        Step::Product
    };

    let delivery = loop {
        let next = match step {
            Step::Address => match ui::choose_address(addresses, None)? {
                Nav::Pick(i) => {
                    address = i;
                    Some(Step::Product)
                }
                Nav::Back => None,
            },
            Step::Product => match ui::choose_group(&groups, true)? {
                Nav::Pick(g) => {
                    group = g;
                    // A one-time item of a title sold in one market has no market step:
                    // there is nothing to choose, exactly as in the new-subscription
                    // screen. Unlike there, a market already subscribed does not decide
                    // it too — the customer chose to add this one.
                    match (groups[g].len() == 1).then_some(0) {
                        Some(m) => {
                            market = m;
                            Some(Step::Quantity)
                        }
                        None => Some(Step::Market),
                    }
                }
                Nav::Back => None,
            },
            Step::Market => match ui::choose_market(groups[group], true)? {
                Nav::Pick(m) => {
                    market = m;
                    Some(Step::Quantity)
                }
                Nav::Back => None,
            },
            Step::Quantity => match ui::ask_new_quantity()? {
                Nav::Pick(q) => {
                    quantity = q;
                    Some(Step::FirstDelivery)
                }
                Nav::Back => None,
            },
            Step::FirstDelivery => {
                let offers = one_time_delivery_offers(
                    charges,
                    addresses[address].id,
                    preferred.as_deref(),
                    chrono::Local::now().date_naive(),
                );
                match ui::ask_date("Add it to which delivery", &offers)? {
                    Nav::Pick(date) => break date,
                    Nav::Back => None,
                }
            }
            // A one-time item has no frequency, and is never swapped.
            Step::Plan => None,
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
    let plan = catalogue.onetime_plan_for(Some(&target.product.product_id()));
    let joins = joins_delivery(charges, address.id, &delivery);
    // An opened delivery is a charge the account did not have before, so the
    // confirmation says which of the two it is.
    let placement = if joins {
        format!("joins the {delivery} delivery")
    } else {
        format!("opens a new delivery on {delivery}")
    };
    let after = format!(
        "{}× {} ({}) · {} each · {placement} · to {}",
        quantity,
        target.product.title,
        target.variant.sku().unwrap_or("-"),
        ui::price_label(target, true),
        address.label()
    );
    if !ui::confirm_change("no one-time item", &after)? {
        ui::info("Nothing changed.");
        return Ok(());
    }

    let item = client.create_onetime(&onetime_body(address, target, plan, quantity, &delivery))?;
    ui::info(&format!(
        "{}× {} ({} {}) was added to the {} delivery.",
        item.quantity,
        item.title(),
        item.price.as_deref().unwrap_or("-"),
        item.presentment_currency.as_deref().unwrap_or(""),
        item.next_charge_scheduled_at
            .as_deref()
            .unwrap_or(&delivery)
    ));
    Ok(())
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
            Step::Product => match ui::choose_group(&groups, false)? {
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
            Step::Market => match ui::choose_market(groups[group], false)? {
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

/// The one-time create call's body.
///
/// The item is scoped to an address and a date, not to a subscription: Recharge folds
/// it into whatever charge is queued then, or opens one. `external_product_id` is
/// optional — Recharge reads the product off the variant — and `plan_id` is not
/// required either, but the product's `onetime` plan carries a discount when it has
/// one, so its id goes along when it exists. `is_onetime` is accepted and ignored; the
/// endpoint is what makes the item one-time.
fn onetime_body(
    address: &Address,
    target: &Target,
    plan: Option<&Plan>,
    quantity: u32,
    delivery: &str,
) -> serde_json::Value {
    let mut body = serde_json::json!({
        "address_id": address.id,
        "external_product_id": { "ecommerce": target.product.product_id() },
        "external_variant_id": { "ecommerce": target.variant.id.to_string() },
        "next_charge_scheduled_at": format!("{delivery}T00:00:00"),
        "quantity": quantity,
        "is_onetime": true,
    });
    if let Some(plan) = plan {
        body["plan_id"] = plan.id.into();
    }
    body
}

/// Whether adding a one-time item at `address_id` on `date` joins a charge already
/// queued, rather than opening a delivery of its own. The confirmation says which,
/// because an opened delivery is a charge the customer did not have before.
fn joins_delivery(charges: &[Charge], address_id: u64, date: &str) -> bool {
    charges
        .iter()
        .filter(|c| c.is_queued())
        .filter(|c| c.address_id == Some(address_id))
        .any(|c| c.scheduled_at.as_deref() == Some(date))
}

/// The deliveries a one-time item can be added to: the ones already queued at the
/// address, then one and two weeks out, so an item can be added to a delivery that is
/// not queued yet. `preferred` is the next date of the subscription whose menu this was
/// reached from, offered first while it is still ahead: that is the delivery the user
/// had in mind.
fn one_time_delivery_offers(
    charges: &[Charge],
    address_id: u64,
    preferred: Option<&str>,
    today: NaiveDate,
) -> Vec<DateOffer> {
    let mut offers = reschedule_offers(charges, &[address_id], today);
    if let Some(preferred) = preferred {
        let ahead = NaiveDate::parse_from_str(preferred, "%Y-%m-%d").is_ok_and(|d| d >= today);
        if ahead && !offers.iter().any(|o| o.date == preferred) {
            offers.insert(
                0,
                DateOffer {
                    date: preferred.to_string(),
                    reason: "this subscription's next delivery".to_string(),
                },
            );
        }
    }
    offers
}

/// The deliveries an existing one-time item can be moved to: the add flow's offers,
/// less the date the item is already on. Picking that date would send a `PUT` that
/// changes nothing and confirm a move from a date to itself.
fn onetime_move_offers(
    charges: &[Charge],
    address_id: u64,
    current: Option<&str>,
    today: NaiveDate,
) -> Vec<DateOffer> {
    one_time_delivery_offers(charges, address_id, None, today)
        .into_iter()
        .filter(|o| Some(o.date.as_str()) != current)
        .collect()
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
            Step::Product => match ui::choose_group(&groups, false)? {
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
            Step::Market => match ui::choose_market(groups[group], false)? {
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

/// The lines of a charge, named as far as they can be: titles of the known
/// subscriptions and of the one-time items, whose line carries the title, plus a
/// count of the lines neither can name.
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

/// The other lines on the same delivery: their titles when they can be named, plus a
/// count of the lines that cannot. A subscription is named from `subs`; a one-time item
/// is named from its charge line, which carries the title — so adding a bar to a box
/// makes the skip and send-now confirmations say so instead of "1 other item(s)".
fn siblings<'a>(
    charge: &'a Charge,
    subs: &'a [Subscription],
    skipped: u64,
) -> (Vec<&'a str>, usize) {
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
            .map(Subscription::title)
            .or(item.title.as_deref())
        {
            Some(title) => named.push(title),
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
    fn a_one_time_item_is_named_from_its_charge_line() {
        // A charge line carries the title, so a one-time item added to a box shows up
        // by name in the skip and send-now confirmations instead of "1 other item(s)".
        let mut c = charge(1, "queued", "2026-11-02", &[7]);
        c.line_items.push(
            serde_json::from_value(serde_json::json!({
                "purchase_item_id": 928853540, "purchase_item_type": "onetime",
                "title": "Fruity Raspberry", "quantity": 1
            }))
            .unwrap(),
        );
        assert_eq!(siblings(&c, &[], 7), (vec!["Fruity Raspberry"], 0));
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

    /// A variant with both prices: 20.35 subscribed, 23.94 one time.
    fn priced_product() -> Product {
        let mut product = product();
        product.variants[0].prices = serde_json::from_value(serde_json::json!({
            "prices": [{ "presentment_prices": [
                { "currency": "PLN", "default_currency": false,
                  "discounted_price": "89.48", "unit_price": "104.62" },
                { "currency": "EUR", "default_currency": true,
                  "discounted_price": "20.35", "unit_price": "23.94" }
            ]}]
        }))
        .unwrap();
        product
    }

    fn onetime_plan() -> Plan {
        serde_json::from_value(serde_json::json!({
            "id": 16435697, "type": "onetime", "title": "One-time",
            "external_product_id": { "ecommerce": "9047084663096" },
        }))
        .unwrap()
    }

    #[test]
    fn the_onetime_payload_names_the_address_the_variant_and_the_date() {
        let product = priced_product();
        let target = Target {
            product: &product,
            variant: product.variant().unwrap(),
        };
        let body = onetime_body(&address(), &target, Some(&onetime_plan()), 2, "2026-12-20");
        assert_eq!(body["address_id"], 174179223);
        assert_eq!(body["external_product_id"]["ecommerce"], "9047084663096");
        assert_eq!(body["external_variant_id"]["ecommerce"], "47997693198648");
        assert_eq!(body["quantity"], 2);
        assert_eq!(body["next_charge_scheduled_at"], "2026-12-20T00:00:00");
        assert_eq!(body["is_onetime"], true);
        assert_eq!(body["plan_id"], 16435697);
        // An item has no cadence. Sending one would make Recharge treat it as a
        // subscription on the same endpoint family.
        assert!(body.get("order_interval_frequency").is_none());
        assert!(body.get("order_interval_unit").is_none());
    }

    #[test]
    fn a_product_without_a_onetime_plan_sends_no_plan_id() {
        let product = priced_product();
        let target = Target {
            product: &product,
            variant: product.variant().unwrap(),
        };
        let body = onetime_body(&address(), &target, None, 1, "2026-12-20");
        assert!(body.get("plan_id").is_none());
        assert_eq!(body["external_variant_id"]["ecommerce"], "47997693198648");
    }

    #[test]
    fn the_onetime_price_is_the_undiscounted_one() {
        // 79 of 510 variants in this store price the two differently; quoting the
        // subscription price would underquote every one-time item.
        let product = priced_product();
        let target = Target {
            product: &product,
            variant: product.variant().unwrap(),
        };
        assert_eq!(ui::price_label(&target, true), "23.94 EUR");
        assert_eq!(ui::price_label(&target, false), "20.35 EUR");
    }

    #[test]
    fn adding_a_onetime_item_joins_a_box_only_when_one_is_queued_then() {
        let charges = vec![queued(1, "2026-12-20", 5), queued(2, "2026-12-27", 6)];
        assert!(joins_delivery(&charges, 5, "2026-12-20"));
        assert!(!joins_delivery(&charges, 5, "2026-12-27"), "other address");
        assert!(
            !joins_delivery(&charges, 5, "2027-01-03"),
            "no box queued that day, so the item opens a delivery of its own"
        );
    }

    #[test]
    fn the_delivery_offers_lead_with_the_subscriptions_next_date() {
        let charges = vec![queued(1, "2026-12-20", 5), queued(2, "2026-12-27", 5)];
        let today = NaiveDate::from_ymd_opt(2026, 12, 1).unwrap();
        let offers: Vec<String> = one_time_delivery_offers(&charges, 5, Some("2027-02-01"), today)
            .into_iter()
            .map(|o| o.date)
            .collect();
        assert_eq!(
            offers[0], "2027-02-01",
            "the next delivery of the subscription whose menu this was reached from"
        );
        assert!(offers.contains(&"2026-12-20".to_string()));
        assert!(offers.contains(&"2026-12-27".to_string()));
    }

    #[test]
    fn an_items_own_date_is_not_offered_as_a_place_to_move_it() {
        // Otherwise the menu leads with a move from a date to itself, and the
        // confirmation reads "2026-12-20 → 2026-12-20 (joins …)".
        let charges = vec![queued(1, "2026-12-20", 5), queued(2, "2026-12-27", 5)];
        let today = NaiveDate::from_ymd_opt(2026, 12, 1).unwrap();
        let offers: Vec<String> = onetime_move_offers(&charges, 5, Some("2026-12-20"), today)
            .into_iter()
            .map(|o| o.date)
            .collect();
        assert!(!offers.contains(&"2026-12-20".to_string()), "its own date");
        assert!(offers.contains(&"2026-12-27".to_string()));
    }

    #[test]
    fn a_past_subscription_date_is_not_offered_as_a_delivery() {
        let charges = vec![queued(1, "2026-12-20", 5)];
        let today = NaiveDate::from_ymd_opt(2026, 12, 1).unwrap();
        let offers: Vec<String> = one_time_delivery_offers(&charges, 5, Some("2020-01-01"), today)
            .into_iter()
            .map(|o| o.date)
            .collect();
        assert!(!offers.contains(&"2020-01-01".to_string()));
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

    fn menu_choices(subs: &mut [Subscription]) -> Vec<ui::Choice> {
        ui::subscription_menu(subs, &HashMap::new())
            .into_iter()
            .map(|(_, choice)| choice)
            .collect()
    }

    #[test]
    fn the_menu_offers_a_new_subscription_and_a_way_out_with_nothing_to_list() {
        // The old code returned early on an empty account, which made "start your
        // first subscription" unreachable exactly where it was needed most.
        let mut subs: Vec<Subscription> = Vec::new();
        assert_eq!(
            menu_choices(&mut subs),
            [
                ui::Choice::NewSubscription,
                ui::Choice::Onetime,
                ui::Choice::Quit
            ],
            "an empty account can still add a one-time product, and quit"
        );

        let mut subs: Vec<Subscription> = serde_json::from_value(serde_json::json!([
            {"id": 1, "status": "active", "order_interval_frequency": 6,
             "order_interval_unit": "week"}
        ]))
        .unwrap();
        assert_eq!(
            menu_choices(&mut subs),
            [
                ui::Choice::Subscription(0),
                ui::Choice::NewSubscription,
                ui::Choice::Onetime,
                ui::Choice::Reschedule,
                ui::Choice::Quit
            ]
        );
    }

    #[test]
    fn a_cancelled_only_account_is_offered_one_time_products_but_no_reschedule() {
        // The choices travel with the rows, so a missing "Reschedule" cannot shift what
        // the row below it means — which is what the row-count arithmetic used to do.
        let mut subs: Vec<Subscription> = serde_json::from_value(serde_json::json!([
            {"id": 1, "status": "cancelled", "order_interval_frequency": 6,
             "order_interval_unit": "week"}
        ]))
        .unwrap();
        let choices = menu_choices(&mut subs);
        assert!(choices.contains(&ui::Choice::Onetime));
        assert!(!choices.contains(&ui::Choice::Reschedule));
        assert_eq!(choices.last(), Some(&ui::Choice::Quit));
    }
}
