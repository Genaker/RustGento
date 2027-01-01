use crate::images::ROLES;
use crate::{args, plain, unique, Entity, Fields, Magento, Result, Row, Store};
use serde::Serialize;
use serde_json::Value;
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

/// The regular price and the one to pay.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize)]
pub struct Cost {
    pub regular: f64,
    #[serde(rename = "final")]
    pub last: f64,
}

/// The prices of a product: its own, and the cheapest and the dearest thing one can buy of it.
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
pub struct Price {
    pub regular: f64,
    #[serde(rename = "final")]
    pub last: f64,
    pub lowest: f64,
    pub highest: f64,
    pub min: Cost,
    pub max: Cost,
}

/// A variant of a configurable product and the values that choose it.
#[derive(Debug, Clone, Serialize)]
pub struct Variant {
    pub product: Product,
    /// `[{attribute_id, code, value, label}]`
    pub choice: Vec<Value>,
}

/// A product the way a shopper sees it. As JSON it is one object: these fields, and the values of
/// the attributes by their codes beside them.
#[derive(Debug, Clone, Default, Serialize)]
pub struct Product {
    pub id: i64,
    pub sku: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub name: Option<String>,
    pub in_stock: bool,
    pub rating: f64,
    pub review_count: i64,
    pub price: Price,
    pub tiers: Vec<Row>,
    /// The values of the other attributes that were asked for, as the database has them.
    #[serde(flatten)]
    pub attributes: HashMap<String, String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub gallery: Option<Vec<Row>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reviews: Option<Vec<Row>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub categories: Option<Vec<Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub variants: Option<Vec<Variant>>,
    /// The attributes a shopper chooses a variant by, with their values.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub options: Option<Vec<Value>>,
    /// The products of a grouped product.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub items: Option<Vec<Product>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub related: Option<Vec<Product>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub upsell: Option<Vec<Product>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub crosssell: Option<Vec<Product>>,
}

impl Product {
    /// The value of an attribute that is not empty.
    pub fn attribute(&self, code: &str) -> Option<&str> {
        self.attributes
            .get(code)
            .map(String::as_str)
            .filter(|value| !value.is_empty())
    }

    /// `related`, `upsell` or `crosssell`.
    pub fn linked(&self, part: &str) -> Option<&Vec<Product>> {
        match part {
            "related" => self.related.as_ref(),
            "upsell" => self.upsell.as_ref(),
            _ => self.crosssell.as_ref(),
        }
    }

    fn link(&mut self, part: &str, products: Vec<Product>) {
        match part {
            "related" => self.related = Some(products),
            "upsell" => self.upsell = Some(products),
            _ => self.crosssell = Some(products),
        }
    }

    /// The product as a JSON object, for a template or another program.
    pub fn json(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }
}

/// What is already known of products before they are read: the variants of a configurable product
/// come from the price index with their prices and their stock.
#[derive(Default)]
pub(crate) struct Known {
    prices: HashMap<i64, Row>,
    available: std::collections::HashSet<i64>,
    today: HashMap<i64, f64>,
}

impl Known {
    /// `offers`: rows of [`crate::Variants::offers`]; `today`: the prices that replace old rules.
    pub(crate) fn of_offers<'r>(
        offers: impl Iterator<Item = &'r Row>,
        today: &HashMap<i64, f64>,
    ) -> Self {
        let mut known = Known {
            today: today.clone(),
            ..Known::default()
        };
        for offer in offers {
            let id = offer.int("id");
            if offer.value("in_stock") == true {
                known.available.insert(id);
            }
            known.prices.insert(id, offer.clone());
        }
        known
    }
}

fn json(products: Vec<Product>) -> Vec<Value> {
    products.iter().map(Product::json).collect()
}

/// Products the way a shopper sees them, put together from the other features. The `read`
/// functions give [`Product`]s, the `load` ones the same as JSON objects.
pub struct Products<'a>(pub &'a Magento);

impl Products<'_> {
    pub async fn by_sku(
        &self,
        skus: &[String],
        store: &Store,
        parts: &Parts,
    ) -> Result<Vec<Value>> {
        Ok(json(self.read_by_sku(skus, store, parts).await?))
    }

    pub async fn read_by_sku(
        &self,
        skus: &[String],
        store: &Store,
        parts: &Parts,
    ) -> Result<Vec<Product>> {
        if skus.is_empty() {
            return Ok(Vec::new());
        }
        let sql = "SELECT entity_id FROM catalog_product_entity WHERE sku IN :skus ORDER BY entity_id DESC";
        let rows = self
            .0
            .db
            .select(sql, args! {skus: unique(skus.iter().cloned())})
            .await?;
        let ids: Vec<i64> = rows.iter().map(|row| row.int("entity_id")).collect();
        self.read(&ids, store, parts, Some(&IN_CATALOG)).await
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
        Ok(json(self.read(ids, store, parts, visibilities).await?))
    }

    /// The products of the catalog in the order of `ids`.
    pub async fn read_in_catalog(
        &self,
        ids: &[i64],
        store: &Store,
        parts: &Parts,
    ) -> Result<Vec<Product>> {
        self.read(ids, store, parts, Some(&IN_CATALOG)).await
    }

    /// The products in the order of `ids` that a shopper can see; `visibilities`: Magento's numbers of
    /// where a product is shown, all of them without it. All products together take the same number
    /// of queries as one.
    pub async fn read(
        &self,
        ids: &[i64],
        store: &Store,
        parts: &Parts,
        visibilities: Option<&[i64]>,
    ) -> Result<Vec<Product>> {
        self.read_known(ids, store, parts, visibilities, None).await
    }

    /// [`Products::read`] that does not ask the database for what is `known` already.
    pub(crate) async fn read_known(
        &self,
        ids: &[i64],
        store: &Store,
        parts: &Parts,
        visibilities: Option<&[i64]>,
        known: Option<Known>,
    ) -> Result<Vec<Product>> {
        let (known_prices, known_stock, today) = match known {
            Some(known) => (Some(known.prices), Some(known.available), Some(known.today)),
            None => (None, None, None),
        };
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
            Box::pin(or_known(known_prices, price.index(&ids, store))),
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
            Box::pin(or_known(known_stock, stock.available(&ids))),
            Box::pin(when(parts.rating, review.summary(&ids, store))),
            Box::pin(when(parts.tiers, price.tiers(&ids, store))),
            Box::pin(when(parts.gallery, images.galleries(&ids, store))),
            Box::pin(when(parts.reviews, review.of_products(&ids, store))),
            Box::pin(when(parts.categories, categories.of_products(&ids, store))),
        )?;
        let mut products: Vec<Product> = ids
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
        self.add_ranges(&mut products, store, parts, today).await?;
        if LINKS.iter().any(|(part, _)| parts.linked(part).is_some()) {
            self.add_linked(&mut products, parts, store).await?;
        }
        if parts.gallery {
            for one in &mut products {
                let mut gallery = galleries.remove(&one.id).unwrap_or_default();
                for picture in gallery
                    .iter_mut()
                    .filter(|picture| picture.value("label").is_null())
                {
                    picture.insert("label".into(), one.name.clone().into());
                }
                one.gallery = Some(gallery);
            }
        }
        if parts.reviews {
            for one in &mut products {
                one.reviews = Some(texts.remove(&one.id).unwrap_or_default());
            }
        }
        if parts.categories {
            let all = unique(own.values().flatten().copied());
            let loaded = categories.load(&all, store, 0, &[]).await?;
            for one in &mut products {
                let some = own[&one.id].iter().filter_map(|id| loaded.get(id));
                one.categories = Some(some.cloned().collect());
            }
        }
        Ok(products)
    }

    /// `price.min` and `price.max`: the cheapest and the dearest thing one can buy
    async fn add_ranges(
        &self,
        products: &mut [Product],
        store: &Store,
        parts: &Parts,
        today: Option<HashMap<i64, f64>>,
    ) -> Result<()> {
        let m = self.0;
        let of = |kind: &str| {
            products
                .iter()
                .filter(|one| one.kind == kind)
                .map(|one| one.id)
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
            .map(|one| one.id)
            .chain(offers.values().flatten().map(|offer| offer.int("id")))
            .chain(in_groups.iter().copied())
            .collect();
        // the prices of today that came with the products cover them when nothing is inside them
        let today = match today {
            Some(today) if configurable.is_empty() && grouped.is_empty() => today,
            _ => m.prices().without_old_rules(&all, store).await?,
        };
        for one in offers.values_mut().flatten() {
            if let Some(price) = today.get(&one.int("id")) {
                one.insert("final_price".into(), (*price).into());
            }
        }
        for (id, one) in costs.iter_mut() {
            if let Some(price) = today.get(id) {
                one.insert("final_price".into(), (*price).into());
            }
        }
        let pair = |row: &Row| Cost {
            regular: row.real("price"),
            last: row.real("final_price"),
        };
        for one in products.iter_mut() {
            if let Some(price) = today.get(&one.id) {
                one.price.last = *price;
            }
            let price = &one.price;
            let side = |value: f64| Cost {
                regular: value,
                last: value,
            };
            let own = Cost {
                regular: price.regular,
                last: price.last,
            };
            let (low, high) = match one.kind.as_str() {
                "configurable" => {
                    let some: Vec<&Row> = offers[&one.id]
                        .iter()
                        .filter(|offer| offer.value("in_stock") == true)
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
                        _ => (side(price.lowest), side(price.highest)),
                    }
                }
                "grouped" => {
                    let some: Vec<&Row> = groups[&one.id]
                        .iter()
                        .filter_map(|id| costs.get(id))
                        .collect();
                    if some.is_empty() {
                        (own, own)
                    } else {
                        let least = |name: &str| {
                            some.iter()
                                .map(|one| one.real(name))
                                .fold(f64::INFINITY, f64::min)
                        };
                        let low = Cost {
                            regular: least("price"),
                            last: least("final_price"),
                        };
                        (low, low)
                    }
                }
                "bundle" => (side(price.lowest), side(price.highest)),
                _ => (own, own),
            };
            one.price.min = low;
            one.price.max = high;
        }
        if let (Some(inside), false) = (&parts.variants, configurable.is_empty()) {
            m.variants()
                .add(products, &offers, store, inside, &today)
                .await?;
        }
        if let (Some(inside), false) = (&parts.items, grouped.is_empty()) {
            let items = Box::pin(self.read(&in_groups, store, inside, None)).await?;
            let items: HashMap<i64, Product> = items.into_iter().map(|one| (one.id, one)).collect();
            for one in products.iter_mut().filter(|one| one.kind == "grouped") {
                let some = groups[&one.id].iter().filter_map(|id| items.get(id));
                one.items = Some(some.cloned().collect());
            }
        }
        Ok(())
    }

    /// related, upsell and crosssell together, with everything that any of them needs
    async fn add_linked(
        &self,
        products: &mut [Product],
        parts: &Parts,
        store: &Store,
    ) -> Result<()> {
        let wanted: Vec<(&str, i64, &Parts)> = LINKS
            .iter()
            .filter_map(|(part, kind)| Some((*part, *kind, parts.linked(part)?)))
            .collect();
        let ids: Vec<i64> = products.iter().map(|one| one.id).collect();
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
        let linked: Vec<i64> = rows.iter().map(|row| row.int("id")).collect();
        let linked = Box::pin(self.read(&linked, store, &more, Some(&IN_CATALOG))).await?;
        let linked: HashMap<i64, Product> = linked
            .into_iter()
            .filter(|one| one.in_stock)
            .map(|one| (one.id, one))
            .collect();
        for one in products.iter_mut() {
            for (part, kind, _) in &wanted {
                let own = rows
                    .iter()
                    .filter(|row| row.int("product_id") == one.id && row.int("type") == *kind);
                let some = own.filter_map(|row| linked.get(&row.int("id")));
                one.link(part, some.cloned().collect());
            }
        }
        Ok(())
    }
}

fn product(
    row: &Row,
    mut values: HashMap<String, String>,
    price: &Row,
    in_stock: bool,
    tiers: Vec<Row>,
    review: Option<&(f64, i64)>,
) -> Product {
    let name = values.remove("name").map(|name| plain(&name));
    Product {
        id: row.int("entity_id"),
        sku: row.text("sku").to_string(),
        kind: row.text("type_id").to_string(),
        name,
        in_stock,
        rating: review.map_or(0.0, |(rating, _)| *rating),
        review_count: review.map_or(0, |(_, count)| *count),
        price: Price {
            regular: price.real("price"),
            last: price.real("final_price"),
            lowest: price.real("min_price"),
            highest: price.real("max_price"),
            ..Price::default()
        },
        tiers,
        attributes: values,
        ..Product::default()
    }
}

/// What is known already, or what `load` gives.
async fn or_known<T>(
    known: Option<T>,
    load: impl std::future::Future<Output = Result<T>>,
) -> Result<T> {
    match known {
        Some(known) => Ok(known),
        None => load.await,
    }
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
