use crate::products::{Known, Product, Variant};
use crate::{args, Fields, Magento, Parts, Result, Row, Store};
use serde_json::{json, Value};
use std::collections::{BTreeSet, HashMap};

/// What is inside configurable and grouped products.
pub struct Variants<'a>(pub &'a Magento);

impl Variants<'_> {
    /// configurable id => `[{id, price, final_price, min_price, max_price, in_stock}]`: its variants that are switched on, from the price index
    pub async fn offers(&self, ids: &[i64], store: &Store) -> Result<HashMap<i64, Vec<Row>>> {
        let space = format!(
            "{} {} {}",
            "offers", store.website_id, store.customer_group_id
        );
        let load = |ids: Vec<i64>| async move { self.offers_of(&ids, store).await };
        self.0.now_of_products(space, ids, load).await
    }

    async fn offers_of(&self, ids: &[i64], store: &Store) -> Result<HashMap<i64, Vec<Row>>> {
        let mut found: HashMap<i64, Vec<Row>> = ids.iter().map(|id| (*id, Vec::new())).collect();
        if ids.is_empty() {
            return Ok(found);
        }
        let rows = self
            .0
            .db
            .select(
                "SELECT l.parent_id, l.product_id AS id, p.price, p.final_price, p.min_price, p.max_price, s.stock_status FROM catalog_product_super_link l
                 JOIN catalog_product_index_price p ON p.entity_id = l.product_id AND p.website_id = :website
                   AND p.customer_group_id = :group
                 LEFT JOIN cataloginventory_stock_status s ON s.product_id = l.product_id
                 WHERE l.parent_id IN :ids ORDER BY l.link_id",
                args! {ids: ids, website: store.website_id, group: store.customer_group_id},
            )
            .await?;
        for mut row in rows {
            row.insert("in_stock".into(), (row.int("stock_status") == 1).into());
            found.entry(row.int("parent_id")).or_default().push(row);
        }
        Ok(found)
    }

    /// configurable id => `[{attribute_id, code, label, position}]`, what the customer chooses
    pub async fn options(&self, ids: &[i64], store: &Store) -> Result<HashMap<i64, Vec<Value>>> {
        let space = format!("variant options {}", store.store_id);
        let load = |ids: Vec<i64>| async move { self.options_of(&ids, store).await };
        self.0.of_products(space, ids, load).await
    }

    async fn options_of(&self, ids: &[i64], store: &Store) -> Result<HashMap<i64, Vec<Value>>> {
        let mut found: HashMap<i64, Vec<Value>> = ids.iter().map(|id| (*id, Vec::new())).collect();
        if ids.is_empty() {
            return Ok(found);
        }
        let rows = self
            .0
            .db
            .select(
                "SELECT s.product_id, s.attribute_id, s.position, a.attribute_code AS code, a.frontend_label,
                        COALESCE(ls.value, ld.value) AS own_label, COALESCE(ls.use_default, ld.use_default) AS use_default
                 FROM catalog_product_super_attribute s
                 JOIN eav_attribute a ON a.attribute_id = s.attribute_id
                 LEFT JOIN catalog_product_super_attribute_label ls ON ls.product_super_attribute_id = s.product_super_attribute_id
                   AND ls.store_id = :store
                 LEFT JOIN catalog_product_super_attribute_label ld ON ld.product_super_attribute_id = s.product_super_attribute_id
                   AND ld.store_id = 0
                 WHERE s.product_id IN :ids ORDER BY s.attribute_id",
                args! {ids: ids, store: store.store_id},
            )
            .await?;
        let names = self.0.attributes().labels(store.store_id).await?;
        for row in &rows {
            let general = names
                .get(&row.int("attribute_id"))
                .map_or(row.text("frontend_label"), String::as_str);
            let label = row
                .opt_text("own_label")
                .filter(|_| row.int("use_default") == 0)
                .unwrap_or(general);
            found.entry(row.int("product_id")).or_default().push(json!({
                "attribute_id": row.int("attribute_id"), "code": row.text("code"), "position": row.int("position"), "label": label,
            }));
        }
        Ok(found)
    }

    /// Puts `options` and `variants` into configurable products (of `Products::load`).
    pub async fn add(
        &self,
        products: &mut [Product],
        offers: &HashMap<i64, Vec<Row>>,
        store: &Store,
        parts: &Parts,
        today: &HashMap<i64, f64>,
    ) -> Result<()> {
        let parents: Vec<i64> = products
            .iter()
            .filter(|one| one.kind == "configurable")
            .map(|one| one.id)
            .collect();
        let mut options = self.options(&parents, store).await?;
        let codes: BTreeSet<String> = options
            .values()
            .flatten()
            .map(|option| option.text("code").to_string())
            .collect();
        let codes: Vec<&str> = codes.iter().map(String::as_str).collect();
        let ids: Vec<i64> = parents
            .iter()
            .flat_map(|id| &offers[id])
            .map(|offer| offer.int("id"))
            .collect();
        let attributes: BTreeSet<i64> = options
            .values()
            .flatten()
            .map(|option| option.int("attribute_id"))
            .collect();
        let labels = self
            .0
            .attributes()
            .options(&attributes.into_iter().collect::<Vec<_>>(), store.store_id)
            .await?;
        let place: HashMap<i64, usize> = labels
            .iter()
            .enumerate()
            .map(|(number, label)| (label.int("id"), number))
            .collect();
        // one pass: the prices and the stock of the variants came with the offers, and the values a
        // variant is chosen by are read together with its other attributes
        let asked: Vec<String> = parts.attributes.clone();
        let mut with_choice = parts.clone();
        with_choice
            .attributes
            .extend(codes.iter().map(|code| code.to_string()));
        let known = Known::of_offers(parents.iter().flat_map(|id| &offers[id]), today);
        let products_of = self.0.products();
        let inside =
            Box::pin(products_of.read_known(&ids, store, &with_choice, None, Some(known))).await?;
        let mut inside: HashMap<i64, Product> =
            inside.into_iter().map(|one| (one.id, one)).collect();
        // a variant is moved into its product, not copied; one that belongs to several products is
        // copied for all but the last of them
        let mut left: HashMap<i64, usize> = HashMap::new();
        for id in &ids {
            *left.entry(*id).or_default() += 1;
        }
        for product in products.iter_mut().filter(|one| one.kind == "configurable") {
            let id = product.id;
            let mut own = options.remove(&id).unwrap_or_default();
            let mut variants = Vec::new();
            for offer in &offers[&id] {
                let variant = offer.int("id");
                let uses = left.entry(variant).or_default();
                *uses = uses.saturating_sub(1);
                let one = if *uses == 0 {
                    inside.remove(&variant)
                } else {
                    inside.get(&variant).cloned()
                };
                let Some(mut one) = one else {
                    continue;
                };
                let values = one.attributes.clone();
                if !own
                    .iter()
                    .all(|option| values.contains_key(option.text("code")))
                {
                    continue;
                }
                // what was read only to know the choice is not a part of the variant
                one.attributes
                    .retain(|code, _| !codes.contains(&code.as_str()) || asked.contains(code));
                let choice: Vec<Value> = own
                    .iter()
                    .map(|option| {
                        let value: i64 = values[option.text("code")].parse().unwrap_or(0);
                        let label = place.get(&value).map_or(Value::Null, |at| labels[*at]["label"].clone());
                        json!({"attribute_id": option["attribute_id"], "code": option["code"], "value": value, "label": label})
                    })
                    .collect();
                variants.push(Variant {
                    product: one,
                    choice,
                });
            }
            for (number, option) in own.iter_mut().enumerate() {
                let mut used: Vec<i64> = variants
                    .iter()
                    .map(|variant| variant.choice[number].int("value"))
                    .collect();
                used.sort_by_key(|value| place.get(value).copied().unwrap_or(usize::MAX));
                used.dedup();
                let values: Vec<Value> = used
                    .iter()
                    .filter_map(|value| place.get(value))
                    .map(|at| Value::Object(labels[*at].clone()))
                    .collect();
                option["values"] = Value::Array(values);
            }
            product.variants = Some(variants);
            product.options = Some(own);
        }
        Ok(())
    }

    /// grouped id => the ids of its parts that can be bought, in the order of the admin
    pub async fn groups(&self, ids: &[i64]) -> Result<HashMap<i64, Vec<i64>>> {
        let space = "groups".to_string();
        let load = |ids: Vec<i64>| async move { self.groups_of(&ids).await };
        self.0.of_products(space, ids, load).await
    }

    async fn groups_of(&self, ids: &[i64]) -> Result<HashMap<i64, Vec<i64>>> {
        let mut found: HashMap<i64, Vec<i64>> = ids.iter().map(|id| (*id, Vec::new())).collect();
        if ids.is_empty() {
            return Ok(found);
        }
        let rows = self
            .0
            .db
            .select(
                "SELECT l.product_id, l.linked_product_id AS id FROM catalog_product_link l
                 JOIN cataloginventory_stock_status s ON s.product_id = l.linked_product_id AND s.stock_status = 1
                 LEFT JOIN catalog_product_link_attribute a ON a.link_type_id = l.link_type_id
                   AND a.product_link_attribute_code = 'position'
                 LEFT JOIN catalog_product_link_attribute_int p ON p.link_id = l.link_id
                   AND p.product_link_attribute_id = a.product_link_attribute_id
                 WHERE l.product_id IN :ids AND l.link_type_id = 3 ORDER BY p.value, l.link_id",
                args! {ids: ids},
            )
            .await?;
        for row in &rows {
            found
                .entry(row.int("product_id"))
                .or_default()
                .push(row.int("id"));
        }
        Ok(found)
    }
}
