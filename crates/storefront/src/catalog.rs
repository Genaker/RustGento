//! What a visitor sees of the catalog. `store` is the store view with the visitor's customer group.
use crate::content::{without_tags, Content};
use crate::listing_query::Filters;
use crate::view::money;
use magento::{
    json, plain, uid, unique, Error, Fields, Magento, Parts, Result, Search, Store, Value,
};
use regex::Regex;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock};
use std::time::Duration;

const SOLD_HERE: [&str; 4] = ["simple", "virtual", "configurable", "grouped"];
const VISIBLE: [i64; 3] = [2, 3, 4];
const SORTS: [&str; 2] = ["name", "price"];
/// The search engine goes no further.
const LAST_RESULT: i64 = 10_000;
const COLOR: i64 = 1;
const MINUTE: Duration = Duration::from_secs(60);

static PLAIN_ADDRESS: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^/?catalog/(product|category)/view/id/(\d{1,9})/?$").unwrap());

/// One page of products to look for.
#[derive(Debug, Default)]
pub struct Wanted {
    pub category: Option<i64>,
    pub text: Option<String>,
    pub filters: Filters,
    /// `price`, or `-price` from the largest
    pub sort: Option<String>,
    pub page: i64,
    pub size: i64,
    pub with_filters: bool,
}

/// Where an address leads.
#[derive(Debug, PartialEq)]
pub struct Route {
    /// product, category or cms-page
    pub kind: Option<String>,
    pub id: i64,
    pub url: String,
    /// 301 or 302 when the visitor must go to `url`, otherwise 0
    pub redirect: i64,
}

pub struct Catalog {
    magento: Arc<Magento>,
}

impl Catalog {
    pub fn new(magento: Arc<Magento>) -> Self {
        Catalog { magento }
    }

    fn content(&self) -> Content<'_> {
        Content(&self.magento)
    }

    // lists

    pub async fn category(&self, id: i64, store: &Store) -> Result<Option<Value>> {
        let categories = self.magento.categories();
        let Some(found) = categories
            .load(&[id], store, 1, &["description"])
            .await?
            .remove(&id)
        else {
            return Ok(None);
        };
        if found["is_active"] != true
            || !categories.is_in(&found, store)
            || id == store.root_category_id
        {
            return Ok(None);
        }
        let near = || {
            found["parents"]
                .as_array()
                .into_iter()
                .chain(found["children"].as_array())
                .flatten()
        };
        let ids: Vec<i64> = std::iter::once(id)
            .chain(near().map(|one| one.int("id")))
            .collect();
        let urls = self.urls("category", &ids, store).await?;
        let links = |name: &str| {
            found[name]
                .as_array()
                .into_iter()
                .flatten()
                .map(|one| link(one, &urls))
                .collect::<Vec<_>>()
        };
        let mut category = link(&found, &urls);
        category["description"] = self
            .content()
            .render(found.opt_text("description").unwrap_or(""), store, 3)
            .await?
            .into();
        category["meta_title"] = found["meta_title"].clone();
        category["meta_description"] = found["meta_description"].clone();
        category["breadcrumbs"] = links("parents").into();
        category["children"] = links("children").into();
        Ok(Some(category))
    }

    /// One page of a category or of what is found by a text; without both the newest products.
    /// A sort or a filter that the shop does not have is left out.
    pub async fn listing(&self, store: &Store, wanted: Wanted) -> Result<Value> {
        let magento = &*self.magento;
        let text = wanted.text.map(|text| {
            text.replace(['"', '\\'], " ")
                .chars()
                .take(128)
                .collect::<String>()
                .trim()
                .to_string()
        });
        let sorts = self
            .sorts(store, wanted.category.is_some(), text.is_some())
            .await?;
        let sort = wanted.sort.filter(|sort| {
            sorts
                .iter()
                .any(|one| one.text("value") == sort.trim_start_matches('-'))
        });
        let (page, size) = (wanted.page.max(1), wanted.size.max(1));
        let mut listing = json!({"items": [], "total": 0, "page": page, "size": size, "pages": 0, "sort": sort.clone().unwrap_or_default(), "sorts": sorts, "filters": []});
        if page * size > LAST_RESULT || text.as_deref() == Some("") {
            return Ok(listing);
        }
        let layers: HashSet<String> = magento
            .search()
            .layers(store)
            .await?
            .into_iter()
            .map(|layer| layer.code)
            .collect();
        let search = Search {
            categories: wanted.category.into_iter().collect(),
            text,
            options: wanted
                .filters
                .options
                .into_iter()
                .filter(|(code, _)| layers.contains(code))
                .collect(),
            price: wanted.filters.price.filter(|_| layers.contains("price")),
            sort,
            page,
            size,
            with_filters: wanted.with_filters,
            category_filter: false,
            ..Search::default()
        };
        let found = match magento.search().find(store, &search).await {
            Err(Error::SearchText) => return Ok(listing),
            found => found?,
        };
        let products = magento
            .products()
            .load_seen(&found.ids, store, &in_card(), Some(&found.visibilities))
            .await?;
        listing["items"] = self.cards(&products, store).await?.into();
        listing["total"] = found.total.into();
        listing["pages"] = ((found.total + size - 1) / size).into();
        listing["filters"] = found.filters.iter().map(filter).collect();
        Ok(listing)
    }

    async fn sorts(&self, store: &Store, in_category: bool, with_text: bool) -> Result<Vec<Value>> {
        let all = self.magento.search().sorts(store).await?;
        let shown = all.into_iter().filter(|one| {
            SORTS.contains(&one.text("value")) || (one.text("value") == "position" && in_category)
        });
        let relevance = with_text.then(|| json!({"value": "relevance", "label": "Relevance"}));
        Ok(relevance.into_iter().chain(shown).collect())
    }

    /// The categories of the menu, two levels, remembered for a minute.
    pub async fn menu(&self, store: &Store) -> Result<Arc<Value>> {
        let key = format!("storefront menu {}", store.store_id);
        self.magento
            .remember(&key, MINUTE, async {
                let root = store.root_category_id;
                let top = self
                    .magento
                    .categories()
                    .load(&[root], store, 2, &[])
                    .await?
                    .remove(&root)
                    .unwrap_or(Value::Null);
                let in_menu = |one: &&Value| one["in_menu"] == true;
                let shown: Vec<&Value> = top["children"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter(in_menu)
                    .collect();
                let children =
                    |one: &Value| one["children"].as_array().cloned().unwrap_or_default();
                let ids: Vec<i64> = shown
                    .iter()
                    .flat_map(|one| {
                        std::iter::once(one.int("id")).chain(
                            children(one)
                                .iter()
                                .map(|child| child.int("id"))
                                .collect::<Vec<_>>(),
                        )
                    })
                    .collect();
                let urls = self.urls("category", &ids, store).await?;
                let items = shown.iter().map(|one| {
                    let mut item = link(one, &urls);
                    item["children"] = children(one)
                        .iter()
                        .filter(in_menu)
                        .map(|child| link(child, &urls))
                        .collect();
                    item
                });
                Ok(items.collect::<Value>())
            })
            .await
    }

    // products

    pub async fn product(&self, id: i64, store: &Store) -> Result<Option<Value>> {
        let products = self
            .magento
            .products()
            .load_seen(&[id], store, &on_page(), Some(&VISIBLE))
            .await?;
        match products.first() {
            Some(one) => Ok(Some(self.page_of(one, store).await?)),
            None => Ok(None),
        }
    }

    pub async fn cards(&self, products: &[Value], store: &Store) -> Result<Vec<Value>> {
        let ids: Vec<i64> = products.iter().map(|one| one.int("id")).collect();
        let urls = self.urls("product", &ids, store).await?;
        let currency = self.magento.stores().currency(store).await?;
        let mut cards = Vec::with_capacity(products.len());
        for one in products {
            cards.push(self.card(one, &urls, &currency, store).await?);
        }
        Ok(cards)
    }

    async fn page_of(&self, one: &Value, store: &Store) -> Result<Value> {
        let (magento, content) = (&*self.magento, self.content());
        let currency = magento.stores().currency(store).await?;
        let symbol = magento.stores().symbol(&currency, store).await?;
        let list = |name: &str| one[name].as_array().cloned().unwrap_or_default();
        let categories: Vec<Value> = {
            // the last one is where the product is at home: the breadcrumbs lead there
            let mut active: Vec<Value> = list("categories")
                .into_iter()
                .filter(|category| category["is_active"] == true)
                .collect();
            active.sort_by_key(|category| category.int("level"));
            let urls = self
                .urls(
                    "category",
                    &active
                        .iter()
                        .map(|category| category.int("id"))
                        .collect::<Vec<_>>(),
                    store,
                )
                .await?;
            active
                .iter()
                .map(|category| link(category, &urls))
                .collect()
        };
        let mut product = self
            .card(
                one,
                &self.urls("product", &[one.int("id")], store).await?,
                &currency,
                store,
            )
            .await?;
        let (description, short_description) = (
            one.opt_text("description").unwrap_or(""),
            one.opt_text("short_description").unwrap_or(""),
        );
        product["description"] = content.render(description, store, 3).await?.into();
        product["short_description"] = content.render(short_description, store, 3).await?.into();
        product["meta_title"] = one["meta_title"].clone();
        product["meta_description"] = one["meta_description"].clone();
        let about = [
            one.opt_text("meta_description").unwrap_or(""),
            &without_tags(product.text("short_description")),
            &without_tags(product.text("description")),
        ]
        .into_iter()
        .find(|text| !text.is_empty())
        .unwrap_or("")
        .chars()
        .take(155)
        .collect::<String>();
        product["about"] = about.into();
        product["can_be_bought"] =
            (SOLD_HERE.contains(&one.text("type")) && one["in_stock"] == true).into();
        let base = magento.images().base_url(store).await?;
        let pictures = list("gallery")
            .into_iter()
            .filter(|picture| picture.text("type") == "image" && picture["disabled"] != true);
        product["gallery"] = pictures.filter_map(|picture| Some(json!({"url": file(picture.opt_text("file"), &base)?, "label": picture.opt_text("label").unwrap_or(one.text("name"))}))).collect();
        product["options"] = list("options").iter().map(option).collect();
        product["variants"] = list("variants").iter().map(|variant| {
            let (offer, price) = (&variant["product"], &variant["product"]["price"]["min"]);
            let was = (price.real("regular") > price.real("final")).then(|| money(price.real("regular"), &symbol));
            json!({"sku": offer["sku"], "options": variant["choice"].as_array().into_iter().flatten().map(choice_uid).collect::<Vec<_>>(),
                   "in_stock": offer["in_stock"], "image": file(offer.opt_text("image"), &base), "price": money(price.real("final"), &symbol), "was": was})
        }).collect();
        for part in ["items", "related", "upsell"] {
            product[part] = self.cards(&list(part), store).await?.into();
        }
        product["tiers"] = list("tiers")
            .iter()
            .map(|tier| json!({"quantity": tier["quantity"], "price": tier["price"]}))
            .collect();
        product["reviews"] = list("reviews").into();
        product["home"] = categories.last().cloned().into_iter().collect();
        product["categories"] = categories.into();
        Ok(product)
    }

    async fn card(
        &self,
        one: &Value,
        urls: &HashMap<i64, String>,
        currency: &str,
        store: &Store,
    ) -> Result<Value> {
        let id = one.int("id");
        let (low, high) = (&one["price"]["min"], &one["price"]["max"]);
        Ok(json!({
            "id": id, "sku": one["sku"], "type": one["type"], "name": one.opt_text("name").unwrap_or(one.text("sku")),
            "url": urls.get(&id).cloned().unwrap_or(format!("/catalog/product/view/id/{id}")),
            "image": self.picture(one.opt_text("small_image"), store).await?, "in_stock": one["in_stock"],
            "price": {"regular": low["regular"], "final": low["final"], "highest": high["final"], "currency": currency},
            "rating": one["rating"], "review_count": one["review_count"],
        }))
    }

    /// The small one that Magento made. It makes a missing one when it is asked for.
    async fn picture(&self, name: Option<&str>, store: &Store) -> Result<Option<String>> {
        match self.magento.images().cached(name, store).await {
            Err(Error::NotAnswered(_)) => {
                Ok(file(name, &self.magento.images().base_url(store).await?))
            }
            found => found.map(Some),
        }
    }

    // pages and addresses

    pub async fn page(&self, store: &Store, identifier: &str) -> Result<Option<Value>> {
        self.page_view(self.magento.cms().page(identifier, store).await?, store)
            .await
    }

    pub async fn page_by_id(&self, store: &Store, id: i64) -> Result<Option<Value>> {
        self.page_view(self.magento.cms().page_by_id(id, store).await?, store)
            .await
    }

    async fn page_view(&self, found: Option<magento::Row>, store: &Store) -> Result<Option<Value>> {
        let Some(found) = found else { return Ok(None) };
        let content = self
            .content()
            .render(found.opt_text("content").unwrap_or(""), store, 3)
            .await?;
        Ok(Some(json!({
            "identifier": found.value("identifier"), "title": found.opt_text("title").unwrap_or(""), "heading": found.value("content_heading"),
            "content": content, "meta_title": found.value("meta_title"), "meta_description": found.value("meta_description"),
        })))
    }

    /// The page that the admin chose as the home page.
    pub async fn home(&self, store: &Store) -> Result<Option<Value>> {
        let chosen = self
            .magento
            .stores()
            .config_or("web/default/cms_home_page", store, "home")
            .await?;
        self.page(store, chosen.split('|').next().unwrap_or("home"))
            .await
    }

    /// A CMS block as HTML, remembered for a minute.
    pub async fn block(&self, identifier: &str, store: &Store) -> Result<Arc<String>> {
        let key = format!("storefront block {identifier} {}", store.store_id);
        self.magento
            .remember(&key, MINUTE, async {
                match self
                    .magento
                    .cms()
                    .blocks(&[identifier.to_string()], store)
                    .await?
                    .remove(identifier)
                {
                    Some(block) => {
                        self.content()
                            .render(block.opt_text("content").unwrap_or(""), store, 3)
                            .await
                    }
                    None => Ok(String::new()),
                }
            })
            .await
    }

    pub async fn route(&self, url: &str, store: &Store) -> Result<Option<Route>> {
        if let Some(plain) = PLAIN_ADDRESS.captures(url) {
            let id = plain[2].parse().unwrap_or(0);
            return Ok(Some(Route {
                kind: Some(plain[1].to_string()),
                id,
                url: format!("/{}", url.trim_matches('/')),
                redirect: 0,
            }));
        }
        let found = self.magento.urls().find(url, store).await?;
        Ok(found.map(|found| Route {
            kind: found.kind,
            id: found.id,
            url: address(&found.path),
            redirect: found.code,
        }))
    }

    /// For the sitemap, remembered for ten minutes.
    pub async fn addresses(&self, store: &Store) -> Result<Arc<Vec<String>>> {
        let key = format!("storefront sitemap {}", store.store_id);
        self.magento
            .remember(&key, 10 * MINUTE, async {
                let root = store.root_category_id;
                let top = self
                    .magento
                    .categories()
                    .load(&[root], store, 10, &[])
                    .await?
                    .remove(&root)
                    .unwrap_or(Value::Null);
                let mut ids = Vec::new();
                active_under(&top, &mut ids);
                let categories = self.magento.urls().of("category", &ids, store).await?;
                let products = self
                    .magento
                    .urls()
                    .of_products_in_catalog(store, 45_000)
                    .await?;
                let paths = unique(ids)
                    .into_iter()
                    .filter_map(|id| categories.get(&id).cloned())
                    .chain(products);
                Ok(std::iter::once("/".to_string())
                    .chain(paths.map(|path| address(&path)))
                    .collect())
            })
            .await
    }

    async fn urls(&self, kind: &str, ids: &[i64], store: &Store) -> Result<HashMap<i64, String>> {
        let found = self.magento.urls().of(kind, ids, store).await?;
        Ok(found
            .into_iter()
            .map(|(id, path)| (id, address(&path)))
            .collect())
    }
}

fn in_card() -> Parts {
    Parts {
        rating: true,
        ..Parts::with_attributes(&["small_image"])
    }
}

fn on_page() -> Parts {
    let card = || Some(Box::new(in_card()));
    Parts {
        rating: true,
        tiers: true,
        gallery: true,
        reviews: true,
        categories: true,
        items: card(),
        related: card(),
        upsell: card(),
        variants: Some(Box::new(Parts::with_attributes(&["image"]))),
        ..Parts::with_attributes(&[
            "small_image",
            "description",
            "short_description",
            "meta_title",
            "meta_description",
        ])
    }
}

/// "//host" would be another site.
fn address(path: &str) -> String {
    if path.starts_with("http://") || path.starts_with("https://") {
        path.to_string()
    } else {
        format!("/{}", path.trim_start_matches(['/', '\\']))
    }
}

fn link(one: &Value, urls: &HashMap<i64, String>) -> Value {
    let id = one.int("id");
    json!({"id": id, "name": one.opt_text("name").unwrap_or(""), "url": urls.get(&id).cloned().unwrap_or(format!("/catalog/category/view/id/{id}"))})
}

fn file(name: Option<&str>, base: &str) -> Option<String> {
    name.filter(|name| !name.is_empty() && *name != "no_selection")
        .map(|name| format!("{base}catalog/product{name}"))
}

/// A price step of the search engine is "10_20", in an address it is "10-20".
fn filter(one: &Value) -> Value {
    let options = one["options"].as_array().into_iter().flatten().map(|option| {
        let value = option["value"].as_str().map_or_else(|| option["value"].to_string(), str::to_string).replace('_', "-");
        json!({"value": value, "label": option.opt_text("label").map(plain).unwrap_or_default(), "count": option["count"]})
    });
    json!({"code": one["code"], "label": one["label"], "options": options.collect::<Vec<_>>()})
}

fn option(option: &Value) -> Value {
    let attribute = option.int("attribute_id");
    let values = option["values"].as_array().into_iter().flatten().map(|value| {
        let color = (value.opt_int("swatch_type") == Some(COLOR)).then(|| value["swatch"].clone());
        json!({"uid": uid(format!("configurable/{attribute}/{}", value.int("id"))), "label": value.opt_text("label").unwrap_or(""), "color": color})
    });
    json!({"code": option["code"], "label": option["label"], "values": values.collect::<Vec<_>>()})
}

fn choice_uid(choice: &Value) -> String {
    uid(format!(
        "configurable/{}/{}",
        choice.int("attribute_id"),
        choice.int("value")
    ))
}

fn active_under(category: &Value, ids: &mut Vec<i64>) {
    for child in category["children"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|child| child["is_active"] == true)
    {
        ids.push(child.int("id"));
        active_under(child, ids);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_address_stays_in_this_shop() {
        assert_eq!(address("gear/bags.html"), "/gear/bags.html");
        assert_eq!(address("//evil.test/x"), "/evil.test/x");
        assert_eq!(address("https://other.test/x"), "https://other.test/x");
    }

    #[test]
    fn a_filter_for_an_address() {
        let found = filter(
            &json!({"code": "price", "label": "Price", "options": [{"value": "10_20", "label": "10-20", "count": 3}, {"value": 49, "label": "Red &amp; blue", "count": 1}]}),
        );
        assert_eq!(found["options"][0]["value"], "10-20");
        assert_eq!(
            found["options"][1],
            json!({"value": "49", "label": "Red & blue", "count": 1})
        );
    }

    #[test]
    fn a_picture_that_is_not_chosen_is_none() {
        assert_eq!(
            file(Some("/a/b.jpg"), "http://shop/media/").as_deref(),
            Some("http://shop/media/catalog/product/a/b.jpg")
        );
        assert_eq!(file(Some("no_selection"), "http://shop/media/"), None);
        assert_eq!(file(None, "http://shop/media/"), None);
    }
}
