use anyhow::{Context, Result, bail};
use serde::de::DeserializeOwned;

use crate::models::{
    API_VERSION, Address, AddressPage, Charge, ChargeEnvelope, ChargePage, Onetime,
    OnetimeEnvelope, OnetimePage, Plan, PlanPage, PortalAccess, Product, ProductSearchPage,
    Subscription, SubscriptionEnvelope, SubscriptionPage,
};

pub const API_BASE: &str = "https://api.rechargeapps.com";
pub const ADMIN_BASE: &str = "https://admin.rechargeapps.com";
pub const SHOP: &str = "yfood-labs.myshopify.com";

/// The one endpoint that does not answer on [`API_VERSION`].
pub const PRODUCT_SEARCH_VERSION: &str = "2021-01";

/// Recharge hands out page sizes up to 250. We always ask for the maximum.
const PAGE_SIZE: &str = "250";

/// `/product_search` answers `page` by `page`; this is the point at which a stuck
/// `has_more` would loop forever rather than a real catalogue end.
const MAX_PRODUCT_PAGES: u32 = 20;

fn address_body(address_id: u64) -> serde_json::Value {
    serde_json::json!({ "address_id": address_id })
}

/// The reschedule call's body: the date, as `YYYY-MM-DD`.
fn date_body(date: &str) -> serde_json::Value {
    serde_json::json!({ "date": date })
}

fn quantity_body(quantity: u32) -> serde_json::Value {
    serde_json::json!({ "quantity": quantity })
}

/// A one-time item's date. The field is not the `date` of [`Client::set_next_charge_date`]:
/// `PUT /onetimes/<id>` answers `200` and changes nothing for `{"date": …}`, so a wrong
/// name is a silent no-op rather than an error.
fn onetime_date_body(date: &str) -> serde_json::Value {
    serde_json::json!({ "next_charge_scheduled_at": date })
}

/// The swap call's body. No `quantity`: leaving it out keeps the current one. The plan
/// is the target product's own, since the old one belongs to a product no longer sold.
fn swap_body(variant_id: &str, plan_id: u64) -> serde_json::Value {
    serde_json::json!({
        "plan_id": plan_id,
        "external_variant_id": { "ecommerce": variant_id },
    })
}

/// Recharge reports a rejected write as `{"errors": …}`, where the value is a string,
/// a list of strings, or a map of either. This flattens whatever arrives into one
/// line: "http status: 422" is not an answer, and a refused subscription carries the
/// only explanation the user will get.
fn explain(body: &str) -> String {
    fn flatten(value: &serde_json::Value, out: &mut Vec<String>) {
        match value {
            serde_json::Value::String(s) => out.push(s.clone()),
            serde_json::Value::Array(items) => items.iter().for_each(|i| flatten(i, out)),
            serde_json::Value::Object(map) => map.values().for_each(|i| flatten(i, out)),
            other => out.push(other.to_string()),
        }
    }
    let Ok(body) = serde_json::from_str::<serde_json::Value>(body) else {
        return body.trim().to_string();
    };
    let mut out = Vec::new();
    flatten(body.get("errors").unwrap_or(&body), &mut out);
    if out.is_empty() {
        return body.to_string();
    }
    out.join("; ")
}

/// The two ways a session ends. Returned by every call so the UI cannot forget to
/// handle it: re-login needs an emailed code, which means a new session, not a retry.
#[derive(Debug)]
pub enum SessionEnd {
    Expired,
    Rejected(String),
}

impl std::fmt::Display for SessionEnd {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SessionEnd::Expired => {
                f.write_str("your session expired — restart yfood to sign in again")
            }
            SessionEnd::Rejected(why) => write!(f, "the session was rejected: {why}"),
        }
    }
}

impl std::error::Error for SessionEnd {}

fn is_unauthorized(e: &ureq::Error) -> bool {
    matches!(e, ureq::Error::StatusCode(401))
}

fn to_session_end(e: ureq::Error) -> anyhow::Error {
    if is_unauthorized(&e) {
        SessionEnd::Expired.into()
    } else {
        SessionEnd::Rejected(e.to_string()).into()
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Write {
    Post,
    Put,
    Delete,
}

pub struct Client {
    agent: ureq::Agent,
    token: String,
}

impl Client {
    pub fn new(token: String) -> Self {
        let agent = ureq::Agent::config_builder()
            .user_agent(concat!("yfood/", env!("CARGO_PKG_VERSION")))
            .build()
            .new_agent();
        Self { agent, token }
    }

    fn get<T: DeserializeOwned>(&self, url: &str, query: &[(&str, &str)]) -> Result<T> {
        self.get_versioned(url, query, API_VERSION)
    }

    /// Same, for the one endpoint that only answers on an older API version.
    fn get_versioned<T: DeserializeOwned>(
        &self,
        url: &str,
        query: &[(&str, &str)],
        version: &str,
    ) -> Result<T> {
        let mut req = self
            .agent
            .get(url)
            .header("X-Recharge-Version", version)
            .header("X-Recharge-Access-Token", &self.token)
            .header("Accept", "application/json");
        for (k, v) in query {
            req = req.query(*k, *v);
        }
        let resp = req.call().map_err(to_session_end)?;
        let mut body = resp.into_body();
        body.read_json::<T>().context("unexpected response body")
    }

    fn send<T: DeserializeOwned>(
        &self,
        method: &str,
        url: &str,
        body: Option<serde_json::Value>,
    ) -> Result<T> {
        let req = match method {
            "PUT" => self.agent.put(url),
            _ => self.agent.post(url),
        };
        let req = req
            .header("X-Recharge-Version", API_VERSION)
            .header("X-Recharge-Access-Token", &self.token)
            .header("Accept", "application/json");
        let result = match body {
            Some(v) => req.send_json(v),
            None => req.send_empty(),
        };
        let resp = result.map_err(to_session_end)?;
        let mut b = resp.into_body();
        b.read_json::<T>().context("unexpected response body")
    }

    /// A POST whose refusal has to be read: Recharge answers `422` with the reason,
    /// which [`to_session_end`] would reduce to a status code. Only a `401` ends the
    /// session; any other refusal becomes "Recharge refused {what}: {reason}" so the
    /// caller can report it and go on. A failure to reach Recharge still ends the
    /// session, as everywhere else. Returns the body of a success.
    fn post_refusable(
        &self,
        url: &str,
        body: Option<serde_json::Value>,
        what: &str,
    ) -> Result<String> {
        self.write_refusable(Write::Post, url, body, what)
    }

    fn put_refusable(
        &self,
        url: &str,
        body: Option<serde_json::Value>,
        what: &str,
    ) -> Result<String> {
        self.write_refusable(Write::Put, url, body, what)
    }

    fn write_refusable(
        &self,
        method: Write,
        url: &str,
        body: Option<serde_json::Value>,
        what: &str,
    ) -> Result<String> {
        // `DELETE` takes no body and ureq types its builder differently, so the two
        // shapes cannot share one value; both read a refusal the same way.
        let result = match method {
            Write::Delete => self
                .agent
                .delete(url)
                .config()
                .http_status_as_error(false)
                .build()
                .header("X-Recharge-Version", API_VERSION)
                .header("X-Recharge-Access-Token", &self.token)
                .header("Accept", "application/json")
                .call(),
            Write::Post | Write::Put => {
                let builder = if method == Write::Put {
                    self.agent.put(url)
                } else {
                    self.agent.post(url)
                };
                let req = builder
                    .config()
                    .http_status_as_error(false)
                    .build()
                    .header("X-Recharge-Version", API_VERSION)
                    .header("X-Recharge-Access-Token", &self.token)
                    .header("Accept", "application/json");
                match body {
                    Some(v) => req.send_json(v),
                    None => req.send_empty(),
                }
            }
        };
        let mut resp = result.map_err(to_session_end)?;
        let status = resp.status();
        let text = resp
            .body_mut()
            .read_to_string()
            .context("unexpected response body")?;
        if !status.is_success() {
            if status.as_u16() == 401 {
                return Err(SessionEnd::Expired.into());
            }
            bail!("Recharge refused {what}: {}", explain(&text));
        }
        Ok(text)
    }

    /// A cheap request used to prove the session is still good.
    pub fn check_alive(&self) -> Result<()> {
        let _: serde_json::Value = self.get(&format!("{API_BASE}/customers"), &[])?;
        Ok(())
    }

    /// Walks a cursor-paginated endpoint.
    ///
    /// Recharge rejects any parameter other than `limit` alongside `cursor`
    /// (`422 "If passing cursor, only limit can be passed with it"`), so the
    /// first page carries the filters and every later page carries only the cursor.
    fn paginate<T, P>(
        &self,
        url: &str,
        first_query: &[(&str, &str)],
        extract: impl Fn(P) -> (Vec<T>, Option<String>),
    ) -> Result<Vec<T>>
    where
        P: DeserializeOwned,
    {
        let mut items = Vec::new();
        let mut cursor: Option<String> = None;
        loop {
            let mut query: Vec<(&str, &str)> = vec![("limit", PAGE_SIZE)];
            match &cursor {
                None => query.extend_from_slice(first_query),
                Some(c) => query.push(("cursor", c.as_str())),
            }
            let page: P = self.get(url, &query)?;
            let (mut got, next) = extract(page);
            items.append(&mut got);
            match next.filter(|c| !c.is_empty()) {
                Some(c) => cursor = Some(c),
                None => break,
            }
        }
        Ok(items)
    }

    pub fn subscriptions(&self) -> Result<Vec<Subscription>> {
        self.paginate(
            &format!("{API_BASE}/subscriptions"),
            &[("include", "address")],
            |p: SubscriptionPage| (p.subscriptions, p.next_cursor),
        )
    }

    /// The one-time items queued on the account. Each belongs to an address and a date,
    /// not to a subscription.
    pub fn onetimes(&self) -> Result<Vec<Onetime>> {
        self.paginate(&format!("{API_BASE}/onetimes"), &[], |p: OnetimePage| {
            (p.onetimes, p.next_cursor)
        })
    }

    /// Adds a product to a delivery as a one-time item.
    ///
    /// `next_charge_scheduled_at` decides the delivery; `commit=true` rebuilds the
    /// queued charges, so a date with a charge already queued joins that box, and an
    /// empty one gets a delivery of its own. A body without `address_id` answers
    /// `404 "Not Found"` rather than a validation error, and one without a date is
    /// refused, so both are always sent.
    pub fn create_onetime(&self, body: &serde_json::Value) -> Result<Onetime> {
        let text = self.post_refusable(
            &format!("{API_BASE}/onetimes"),
            Some(body.clone()),
            "the one-time item",
        )?;
        let resp: OnetimeEnvelope =
            serde_json::from_str(&text).context("unexpected response body")?;
        resp.onetime.context("the one-time item was not returned")
    }

    /// Moves a one-time item to another date. `commit=true` rebuilds the queued charges
    /// around it, or the item stays on the charge it was written to.
    pub fn set_onetime_date(&self, id: u64, date: &str) -> Result<Onetime> {
        let text = self.put_refusable(
            &format!("{API_BASE}/onetimes/{id}?commit=true"),
            Some(onetime_date_body(date)),
            "the date",
        )?;
        let resp: OnetimeEnvelope =
            serde_json::from_str(&text).context("unexpected response body")?;
        resp.onetime.context("the one-time item was not returned")
    }

    /// Changes how many of a one-time item ship. Same call as
    /// [`Client::set_onetime_date`], which is why both send `commit=true`.
    pub fn set_onetime_quantity(&self, id: u64, quantity: u32) -> Result<Onetime> {
        let text = self.put_refusable(
            &format!("{API_BASE}/onetimes/{id}?commit=true"),
            Some(quantity_body(quantity)),
            "the quantity",
        )?;
        let resp: OnetimeEnvelope =
            serde_json::from_str(&text).context("unexpected response body")?;
        resp.onetime.context("the one-time item was not returned")
    }

    /// Removes a one-time item. `DELETE` answers `204` with no body, and `commit=true`
    /// is what takes it off the queued charge.
    pub fn delete_onetime(&self, id: u64) -> Result<()> {
        self.write_refusable(
            Write::Delete,
            &format!("{API_BASE}/onetimes/{id}?commit=true"),
            None,
            "the removal",
        )?;
        Ok(())
    }

    /// The full plan catalogue, including the `onetime` plans the catalogue keeps
    /// alongside the subscription ones. Only ever fetched unfiltered: filtering
    /// `/plans` by product id truncates at one page and silently loses plans.
    pub fn plans(&self) -> Result<Vec<Plan>> {
        self.paginate(&format!("{API_BASE}/plans"), &[], |p: PlanPage| {
            (p.plans, p.next_cursor)
        })
    }

    pub fn set_plan_and_quantity(
        &self,
        id: u64,
        plan_id: Option<u64>,
        qty: Option<u32>,
    ) -> Result<Subscription> {
        let mut body = serde_json::Map::new();
        if let Some(plan) = plan_id {
            body.insert("plan_id".into(), plan.into());
        }
        if let Some(q) = qty {
            body.insert("quantity".into(), q.into());
        }
        let resp: crate::models::SubscriptionEnvelope = self.send(
            "PUT",
            &format!("{API_BASE}/subscriptions/{id}?commit=true"),
            Some(serde_json::Value::Object(body)),
        )?;
        resp.subscription
            .context("the subscription was not returned")
    }

    /// Swaps the product of one subscription: the Shopify variant it delivers, and the
    /// target's plan that goes with it.
    pub fn swap_subscription(
        &self,
        id: u64,
        variant_id: &str,
        plan_id: u64,
    ) -> Result<Subscription> {
        let resp: crate::models::SubscriptionEnvelope = self.send(
            "PUT",
            &format!("{API_BASE}/subscriptions/{id}?commit=true"),
            Some(swap_body(variant_id, plan_id)),
        )?;
        resp.subscription
            .context("the subscription was not returned")
    }

    /// Moves one subscription to another saved address. `PUT /addresses/{id}` is not
    /// it: that edits the address itself and moves every subscription on it.
    pub fn change_subscription_address(&self, id: u64, address_id: u64) -> Result<Subscription> {
        let resp: crate::models::SubscriptionEnvelope = self.send(
            "POST",
            &format!("{API_BASE}/subscriptions/{id}/change_address"),
            Some(address_body(address_id)),
        )?;
        resp.subscription
            .context("the subscription was not returned")
    }

    /// Sets the date of one subscription's next delivery. Recharge builds a box from the
    /// subscriptions at an address that share a date, so moving some of them to a date
    /// apart from the rest splits the box.
    ///
    /// A refusal is read as [`Client::create_subscription`] reads one: its reason is kept,
    /// and only a `401` ends the session. Through [`to_session_end`] a `422` would end
    /// it, and the caller could no longer report that one subscription and go on.
    pub fn set_next_charge_date(&self, id: u64, date: &str) -> Result<Subscription> {
        let text = self.post_refusable(
            &format!("{API_BASE}/subscriptions/{id}/set_next_charge_date"),
            Some(date_body(date)),
            "the date",
        )?;
        let resp: SubscriptionEnvelope =
            serde_json::from_str(&text).context("unexpected response body")?;
        resp.subscription
            .context("the subscription was not returned")
    }

    /// The queued deliveries. Skipping works on these, not on subscriptions.
    pub fn charges(&self) -> Result<Vec<Charge>> {
        self.paginate(
            &format!("{API_BASE}/charges"),
            &[("sort_by", "scheduled_at-asc")],
            |p: ChargePage| (p.charges, p.next_cursor),
        )
    }

    /// Skips one subscription's line on a queued charge.
    ///
    /// `POST /subscriptions/{id}/charges/skip` is not it: when a charge is already
    /// queued for that subscription Recharge answers `422 "A charge already exists
    /// for this item. Please use the skip existing charge endpoint instead"`. The
    /// existing-charge endpoint takes charge and purchase-item ids.
    pub fn skip_charge_item(&self, charge_id: u64, subscription_id: u64) -> Result<Charge> {
        let resp: ChargeEnvelope = self.send(
            "POST",
            &format!("{API_BASE}/charges/{charge_id}/skip"),
            Some(serde_json::json!({ "purchase_item_ids": [subscription_id] })),
        )?;
        resp.charge.context("the charge was not returned")
    }

    /// One charge, fetched to follow it after [`Client::process_charge`].
    pub fn charge(&self, id: u64) -> Result<Charge> {
        let resp: ChargeEnvelope = self.get(&format!("{API_BASE}/charges/{id}"), &[])?;
        resp.charge.context("the charge was not returned")
    }

    /// "Send now": charges a queued delivery immediately, with every line on it.
    /// The `200` only means `pending`; the outcome (`success`, or `error` with the
    /// reason) arrives later, so follow it with [`Client::charge`]. A second call on
    /// the same charge is a `422 "charge already processed"`.
    pub fn process_charge(&self, id: u64) -> Result<Charge> {
        let text = self.post_refusable(
            &format!("{API_BASE}/charges/{id}/process"),
            None,
            "to send the delivery now",
        )?;
        let resp: ChargeEnvelope =
            serde_json::from_str(&text).context("unexpected response body")?;
        resp.charge.context("the charge was not returned")
    }

    pub fn cancel(&self, id: u64, reason: &str) -> Result<Subscription> {
        let resp: crate::models::SubscriptionEnvelope = self.send(
            "POST",
            &format!("{API_BASE}/subscriptions/{id}/cancel"),
            Some(serde_json::json!({ "cancellation_reason": reason })),
        )?;
        resp.subscription
            .context("the subscription was not returned")
    }

    pub fn activate(&self, id: u64) -> Result<Subscription> {
        let resp: crate::models::SubscriptionEnvelope = self.send(
            "POST",
            &format!("{API_BASE}/subscriptions/{id}/activate"),
            None,
        )?;
        resp.subscription
            .context("the subscription was not returned")
    }

    /// Where to send the user for everything this tool does not do.
    pub fn portal_url(&self) -> Result<Option<String>> {
        let access: PortalAccess = self.get(&format!("{API_BASE}/portal_access"), &[])?;
        Ok(access.portal_url)
    }

    /// The customer's shipping addresses. A new subscription must name one.
    pub fn addresses(&self) -> Result<Vec<Address>> {
        let page: AddressPage = self.get(&format!("{API_BASE}/addresses"), &[])?;
        Ok(page.addresses)
    }

    /// Every product in the store, with the Shopify variant ids a new subscription
    /// needs.
    ///
    /// Only answers on `2021-01`: `2021-11` is a 404 and `2022-06` a
    /// `400 Invalid api_version`. Its pagination is `page` with a `has_more` flag,
    /// not the cursor form [`Client::paginate`] speaks, and `limit` is capped at 250.
    pub fn products(&self) -> Result<Vec<Product>> {
        let mut products = Vec::new();
        for page in 1..=MAX_PRODUCT_PAGES {
            let page_number = page.to_string();
            let page: ProductSearchPage = self.get_versioned(
                &format!("{API_BASE}/product_search"),
                &[("limit", PAGE_SIZE), ("page", &page_number)],
                PRODUCT_SEARCH_VERSION,
            )?;
            let last = page.products.is_empty();
            products.extend(page.products);
            if !page.has_more || last {
                break;
            }
        }
        Ok(products)
    }

    /// Creates a subscription.
    ///
    /// The one write whose refusal has to be read: Recharge answers `422` with the
    /// reason ("Cannot be in the past", "Variant … does not exist in available
    /// product catalog"), which [`to_session_end`] would reduce to a status code.
    /// `commit=true` regenerates the queued charges before answering, which is what
    /// makes a create on an existing delivery date join that delivery.
    pub fn create_subscription(&self, body: &serde_json::Value) -> Result<Subscription> {
        let text = self.post_refusable(
            &format!("{API_BASE}/subscriptions?commit=true"),
            Some(body.clone()),
            "the subscription",
        )?;
        let resp: SubscriptionEnvelope =
            serde_json::from_str(&text).context("unexpected response body")?;
        resp.subscription
            .context("the subscription was not returned")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn swap_body_carries_the_variant_and_plan_but_no_quantity() {
        assert_eq!(
            swap_body("47997692674360", 16435698),
            serde_json::json!({
                "plan_id": 16435698,
                "external_variant_id": { "ecommerce": "47997692674360" },
            })
        );
    }

    #[test]
    fn reschedule_body_carries_the_date() {
        assert_eq!(
            date_body("2026-11-09"),
            serde_json::json!({ "date": "2026-11-09" })
        );
    }

    #[test]
    fn a_onetime_date_uses_the_full_field_name() {
        // `PUT /onetimes/<id>` answers 200 and changes nothing to `{"date": …}`, which
        // is what `set_next_charge_date` takes. A wrong name is a silent no-op, so the
        // field it does accept is pinned here rather than discovered in the UI.
        assert_eq!(
            onetime_date_body("2026-12-27"),
            serde_json::json!({ "next_charge_scheduled_at": "2026-12-27" })
        );
        assert!(
            onetime_date_body("2026-12-27").get("date").is_none(),
            "the reschedule field is silently ignored by this endpoint"
        );
    }

    #[test]
    fn a_onetime_quantity_is_a_plain_number() {
        assert_eq!(quantity_body(3), serde_json::json!({ "quantity": 3 }));
    }

    #[test]
    fn change_address_body_names_the_address() {
        assert_eq!(address_body(42), serde_json::json!({ "address_id": 42 }));
    }

    #[test]
    fn unauthorized_is_reported_as_an_expired_session() {
        let err = to_session_end(ureq::Error::StatusCode(401));
        assert!(
            err.downcast_ref::<SessionEnd>()
                .is_some_and(|e| matches!(e, SessionEnd::Expired))
        );
    }

    #[test]
    fn other_statuses_are_not_mistaken_for_expiry() {
        for code in [403, 422, 500] {
            let err = to_session_end(ureq::Error::StatusCode(code));
            match err.downcast_ref::<SessionEnd>() {
                Some(SessionEnd::Rejected(_)) => {}
                other => panic!("expected Rejected for {code}, got {other:?}"),
            }
        }
    }

    #[test]
    fn a_charge_already_processed_keeps_the_reason() {
        assert_eq!(
            explain(r#"{"errors":{"status":"charge already processed"}}"#),
            "charge already processed"
        );
    }

    #[test]
    fn a_refused_subscription_keeps_the_reason() {
        // The shapes Recharge answers a rejected create with. A bare status code
        // would throw every one of them away.
        assert_eq!(
            explain(r#"{"errors":{"next_charge_scheduled_at":"Cannot be in the past"}}"#),
            "Cannot be in the past"
        );
        assert_eq!(
            explain(
                r#"{"errors":{"_schema":["address_id, external_variant_id, quantity are required fields."]}}"#
            ),
            "address_id, external_variant_id, quantity are required fields."
        );
        assert_eq!(
            explain(r#"{"errors":{"quantity":["Must be at least 1."]}}"#),
            "Must be at least 1."
        );
        assert_eq!(explain(r#"{"errors":"Not Found"}"#), "Not Found");
        // No errors envelope at all, and not even JSON.
        assert_eq!(
            explain(r#"{"error":"bad authentication"}"#),
            "bad authentication"
        );
        assert_eq!(explain("  <html>gateway</html> "), "<html>gateway</html>");
    }
}
