mod api;
mod catalogue;
mod jwt;
mod login;
mod models;
mod ui;

use anyhow::{Result, bail};

use api::{Client, SessionEnd};
use catalogue::Catalogue;
use login::Session;
use models::{Charge, Subscription};
use ui::Action;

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
    // The catalogue is fetched whole — including the one-time plans a future
    // "add a subscription" screen will need — and lives in memory from here on.
    let mut subs = client.subscriptions()?;
    // Queued deliveries, needed to skip one: Recharge skips a line on a charge,
    // not a date on a subscription.
    let mut charges = client.charges()?;
    let catalogue = Catalogue::new(client.plans()?);

    loop {
        ensure_session(&session)?;
        ui::banner(
            &session.email,
            session.minutes_left(),
            subs.len(),
            catalogue.total(),
        );
        if subs.is_empty() {
            ui::info("No subscriptions on this account.");
            return Ok(());
        }

        let Some(index) = ui::choose_subscription(&mut subs)? else {
            return Ok(());
        };
        let sub = subs[index].clone();

        match ui::choose_action(&sub)? {
            Action::Back => {}
            Action::Frequency => change_frequency(&client, &catalogue, &sub)?,
            Action::Quantity => change_quantity(&client, &sub)?,
            Action::Skip => skip_delivery(&client, &charges, &subs, &sub)?,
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
        .filter(|li| li.purchase_item_id != Some(skipped))
    {
        match item
            .purchase_item_id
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
    fn a_charge_exposes_only_its_subscription_lines() {
        let c: Charge = serde_json::from_str(
            r#"{"id":1,"status":"queued","scheduled_at":"2026-11-02","line_items":[
                 {"purchase_item_id":11,"purchase_item_type":"subscription"},
                 {"purchase_item_id":22,"purchase_item_type":"onetime"}]}"#,
        )
        .unwrap();
        assert_eq!(c.subscription_ids().collect::<Vec<_>>(), vec![11]);
    }
}
