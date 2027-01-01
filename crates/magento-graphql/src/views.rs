//! Data of the library => the fields of Magento's GraphQL. What costs
//! something, or may be left to Magento, is made only when it is asked for.
use crate::{Failure, Selected};
use futures::future::BoxFuture;
use magento::{json, money, uid, Cost, Fields, Magento, Map, Product, Row, Store, Value};
use std::collections::HashMap;

type Answer<T = Value> = Result<T, Failure>;

/// The field of a product => the part of `Products::load`.
pub const LINKS: [(&str, &str); 3] = [
    ("related_products", "related"),
    ("upsell_products", "upsell"),
    ("crosssell_products", "crosssell"),
];
const TYPES: [(&str, &str); 6] = [
    ("simple", "SimpleProduct"),
    ("virtual", "VirtualProduct"),
    ("bundle", "BundleProduct"),
    ("downloadable", "DownloadableProduct"),
    ("configurable", "ConfigurableProduct"),
    ("grouped", "GroupedProduct"),
];

pub struct Views<'a> {
    magento: &'a Magento,
    pub store: Store,
    pub currency: String,
    product_suffix: String,
    category_suffix: String,
}

impl<'a> Views<'a> {
    pub async fn new(magento: &'a Magento, store: Store) -> Answer<Views<'a>> {
        let stores = magento.stores();
        Ok(Views {
            currency: stores.currency(&store).await?,
            product_suffix: stores
                .config_or("catalog/seo/product_url_suffix", &store, ".html")
                .await?,
            category_suffix: stores
                .config_or("catalog/seo/category_url_suffix", &store, ".html")
                .await?,
            magento,
            store,
        })
    }

    fn money(&self, value: f64) -> Value {
        json!({"value": value, "currency": self.currency})
    }

    fn discount(&self, regular: f64, last: f64, percent: Option<f64>) -> Value {
        let off = if regular > last {
            money(regular - last)
        } else {
            0.0
        };
        let percent = percent
            .filter(|percent| *percent != 0.0)
            .unwrap_or(if off > 0.0 {
                money(off / regular * 100.0)
            } else {
                0.0
            });
        json!({"amount_off": off, "percent_off": percent})
    }

    fn price(&self, price: Cost) -> Value {
        let (regular, last) = (price.regular, price.last);
        owned([
            ("regular_price", self.money(regular)),
            ("final_price", self.money(last)),
            ("discount", self.discount(regular, last, None)),
        ])
    }

    async fn image(
        &self,
        file: Option<&str>,
        label: &Value,
        asked: &Selected,
    ) -> Answer<Map<String, Value>> {
        let mut view = Map::new();
        view.insert("__typename".into(), "ProductImage".into());
        view.insert("label".into(), label.clone());
        if asked.has("url") {
            view.insert(
                "url".into(),
                self.magento
                    .images()
                    .cached(file, &self.store)
                    .await?
                    .into(),
            );
        }
        Ok(view)
    }

    pub async fn products(&self, products: &[Product], asked: &Selected) -> Answer {
        let mut views = Vec::with_capacity(products.len());
        for one in products {
            views.push(self.product(one, asked).await?);
        }
        Ok(Value::Array(views))
    }

    /// Only what is asked for is made: a variant is often asked for its sku alone.
    pub fn product<'b>(&'b self, one: &'b Product, asked: &'b Selected) -> BoxFuture<'b, Answer> {
        Box::pin(async move {
            let Some((_, name)) = TYPES.iter().find(|(known, _)| *known == one.kind) else {
                return Err(Failure::left(format!("a product of the type {}", one.kind)));
            };
            let mut view = no_route(name);
            let mut put = |field: &str, value: Value| {
                if asked.has(field) {
                    view.insert(field.into(), value);
                }
            };
            put("uid", uid(one.id).into());
            put("id", one.id.into());
            put("sku", one.sku.as_str().into());
            put("name", one.name.clone().into());
            put("review_count", one.review_count.into());
            put("rating_summary", one.rating.into());
            put("staged", false.into());
            put("url_suffix", self.product_suffix.as_str().into());
            let status = if one.in_stock {
                "IN_STOCK"
            } else {
                "OUT_OF_STOCK"
            };
            put("stock_status", status.into());
            for code in [
                "url_key",
                "page_layout",
                "meta_title",
                "meta_description",
                "meta_keyword",
            ] {
                put(code, one.attributes.get(code).cloned().into());
            }
            if asked.has("small_image") {
                let label = one.attributes.get("small_image_label").map(String::as_str);
                let label = label.or(one.name.as_deref());
                view.insert(
                    "small_image".into(),
                    self.image(
                        one.attribute("small_image"),
                        &label.into(),
                        asked.get("small_image"),
                    )
                    .await?
                    .into(),
                );
            }
            let price = &one.price;
            if asked.has("price_range") {
                view.insert(
                    "price_range".into(),
                    owned([
                        ("minimum_price", self.price(price.min)),
                        ("maximum_price", self.price(price.max)),
                    ]),
                );
            }
            if asked.has("price_tiers") {
                let tiers = one.tiers.iter().map(|tier| {
                    let discount =
                        self.discount(price.regular, tier.real("price"), tier.opt_real("percent"));
                    owned([
                        ("quantity", tier.value("quantity").clone()),
                        ("final_price", self.money(tier.real("price"))),
                        ("discount", discount),
                    ])
                });
                view.insert("price_tiers".into(), tiers.collect());
            }
            for code in ["short_description", "description"] {
                if asked.has(code) {
                    view.insert(code.into(), text(one, code)?);
                }
            }
            if let (true, Some(gallery)) = (asked.has("media_gallery"), &one.gallery) {
                let mut pictures = Vec::with_capacity(gallery.len());
                for picture in gallery {
                    pictures.push(
                        self.picture(picture, one, asked.get("media_gallery"))
                            .await?,
                    );
                }
                view.insert("media_gallery".into(), pictures.into());
            }
            if let (true, Some(reviews)) = (asked.has("reviews"), &one.reviews) {
                let page = &asked.get("reviews").args;
                view.insert(
                    "reviews".into(),
                    reviews_page(reviews, page.int("pageSize"), page.int("currentPage"))?,
                );
            }
            if let (true, Some(categories)) = (asked.has("categories"), &one.categories) {
                view.insert(
                    "categories".into(),
                    self.categories(categories, asked.get("categories")).await?,
                );
            }
            if let (true, Some(variants)) = (asked.has("variants"), &one.variants) {
                let wanted = asked.get("variants").get("product");
                let mut found = Vec::with_capacity(variants.len());
                for variant in variants {
                    let attributes = variant.choice.iter().map(|choice| {
                        let uid = uid(format!(
                            "configurable/{}/{}",
                            choice.int("attribute_id"),
                            choice.int("value")
                        ));
                        json!({"uid": uid, "code": choice["code"], "value_index": choice["value"], "label": choice["label"]})
                    });
                    let attributes = Value::Array(attributes.collect());
                    found.push(owned([
                        ("attributes", attributes),
                        ("product", self.product(&variant.product, wanted).await?),
                    ]));
                }
                view.insert("variants".into(), found.into());
            }
            if let (true, Some(options)) = (asked.has("configurable_options"), &one.options) {
                view.insert(
                    "configurable_options".into(),
                    options
                        .iter()
                        .map(|option| configurable_option(one.id, option))
                        .collect::<Answer<Vec<_>>>()?
                        .into(),
                );
            }
            if let (true, Some(items)) = (asked.has("items"), &one.items) {
                let wanted = asked.get("items").get("product");
                let mut found = Vec::with_capacity(items.len());
                for item in items {
                    found.push(owned([("product", self.product(item, wanted).await?)]));
                }
                view.insert("items".into(), found.into());
            }
            for (field, part) in LINKS {
                if let (true, Some(linked)) = (asked.has(field), one.linked(part)) {
                    view.insert(field.into(), self.products(linked, asked.get(field)).await?);
                }
            }
            Ok(Value::Object(view))
        })
    }

    async fn picture(&self, picture: &Row, one: &Product, asked: &Selected) -> Answer {
        if picture.text("type") != "image" {
            return Err(Failure::left("product video"));
        }
        let file = picture.opt_text("file");
        let mut view = self.image(file, picture.value("label"), asked).await?;
        view.insert("position".into(), picture.value("position").clone());
        view.insert("disabled".into(), picture.value("disabled").clone());
        let roles = magento::ROLES
            .iter()
            .filter(|role| file.is_some() && one.attribute(role) == file);
        view.insert(
            "types".into(),
            roles.map(|role| Value::from(*role)).collect(),
        );
        Ok(Value::Object(view))
    }

    /// Categories with their children; how many products are in them is one query for all.
    pub async fn categories(&self, categories: &[Value], asked: &Selected) -> Answer {
        let mut counts = HashMap::new();
        if wants_counts(asked) {
            let mut ids = Vec::new();
            ids_of(categories, &mut ids);
            counts = self
                .magento
                .categories()
                .product_counts(&ids, &self.store)
                .await?;
        }
        categories
            .iter()
            .map(|one| self.category(one, asked, &counts))
            .collect()
    }

    fn category(&self, one: &Value, asked: &Selected, counts: &HashMap<i64, i64>) -> Answer {
        let mut view = no_route("CategoryTree");
        let id = one.int("id");
        view.insert("uid".into(), uid(id).into());
        view.insert("url_suffix".into(), self.category_suffix.clone().into());
        for code in [
            "id",
            "name",
            "level",
            "position",
            "is_anchor",
            "display_mode",
            "page_layout",
            "meta_title",
            "meta_description",
            "url_path",
            "url_key",
        ] {
            view.insert(code.into(), one[code].clone());
        }
        let path: Vec<String> = one["path"]
            .as_array()
            .into_iter()
            .flatten()
            .map(Value::to_string)
            .collect();
        view.insert("path".into(), path.join("/").into());
        view.insert(
            "include_in_menu".into(),
            i64::from(one["in_menu"] == true).into(),
        );
        if asked.has("image") && one.opt_text("image").is_some_and(|image| !image.is_empty()) {
            return Err(Failure::left("category picture"));
        }
        let parents = one["parents"]
            .as_array()
            .filter(|parents| !parents.is_empty());
        let breadcrumbs = parents.map(|parents| parents.iter().map(|parent| {
            json!({"category_id": parent["id"], "category_uid": uid(parent.int("id")), "category_level": parent["level"], "category_name": parent["name"],
                   "category_url_path": parent["url_path"], "category_url_key": parent["url_key"]})
        }));
        view.insert(
            "breadcrumbs".into(),
            breadcrumbs.map_or(Value::Null, Iterator::collect),
        );
        if asked.has("children") || asked.has("children_count") {
            let Some(children) = one["children"].as_array() else {
                return Err(Failure::left("children of the categories of a product"));
            };
            view.insert("children_count".into(), children.len().to_string().into());
            let inside = children
                .iter()
                .map(|child| self.category(child, asked.get("children"), counts));
            view.insert("children".into(), inside.collect::<Answer>()?);
        }
        let count = counts.get(&id).copied().unwrap_or(0);
        view.insert("product_count".into(), count.into());
        view.insert("products".into(), json!({"total_count": count}));
        Ok(Value::Object(view))
    }

    /// The filters of a list; the category ones can be only the children of the asked categories.
    pub fn filters(&self, filters: &[Value], categories: &[i64], only_children: bool) -> Value {
        let mut view = Vec::new();
        for one in filters {
            let mut options: Vec<Value> = one["options"].as_array().cloned().unwrap_or_default();
            if one.text("code") == "category_uid" {
                if only_children && !categories.is_empty() {
                    options.retain(|option| {
                        categories.contains(&option.int("parent")) && option["is_active"] == true
                    });
                }
                for option in &mut options {
                    option["value"] = uid(option.int("value")).into();
                }
            }
            if !options.is_empty() {
                view.push(json!({"attribute_code": one["code"], "label": one["label"], "position": one["position"], "count": options.len(), "options": options}));
            }
        }
        Value::Array(view)
    }

    pub fn cms_page(&self, page: &Row) -> Value {
        let mut view = no_route("CmsPage");
        view.insert("url_key".into(), page.value("identifier").clone());
        for code in [
            "identifier",
            "title",
            "content_heading",
            "page_layout",
            "meta_title",
            "meta_description",
            "meta_keywords",
        ] {
            view.insert(code.into(), page.value(code).clone());
        }
        Value::Object(view)
    }

    pub async fn store_config(&self, store: &Store) -> Answer {
        let stores = self.magento.stores();
        Ok(json!({
            "id": store.store_id, "code": store.code, "store_code": store.code, "store_name": store.name, "store_sort_order": store.sort_order,
            "is_default_store": store.is_default, "store_group_code": store.group_code, "store_group_name": store.group_name,
            "is_default_store_group": store.is_default_of_group, "website_id": store.website_id, "website_code": store.website_code,
            "website_name": store.website_name, "root_category_uid": uid(store.root_category_id),
            "locale": stores.config_or("general/locale/code", store, "en_US").await?,
            "base_currency_code": stores.config_or("currency/options/base", store, "USD").await?,
            "default_display_currency_code": stores.config_or("currency/options/default", store, "USD").await?,
            "welcome": stores.config_or("design/header/welcome", store, "Default welcome msg!").await?,
        }))
    }
}

/// An object of values that are already made. `json!` would copy each of them once more, which is
/// a whole product for a variant.
fn owned<const N: usize>(fields: [(&str, Value); N]) -> Value {
    let fields = fields
        .into_iter()
        .map(|(name, value)| (name.to_string(), value));
    Value::Object(fields.collect())
}

pub fn page_info(page: i64, size: i64, total: i64) -> Value {
    json!({"current_page": page, "page_size": size, "total_pages": (total + size - 1) / size})
}

/// What every type with an address has; a route fills it in.
fn no_route(type_name: &str) -> Map<String, Value> {
    let mut view = Map::new();
    view.insert("__typename".into(), type_name.into());
    view.insert("relative_url".into(), Value::Null);
    view.insert("redirect_code".into(), 0.into());
    view.insert("type".into(), Value::Null);
    view
}

fn text(one: &Product, code: &str) -> Answer {
    let value = one.attribute(code).unwrap_or("");
    if value.contains("{{") {
        return Err(Failure::left(format!(
            "directives in the {code} of {}",
            one.sku
        )));
    }
    Ok(json!({"html": value}))
}

fn configurable_option(product: i64, option: &Value) -> Answer {
    let attribute = option.int("attribute_id");
    let values = option["values"].as_array().into_iter().flatten().map(|value| {
        Ok(json!({"uid": uid(format!("configurable/{attribute}/{}", value.int("id"))), "label": value["label"], "value_index": value["id"],
                  "use_default_value": true, "swatch_data": swatch(value)?}))
    });
    Ok(json!({
        "uid": uid(format!("configurable/{product}/{attribute}")), "attribute_uid": uid(attribute), "attribute_id": attribute,
        "attribute_code": option["code"], "position": option["position"], "label": option["label"], "values": values.collect::<Answer<Vec<_>>>()?,
    }))
}

fn swatch(value: &Value) -> Answer {
    let type_name = match value.opt_int("swatch_type") {
        None => return Ok(Value::Null),
        Some(0) => "TextSwatchData",
        Some(1) => "ColorSwatchData",
        Some(_) => return Err(Failure::left("picture swatch")),
    };
    Ok(json!({"__typename": type_name, "value": value["swatch"]}))
}

fn reviews_page(reviews: &[Row], size: i64, page: i64) -> Answer {
    if size < 1 || page < 1 {
        return Err(Failure::left("page of reviews"));
    }
    let shown = reviews.iter().skip(((page - 1) * size) as usize).take(size as usize).map(|one| {
        json!({"nickname": one.value("nickname"), "summary": one.value("title"), "text": one.value("text"), "created_at": one.value("created_at"), "average_rating": one.value("rating")})
    });
    Ok(
        json!({"page_info": page_info(page, size, reviews.len() as i64), "items": shown.collect::<Vec<_>>()}),
    )
}

fn wants_counts(asked: &Selected) -> bool {
    asked.has("product_count")
        || asked.has("products")
        || (asked.has("children") && wants_counts(asked.get("children")))
}

fn ids_of(categories: &[Value], ids: &mut Vec<i64>) {
    for one in categories {
        ids.push(one.int("id"));
        ids_of(one["children"].as_array().map_or(&[], Vec::as_slice), ids);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_page_of_reviews() {
        let review = |n: i64| json!({"nickname": n, "title": "t", "text": "x", "created_at": "2026", "rating": 80});
        let reviews: Vec<Row> = (1..=5)
            .map(|n| review(n).as_object().unwrap().clone())
            .collect();
        let page = reviews_page(&reviews, 2, 3).unwrap();
        assert_eq!(
            page["page_info"],
            json!({"current_page": 3, "page_size": 2, "total_pages": 3})
        );
        assert_eq!(page["items"].as_array().unwrap().len(), 1);
        assert_eq!(page["items"][0]["nickname"], 5);
        assert!(reviews_page(&reviews, 0, 1).is_err());
    }

    #[test]
    fn a_swatch_is_a_text_or_a_color_and_a_picture_is_left() {
        assert_eq!(swatch(&json!({"swatch_type": null})).unwrap(), Value::Null);
        assert_eq!(
            swatch(&json!({"swatch_type": 1, "swatch": "#000"})).unwrap(),
            json!({"__typename": "ColorSwatchData", "value": "#000"})
        );
        assert!(matches!(
            swatch(&json!({"swatch_type": 2})),
            Err(Failure::Left(_))
        ));
    }

    #[test]
    fn a_text_with_directives_is_left() {
        let with = |description: &str| Product {
            sku: "a".to_string(),
            attributes: [("description".to_string(), description.to_string())].into(),
            ..Product::default()
        };
        assert_eq!(
            text(&with("<p>Bag</p>"), "description").unwrap(),
            json!({"html": "<p>Bag</p>"})
        );
        assert_eq!(
            text(&Product::default(), "description").unwrap(),
            json!({"html": ""})
        );
        assert!(text(&with("{{widget}}"), "description").is_err());
    }
}
