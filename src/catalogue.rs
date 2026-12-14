use std::collections::HashMap;

use crate::models::{Plan, Product, Variant};

/// Every plan the store offers, indexed by product.
///
/// Built once at startup and kept in memory for the life of the process: the
/// catalogue is per-product and a frequency change only swaps `plan_id` on a
/// subscription, so it never goes stale while the program is running. Holding all
/// of it (including `onetime` plans) is what lets the new-subscription screen pick
/// a plan without another round trip.
#[derive(Debug, Default)]
pub struct Catalogue {
    all: Vec<Plan>,
    by_product: HashMap<String, Vec<usize>>,
}

impl Catalogue {
    pub fn new(plans: Vec<Plan>) -> Self {
        let mut by_product: HashMap<String, Vec<usize>> = HashMap::new();
        for (idx, plan) in plans.iter().enumerate() {
            if let Some(product) = plan.product_id() {
                by_product.entry(product.to_string()).or_default().push(idx);
            }
        }
        // Menus read best shortest-interval first.
        for indexes in by_product.values_mut() {
            indexes.sort_by_key(|&i| {
                let p = &plans[i];
                let (n, unit) = p.interval().unwrap_or((i64::MAX, ""));
                (n, unit.to_string())
            });
        }
        Self {
            all: plans,
            by_product,
        }
    }

    pub fn total(&self) -> usize {
        self.all.len()
    }

    /// Plans offered for a product, in display order. Includes `onetime` plans so
    /// the new-subscription screen can see everything the store offers; the
    /// frequency menus filter them out themselves via
    /// [`Catalogue::subscription_plans_for`].
    pub fn plans_for(&self, product_id: Option<&str>) -> impl Iterator<Item = &Plan> {
        product_id
            .and_then(|p| self.by_product.get(p))
            .into_iter()
            .flatten()
            .map(move |&i| &self.all[i])
    }

    /// Only the plans a subscription can be switched to.
    pub fn subscription_plans_for(&self, product_id: Option<&str>) -> Vec<&Plan> {
        self.plans_for(product_id)
            .filter(|p| p.is_subscription())
            .collect()
    }

    /// The single `onetime` plan a product is sold as, if any.
    ///
    /// A product has at most one, and it carries no interval. It can carry a discount
    /// (the Batman bars are 10 % off), which naming it on a one-time item is what
    /// applies, so the create call sends its id when it exists.
    pub fn onetime_plan_for(&self, product_id: Option<&str>) -> Option<&Plan> {
        self.plans_for(product_id).find(|p| p.is_onetime())
    }
}

/// A product a new subscription can be created for, with the variant id the create
/// call takes.
#[derive(Debug, Clone)]
pub struct Target<'a> {
    pub product: &'a Product,
    pub variant: &'a Variant,
}

/// The products a new subscription can be started on.
///
/// Both payloads are needed and neither is enough alone. `/product_search` knows the
/// variant ids and which products the store offers; `/plans` is the only authority on
/// which plans exist. Six products carry subscription plans but are absent from
/// `/product_search`, so there is no variant id to send; and a plan id that
/// `/plans` does not know is silently ignored by the create call, which leaves a
/// subscription with no interval at all. Taking only products that have both keeps
/// the menu to what can actually be created — 90 products in the catalogue this was
/// written against.
pub fn targets<'a>(products: &'a [Product], catalogue: &'a Catalogue) -> Vec<Target<'a>> {
    let mut targets: Vec<Target> = Vec::new();
    for product in products.iter().filter(|p| p.is_offered()) {
        let Some(variant) = product.variant() else {
            continue;
        };
        let product_id = product.product_id();
        if catalogue
            .subscription_plans_for(Some(&product_id))
            .is_empty()
        {
            continue;
        }
        targets.push(Target { product, variant });
    }
    // Products share titles across kinds and markets — "Classic Choco" is both a
    // drink and a powder — so the sort has to fall through to the SKU, which is what
    // the menu shows to tell them apart.
    targets.sort_by_key(|t| {
        (
            t.product.kind.clone(),
            t.product.title.to_lowercase(),
            t.variant.sku().unwrap_or_default().to_lowercase(),
        )
    });
    targets
}

/// Whether each variant is in stock, keyed by Shopify variant id, so a subscription
/// can be matched to its variant. A variant without an `available` flag is left out,
/// and so shows no marker.
pub fn stock_by_variant(products: &[Product]) -> HashMap<String, bool> {
    products
        .iter()
        .flat_map(|p| p.variants.iter())
        .filter_map(|v| v.available.map(|available| (v.id.to_string(), available)))
        .collect()
}

/// The products that can be added to a delivery as a one-time item.
///
/// Almost the rule of [`targets`], with the one difference that matters: a subscription
/// plan is not required, because a one-time item needs none. Twenty-five products —
/// every bar, the shaker, the bottle deposit, several drinks — are sold one-time only
/// and have no subscription plan at all, so [`targets`] drops them; they are exactly
/// what people add to a delivery. The `onetime` plan is required, and every offered
/// product on this store has one.
pub fn onetime_targets<'a>(products: &'a [Product], catalogue: &'a Catalogue) -> Vec<Target<'a>> {
    let mut targets: Vec<Target> = Vec::new();
    for product in products.iter().filter(|p| p.is_offered()) {
        let Some(variant) = product.variant() else {
            continue;
        };
        if catalogue
            .onetime_plan_for(Some(&product.product_id()))
            .is_none()
        {
            continue;
        }
        targets.push(Target { product, variant });
    }
    // The same order the subscription menu uses, for the same reason: a title repeats
    // across kinds and markets, and the SKU tells them apart.
    targets.sort_by_key(|t| {
        (
            t.product.kind.clone(),
            t.product.title.to_lowercase(),
            t.variant.sku().unwrap_or_default().to_lowercase(),
        )
    });
    targets
}

/// Splits sorted targets into one group per title and kind: the markets a drink is
/// sold in. `targets` sorts by kind and title before SKU, so each group is a run of
/// neighbours.
pub fn title_groups<'t, 'a>(targets: &'t [Target<'a>]) -> Vec<&'t [Target<'a>]> {
    let same_title = |a: &Target, b: &Target| {
        a.product.kind == b.product.kind
            && a.product.title.to_lowercase() == b.product.title.to_lowercase()
    };
    let mut groups = Vec::new();
    let mut start = 0;
    while start < targets.len() {
        let end = start
            + targets[start..]
                .iter()
                .take_while(|t| same_title(t, &targets[start]))
                .count();
        groups.push(&targets[start..end]);
        start = end;
    }
    groups
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stock_is_keyed_by_variant_id_and_skips_variants_without_a_flag() {
        let products: Vec<Product> = serde_json::from_value(serde_json::json!([
            { "external_product_id": 1, "variants": [
                { "id": 10, "available": false },
                { "id": 11 }
            ]},
            { "external_product_id": 2, "variants": [{ "id": 20, "available": true }]}
        ]))
        .unwrap();
        let stock = stock_by_variant(&products);
        assert_eq!(stock.len(), 2);
        assert_eq!(stock.get("10"), Some(&false));
        assert_eq!(stock.get("20"), Some(&true));
        assert_eq!(stock.get("11"), None);
    }

    fn plan(id: u64, kind: &str, product: &str, freq: Option<i64>) -> Plan {
        serde_json::from_value(serde_json::json!({
            "id": id,
            "type": kind,
            "title": format!("plan {id}"),
            "external_product_id": { "ecommerce": product },
            "subscription_preferences": {
                "order_interval_frequency": freq,
                "interval_unit": if freq.is_some() { Some("week") } else { None },
            }
        }))
        .unwrap()
    }

    #[test]
    fn indexes_plans_by_product_in_interval_order() {
        let cat = Catalogue::new(vec![
            plan(1, "subscription", "111", Some(6)),
            plan(2, "subscription", "111", Some(2)),
            plan(3, "subscription", "222", Some(4)),
        ]);
        let got: Vec<u64> = cat.plans_for(Some("111")).map(|p| p.id).collect();
        assert_eq!(got, vec![2, 1], "shortest interval first");
        assert_eq!(cat.plans_for(Some("333")).count(), 0);
        assert_eq!(cat.plans_for(None).count(), 0);
    }

    #[test]
    fn frequency_menus_exclude_onetime_plans() {
        let cat = Catalogue::new(vec![
            plan(1, "onetime", "111", None),
            plan(2, "subscription", "111", Some(6)),
        ]);
        // The catalogue keeps everything, so the new-subscription screen can see
        // all of it; a frequency menu must not offer the one-time plan.
        assert_eq!(cat.plans_for(Some("111")).count(), 2);
        // A frequency menu must not offer the one-time plan.
        let menu: Vec<u64> = cat
            .subscription_plans_for(Some("111"))
            .iter()
            .map(|p| p.id)
            .collect();
        assert_eq!(menu, vec![2]);
    }
}

#[cfg(test)]
mod target_tests {
    use super::*;

    fn product(value: serde_json::Value) -> Product {
        serde_json::from_value(value).unwrap()
    }

    fn plan(id: u64, product: &str, freq: i64) -> Plan {
        serde_json::from_value(serde_json::json!({
            "id": id,
            "type": "subscription",
            "title": format!("Delivery every {freq} weeks with 15% discount"),
            "external_product_id": { "ecommerce": product },
            "subscription_preferences": {
                "order_interval_frequency": freq,
                "interval_unit": "week",
            }
        }))
        .unwrap()
    }

    fn product_with(id: u64, title: &str) -> serde_json::Value {
        serde_json::json!({
            "external_product_id": id,
            "title": title,
            "type": "Drink",
            "is_published": true,
            "is_deleted": false,
            "in_recharge": true,
            "tags": ["show-in-collection"],
            "variants": [{ "id": id * 10, "sku": format!("sku-{id}"), "is_deleted": false }],
        })
    }

    #[test]
    fn a_target_needs_an_offered_product_a_variant_and_a_plan() {
        let catalogue = Catalogue::new(vec![plan(1, "111", 4)]);
        let products = vec![
            product(product_with(111, "Vanilla")),
            product(product_with(222, "Has no plans")),
        ];
        let targets = targets(&products, &catalogue);
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].product.title, "Vanilla");
        assert_eq!(targets[0].variant.id, 1110);
    }

    #[test]
    fn a_product_without_a_variant_is_not_a_target() {
        // Six products in `/plans` are absent from `/product_search`; without a
        // variant there is no `external_variant_id` to send.
        let catalogue = Catalogue::new(vec![plan(1, "111", 4)]);
        let mut ghost = product_with(111, "Ghost");
        ghost["variants"] = serde_json::json!([]);
        assert!(targets(&[product(ghost)], &catalogue).is_empty());
    }

    #[test]
    fn hidden_unpublished_and_deleted_products_are_not_targets() {
        let catalogue = Catalogue::new(vec![
            plan(1, "111", 4),
            plan(2, "222", 4),
            plan(3, "333", 4),
            plan(4, "444", 4),
        ]);
        let mut hidden = product_with(111, "Shaker");
        hidden["tags"] = serde_json::json!(["hide-in-recharge"]);
        let mut unpublished = product_with(222, "Staged");
        unpublished["is_published"] = serde_json::json!(false);
        let mut deleted = product_with(333, "Gone");
        deleted["is_deleted"] = serde_json::json!(true);
        let mut not_in_recharge = product_with(444, "Outside");
        not_in_recharge["in_recharge"] = serde_json::json!(false);
        let products = [hidden, unpublished, deleted, not_in_recharge].map(product);
        assert!(targets(&products, &catalogue).is_empty());
    }

    #[test]
    fn targets_sort_by_kind_then_title_then_sku() {
        let catalogue = Catalogue::new(vec![
            plan(1, "111", 4),
            plan(2, "222", 4),
            plan(3, "333", 4),
        ]);
        let mut powder = product_with(222, "Classic Choco");
        powder["type"] = serde_json::json!("Powder");
        powder["variants"][0]["sku"] = serde_json::json!("40002b");
        let mut drink = product_with(111, "Classic Choco");
        drink["variants"][0]["sku"] = serde_json::json!("002_NL");
        let products = [powder, product_with(333, "Vanilla"), drink].map(product);
        let menu: Vec<String> = targets(&products, &catalogue)
            .iter()
            .map(|t| format!("{}/{}", t.product.kind, t.variant.sku().unwrap_or("-")))
            .collect();
        assert_eq!(
            menu,
            ["Drink/002_NL", "Drink/sku-333", "Powder/40002b"],
            "drinks before powders, same title ordered by SKU"
        );
    }

    #[test]
    fn the_markets_of_one_title_and_kind_form_one_group() {
        let catalogue = Catalogue::new(vec![
            plan(1, "111", 4),
            plan(2, "222", 4),
            plan(3, "333", 4),
            plan(4, "444", 4),
        ]);
        let mut nl = product_with(111, "Classic Choco");
        nl["variants"][0]["sku"] = serde_json::json!("002_NL");
        let mut de = product_with(222, "Classic Choco");
        de["variants"][0]["sku"] = serde_json::json!("002_DE");
        let mut powder = product_with(333, "Classic Choco");
        powder["type"] = serde_json::json!("Powder");
        let other = product_with(444, "Vanilla");
        let products = [nl, de, powder, other].map(product);
        let targets = targets(&products, &catalogue);
        let groups: Vec<Vec<&str>> = title_groups(&targets)
            .iter()
            .map(|g| g.iter().map(|t| t.variant.sku().unwrap_or("-")).collect())
            .collect();
        assert_eq!(
            groups,
            [vec!["002_DE", "002_NL"], vec!["sku-444"], vec!["sku-333"]],
            "the drink's two markets share a row; the powder with the same title does not"
        );
    }
}

#[cfg(test)]
mod onetime_tests {
    use super::*;

    fn plan(id: u64, kind: &str, product: &str, freq: Option<i64>) -> Plan {
        serde_json::from_value(serde_json::json!({
            "id": id,
            "type": kind,
            "title": if kind == "onetime" { "One-time".to_string() } else { format!("plan {id}") },
            "external_product_id": { "ecommerce": product },
            "subscription_preferences": {
                "order_interval_frequency": freq,
                "interval_unit": if freq.is_some() { Some("week") } else { None },
            }
        }))
        .unwrap()
    }

    fn product_with(id: u64, title: &str, kind: &str) -> Product {
        serde_json::from_value(serde_json::json!({
            "external_product_id": id,
            "title": title,
            "type": kind,
            "is_published": true,
            "is_deleted": false,
            "in_recharge": true,
            "tags": ["show-in-collection"],
            "variants": [{ "id": id * 10, "sku": format!("sku-{id}"), "is_deleted": false }],
        }))
        .unwrap()
    }

    #[test]
    fn a_product_sold_only_one_time_is_a_one_time_target() {
        // Every bar, the shaker and the bottle deposit are sold one-time only: no
        // subscription plan, so `targets` drops them and the one-time menu must not.
        let catalogue = Catalogue::new(vec![
            plan(1, "onetime", "111", None),
            plan(2, "subscription", "222", Some(4)),
            plan(3, "onetime", "222", None),
        ]);
        let products = vec![
            product_with(111, "Fruity Raspberry", "Bar"),
            product_with(222, "Classic Choco", "Drink"),
            product_with(333, "Ghost", "Drink"),
        ];
        let one_time: Vec<&str> = onetime_targets(&products, &catalogue)
            .iter()
            .map(|t| t.product.title.as_str())
            .collect();
        assert_eq!(one_time, ["Fruity Raspberry", "Classic Choco"]);
        let subscribed: Vec<&str> = targets(&products, &catalogue)
            .iter()
            .map(|t| t.product.title.as_str())
            .collect();
        assert_eq!(
            subscribed,
            ["Classic Choco"],
            "the bar has no subscription plan, so it stays out of that menu"
        );
    }

    #[test]
    fn a_onetime_target_still_needs_an_offered_product_and_a_variant() {
        let catalogue = Catalogue::new(vec![
            plan(1, "onetime", "111", None),
            plan(2, "onetime", "222", None),
            plan(3, "onetime", "333", None),
            plan(4, "onetime", "444", None),
        ]);
        let mut hidden = product_with(111, "Shaker", "Shaker");
        hidden.tags = vec!["hide-in-recharge".into()];
        let mut no_variant = product_with(222, "Ghost", "Bar");
        no_variant.variants.clear();
        let mut unpublished = product_with(333, "Staged", "Bar");
        unpublished.is_published = false;
        let products = [
            hidden,
            no_variant,
            unpublished,
            product_with(444, "Bar", "Bar"),
        ];
        let targets: Vec<&str> = onetime_targets(&products, &catalogue)
            .iter()
            .map(|t| t.product.title.as_str())
            .collect();
        assert_eq!(targets, ["Bar"]);
    }

    #[test]
    fn a_onetime_plan_is_found_per_product() {
        let catalogue = Catalogue::new(vec![
            plan(1, "subscription", "111", Some(4)),
            plan(2, "onetime", "111", None),
            plan(3, "subscription", "222", Some(6)),
        ]);
        assert_eq!(
            catalogue.onetime_plan_for(Some("111")).map(|p| p.id),
            Some(2)
        );
        assert!(catalogue.onetime_plan_for(Some("222")).is_none());
        assert!(catalogue.onetime_plan_for(None).is_none());
    }
}
