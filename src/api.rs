use anyhow::{Context, Result};
use serde::de::DeserializeOwned;

use crate::models::{
    API_VERSION, Charge, ChargeEnvelope, ChargePage, Plan, PlanPage, PortalAccess, Subscription,
    SubscriptionPage,
};

pub const API_BASE: &str = "https://api.rechargeapps.com";
pub const ADMIN_BASE: &str = "https://admin.rechargeapps.com";
pub const SHOP: &str = "yfood-labs.myshopify.com";

/// Recharge hands out page sizes up to 250. We always ask for the maximum.
const PAGE_SIZE: &str = "250";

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
        let mut req = self
            .agent
            .get(url)
            .header("X-Recharge-Version", API_VERSION)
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

    /// The full plan catalogue, including the `onetime` plans that a future
    /// "add a subscription" screen needs. Only ever fetched unfiltered: filtering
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
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
