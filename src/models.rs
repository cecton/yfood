use serde::{Deserialize, Serialize};

/// Tells Recharge which response shape to use. With it every payload is stable:
/// `price` is a decimal string, frequencies are ints, dates are `YYYY-MM-DD` and
/// statuses are lowercase.
pub const API_VERSION: &str = "2021-11";

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Subscription {
    pub id: u64,
    pub status: String,
    #[serde(default)]
    pub product_title: Option<String>,
    #[serde(default)]
    pub variant_title: Option<String>,
    #[serde(default)]
    pub quantity: u32,
    #[serde(default)]
    pub price: Option<String>,
    pub order_interval_frequency: i64,
    pub order_interval_unit: String,
    #[serde(default)]
    pub next_charge_scheduled_at: Option<String>,
    #[serde(default)]
    pub cancelled_at: Option<String>,
    #[serde(default)]
    pub external_product_id: Option<ExternalId>,
}

impl Subscription {
    /// `"Fruity Collection / 3x"` — the one-line label used in menus.
    pub fn label(&self) -> String {
        match self.variant_title.as_deref() {
            Some(v) if !v.is_empty() => format!("{} / {}", self.title(), v),
            _ => self.title().to_string(),
        }
    }

    pub fn title(&self) -> &str {
        self.product_title.as_deref().unwrap_or("(untitled)")
    }

    pub fn interval(&self) -> String {
        format!(
            "{} {}",
            self.order_interval_frequency, self.order_interval_unit
        )
    }

    pub fn product_id(&self) -> Option<&str> {
        self.external_product_id.as_ref().and_then(ExternalId::id)
    }

    pub fn is_active(&self) -> bool {
        self.status.eq_ignore_ascii_case("active")
    }
}

/// Recharge nests ids as `{"ecommerce": "123"}`.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ExternalId {
    #[serde(default)]
    pub ecommerce: Option<String>,
}

impl ExternalId {
    pub fn id(&self) -> Option<&str> {
        self.ecommerce.as_deref().filter(|s| !s.is_empty())
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Plan {
    pub id: u64,
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub external_product_id: Option<ExternalId>,
    #[serde(default)]
    pub subscription_preferences: Preferences,
}

impl Plan {
    pub fn interval(&self) -> Option<(i64, &str)> {
        Some((
            self.subscription_preferences.order_interval_frequency?,
            self.subscription_preferences.interval_unit.as_deref()?,
        ))
    }

    /// Only `subscription` plans can be picked for a subscription; `onetime` ones
    /// show up in the same payload and must not reach a frequency menu.
    pub fn is_subscription(&self) -> bool {
        self.kind == "subscription"
    }

    pub fn product_id(&self) -> Option<&str> {
        self.external_product_id.as_ref().and_then(ExternalId::id)
    }

    pub fn short_interval(&self) -> String {
        match self.interval() {
            Some((n, unit)) => format!("every {n} {unit}{}", if n == 1 { "" } else { "s" }),
            None => self.title.clone(),
        }
    }
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct Preferences {
    #[serde(default)]
    pub order_interval_frequency: Option<i64>,
    #[serde(default)]
    pub interval_unit: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct SubscriptionPage {
    #[serde(default)]
    pub next_cursor: Option<String>,
    #[serde(default)]
    pub subscriptions: Vec<Subscription>,
}

#[derive(Debug, Deserialize)]
pub struct PlanPage {
    #[serde(default)]
    pub next_cursor: Option<String>,
    #[serde(default)]
    pub plans: Vec<Plan>,
}

/// A scheduled (or past) delivery. Skipping happens at this level, not on the
/// subscription: a queued charge groups the subscriptions that ship together.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Charge {
    pub id: u64,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub scheduled_at: Option<String>,
    #[serde(default)]
    pub line_items: Vec<LineItem>,
}

impl Charge {
    /// The subscriptions riding on this charge.
    pub fn subscription_ids(&self) -> impl Iterator<Item = u64> + '_ {
        self.line_items.iter().filter_map(|li| {
            (li.purchase_item_type.as_deref() == Some("subscription"))
                .then_some(li.purchase_item_id)
                .flatten()
        })
    }

    pub fn is_queued(&self) -> bool {
        self.status.as_deref() == Some("queued")
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct LineItem {
    #[serde(default)]
    pub purchase_item_id: Option<u64>,
    #[serde(default)]
    pub purchase_item_type: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct ChargePage {
    #[serde(default)]
    pub next_cursor: Option<String>,
    #[serde(default)]
    pub charges: Vec<Charge>,
}

#[derive(Debug, Deserialize)]
pub struct ChargeEnvelope {
    #[serde(default)]
    pub charge: Option<Charge>,
}

#[derive(Debug, Deserialize)]
pub struct SubscriptionEnvelope {
    #[serde(default)]
    pub subscription: Option<Subscription>,
}

/// The customer portal link, used for everything this tool does not implement.
#[derive(Debug, Deserialize)]
pub struct PortalAccess {
    #[serde(default)]
    pub portal_url: Option<String>,
}
