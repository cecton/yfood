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
    #[serde(default)]
    pub external_variant_id: Option<ExternalId>,
    #[serde(default)]
    pub address_id: Option<u64>,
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

    /// The Shopify variant id, the key the stock lookup is indexed by.
    pub fn variant_id(&self) -> Option<&str> {
        self.external_variant_id.as_ref().and_then(ExternalId::id)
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

    /// The plan a one-time item of this product names. It carries no interval, and may
    /// carry a discount, which naming it is what applies.
    pub fn is_onetime(&self) -> bool {
        self.kind == "onetime"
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
    /// A charge ships to exactly one address, which is why two subscriptions on
    /// different addresses never share a delivery.
    #[serde(default)]
    pub address_id: Option<u64>,
    #[serde(default)]
    pub line_items: Vec<LineItem>,
    /// What the whole box costs, as Recharge writes it ("40.70").
    #[serde(default)]
    pub total_price: Option<String>,
    #[serde(default)]
    pub currency: Option<String>,
    /// Why a charge failed, once its status is `error`.
    #[serde(default)]
    pub error: Option<String>,
}

impl Charge {
    /// The subscriptions riding on this charge.
    pub fn subscription_ids(&self) -> impl Iterator<Item = u64> + '_ {
        self.line_items.iter().filter_map(LineItem::subscription_id)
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
    /// Present on every line of a charge, subscription or not: the only way to name a
    /// line the subscription list cannot.
    #[serde(default)]
    pub title: Option<String>,
}

impl LineItem {
    /// The subscription this line is, if it is one. Ids are only comparable between
    /// subscription lines: a one-time item's `purchase_item_id` is an id of another kind.
    pub fn subscription_id(&self) -> Option<u64> {
        (self.purchase_item_type.as_deref() == Some("subscription"))
            .then_some(self.purchase_item_id)
            .flatten()
    }
}

/// A one-time item: a product charged once, on one delivery.
///
/// Recharge scopes it to an `address_id` and a `next_charge_scheduled_at`, not to a
/// subscription — there is no subscription id in the record, and
/// `/subscriptions/<id>/onetimes` is a `404`. The charge queued for that date at that
/// address is what it rides on, and creating one on an empty date opens a delivery of
/// its own.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Onetime {
    pub id: u64,
    #[serde(default)]
    pub address_id: Option<u64>,
    #[serde(default)]
    pub product_title: Option<String>,
    #[serde(default)]
    pub variant_title: Option<String>,
    #[serde(default)]
    pub sku: Option<String>,
    #[serde(default)]
    pub quantity: u32,
    /// The full price of one unit, with no subscription discount.
    #[serde(default)]
    pub price: Option<String>,
    #[serde(default)]
    pub presentment_currency: Option<String>,
    #[serde(default)]
    pub next_charge_scheduled_at: Option<String>,
    #[serde(default)]
    pub is_cancelled: bool,
    #[serde(default)]
    pub external_product_id: Option<ExternalId>,
    #[serde(default)]
    pub external_variant_id: Option<ExternalId>,
}

impl Onetime {
    pub fn title(&self) -> &str {
        self.product_title.as_deref().unwrap_or("(untitled)")
    }
}

#[derive(Debug, Deserialize)]
pub struct OnetimePage {
    #[serde(default)]
    pub next_cursor: Option<String>,
    #[serde(default)]
    pub onetimes: Vec<Onetime>,
}

#[derive(Debug, Deserialize)]
pub struct OnetimeEnvelope {
    #[serde(default)]
    pub onetime: Option<Onetime>,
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

/// A shipping address. A new subscription must name one: it decides where the box
/// goes and which payment method the charge runs on.
#[derive(Debug, Clone, Deserialize)]
pub struct Address {
    pub id: u64,
    #[serde(default)]
    pub country_code: Option<String>,
    #[serde(default)]
    pub address1: Option<String>,
    #[serde(default)]
    pub zip: Option<String>,
    #[serde(default)]
    pub city: Option<String>,
}

impl Address {
    /// `"rue de Mont 17, 5330 Maillen (BE)"` — enough to tell two addresses apart.
    pub fn label(&self) -> String {
        let place = match (self.zip.as_deref(), self.city.as_deref()) {
            (Some(zip), Some(city)) => Some(format!("{zip} {city}")),
            (Some(zip), None) => Some(zip.to_string()),
            (None, Some(city)) => Some(city.to_string()),
            (None, None) => None,
        };
        let mut parts: Vec<String> = Vec::new();
        if let Some(street) = self.address1.as_deref().filter(|s| !s.is_empty()) {
            parts.push(street.to_string());
        }
        if let Some(place) = place {
            parts.push(place);
        }
        if let Some(country) = self.country_code.as_deref().filter(|c| !c.is_empty()) {
            parts.push(format!("({country})"));
        }
        if parts.is_empty() {
            format!("address {}", self.id)
        } else {
            parts.join(", ")
        }
    }
}

#[derive(Debug, Deserialize)]
pub struct AddressPage {
    #[serde(default)]
    pub addresses: Vec<Address>,
}

/// A product from `/product_search`, cut down to what a picker needs: the payload is
/// nearly a megabyte of descriptions, images, metafields, tax codes and prices in a
/// dozen currencies.
///
/// `available_country_codes` is deliberately absent. It looks like a shipping rule and
/// is not: the account this tool was written against takes deliveries of products
/// whose country list is `["DE"]` only. A variant's `available` is read, but only to
/// mark a row as out of stock; filtering on it would hide products the customer
/// already receives, since a product on sale in the NL store reports `available: false`.
#[derive(Debug, Clone, Deserialize)]
pub struct Product {
    pub external_product_id: u64,
    #[serde(default)]
    pub title: String,
    #[serde(default, rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub is_published: bool,
    #[serde(default)]
    pub is_deleted: bool,
    #[serde(default)]
    pub in_recharge: bool,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub variants: Vec<Variant>,
}

impl Product {
    /// Whether the store offers the product at all. `/product_search` also returns
    /// the free shaker, whose `hide-in-recharge` tag is the storefront's way of
    /// saying "not something you subscribe to".
    pub fn is_offered(&self) -> bool {
        self.is_published
            && !self.is_deleted
            && self.in_recharge
            && !self.tags.iter().any(|t| t == "hide-in-recharge")
    }

    pub fn product_id(&self) -> String {
        self.external_product_id.to_string()
    }

    /// Every yfood subscription product has one variant; the bottle deposit is the
    /// one product in the catalogue with two.
    pub fn variant(&self) -> Option<&Variant> {
        self.variants.iter().find(|v| !v.is_deleted)
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct Variant {
    /// The Shopify variant id, which is what `external_variant_id.ecommerce` takes.
    pub id: u64,
    #[serde(default)]
    pub sku: Option<String>,
    #[serde(default)]
    pub is_deleted: bool,
    /// Whether the variant is in stock, as the store reports it. `None` when the
    /// payload carries no flag.
    #[serde(default)]
    pub available: Option<bool>,
    #[serde(default)]
    pub prices: Prices,
}

impl Variant {
    pub fn sku(&self) -> Option<&str> {
        self.sku.as_deref().filter(|s| !s.is_empty())
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Prices {
    #[serde(default)]
    pub prices: Vec<PriceSet>,
}

impl Prices {
    fn own_currency(&self) -> Option<&PresentmentPrice> {
        self.prices
            .iter()
            .flat_map(|p| p.presentment_prices.iter())
            .find(|p| p.default_currency)
    }

    /// The price of one delivery, e.g. `"20.35"`, discount included.
    pub fn discounted(&self) -> Option<&str> {
        self.own_currency()
            .and_then(|p| p.discounted_price.as_deref())
    }

    /// The full price of one unit, before the subscription discount: what a one-time
    /// item is charged. 79 of this store's 510 variants differ — `20.35` subscribed,
    /// `23.94` one time — so the two must not be shown interchangeably.
    pub fn full(&self) -> Option<&str> {
        self.own_currency().and_then(|p| p.unit_price.as_deref())
    }

    pub fn currency(&self) -> Option<&str> {
        self.own_currency()
            .map(|p| p.currency.as_str())
            .filter(|c| !c.is_empty())
    }
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct PriceSet {
    #[serde(default)]
    pub presentment_prices: Vec<PresentmentPrice>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct PresentmentPrice {
    #[serde(default)]
    pub currency: String,
    #[serde(default)]
    pub default_currency: bool,
    #[serde(default)]
    pub discounted_price: Option<String>,
    /// The undiscounted price of one unit. Present on every entry of this store's
    /// `/product_search`, but defaulted so an older payload still reads.
    #[serde(default)]
    pub unit_price: Option<String>,
}

/// `/product_search` paginates with `page` and a `has_more` flag, not with a cursor.
#[derive(Debug, Deserialize)]
pub struct ProductSearchPage {
    #[serde(default)]
    pub has_more: bool,
    #[serde(default)]
    pub products: Vec<Product>,
}

#[cfg(test)]
mod product_tests {
    use super::*;

    /// Trimmed from a live `/product_search` answer: a DE-only drink, the drink and
    /// powder that share the title "Classic Choco", the free shaker, and the only
    /// product with two variants.
    const FIXTURE: &str = include_str!("../tests/fixtures/product_search.json");

    fn products() -> Vec<Product> {
        serde_json::from_str(FIXTURE).unwrap()
    }

    #[test]
    fn reads_the_product_search_payload() {
        let products = products();
        assert_eq!(products.len(), 5);
        let straw = &products[0];
        assert_eq!(straw.title, "Fruity Strawberry");
        assert_eq!(straw.product_id(), "9047084466488");
        assert_eq!(straw.kind, "Drink");
        let variant = straw.variant().unwrap();
        assert_eq!(variant.id, 47997692674360, "the Shopify variant id");
        assert_eq!(variant.sku(), Some("60002_DE"));
        assert_eq!(
            variant.prices.discounted(),
            Some("20.35"),
            "the EUR price, not the PLN one"
        );
        assert_eq!(variant.prices.currency(), Some("EUR"));
    }

    #[test]
    fn the_free_shaker_is_not_offered() {
        let products = products();
        let shaker = products.iter().find(|p| p.title == "Basic Shaker").unwrap();
        assert!(!shaker.is_offered());
        assert!(products[0].is_offered());
    }

    #[test]
    fn a_product_with_two_variants_offers_one() {
        let products = products();
        let deposit = products
            .iter()
            .find(|p| p.title == "Bottle deposit")
            .unwrap();
        assert_eq!(deposit.variants.len(), 2);
        assert_eq!(deposit.variant().map(|v| v.id), Some(48983435346232));
    }

    #[test]
    fn a_deleted_variant_is_not_offered() {
        let product: Product = serde_json::from_value(serde_json::json!({
            "external_product_id": 1,
            "variants": [
                { "id": 10, "is_deleted": true },
                { "id": 11, "is_deleted": false }
            ]
        }))
        .unwrap();
        assert_eq!(product.variant().map(|v| v.id), Some(11));
        let none: Product = serde_json::from_value(serde_json::json!({
            "external_product_id": 1,
            "variants": [{ "id": 10, "is_deleted": true }]
        }))
        .unwrap();
        assert!(none.variant().is_none());
    }

    #[test]
    fn blank_skus_and_missing_prices_stay_absent() {
        let variant: Variant = serde_json::from_value(serde_json::json!({
            "id": 1, "sku": "", "prices": {}
        }))
        .unwrap();
        assert_eq!(variant.sku(), None);
        assert_eq!(variant.prices.discounted(), None);
        assert_eq!(variant.prices.currency(), None);
    }

    #[test]
    fn address_labels_distinguish_two_streets() {
        let address: Address = serde_json::from_value(serde_json::json!({
            "id": 1, "address1": "rue de Mont 17", "zip": "5330", "city": "Maillen",
            "country_code": "BE"
        }))
        .unwrap();
        assert_eq!(address.label(), "rue de Mont 17, 5330 Maillen, (BE)");

        let bare: Address = serde_json::from_value(serde_json::json!({"id": 7})).unwrap();
        assert_eq!(bare.label(), "address 7");
    }
}

#[cfg(test)]
mod onetime_tests {
    use super::*;

    /// Trimmed from a live `/onetimes` answer.
    const FIXTURE: &str = r#"{
        "next_cursor": null,
        "onetimes": [
            {
                "id": 928853540,
                "address_id": 174179223,
                "customer_id": 159737565,
                "external_product_id": { "ecommerce": "9047081058616" },
                "external_variant_id": { "ecommerce": "47997689168184" },
                "is_cancelled": false,
                "next_charge_scheduled_at": "2026-12-20",
                "presentment_currency": "EUR",
                "price": "31.99",
                "product_title": "Fruity Raspberry",
                "quantity": 1,
                "sku": "30025",
                "variant_title": null
            }
        ]
    }"#;

    #[test]
    fn reads_the_onetimes_payload() {
        let page: OnetimePage = serde_json::from_str(FIXTURE).unwrap();
        let item = &page.onetimes[0];
        assert_eq!(item.id, 928853540);
        assert_eq!(item.address_id, Some(174179223));
        assert_eq!(item.title(), "Fruity Raspberry");
        assert_eq!(item.sku.as_deref(), Some("30025"));
        assert_eq!(item.quantity, 1);
        assert_eq!(item.price.as_deref(), Some("31.99"));
        assert_eq!(item.next_charge_scheduled_at.as_deref(), Some("2026-12-20"));
        assert!(!item.is_cancelled);
    }

    #[test]
    fn a_minimal_onetime_still_reads() {
        let item: Onetime = serde_json::from_str(r#"{"id": 7}"#).unwrap();
        assert_eq!(item.title(), "(untitled)");
        assert_eq!(item.sku, None);
        assert_eq!(item.quantity, 0);
        assert_eq!(item.address_id, None);
    }

    #[test]
    fn a_charge_line_carries_the_title_of_a_one_time_item() {
        let line: LineItem = serde_json::from_str(
            r#"{"purchase_item_id": 928853540, "purchase_item_type": "onetime",
                "title": "Fruity Raspberry"}"#,
        )
        .unwrap();
        assert_eq!(line.subscription_id(), None, "an id of another kind");
        assert_eq!(line.title.as_deref(), Some("Fruity Raspberry"));
    }
}
