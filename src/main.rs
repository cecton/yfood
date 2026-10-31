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
use models::Subscription;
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

    // Two requests to get going: the live subscription list, then the plan catalogue.
    // The catalogue is fetched whole — including the one-time plans a future
    // "add a subscription" screen will need — and lives in memory from here on.
    let mut subs = client.subscriptions()?;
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

        let Some(index) = ui::choose_subscription(&subs)? else {
            return Ok(());
        };
        let sub = subs[index].clone();

        match ui::choose_action(&sub)? {
            Action::Back => {}
            Action::Frequency => change_frequency(&client, &catalogue, &sub)?,
            Action::Quantity => change_quantity(&client, &sub)?,
            Action::Skip => skip_delivery(&client, &sub)?,
            Action::Cancel => cancel(&client, &sub)?,
            Action::Activate => activate(&client, &sub)?,
            Action::Portal => open_portal(&client)?,
        }

        // Only the subscription list can have changed; the catalogue cannot.
        subs = client.subscriptions()?;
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

fn skip_delivery(client: &Client, sub: &Subscription) -> Result<()> {
    let Some(date) = ui::ask_skip_date(sub.next_charge_scheduled_at.as_deref())? else {
        return Ok(());
    };
    if !ui::confirm_destructive(&format!(
        "Move the next {} delivery to {date}?",
        sub.title()
    ))? {
        ui::info("Nothing changed.");
        return Ok(());
    }
    client.skip_next_charge(sub.id, &date)?;
    ui::info(&format!("The next {} delivery is now {date}.", sub.title()));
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
    let reason = ui::ask_cancel_reason()?;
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
