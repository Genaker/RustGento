//! The fields of `Query`.
use crate::query::{answer, plan};
use crate::schema::Schema;
use crate::views::{page_info, Views, LINKS};
use crate::{Failure, Node, Selected};
use magento::{id_of_uid, json, unique, Fields, Magento, Map, Parts, Row, Search, Value};
use std::sync::Arc;

type Answer<T = Value> = Result<T, Failure>;

const ATTRIBUTES: [&str; 7] = [
    "url_key",
    "page_layout",
    "short_description",
    "description",
    "meta_title",
    "meta_description",
    "meta_keyword",
];
const MAX_PAGE_SIZE: i64 = 300;

/// Who asks: the headers of Magento's GraphQL.
#[derive(Debug, Default, Clone, Copy)]
pub struct Visitor<'a> {
    /// `Store`: the code of a store view
    pub store: Option<&'a str>,
    /// `Authorization`: `Bearer` and the token of a customer
    pub authorization: Option<&'a str>,
    /// `Content-Currency`
    pub currency: Option<&'a str>,
}

/// How many different queries are kept read.
const PLANS: u64 = 2000;

/// Answers a request with the data, or with the reason why there is none.
pub struct GraphQL {
    magento: Arc<Magento>,
    schema: Schema,
    /// What a request asks for, by its text: a shop sends the same few queries again and again.
    plans: moka::sync::Cache<String, Arc<Vec<Node>>>,
}

impl GraphQL {
    pub fn new(magento: Arc<Magento>) -> Self {
        GraphQL {
            magento,
            schema: Schema::magento(),
            plans: moka::sync::Cache::new(PLANS),
        }
    }

    /// The fields the request asks for. A query read once is not read again; one that is not valid
    /// is not kept.
    fn plan(&self, request: &Value, query: &str) -> Answer<Arc<Vec<Node>>> {
        let operation = request["operationName"].as_str();
        let key = format!(
            "{query}\u{0}{}\u{0}{}",
            operation.unwrap_or(""),
            request["variables"]
        );
        if let Some(nodes) = self.plans.get(&key) {
            return Ok(nodes);
        }
        let variables = request["variables"]
            .as_object()
            .cloned()
            .unwrap_or_default();
        let nodes = Arc::new(plan(&self.schema, query, operation, &variables)?);
        self.plans.insert(key, nodes.clone());
        Ok(nodes)
    }

    /// `request`: `{"query": ..., "variables": ..., "operationName": ...}`
    pub async fn answer(&self, request: &Value, visitor: Visitor<'_>) -> Answer {
        let Some(query) = request["query"]
            .as_str()
            .filter(|query| !query.trim().is_empty())
        else {
            return Err(Failure::Invalid("Query is missing".into()));
        };
        let nodes = self.plan(request, query)?;
        let magento = &*self.magento;
        let Some(store) = magento
            .stores()
            .get(visitor.store.filter(|code| !code.is_empty()))
            .await?
        else {
            return Err(Failure::left("unknown store"));
        };
        let store = magento
            .customers()
            .store_for(&store, visitor.authorization)
            .await?;
        let views = Views::new(magento, store).await?;
        if visitor
            .currency
            .is_some_and(|currency| !currency.is_empty() && currency != views.currency)
        {
            return Err(Failure::left("converted prices"));
        }
        let mut data = Map::new();
        for node in nodes.iter() {
            let value = match &node.ty {
                None => "Query".into(),
                Some(ty) => {
                    let found = self
                        .field(
                            &node.name,
                            &node.args,
                            &Selected::of(&node.children)?,
                            &views,
                        )
                        .await?;
                    answer(&self.schema, &found, ty, node)?
                }
            };
            data.insert(node.key.clone(), value);
        }
        Ok(Value::Object(data))
    }

    async fn field(&self, name: &str, args: &Row, asked: &Selected, views: &Views<'_>) -> Answer {
        match name {
            "products" => self.products(args, asked, views).await,
            "categoryList" => {
                views
                    .categories(&self.category_list(args, asked, views).await?, asked)
                    .await
            }
            "categories" => self.categories(args, asked, views).await,
            "route" => self.route(args, asked, views).await,
            "cmsPage" => self.cms_page(args, views).await,
            "cmsBlocks" => self.cms_blocks(args, views).await,
            "storeConfig" => views.store_config(&views.store).await,
            "availableStores" => self.available_stores(args, views).await,
            "currency" => self.currency(views).await,
            _ => Err(Failure::left(name)),
        }
    }

    async fn products(&self, args: &Row, asked: &Selected, views: &Views<'_>) -> Answer {
        let (magento, store) = (&*self.magento, &views.store);
        let (size, page) = (args.int("pageSize"), args.int("currentPage"));
        let text = args.opt_text("search").filter(|text| !text.is_empty());
        let filter = object_of(args.value("filter"), "filter")?;
        let sort = object_of(args.value("sort"), "sort")?;
        if (text.is_none() && filter.is_empty()) || size < 1 || page < 1 || size > MAX_PAGE_SIZE {
            return Err(Failure::left("product query"));
        }
        let mut wanted = wanted(&filter, &sort)?;
        let parts = product_parts(asked.get("items"));
        // products by SKU need no search index
        let only_skus = filter.len() == 1
            && filter.contains_key("sku")
            && text.is_none()
            && sort.is_empty()
            && !asked.has("aggregations");
        let (items, total, filters) = if only_skus {
            if wanted.skus.len() as i64 > size || page > 1 {
                return Err(Failure::left("more products than one page"));
            }
            let items = magento
                .products()
                .read_by_sku(&wanted.skus, store, &parts)
                .await?;
            let total = items.len() as i64;
            (items, total, Vec::new())
        } else {
            wanted.text = text.map(str::to_string);
            (wanted.page, wanted.size, wanted.with_filters) =
                (page, size, asked.has("aggregations"));
            let found = magento.search().find(store, &wanted).await?;
            if found.total > 0 && (page - 1) * size >= found.total {
                return Err(Failure::left("page past the last one"));
            }
            let mut items = Vec::new();
            if asked.has("items") {
                items = magento
                    .products()
                    .read(&found.ids, store, &parts, Some(&found.visibilities))
                    .await?;
                if items.len() != found.ids.len() {
                    return Err(Failure::left("the search index is behind the database"));
                }
            }
            (items, found.total, found.filters)
        };
        let mut view = Map::new();
        view.insert(
            "items".into(),
            views.products(&items, asked.get("items")).await?,
        );
        view.insert("total_count".into(), total.into());
        view.insert("page_info".into(), page_info(page, size, total));
        if asked.has("aggregations") {
            let only_children = asked.get("aggregations").args.value("filter")["category"]
                ["includeDirectChildrenOnly"]
                == true;
            view.insert(
                "aggregations".into(),
                views.filters(&filters, &wanted.categories, only_children),
            );
        }
        if asked.has("sort_fields") {
            let default = magento
                .stores()
                .config_or("catalog/frontend/default_sort_by", store, "position")
                .await?;
            view.insert(
                "sort_fields".into(),
                json!({"default": default, "options": magento.search().sorts(store).await?}),
            );
        }
        Ok(Value::Object(view))
    }

    /// The active categories of the store, by their position.
    async fn category_list(
        &self,
        args: &Row,
        asked: &Selected,
        views: &Views<'_>,
    ) -> Answer<Vec<Value>> {
        let store = &views.store;
        let filters = object_of(args.value("filters"), "category filter")?;
        let ids: Vec<i64> = match (
            filters.len(),
            filters.get("ids"),
            filters.get("category_uid"),
        ) {
            (0, _, _) => vec![store.root_category_id],
            (1, Some(ids), _) => list_of(ids, "category filter")?
                .iter()
                .map(|id| number(id, "category filter"))
                .collect::<Answer<_>>()?,
            (1, _, Some(uids)) => list_of(uids, "category filter")?
                .iter()
                .map(|uid| id_of(uid))
                .collect::<Answer<_>>()?,
            _ => return Err(Failure::left("category filter")),
        };
        let categories = self.magento.categories();
        let mut loaded = categories
            .load(&ids, store, category_depth(asked), &[])
            .await?;
        let found = unique(ids).into_iter().filter_map(|id| loaded.remove(&id));
        let mut found: Vec<Value> = found
            .filter(|one| one["is_active"] == true && categories.is_in(one, store))
            .collect();
        found.sort_by_key(|one| (one.int("position"), one.int("id")));
        Ok(found)
    }

    async fn categories(&self, args: &Row, asked: &Selected, views: &Views<'_>) -> Answer {
        let (size, page) = (args.int("pageSize"), args.int("currentPage"));
        if size < 1 || page < 1 {
            return Err(Failure::left("page of categories"));
        }
        let found = self.category_list(args, asked.get("items"), views).await?;
        let shown: Vec<Value> = found
            .iter()
            .skip(((page - 1) * size) as usize)
            .take(size as usize)
            .cloned()
            .collect();
        Ok(
            json!({"items": views.categories(&shown, asked.get("items")).await?, "total_count": found.len(),
                  "page_info": page_info(page, size, found.len() as i64)}),
        )
    }

    async fn route(&self, args: &Row, asked: &Selected, views: &Views<'_>) -> Answer {
        let (magento, store) = (&*self.magento, &views.store);
        let url = args.text("url");
        if matches!(url.trim(), "" | "0") {
            return Err(Failure::left("empty url"));
        }
        let Some(found) = magento.urls().find(url, store).await? else {
            return Ok(Value::Null);
        };
        let kind = found.kind.as_deref();
        let view = match kind {
            Some("product") => match magento
                .products()
                .read_in_catalog(&[found.id], store, &product_parts(asked))
                .await?
                .first()
            {
                Some(product) => Some(views.product(product, asked).await?),
                None => None,
            },
            Some("category") => match magento
                .categories()
                .load(&[found.id], store, category_depth(asked), &[])
                .await?
                .remove(&found.id)
            {
                Some(category) => views
                    .categories(&[category], asked)
                    .await?
                    .as_array_mut()
                    .and_then(Vec::pop),
                None => None,
            },
            Some("cms-page") => magento
                .cms()
                .page_by_id(found.id, store)
                .await?
                .map(|page| views.cms_page(&page)),
            Some(_) => None,
            None => Some(json!({"__typename": "RoutableUrl"})),
        };
        let Some(Value::Object(mut view)) = view else {
            return Err(Failure::left(format!(
                "{} {}",
                kind.unwrap_or("address"),
                found.id
            )));
        };
        view.insert("relative_url".into(), found.path.into());
        view.insert("redirect_code".into(), found.code.into());
        view.insert(
            "type".into(),
            kind.map_or(Value::Null, |kind| {
                kind.to_uppercase().replace('-', "_").into()
            }),
        );
        Ok(Value::Object(view))
    }

    async fn cms_page(&self, args: &Row, views: &Views<'_>) -> Answer {
        let cms = self.magento.cms();
        let page = match (
            args.opt_text("identifier")
                .filter(|identifier| !identifier.is_empty()),
            args.opt_int("id").filter(|id| *id != 0),
        ) {
            (Some(identifier), _) => cms.page(identifier, &views.store).await?,
            (None, Some(id)) => cms.page_by_id(id, &views.store).await?,
            (None, None) => None,
        };
        page.map(|page| views.cms_page(&page))
            .ok_or_else(|| Failure::left("CMS page"))
    }

    async fn cms_blocks(&self, args: &Row, views: &Views<'_>) -> Answer {
        let asked = args
            .value("identifiers")
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();
        let identifiers: Vec<String> = asked
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect();
        let mut blocks = self
            .magento
            .cms()
            .blocks(&identifiers, &views.store)
            .await?;
        if identifiers.is_empty()
            || identifiers.len() != asked.len()
            || identifiers
                .iter()
                .any(|identifier| !blocks.contains_key(identifier))
        {
            return Err(Failure::left("CMS block"));
        }
        let items: Vec<Value> = unique(identifiers)
            .iter()
            .filter_map(|identifier| blocks.remove(identifier))
            .map(Value::Object)
            .collect();
        Ok(json!({"items": items}))
    }

    async fn available_stores(&self, args: &Row, views: &Views<'_>) -> Answer {
        let (store, in_group) = (&views.store, args.value("useCurrentGroup") == true);
        let mut found = Vec::new();
        for one in self.magento.stores().all().await?.iter() {
            if one.website_id == store.website_id && (!in_group || one.group_id == store.group_id) {
                found.push(views.store_config(one).await?);
            }
        }
        Ok(Value::Array(found))
    }

    async fn currency(&self, views: &Views<'_>) -> Answer {
        let (stores, store, base) = (self.magento.stores(), &views.store, &views.currency);
        let allowed = stores
            .config_or("currency/options/allow", store, "USD,EUR")
            .await?;
        let codes: Vec<&str> = allowed.split(',').collect();
        let rates = stores.rates(base).await?;
        let mut exchange = Vec::new();
        for code in &codes {
            let Some(rate) = (code == base)
                .then_some(1.0)
                .or_else(|| rates.get(*code).copied())
            else {
                return Err(Failure::left("currency without a rate"));
            };
            exchange.push(json!({"currency_to": code, "rate": rate}));
        }
        let symbol = stores.symbol(base, store).await?;
        Ok(json!({
            "base_currency_code": base, "base_currency_symbol": symbol, "default_display_currency_code": base,
            "default_display_currency_symbol": symbol, "available_currency_codes": codes, "exchange_rates": exchange,
        }))
    }
}

/// The filter and the sort of a query => what `CatalogSearch::find` looks for.
fn wanted(filter: &Map<String, Value>, sort: &Map<String, Value>) -> Answer<Search> {
    let mut wanted = Search::default();
    for (code, condition) in filter {
        match code.as_str() {
            "category_uid" => {
                wanted.categories = list_of(condition, code)?
                    .iter()
                    .map(|uid| id_of(uid))
                    .collect::<Answer<_>>()?
            }
            "category_id" => {
                wanted.categories = list_of(condition, code)?
                    .iter()
                    .map(|id| number(id, code))
                    .collect::<Answer<_>>()?
            }
            "sku" => wanted.skus = list_of(condition, code)?,
            "price" => wanted.price = Some((side(condition, "from")?, side(condition, "to")?)),
            _ => wanted
                .options
                .push((code.clone(), list_of(condition, &format!("filter {code}"))?)),
        }
    }
    let mut sorts = sort.iter();
    if let Some((code, direction)) = sorts.next() {
        wanted.sort = Some(match (direction.as_str(), sorts.next()) {
            (Some("DESC"), None) if code != "relevance" => format!("-{code}"),
            (Some("ASC" | "DESC"), None) => code.clone(),
            _ => return Err(Failure::left("sort")),
        });
    }
    Ok(wanted)
}

/// `from` or `to` of a price filter
fn side(condition: &Value, name: &str) -> Answer<Option<f64>> {
    let Some(sides) = condition.as_object() else {
        return Err(Failure::left("filter price"));
    };
    match sides.get(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(number)) => Ok(number.as_f64()),
        Some(Value::String(text)) => text
            .trim()
            .parse()
            .map(Some)
            .map_err(|_| Failure::left("filter price")),
        Some(_) => Err(Failure::left("filter price")),
    }
}

/// `{"eq": "1"}` or `{"in": ["1", "2"]}`
fn list_of(condition: &Value, what: &str) -> Answer<Vec<String>> {
    let left = || Failure::left(what);
    let sides = condition
        .as_object()
        .filter(|sides| !sides.is_empty() && sides.keys().all(|key| key == "eq" || key == "in"))
        .ok_or_else(left)?;
    let listed = sides
        .get("in")
        .and_then(Value::as_array)
        .into_iter()
        .flatten();
    let values = sides
        .get("eq")
        .into_iter()
        .chain(listed)
        .filter(|value| !value.is_null());
    let values: Vec<String> = values
        .map(|value| {
            value
                .as_str()
                .map_or_else(|| value.to_string(), str::to_string)
        })
        .collect();
    if values.is_empty() {
        return Err(left());
    }
    Ok(values)
}

fn object_of(value: &Value, what: &str) -> Answer<Map<String, Value>> {
    match value {
        Value::Null => Ok(Map::new()),
        Value::Object(fields) => Ok(fields.clone()),
        _ => Err(Failure::left(what)),
    }
}

fn number(value: &str, what: &str) -> Answer<i64> {
    value.trim().parse().map_err(|_| Failure::left(what))
}

fn id_of(uid: &str) -> Answer<i64> {
    id_of_uid(uid).ok_or_else(|| Failure::left("uid"))
}

/// The fields of a product => what `Products::load` reads.
pub fn product_parts(asked: &Selected) -> Parts {
    let mut attributes: Vec<String> = ATTRIBUTES
        .iter()
        .filter(|code| asked.has(code))
        .map(|code| code.to_string())
        .collect();
    if asked.has("small_image") {
        attributes.extend(["small_image".to_string(), "small_image_label".to_string()]);
    }
    let linked = |field: &str| {
        asked
            .has(field)
            .then(|| Box::new(product_parts(asked.get(field))))
    };
    Parts {
        attributes,
        rating: asked.has("rating_summary") || asked.has("review_count"),
        tiers: asked.has("price_tiers"),
        gallery: asked.has("media_gallery"),
        reviews: asked.has("reviews"),
        categories: asked.has("categories"),
        variants: (asked.has("variants") || asked.has("configurable_options"))
            .then(|| Box::new(product_parts(asked.get("variants").get("product")))),
        items: asked
            .has("items")
            .then(|| Box::new(product_parts(asked.get("items").get("product")))),
        related: linked(LINKS[0].0),
        upsell: linked(LINKS[1].0),
        crosssell: linked(LINKS[2].0),
    }
}

/// How many levels of children are asked for.
fn category_depth(asked: &Selected) -> usize {
    if asked.has("children") {
        1 + category_depth(asked.get("children"))
    } else {
        usize::from(asked.has("children_count"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::schema::Schema;

    fn asked(query: &str) -> Selected {
        Selected::of(&plan(&Schema::magento(), query, None, &Map::new()).unwrap()).unwrap()
    }

    #[test]
    fn only_what_is_asked_is_read() {
        let query = "{ products(search: \"a\") { items { sku name description { html } small_image { url }
            ... on ConfigurableProduct { variants { product { sku media_gallery { url } } } } related_products { sku price_tiers { quantity } } } } }";
        let parts = product_parts(asked(query).get("products").get("items"));
        assert_eq!(
            parts.attributes,
            ["description", "small_image", "small_image_label"]
        );
        assert!(
            !parts.rating
                && !parts.gallery
                && !parts.reviews
                && parts.items.is_none()
                && parts.upsell.is_none()
        );
        assert!(parts.variants.as_ref().unwrap().gallery);
        assert!(parts.related.as_ref().unwrap().tiers);
        assert!(product_parts(
            asked("{ products(search: \"a\") { items { sku } } }")
                .get("products")
                .get("items")
        )
        .variants
        .is_none());
    }

    #[test]
    fn children_are_read_as_deep_as_asked() {
        let depth = |query: &str| category_depth(asked(query).get("categoryList"));
        assert_eq!(depth("{ categoryList { name } }"), 0);
        assert_eq!(depth("{ categoryList { children_count } }"), 1);
        assert_eq!(
            depth("{ categoryList { children { children { name children_count } } } }"),
            3
        );
    }

    #[test]
    fn a_filter_and_a_sort_become_a_search() {
        let filter = json!({"category_uid": {"eq": "NA=="}, "sku": {"in": ["a", "b"]}, "price": {"from": "10", "to": null}, "color": {"eq": 49}});
        let found = wanted(
            filter.as_object().unwrap(),
            json!({"price": "DESC"}).as_object().unwrap(),
        )
        .unwrap();
        assert_eq!(found.categories, [4]);
        assert_eq!(found.skus, ["a", "b"]);
        assert_eq!(found.price, Some((Some(10.0), None)));
        assert_eq!(
            found.options,
            [("color".to_string(), vec!["49".to_string()])]
        );
        assert_eq!(found.sort.as_deref(), Some("-price"));
        let sorted =
            |sort: Value| wanted(&Map::new(), sort.as_object().unwrap()).map(|found| found.sort);
        assert_eq!(
            sorted(json!({"relevance": "DESC"})).unwrap().as_deref(),
            Some("relevance")
        );
        assert_eq!(
            sorted(json!({"name": "ASC"})).unwrap().as_deref(),
            Some("name")
        );
        assert!(sorted(json!({"name": "UP"})).is_err());
        assert!(sorted(json!({"name": "ASC", "price": "ASC"})).is_err());
    }

    #[test]
    fn a_condition_that_is_not_eq_or_in_is_left() {
        let left = |condition: Value| list_of(&condition, "filter").is_err();
        assert!(left(json!({"match": "bag"})));
        assert!(left(json!({})));
        assert!(left(json!({"eq": null})));
        assert!(left(json!("4")));
        assert!(wanted(
            json!({"category_uid": {"eq": "not a uid"}})
                .as_object()
                .unwrap(),
            &Map::new()
        )
        .is_err());
        assert!(wanted(json!({"price": 5}).as_object().unwrap(), &Map::new()).is_err());
    }
}
