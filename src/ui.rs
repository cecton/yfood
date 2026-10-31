use std::collections::HashMap;

use anyhow::{Context, Result};
use console::Term;
use dialoguer::{Confirm, Input, Select, theme::ColorfulTheme};

use crate::catalogue::{Catalogue, Target};
use crate::models::{Address, Plan, Subscription};

/// The label on a row whose variant the store reports as not in stock.
const OUT_OF_STOCK: &str = "out of stock";

fn theme() -> ColorfulTheme {
    ColorfulTheme::default()
}

fn term() -> Term {
    Term::buffered_stderr()
}

/// Prompts fail rather than panic when there is no terminal, so `yfood | tee log`
/// and friends get one readable line instead of a stack trace.
fn pick(prompt: &str, items: &[String], default: usize) -> Result<usize> {
    Select::with_theme(&theme())
        .with_prompt(prompt)
        .items(items)
        .default(default)
        .interact_on(&term())
        .context("this needs an interactive terminal")
}

fn confirm(prompt: &str) -> Result<bool> {
    Confirm::with_theme(&theme())
        .with_prompt(prompt)
        .default(false)
        .interact_on(&term())
        .context("this needs an interactive terminal")
}

fn ask<T>(prompt: &str, default: Option<T>) -> Result<T>
where
    T: Clone + std::str::FromStr + ToString,
    <T as std::str::FromStr>::Err: ToString,
{
    let theme = theme();
    let mut input = Input::<T>::with_theme(&theme).with_prompt(prompt);
    if let Some(d) = default {
        input = input.default(d);
    }
    input
        .interact_text_on(&term())
        .context("this needs an interactive terminal")
}

/// `stock` is keyed by variant id (see `catalogue::stock_by_variant`). Only an active
/// subscription is marked: a cancelled one will not ship, so its stock is irrelevant.
pub fn subscription_line(sub: &Subscription, stock: &HashMap<String, bool>) -> String {
    let next = sub
        .next_charge_scheduled_at
        .clone()
        .unwrap_or_else(|| "—".into());
    let line = format!(
        "{:<5} {:<20} {:>2}× / {:<7} next {:<10} {}",
        sub.id,
        truncate(sub.title(), 20),
        sub.quantity,
        sub.interval(),
        next,
        sub.status
    );
    let out_of_stock = sub.is_active()
        && sub
            .variant_id()
            .and_then(|id| stock.get(id))
            .is_some_and(|available| !available);
    if out_of_stock {
        format!("{line}  {OUT_OF_STOCK}")
    } else {
        line
    }
}

fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Action {
    Frequency,
    Quantity,
    Address,
    Skip,
    Swap,
    Cancel,
    Activate,
    Portal,
    Back,
}

/// The rows of the action menu, each with the action it runs. Swapping and cancelling
/// only make sense on an active subscription.
pub fn action_menu(sub: &Subscription) -> Vec<(String, Action)> {
    let mut rows = vec![
        (
            "Change how often it is delivered".to_string(),
            Action::Frequency,
        ),
        (
            format!("Change quantity (now {})", sub.quantity),
            Action::Quantity,
        ),
        ("Change the delivery address".to_string(), Action::Address),
        ("Skip the next delivery".to_string(), Action::Skip),
    ];
    if sub.is_active() {
        rows.push(("Swap the product".to_string(), Action::Swap));
        rows.push(("Cancel this subscription".to_string(), Action::Cancel));
    } else {
        rows.push(("Reactivate this subscription".to_string(), Action::Activate));
    }
    rows.push((
        "Open the full portal in a browser".to_string(),
        Action::Portal,
    ));
    rows.push(("Back".to_string(), Action::Back));
    rows
}

pub fn choose_action(sub: &Subscription) -> Result<Action> {
    let menu = action_menu(sub);
    let labels: Vec<String> = menu.iter().map(|(label, _)| label.clone()).collect();
    let index = pick(
        &format!("What do you want to do with {}?", sub.label()),
        &labels,
        0,
    )?;
    Ok(menu.get(index).map_or(Action::Back, |(_, action)| *action))
}

/// Orders the subscription menu: active first, then by next delivery date, then
/// alphabetically by product title. Within a group, a subscription without a
/// next date — a cancelled one usually has none — sorts last, the same
/// convention `next_queued` uses for undated charges. The list is sorted here,
/// not where it is fetched, because it is refetched after every action and the
/// menu is the one consumer that cares about the order.
fn sort_for_menu(subs: &mut [Subscription]) {
    subs.sort_by_key(|s| {
        (
            !s.is_active(),
            s.next_charge_scheduled_at.is_none(),
            s.next_charge_scheduled_at.clone(),
            s.title().to_lowercase(),
        )
    });
}

/// What the top-level menu resolves to. The list of subscriptions is no longer the
/// only way out of the program, so the caller has to be told which of the three.
pub enum Choice {
    /// An index into the slice `choose_subscription` sorted.
    Subscription(usize),
    NewSubscription,
    Quit,
}

/// The rows of the subscription menu and the index of the "New subscription" entry,
/// which is the list length. Split out from [`choose_subscription`] so the shape can
/// be tested without a terminal.
pub fn subscription_menu(
    subs: &mut [Subscription],
    stock: &HashMap<String, bool>,
) -> (Vec<String>, usize) {
    sort_for_menu(subs);
    let count = subs.len();
    let mut rows: Vec<String> = subs.iter().map(|s| subscription_line(s, stock)).collect();
    rows.push("New subscription…".to_string());
    rows.push("Quit".to_string());
    (rows, count)
}

/// The menu shows the list in [`sort_for_menu`] order and returns an index into
/// that same (now sorted) slice, so the caller can index it directly. "New
/// subscription" and "Quit" are appended after the list, so an account with no
/// subscriptions still has something to pick.
pub fn choose_subscription(
    subs: &mut [Subscription],
    stock: &HashMap<String, bool>,
) -> Result<Choice> {
    let (rows, count) = subscription_menu(subs, stock);
    let prompt = if count == 0 {
        "No subscriptions yet"
    } else {
        "Subscriptions"
    };
    Ok(match pick(prompt, &rows, 0)? {
        i if i == count => Choice::NewSubscription,
        i if i > count => Choice::Quit,
        i => Choice::Subscription(i),
    })
}

/// What a step of the new-subscription screen resolves to: a pick, or Back to the step
/// before it.
pub enum Nav<T> {
    Pick(T),
    Back,
}

/// The row that steps back, the same one `choose_action` ends with.
const BACK: &str = "Back";

/// Maps the row a picker returned to `Nav`. The Back row is the one after the `options`.
fn nav(index: usize, options: usize) -> Nav<usize> {
    if index < options {
        Nav::Pick(index)
    } else {
        Nav::Back
    }
}

/// Returns the address to deliver to. `current` is the address a subscription being
/// moved ships to now, and that row is marked; a new subscription passes `None`. The
/// new-subscription screen only asks when the account has several addresses.
pub fn choose_address(addresses: &[Address], current: Option<u64>) -> Result<Nav<usize>> {
    let mut labels: Vec<String> = addresses.iter().map(|a| address_row(a, current)).collect();
    labels.push(BACK.to_string());
    Ok(nav(pick("Deliver to", &labels, 0)?, addresses.len()))
}

fn address_row(address: &Address, current: Option<u64>) -> String {
    if current == Some(address.id) {
        format!("{}  (current)", address.label())
    } else {
        address.label()
    }
}

/// `"Fruity Strawberry    Drink   60002_DE   20.35 EUR"` — the title alone is not
/// enough: 90 products share 30 titles, and the same drink is sold per market.
pub fn target_line(target: &Target) -> String {
    let price = match (
        target.variant.prices.discounted(),
        target.variant.prices.currency(),
    ) {
        (Some(price), Some(currency)) => format!("{price} {currency}"),
        (Some(price), None) => price.to_string(),
        _ => "-".to_string(),
    };
    let line = format!(
        "{:<24} {:<7} {:<12} {:>10}",
        truncate(&target.product.title, 24),
        truncate(&target.product.kind, 7),
        target.variant.sku().unwrap_or("-"),
        price
    );
    if target.variant.available == Some(false) {
        format!("{line}  {OUT_OF_STOCK}")
    } else {
        line
    }
}

/// The product menu: one row per title and kind, so a drink sold in several markets
/// is one row. A title sold in a single market shows its SKU and price, since there
/// is no market step to show them later.
pub fn choose_group(groups: &[&[Target]]) -> Result<Nav<usize>> {
    let mut rows: Vec<String> = groups.iter().map(|g| group_line(g)).collect();
    rows.push(BACK.to_string());
    Ok(nav(pick("Which product?", &rows, 0)?, groups.len()))
}

fn group_line(group: &[Target]) -> String {
    match group {
        [only] => target_line(only),
        [first, ..] => format!(
            "{:<24} {:<7} {} markets",
            truncate(&first.product.title, 24),
            truncate(&first.product.kind, 7),
            group.len()
        ),
        [] => String::new(),
    }
}

/// The market of a title, with its SKU and price. Only asked when the title is sold in
/// more than one.
pub fn choose_market(group: &[Target]) -> Result<Nav<usize>> {
    let title = group.first().map_or("", |t| t.product.title.as_str());
    let mut rows: Vec<String> = group.iter().map(target_line).collect();
    rows.push(BACK.to_string());
    Ok(nav(
        pick(&format!("Which market for {title}?"), &rows, 0)?,
        group.len(),
    ))
}

/// The delivery frequency of the product a subscription is started on or swapped to.
/// `default` is the row the cursor starts on.
pub fn choose_new_plan(title: &str, plans: &[&Plan], default: usize) -> Result<Nav<usize>> {
    let mut rows: Vec<String> = plans.iter().map(|p| p.short_interval()).collect();
    rows.push(BACK.to_string());
    Ok(nav(
        pick(&format!("Delivery frequency for {title}"), &rows, default)?,
        plans.len(),
    ))
}

/// A quantity for a subscription that does not exist yet: there is no current value
/// to leave alone, so the default of 1 is a real answer rather than "unchanged". Zero
/// is not a quantity, so it goes back.
pub fn ask_new_quantity() -> Result<Nav<u32>> {
    let quantity: u32 = ask("How many per delivery (0 to go back)", Some(1u32))?;
    Ok(if quantity == 0 {
        Nav::Back
    } else {
        Nav::Pick(quantity)
    })
}

/// The date of the first delivery. `default` is the next delivery already queued at the
/// chosen address, so the default joins a box that ships.
pub fn ask_first_delivery(default: Option<&str>) -> Result<Nav<String>> {
    let mut rows: Vec<String> = Vec::new();
    if let Some(date) = default {
        rows.push(format!("{date} · next queued delivery"));
    }
    rows.push("Another date…".to_string());
    rows.push(BACK.to_string());
    let index = pick("First delivery", &rows, 0)?;
    if index == rows.len() - 1 {
        return Ok(Nav::Back);
    }
    if let (Some(date), 0) = (default, index) {
        return Ok(Nav::Pick(date.to_string()));
    }
    let date: String = Input::<String>::with_theme(&theme())
        .with_prompt("Date (YYYY-MM-DD)")
        .allow_empty(false)
        .interact_text_on(&term())
        .context("this needs an interactive terminal")?;
    Ok(Nav::Pick(date.trim().to_string()))
}

/// Returns the picked plan, or `None` when the user backs out.
pub fn choose_plan<'a>(catalogue: &'a Catalogue, sub: &Subscription) -> Result<Option<&'a Plan>> {
    let plans = catalogue.subscription_plans_for(sub.product_id());
    if plans.is_empty() {
        return Ok(None);
    }
    let current = sub.interval();
    let items: Vec<String> = plans
        .iter()
        .map(|p| {
            let label = p.short_interval();
            match p.interval() {
                Some((n, unit)) if format!("{n} {unit}") == current => {
                    format!("{label}  (current)")
                }
                _ => label,
            }
        })
        .collect();
    let default = plans
        .iter()
        .position(|p| {
            p.interval()
                .is_some_and(|(n, unit)| format!("{n} {unit}") == current)
        })
        .unwrap_or(0);
    let chosen = pick(
        &format!("Delivery frequency for {}", sub.title()),
        &items,
        default,
    )?;
    Ok(Some(plans[chosen]))
}

pub fn ask_quantity(current: u32) -> Result<Option<u32>> {
    let qty: u32 = ask(
        &format!("How many per delivery (now {current})"),
        Some(current),
    )?;
    Ok(if qty == current { None } else { Some(qty) })
}

/// Returns `None` when the user leaves it blank, meaning "do not cancel".
///
/// The usual reason is prefilled as initial text rather than as a dialoguer
/// default: a default would be returned on an empty line, so blank could never
/// mean "back out". Erasing the text leaves the prompt blank and aborts.
pub fn ask_cancel_reason() -> Result<Option<String>> {
    let theme = theme();
    let reason: String = Input::with_theme(&theme)
        .with_prompt("Reason (sent to yfood)")
        .with_initial_text("No longer needed")
        .allow_empty(true)
        .interact_text_on(&term())
        .context("this needs an interactive terminal")?;
    let reason = reason.trim().to_string();
    Ok(if reason.is_empty() {
        None
    } else {
        Some(reason)
    })
}

pub fn confirm_change(before: &str, after: &str) -> Result<bool> {
    confirm(&format!("Change {} → {}?", before, after))
}

pub fn confirm_destructive(prompt: &str) -> Result<bool> {
    confirm(prompt)
}

pub fn banner(session_email: &str, minutes_left: i64, subs: usize, plans: usize) {
    let term = Term::stdout();
    let _ = term.write_line(&format!(
        "yfood · {session_email} · {minutes_left} min left · {subs} subscriptions · {plans} plans cached"
    ));
}

pub fn info(msg: &str) {
    let _ = Term::stdout().write_line(msg);
}

pub fn error(msg: &str) {
    let _ = Term::stderr().write_line(&console::style(msg).red().to_string());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn address_rows_mark_the_current_one() {
        let address = |id| -> Address {
            serde_json::from_value(serde_json::json!({ "id": id, "city": "Maillen" })).unwrap()
        };
        assert_eq!(address_row(&address(1), Some(1)), "Maillen  (current)");
        assert_eq!(address_row(&address(2), Some(1)), "Maillen");
        assert_eq!(address_row(&address(2), None), "Maillen");
    }

    #[test]
    fn menu_sorts_active_first_then_date_then_title() {
        fn sub(status: &str, title: &str, next: Option<&str>) -> Subscription {
            serde_json::from_value(serde_json::json!({
                "id": 1,
                "status": status,
                "product_title": title,
                "order_interval_frequency": 2,
                "order_interval_unit": "weeks",
                "next_charge_scheduled_at": next,
            }))
            .unwrap()
        }
        // Each fixture defeats one wrong ordering: the cancelled one is the
        // earliest by date, Zucchini beats apple and Berry by date but loses on
        // title, and the lowercase `apple` only comes before `Berry` when the
        // comparison ignores case.
        let mut subs = vec![
            sub("active", "Vanilla", Some("2026-12-01")),
            sub("cancelled", "Coconut", Some("2026-10-01")),
            sub("active", "Apple", None),
            sub("active", "Berry", Some("2026-11-02")),
            sub("active", "apple", Some("2026-11-02")),
            sub("active", "Zucchini", Some("2026-11-01")),
        ];
        sort_for_menu(&mut subs);
        let titles: Vec<&str> = subs.iter().map(|s| s.title()).collect();
        assert_eq!(
            titles,
            ["Zucchini", "apple", "Berry", "Vanilla", "Apple", "Coconut"],
            "actives by next date then title, undated last, cancelled after all actives"
        );
    }

    #[test]
    fn truncates_long_titles_on_char_boundaries() {
        assert_eq!(truncate("short", 20), "short");
        let long = truncate("Fruity Collection Extra Long Name", 20);
        assert_eq!(long.chars().count(), 20);
        assert!(long.ends_with('…'));
        // Multi-byte input must not panic.
        assert_eq!(truncate("héllo wörld", 5).chars().count(), 5);
    }

    fn product(title: &str, kind: &str, variant: serde_json::Value) -> crate::models::Product {
        serde_json::from_value(serde_json::json!({
            "external_product_id": 1,
            "title": title,
            "type": kind,
            "variants": [variant],
        }))
        .unwrap()
    }

    #[test]
    fn the_target_line_shows_what_tells_duplicates_apart() {
        let product = product(
            "Classic Choco",
            "Drink",
            serde_json::json!({
                "id": 2,
                "sku": "002_NL",
                "prices": { "prices": [{ "presentment_prices": [
                    { "currency": "PLN", "default_currency": false, "discounted_price": "89.48" },
                    { "currency": "EUR", "default_currency": true, "discounted_price": "20.35" }
                ]}]}
            }),
        );
        let line = Target {
            product: &product,
            variant: product.variant().unwrap(),
        };
        let rendered = target_line(&line);
        assert!(rendered.contains("Classic Choco"), "{rendered}");
        assert!(rendered.contains("Drink"), "{rendered}");
        assert!(rendered.contains("002_NL"), "the SKU is the disambiguator");
        assert!(rendered.contains("20.35 EUR"), "{rendered}");
        assert!(
            !rendered.contains("89.48"),
            "only the store's own currency, not every presentment price: {rendered}"
        );
    }

    #[test]
    fn the_row_after_the_options_is_back() {
        assert!(matches!(nav(0, 2), Nav::Pick(0)));
        assert!(matches!(nav(1, 2), Nav::Pick(1)));
        assert!(matches!(nav(2, 2), Nav::Back));
    }

    #[test]
    fn a_target_without_a_sku_or_price_still_renders() {
        let product = product("Bottle deposit", "Deposit", serde_json::json!({"id": 2}));
        let line = Target {
            product: &product,
            variant: product.variant().unwrap(),
        };
        let rendered = target_line(&line);
        assert!(rendered.contains("Bottle deposit"), "{rendered}");
        assert!(rendered.contains("Deposit"), "{rendered}");
        assert!(
            rendered.contains(" - "),
            "missing values render as -: {rendered}"
        );
    }

    #[test]
    fn only_a_variant_reported_out_of_stock_is_marked() {
        let sold_out = product(
            "Fruity Strawberry",
            "Drink",
            serde_json::json!({"id": 2, "sku": "60002_NL", "available": false}),
        );
        let in_stock = product(
            "Fruity Strawberry",
            "Drink",
            serde_json::json!({"id": 3, "sku": "60002_DE", "available": true}),
        );
        let unknown = product(
            "Fruity Strawberry",
            "Drink",
            serde_json::json!({"id": 4, "sku": "60002_AT"}),
        );
        let line = |p: &crate::models::Product| {
            target_line(&Target {
                product: p,
                variant: p.variant().unwrap(),
            })
        };
        assert!(
            line(&sold_out).ends_with(OUT_OF_STOCK),
            "{}",
            line(&sold_out)
        );
        assert!(!line(&in_stock).contains(OUT_OF_STOCK));
        assert!(!line(&unknown).contains(OUT_OF_STOCK));
    }

    #[test]
    fn a_subscription_is_marked_only_while_active_and_out_of_stock() {
        let mut stock = HashMap::new();
        stock.insert("47997692674360".to_string(), false);
        let sub = |status: &str| -> Subscription {
            serde_json::from_value(serde_json::json!({
                "id": 1, "status": status, "product_title": "Fruity Strawberry",
                "order_interval_frequency": 6, "order_interval_unit": "week",
                "external_variant_id": { "ecommerce": "47997692674360" }
            }))
            .unwrap()
        };
        assert!(subscription_line(&sub("active"), &stock).ends_with(OUT_OF_STOCK));
        assert!(!subscription_line(&sub("cancelled"), &stock).contains(OUT_OF_STOCK));
        assert!(!subscription_line(&sub("active"), &HashMap::new()).contains(OUT_OF_STOCK));
    }
}
