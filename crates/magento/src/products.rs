use crate::images::ROLES;
use crate::{args, plain, unique, Entity, Fields, Magento, Result, Row, Store};
use serde_json::{json, Map, Value};
use std::collections::HashMap;

const IN_CATALOG: [i64; 2] = [2, 4];
const ALWAYS: [&str; 3] = ["name", "status", "visibility"];
/// The parts with other products inside and Magento's number of each link.
const LINKS: [(&str, i64); 3] = [("related", 1), ("upsell", 4), ("crosssell", 5)];

/// What to add to the products, and to the products inside them. What is
/// not asked for is not read.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Parts {
    /// The codes of the attributes: `["url_key", "description"]`.
    pub attributes: Vec<String>,
    pub rating: bool,
    pub tiers: bool,
    pub gallery: bool,
    pub reviews: bool,
    pub categories: bool,
    /// The variants of configurable products, with these parts.
    pub variants: Option<Box<Parts>>,
    /// The products of grouped products.
    pub items: Option<Box<Parts>>,
    pub related: Option<Box<Parts>>,
    pub upsell: Option<Box<Parts>>,
    pub crosssell: Option<Box<Parts>>,
}

impl Parts {
    pub fn with_attributes(codes: &[&str]) -> Self {
        Parts {
            attributes: codes.iter().map(|code| code.to_string()).collect(),
            ..Parts::default()
        }
    }

    fn linked(&self, part: &str) -> Option<&Parts> {
        match part {
            "related" => self.related.as_deref(),
            "upsell" => self.upsell.as_deref(),
            _ => self.crosssell.as_deref(),
        }
    }

    /// Everything that either of the two asks for.
    pub fn merge(&self, other: &Parts) -> Parts {
        let inside = |one: &Option<Box<Parts>>, other: &Option<Box<Parts>>| match (one, other) {
            (Some(one), Some(other)) => Some(Box::new(one.merge(other))),
            (one, other) => one.clone().or_else(|| other.clone()),
        };
        Parts {
            attributes: unique(self.attributes.iter().chain(&other.attributes).cloned()),
            rating: self.rating || other.rating,
            tiers: self.tiers || other.tiers,
            gallery: self.gallery || other.gallery,
            reviews: self.reviews || other.reviews,
            categories: self.categories || other.categories,
            variants: inside(&self.variants, &other.variants),
            items: inside(&self.items, &other.items),
            related: inside(&self.related, &other.related),
            upsell: inside(&self.upsell, &other.upsell),
            crosssell: inside(&self.crosssell, &other.crosssell),
        }
    }
}

/// Products the way a shopper sees them, put together from the other features.
pub struct Products<'a>(pub &'a Magento);

impl Products<'_> {
    pub async fn by_sku(
        &self,
        skus: &[String],
        store: &Store,
        parts: &Parts,
    ) -> Result<Vec<Value>> {
        if skus.is_empty() {
            return Ok(Vec::new());
        }
        let sql = "SELECT entity_id FROM catalog_product_entity WHERE sku IN :skus ORDER BY entity_id DESC";
        let rows = self
            .0
            .db
            .select(sql, args! {skus: unique(skus.iter().cloned())})
            .await?;
        self.load(
            &rows
                .iter()
                .map(|row| row.int("entity_id"))
                .collect::<Vec<_>>(),
            store,
            parts,
        )
        .await
    }

    pub async fn id_of(&self, sku: &str) -> Result<Option<i64>> {
        let load = async {
            let sql = "SELECT entity_id FROM catalog_product_entity WHERE sku = :sku";
            let row = self.0.db.one(sql, args! {sku: sku}).await?;
            Ok(row.map(|row| row.int("entity_id")))
        };
        Ok(*self.0.by_key(&format!("sku {sku}"), load).await?)
    }

    pub async fn get(&self, id: i64, store: &Store, parts: &Parts) -> Result<Option<Value>> {
        Ok(self.load(&[id], store, parts).await?.into_iter().next())
    }

    /// The products in the order of `ids`, without those that a shopper
    /// cannot see in the catalog. All products together take the same
    /// number of queries as one.
    pub async fn load(&self, ids: &[i64], store: &Store, parts: &Parts) -> Result<Vec<Value>> {
        self.load_seen(ids, store, parts, Some(&IN_CATALOG)).await
    }

    /// As [`Products::load`], with the products that are not shown on their own: variants and parts of a group.
    pub async fn load_any(&self, ids: &[i64], store: &Store, parts: &Parts) -> Result<Vec<Value>> {
        self.load_seen(ids, store, parts, None).await
    }

    /// `visibilities`: Magento's numbers of where a product is shown.
    pub async fn load_seen(
        &self,
        ids: &[i64],
        store: &Store,
        parts: &Parts,
        visibilities: Option<&[i64]>,
    ) -> Result<Vec<Value>> {
        let ids = unique(ids.iter().copied());
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let m = self.0;
        let roles: &[&str] = if parts.gallery { &ROLES } else { &[] };
        let codes = unique(
            ALWAYS
                .iter()
                .copied()
                .chain(parts.attributes.iter().map(String::as_str))
                .chain(roles.iter().copied()),
        );
        let (attributes, price) = (m.attributes(), m.prices());
        let sql = "SELECT e.entity_id, e.sku, e.type_id FROM catalog_product_entity e
                   JOIN catalog_product_website w ON w.product_id = e.entity_id AND w.website_id = :website
                   WHERE e.entity_id IN :ids";
        let load = |ids: Vec<i64>| async move {
            let rows =
                m.db.select(sql, args! {ids: ids, website: store.website_id})
                    .await?;
            Ok(rows
                .into_iter()
                .map(|row| (row.int("entity_id"), row))
                .collect())
        };
        let space = format!("products of website {}", store.website_id);
        // what does not wait for each other is asked of the database at the same time; each on the heap,
        // together they are too much for the stack
        let (mut values, prices, rows): (_, _, HashMap<i64, Row>) = tokio::try_join!(
            Box::pin(attributes.values(&ids, &codes, store.store_id, Entity::Product)),
            Box::pin(price.index(&ids, store)),
            Box::pin(m.of_products(space, &ids, load)),
        )?;
        let seen = |id: &i64| {
            let own = &values[id];
            let visibility = own
                .get("visibility")
                .and_then(|value| value.parse::<i64>().ok())
                .unwrap_or(0);
            rows.contains_key(id)
                && prices.contains_key(id)
                && own.get("status").map(String::as_str) == Some("1")
                && visibilities.is_none_or(|some| some.contains(&visibility))
        };
        let ids: Vec<i64> = ids.into_iter().filter(seen).collect();
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let (stock, review, images, categories) =
            (m.stock(), m.reviews(), m.images(), m.categories());
        let (available, reviews, mut tiers, mut galleries, mut texts, own) = tokio::try_join!(
            Box::pin(stock.available(&ids)),
            Box::pin(when(parts.rating, review.summary(&ids, store))),
            Box::pin(when(parts.tiers, price.tiers(&ids, store))),
            Box::pin(when(parts.gallery, images.galleries(&ids, store))),
            Box::pin(when(parts.reviews, review.of_products(&ids, store))),
            Box::pin(when(parts.categories, categories.of_products(&ids, store))),
        )?;
        let mut products: Vec<Value> = ids
            .iter()
            .map(|id| {
                let tiers = tiers.remove(id).unwrap_or_default();
                product(
                    &rows[id],
                    values.remove(id).unwrap_or_default(),
                    &prices[id],
                    available.contains(id),
                    tiers,
                    reviews.get(id),
                )
            })
            .collect();
        self.add_ranges(&mut products, store, parts).await?;
        if LINKS.iter().any(|(part, _)| parts.linked(part).is_some()) {
            self.add_linked(&mut products, parts, store).await?;
        }
        if parts.gallery {
            for one in &mut products {
                let mut gallery = galleries.remove(&one.int("id")).unwrap_or_default();
                for picture in gallery
                    .iter_mut()
                    .filter(|picture| picture["label"].is_null())
                {
                    picture.insert("label".into(), one["name"].clone());
                }
                one["gallery"] = gallery.into_iter().map(Value::Object).collect();
            }
        }
        if parts.reviews {
            for one in &mut products {
                let texts = texts.remove(&one.int("id")).unwrap_or_default();
                one["reviews"] = texts.into_iter().map(Value::Object).collect();
            }
        }
        if parts.categories {
            let all = unique(own.values().flatten().copied());
            let loaded = categories.load(&all, store, 0, &[]).await?;
            for one in &mut products {
                let some: Vec<&Value> = own[&one.int("id")]
                    .iter()
                    .filter_map(|id| loaded.get(id))
                    .collect();
                one["categories"] = json!(some);
            }
        }
        Ok(products)
    }

    /// `price.min` and `price.max`: the cheapest and the dearest thing one can buy, `{regular, final}`
    async fn add_ranges(&self, products: &mut [Value], store: &Store, parts: &Parts) -> Result<()> {
        let m = self.0;
        let of = |kind: &str| {
            products
                .iter()
                .filter(|one| one["type"] == kind)
                .map(|one| one.int("id"))
                .collect::<Vec<_>>()
        };
        let (configurable, grouped) = (of("configurable"), of("grouped"));
        let variants = m.variants();
        let (mut offers, groups) = tokio::try_join!(
            Box::pin(variants.offers(&configurable, store)),
            Box::pin(variants.groups(&grouped)),
        )?;
        let in_groups = unique(groups.values().flatten().copied());
        let mut costs = m.prices().index(&in_groups, store).await?;
        let all: Vec<i64> = products
            .iter()
            .map(|one| one.int("id"))
            .chain(offers.values().flatten().map(|offer| offer.int("id")))
            .chain(in_groups.iter().copied())
            .collect();
        let today = m.prices().without_old_rules(&all, store).await?;
        for one in offers.values_mut().flatten() {
            if let Some(price) = today.get(&one.int("id")) {
                one.insert("final_price".into(), json!(price));
            }
        }
        for (id, one) in costs.iter_mut() {
            if let Some(price) = today.get(id) {
                one.insert("final_price".into(), json!(price));
            }
        }
        for one in products.iter_mut() {
            let id = one.int("id");
            if let Some(price) = today.get(&id) {
                one["price"]["final"] = json!(price);
            }
            let price = one["price"].clone();
            let side = |name: &str| json!({"regular": price[name], "final": price[name]});
            let own = json!({"regular": price["regular"], "final": price["final"]});
            let pair =
                |row: &Row| json!({"regular": row.real("price"), "final": row.real("final_price")});
            let (low, high) = match one.text("type") {
                "configurable" => {
                    let some: Vec<&Row> = offers[&id]
                        .iter()
                        .filter(|offer| offer["in_stock"] == true)
                        .collect();
                    let by_final = |one: &&&Row, other: &&&Row| {
                        one.real("final_price")
                            .total_cmp(&other.real("final_price"))
                    };
                    // of equal prices the first is the lowest and the first is the highest, as in a list sorted once
                    match (
                        some.iter().min_by(by_final),
                        some.iter().rev().max_by(by_final),
                    ) {
                        (Some(low), Some(high)) => (pair(low), pair(high)),
                        _ => (side("lowest"), side("highest")),
                    }
                }
                "grouped" => {
                    let some: Vec<&Row> =
                        groups[&id].iter().filter_map(|id| costs.get(id)).collect();
                    if some.is_empty() {
                        (own.clone(), own)
                    } else {
                        let least = |name: &str| {
                            some.iter()
                                .map(|one| one.real(name))
                                .fold(f64::INFINITY, f64::min)
                        };
                        let low = json!({"regular": least("price"), "final": least("final_price")});
                        (low.clone(), low)
                    }
                }
                "bundle" => (side("lowest"), side("highest")),
                _ => (own.clone(), own),
            };
            one["price"]["min"] = low;
            one["price"]["max"] = high;
        }
        if let (Some(inside), false) = (&parts.variants, configurable.is_empty()) {
            m.variants().add(products, &offers, store, inside).await?;
        }
        if let (Some(inside), false) = (&parts.items, grouped.is_empty()) {
            let items = Box::pin(self.load_any(&in_groups, store, inside)).await?;
            let items: HashMap<i64, Value> =
                items.into_iter().map(|one| (one.int("id"), one)).collect();
            for one in products.iter_mut().filter(|one| one["type"] == "grouped") {
                let some: Vec<&Value> = groups[&one.int("id")]
                    .iter()
                    .filter_map(|id| items.get(id))
                    .collect();
                one["items"] = json!(some);
            }
        }
        Ok(())
    }

    /// related, upsell and crosssell together, with everything that any of them needs
    async fn add_linked(&self, products: &mut [Value], parts: &Parts, store: &Store) -> Result<()> {
        let wanted: Vec<(&str, i64, &Parts)> = LINKS
            .iter()
            .filter_map(|(part, kind)| Some((*part, *kind, parts.linked(part)?)))
            .collect();
        let ids: Vec<i64> = products.iter().map(|one| one.int("id")).collect();
        let kinds: Vec<i64> = wanted.iter().map(|(_, kind, _)| *kind).collect();
        let all: Vec<i64> = LINKS.iter().map(|(_, kind)| *kind).collect();
        let load = |ids: Vec<i64>| async move {
            let rows = self
                .0
                .db
                .select(
                    "SELECT l.product_id, l.linked_product_id AS id, l.link_type_id AS type FROM catalog_product_link l
                     LEFT JOIN catalog_product_link_attribute a ON a.link_type_id = l.link_type_id
                       AND a.product_link_attribute_code = 'position'
                     LEFT JOIN catalog_product_link_attribute_int p ON p.link_id = l.link_id
                       AND p.product_link_attribute_id = a.product_link_attribute_id
                     WHERE l.product_id IN :ids AND l.link_type_id IN :types ORDER BY p.value, l.link_id",
                    args! {ids: ids, types: all},
                )
                .await?;
            let mut found: HashMap<i64, Vec<Row>> = HashMap::new();
            for row in rows {
                found.entry(row.int("product_id")).or_default().push(row);
            }
            Ok(found)
        };
        // the links of every kind are kept together, in the order of the admin for each product
        let mut found = self.0.of_products("links".to_string(), &ids, load).await?;
        let rows: Vec<Row> = ids
            .iter()
            .flat_map(|id| found.remove(id).unwrap_or_default())
            .filter(|row| kinds.contains(&row.int("type")))
            .collect();
        let more = wanted
            .iter()
            .fold(Parts::default(), |all, (_, _, inside)| all.merge(inside));
        let linked = Box::pin(self.load(
            &rows.iter().map(|row| row.int("id")).collect::<Vec<_>>(),
            store,
            &more,
        ))
        .await?;
        let linked: HashMap<i64, Value> = linked
            .into_iter()
            .filter(|one| one["in_stock"] == true)
            .map(|one| (one.int("id"), one))
            .collect();
        for one in products.iter_mut() {
            let id = one.int("id");
            for (part, kind, _) in &wanted {
                let own = rows
                    .iter()
                    .filter(|row| row.int("product_id") == id && row.int("type") == *kind);
                let some: Vec<&Value> = own.filter_map(|row| linked.get(&row.int("id"))).collect();
                one[*part] = json!(some);
            }
        }
        Ok(())
    }
}

fn product(
    row: &Row,
    values: HashMap<String, String>,
    price: &Row,
    in_stock: bool,
    tiers: Vec<Row>,
    review: Option<&(f64, i64)>,
) -> Value {
    let mut one: Map<String, Value> = values
        .into_iter()
        .map(|(code, value)| (code, Value::String(value)))
        .collect();
    let name = one.get("name").and_then(Value::as_str).map(plain);
    one.insert("name".into(), name.map_or(Value::Null, Value::String));
    one.insert("id".into(), row.int("entity_id").into());
    one.insert("sku".into(), row["sku"].clone());
    one.insert("type".into(), row["type_id"].clone());
    one.insert("in_stock".into(), in_stock.into());
    one.insert("tiers".into(), json!(tiers));
    one.insert(
        "rating".into(),
        json!(review.map_or(0.0, |(rating, _)| *rating)),
    );
    one.insert(
        "review_count".into(),
        json!(review.map_or(0, |(_, count)| *count)),
    );
    one.insert(
        "price".into(),
        json!({"regular": price.real("price"), "final": price.real("final_price"), "lowest": price.real("min_price"),
               "highest": price.real("max_price")}),
    );
    Value::Object(one)
}

/// What `load` gives when it is wanted, and nothing when it is not: the database is not asked then.
async fn when<T: Default>(
    wanted: bool,
    load: impl std::future::Future<Output = Result<T>>,
) -> Result<T> {
    if wanted {
        load.await
    } else {
        Ok(T::default())
    }
}
