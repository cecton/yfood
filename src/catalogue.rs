use std::collections::HashMap;

use crate::models::Plan;

/// Every plan the store offers, indexed by product.
///
/// Built once at startup and kept in memory for the life of the process: the
/// catalogue is per-product and a frequency change only swaps `plan_id` on a
/// subscription, so it never goes stale while the program is running. Holding all
/// of it (including `onetime` plans) is what will let us add a "new subscription"
/// screen without another round trip.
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

    /// Plans offered for a product, in display order. Includes `onetime` plans so a
    /// future "add subscription" screen can offer them; the frequency menu filters
    /// them out itself via [`Catalogue::subscription_plans_for`].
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
}

#[cfg(test)]
mod tests {
    use super::*;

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
        // The catalogue keeps everything, for the future "add a subscription" screen.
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
