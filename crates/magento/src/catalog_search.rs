use crate::{Attribute, Entity, Error, Fields, Magento, Result, Store};
use serde_json::{json, Map, Value};
use std::collections::HashMap;

const IN_CATALOG: [i64; 2] = [2, 4];
const IN_SEARCH: [i64; 2] = [3, 4];
/// The words that Magento takes out of an English search (stopwords_en_US.csv).
const STOP_WORDS: [&str; 33] = [
    "a", "an", "and", "are", "as", "at", "be", "but", "by", "for", "if", "in", "into", "is", "it",
    "no", "not", "of", "on", "or", "s", "such", "t", "that", "the", "their", "then", "there",
    "these", "they", "this", "to", "was",
];
const MORE_STOP_WORDS: [&str; 2] = ["will", "with"];
/// How long to wait before a busy search engine is asked again.
const BUSY: [std::time::Duration; 2] = [
    std::time::Duration::from_millis(40),
    std::time::Duration::from_millis(160),
];
const STEPS: [i64; 6] = [1, 10, 100, 1000, 10000, 100000];

/// Elasticsearch or OpenSearch of the shop: the address is
/// `Options::opensearch_url`, or what the admin of Magento has.
pub struct SearchServer<'a>(pub &'a Magento);

impl SearchServer<'_> {
    /// A busy engine (429 or 503) is asked again, twice at most: it is busy for a moment, the page is not.
    ///
    /// The same question is answered from the memory while it is fresh: a
    /// category page asks the same of the engine for every visitor.
    pub async fn ask(&self, store: &Store, body: &Value) -> Result<Value> {
        let url = self.address(store).await?;
        let key = format!("search {url} {body}");
        let answer = self.0.by_key(&key, self.ask_engine(url, body)).await?;
        Ok((*answer).clone())
    }

    async fn ask_engine(&self, url: String, body: &Value) -> Result<Value> {
        let mut tries = 0;
        loop {
            let started = std::time::Instant::now();
            let sent = self.0.http.post(&url).json(body).send().await;
            database::Meter::add("search", &url, started);
            let answer = sent.map_err(|problem| {
                let kind = if problem.is_timeout() {
                    "timeout"
                } else if problem.is_connect() {
                    "no connection"
                } else {
                    "request"
                };
                Error::not_answered(format!("search engine: {kind}"))
            })?;
            let status = answer.status().as_u16();
            if matches!(status, 429 | 503) && tries < BUSY.len() {
                tokio::time::sleep(BUSY[tries]).await;
                tries += 1;
                continue;
            }
            if status != 200 {
                return Err(Error::not_answered(format!(
                    "search engine answered {status}"
                )));
            }
            return answer
                .json()
                .await
                .map_err(|_| Error::not_answered("search engine: not JSON"));
        }
    }

    async fn address(&self, store: &Store) -> Result<String> {
        let stores = self.0.stores();
        let Some(engine) = stores
            .config("catalog/search/engine", store)
            .await?
            .filter(|engine| !engine.is_empty())
        else {
            return Err(Error::not_answered("search engine setting"));
        };
        let setting = |name: &'static str, default: &'static str| {
            let path = format!("catalog/search/{engine}_{name}");
            async move { self.0.stores().config_or(&path, store, default).await }
        };
        let base = match &self.0.options.opensearch_url {
            Some(url) => url.trim_end_matches('/').to_string(),
            None => {
                if setting("enable_auth", "0").await? == "1" {
                    return Err(Error::not_answered(
                        "password of the search engine, set OPENSEARCH_URL",
                    ));
                }
                let host = setting("server_hostname", "localhost").await?;
                let host = if host.contains("://") {
                    host
                } else {
                    format!("http://{host}")
                };
                format!("{host}:{}", setting("server_port", "9200").await?)
            }
        };
        Ok(format!(
            "{base}/{}_product_{}/_search",
            setting("index_prefix", "magento2").await?,
            store.store_id
        ))
    }
}

/// What to look for. `Search::default()` is the first page of everything in the catalog.
#[derive(Debug, Clone, PartialEq)]
pub struct Search {
    pub categories: Vec<i64>,
    pub text: Option<String>,
    pub skus: Vec<String>,
    /// `("color", ["49", "50"])`: ids of options
    pub options: Vec<(String, Vec<String>)>,
    /// from and to; `None` is no limit
    pub price: Option<(Option<f64>, Option<f64>)>,
    /// position, name, price or relevance; `-price` is from the largest
    pub sort: Option<String>,
    pub page: i64,
    pub size: i64,
    /// count the products of every option too
    pub with_filters: bool,
    /// `false` leaves the categories out of the filters, and nothing is read for them
    pub category_filter: bool,
}

impl Default for Search {
    fn default() -> Self {
        Search {
            categories: Vec::new(),
            text: None,
            skus: Vec::new(),
            options: Vec::new(),
            price: None,
            sort: None,
            page: 1,
            size: 12,
            with_filters: false,
            category_filter: true,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct Found {
    pub ids: Vec<i64>,
    pub total: i64,
    /// Magento's numbers of where the found products are shown.
    pub visibilities: Vec<i64>,
    /// `[{code, label, position, options: [{value, label, count}]}]`
    pub filters: Vec<Value>,
}

/// Which products are in a category or are found by a text, in which order,
/// and their filters: from Magento's own search index, with the queries
/// that Magento sends.
pub struct CatalogSearch<'a>(pub &'a Magento);

impl CatalogSearch<'_> {
    pub async fn find(&self, store: &Store, search: &Search) -> Result<Found> {
        let layers = self.layers(store).await?;
        let text = search.text.as_deref().filter(|text| !text.is_empty());
        let visibilities = if text.is_some() {
            IN_SEARCH
        } else {
            IN_CATALOG
        };
        let mut must = vec![json!({"terms": {"visibility": visibilities}})];
        if !search.categories.is_empty() {
            must.push(json!({"terms": {"category_ids": search.categories}}));
        }
        if !search.skus.is_empty() {
            must.push(json!({"terms": {"sku.keyword": search.skus}}));
        }
        let price = format!("price_{}_{}", store.customer_group_id, store.website_id);
        if let Some((from, to)) = search.price {
            let mut range = Map::new();
            for (sign, limit) in [("gte", from), ("lte", to)] {
                if let Some(limit) = limit {
                    range.insert(sign.into(), json!(limit));
                }
            }
            must.push(json!({"range": {price.as_str(): range}}));
        }
        for (code, wanted) in &search.options {
            if !layers
                .iter()
                .any(|layer| layer.code == *code && layer.input != "price")
            {
                return Err(Error::not_answered(format!("filter {code}")));
            }
            must.push(json!({"terms": {code.as_str(): wanted}}));
        }
        let mut query = Map::new();
        query.insert("must".into(), Value::Array(must));
        if let Some(text) = text {
            query.insert("should".into(), Value::Array(self.text(text, store).await?));
            query.insert("minimum_should_match".into(), json!(1));
        }
        let default = if text.is_some() {
            Some("relevance")
        } else {
            (search.categories.len() == 1).then_some("position")
        };
        let mut body = json!({
            "query": {"bool": query}, "from": (search.page - 1) * search.size, "size": search.size, "_source": false,
            "track_total_hits": true, "sort": sort(search.sort.as_deref().or(default), &search.categories, &price)?,
        });
        if search.with_filters {
            body["aggs"] = counts(&layers, &price);
        }
        let answer = self.0.search_server().ask(store, &body).await?;
        let total = answer["hits"]["total"].int("value");
        let ids = answer["hits"]["hits"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|hit| hit.opt_int("_id"))
            .collect();
        let filters = if search.with_filters && total > 0 {
            self.filters(
                &layers,
                &answer["aggregations"],
                store,
                search.category_filter,
            )
            .await?
        } else {
            Vec::new()
        };
        Ok(Found {
            ids,
            total,
            visibilities: visibilities.to_vec(),
            filters,
        })
    }

    /// The attributes with "Use in Layered Navigation".
    pub async fn layers(&self, store: &Store) -> Result<Vec<Attribute>> {
        let steps = self
            .0
            .stores()
            .config_or(
                "catalog/layered_navigation/price_range_calculation",
                store,
                "auto",
            )
            .await?;
        if steps != "auto" {
            return Err(Error::not_answered("price steps of the admin"));
        }
        let all = self.0.attributes().all(Entity::Product).await?;
        let chosen = |one: &&Attribute| {
            one.is_filterable != 0
                && (["select", "multiselect", "boolean"].contains(&one.input.as_str())
                    || one.code == "price")
        };
        Ok(all.iter().filter(chosen).cloned().collect())
    }

    /// The relevance of Magento: the weight of each attribute plus one.
    async fn text(&self, text: &str, store: &Store) -> Result<Vec<Value>> {
        let stop = |word: &&str| !STOP_WORDS.contains(word) && !MORE_STOP_WORDS.contains(word);
        let words = text
            .split(' ')
            .filter(stop)
            .collect::<Vec<_>>()
            .join(" ")
            .trim()
            .to_string();
        let stores = self.0.stores();
        let engine = stores.config_or("catalog/search/engine", store, "").await?;
        let least = stores
            .config(
                &format!("catalog/search/{engine}_minimum_should_match"),
                store,
            )
            .await?;
        if stores
            .config_or("general/locale/code", store, "en_US")
            .await?
            != "en_US"
            || least.is_some_and(|least| !least.is_empty())
        {
            return Err(Error::not_answered("search settings"));
        }
        // Magento looks for a number in prices and other fields as well
        if words.is_empty()
            || text.chars().count() > 128
            || text.contains(['"', '\\'])
            || is_number(&words)
        {
            return Err(Error::SearchText);
        }
        let mut weights: HashMap<&str, i64> = HashMap::from([("sku", 1), ("name", 1)]);
        let both = json!({"match": {"_search": {"query": words, "boost": 2}}});
        let mut should = vec![
            json!({"match": {"sku": {"query": words, "boost": 2}}}),
            both.clone(),
        ];
        let all = self.0.attributes().all(Entity::Product).await?;
        for one in all.iter() {
            if !(one.is_searchable
                || one.is_filterable != 0
                || one.is_visible_in_advanced_search
                || one.is_filterable_in_search)
            {
                continue;
            }
            weights.insert(&one.code, one.search_weight);
            if ["price", "date", "datetime", "weight"].contains(&one.input.as_str())
                || ["decimal", "datetime"].contains(&one.backend.as_str())
            {
                continue;
            }
            let chosen = ["select", "multiselect", "boolean"].contains(&one.input.as_str());
            let field = if chosen {
                format!("{}_value", one.code)
            } else {
                one.code.clone()
            };
            should
                .push(json!({"match": {field: {"query": words, "boost": one.search_weight + 1}}}));
        }
        should.push(both);
        for (code, analyzer) in [("name", "prefix_search"), ("sku", "sku_prefix_search")] {
            should.push(json!({"match_phrase_prefix": {code: {"query": words, "boost": weights[code] + 1, "analyzer": analyzer}}}));
        }
        Ok(should)
    }

    async fn filters(
        &self,
        layers: &[Attribute],
        found: &Value,
        store: &Store,
        category_filter: bool,
    ) -> Result<Vec<Value>> {
        let names = self.0.attributes().labels(store.store_id).await?;
        let label = |layer: &Attribute| {
            names
                .get(&layer.id)
                .cloned()
                .unwrap_or_else(|| layer.label.clone())
        };
        // code => (value, count) in the order of the search engine
        let buckets: Vec<(&Attribute, Vec<(String, i64)>)> = layers
            .iter()
            .filter(|layer| layer.code != "price")
            .map(|layer| {
                let some = found[format!("layer_{}", layer.code)]["buckets"]
                    .as_array()
                    .into_iter()
                    .flatten();
                (
                    layer,
                    some.map(|one| (key(&one["key"]), one.int("doc_count")))
                        .collect(),
                )
            })
            .collect();
        let mut with_options: Vec<i64> = buckets
            .iter()
            .filter(|(layer, some)| !some.is_empty() && layer.input != "boolean")
            .map(|(layer, _)| layer.id)
            .collect();
        with_options.sort_unstable();
        let options = self
            .0
            .attributes()
            .options(&with_options, store.store_id)
            .await?;
        let mut result = Vec::new();
        if let Some(layer) = layers.iter().find(|layer| layer.code == "price") {
            result.push(json!({"code": "price", "label": label(layer), "position": layer.position, "options": price_steps(found)?}));
        }
        if category_filter {
            result.push(json!({"code": "category_uid", "label": "Category", "position": null, "options": self.categories(found, store).await?}));
        }
        for (layer, counts) in &buckets {
            let mut known: Vec<(String, String)> = if layer.input == "boolean" {
                vec![("0".into(), "No".into()), ("1".into(), "Yes".into())]
            } else {
                let own = options
                    .iter()
                    .filter(|one| one.int("attribute_id") == layer.id);
                own.map(|one| (one.int("id").to_string(), one.text("label").to_string()))
                    .collect()
            };
            for (value, _) in counts {
                if !known.iter().any(|(id, _)| id == value) {
                    known.push((value.clone(), value.clone()));
                }
            }
            let count = |value: &str| {
                counts
                    .iter()
                    .find(|(id, _)| id == value)
                    .map_or(0, |(_, count)| *count)
            };
            // 2: "Filterable (no results)"
            let shown = known.iter().filter(|(value, _)| {
                count(value) > 0 || (!counts.is_empty() && layer.is_filterable == 2)
            });
            let shown: Vec<Value> = shown
                .map(
                    |(value, label)| json!({"value": value, "label": label, "count": count(value)}),
                )
                .collect();
            result.push(json!({"code": layer.code, "label": label(layer), "position": layer.position, "options": shown}));
        }
        Ok(result
            .into_iter()
            .filter(|one| {
                one["options"]
                    .as_array()
                    .is_some_and(|options| !options.is_empty())
            })
            .collect())
    }

    async fn categories(&self, found: &Value, store: &Store) -> Result<Vec<Value>> {
        if self
            .0
            .stores()
            .config_or("catalog/layered_navigation/display_category", store, "1")
            .await?
            != "1"
        {
            return Ok(Vec::new());
        }
        let counts: Vec<(i64, i64)> = found["categories"]["buckets"]
            .as_array()
            .into_iter()
            .flatten()
            .map(|one| (one.int("key"), one.int("doc_count")))
            .collect();
        let ids: Vec<i64> = counts.iter().map(|(id, _)| *id).collect();
        let categories = self.0.categories().load(&ids, store, 0, &[]).await?;
        let shown = counts.iter().filter_map(|(id, count)| {
            let one = categories.get(id).filter(|one| *id != store.root_category_id && self.0.categories().is_in(one, store))?;
            let path = one["path"].as_array()?;
            let parent = path.get(path.len().checked_sub(2)?)?;
            Some(json!({"value": id, "label": one["name"], "count": count, "parent": parent, "is_active": one["is_active"]}))
        });
        Ok(shown.collect())
    }

    /// What a list can be sorted by: `[{value, label}]`
    pub async fn sorts(&self, store: &Store) -> Result<Vec<Value>> {
        let names = self.0.attributes().labels(store.store_id).await?;
        let all = self.0.attributes().all(Entity::Product).await?;
        let own = all.iter().filter(|one| one.used_for_sort_by);
        let own = own.map(
            |one| json!({"value": one.code, "label": names.get(&one.id).unwrap_or(&one.label)}),
        );
        Ok(
            std::iter::once(json!({"value": "position", "label": "Position"}))
                .chain(own)
                .collect(),
        )
    }
}

fn key(value: &Value) -> String {
    value
        .as_str()
        .map_or_else(|| value.to_string(), String::from)
}

fn is_number(words: &str) -> bool {
    !words.is_empty()
        && words
            .chars()
            .all(|sign| sign.is_ascii_digit() || "+-.eE".contains(sign))
        && words.parse::<f64>().is_ok()
}

fn sort(sort: Option<&str>, categories: &[i64], price: &str) -> Result<Value> {
    let by_id = |order: &str| json!({"_script": {"type": "number", "script": {"source": "Long.parseLong(doc['_id'].value)", "lang": "painless"}, "order": order}});
    let Some(sort) = sort else {
        return Ok(json!([by_id("desc")]));
    };
    let (name, order) = sort
        .strip_prefix('-')
        .map_or((sort, "asc"), |name| (name, "desc"));
    match name {
        "relevance" => Ok(json!([{"_score": {"order": "desc"}}, by_id("desc")])),
        // a category without products has no such field
        "position" if categories.len() == 1 => Ok(
            json!([{format!("position_category_{}", categories[0]): {"order": order, "unmapped_type": "integer"}}, by_id("desc")]),
        ),
        "name" => Ok(json!([{"name.sort_name": {"order": order}}, by_id(order)])),
        "price" => Ok(json!([{price: {"order": order}}, by_id(order)])),
        _ => Err(Error::not_answered(format!("sort by {name}"))),
    }
}

fn counts(layers: &[Attribute], price: &str) -> Value {
    let mut counts = Map::new();
    for layer in layers.iter().filter(|layer| layer.code != "price") {
        counts.insert(
            format!("layer_{}", layer.code),
            json!({"terms": {"field": layer.code, "size": 500}}),
        );
    }
    counts.insert(
        "categories".into(),
        json!({"terms": {"field": "category_ids", "size": 500}}),
    );
    if layers.iter().any(|layer| layer.code == "price") {
        counts.insert("price_max".into(), json!({"max": {"field": price}}));
        for step in STEPS {
            counts.insert(
                format!("price_{step}"),
                json!({"histogram": {"field": price, "interval": step, "min_doc_count": 1}}),
            );
        }
    }
    Value::Object(counts)
}

/// Magento's "auto" steps: the largest power of ten that gives two of them, not below 10.
fn price_steps(found: &Value) -> Result<Vec<Value>> {
    let highest = found["price_max"].real("value") as i64;
    let mut step = 10_i64.pow(highest.to_string().len() as u32 - 1);
    if !STEPS.contains(&step) {
        return Err(Error::not_answered("price steps"));
    }
    let buckets = |step: i64| {
        found[format!("price_{step}")]["buckets"]
            .as_array()
            .cloned()
            .unwrap_or_default()
    };
    while step > 10 && buckets(step).len() < 2 {
        step /= 10;
    }
    let steps = buckets(step).into_iter().map(|one| {
        let number = (one.real("key") / step as f64).floor() as i64;
        let (from, to) = (number * step, (number + 1) * step);
        json!({"value": format!("{from}_{to}"), "label": format!("{from}-{to}"), "count": one.int("doc_count")})
    });
    Ok(steps.collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_number_is_not_a_search_text() {
        assert!(is_number("42") && is_number("-1.5e3") && is_number(".5"));
        assert!(!is_number("bag") && !is_number("inf") && !is_number("24-MB01"));
    }

    #[test]
    fn price_steps_are_the_largest_that_give_two() {
        let found = json!({"price_max": {"value": 77.0},
            "price_10": {"buckets": [{"key": 20.0, "doc_count": 3}, {"key": 70.0, "doc_count": 1}]}});
        let steps = price_steps(&found).unwrap();
        assert_eq!(
            steps,
            [
                json!({"value": "20_30", "label": "20-30", "count": 3}),
                json!({"value": "70_80", "label": "70-80", "count": 1})
            ]
        );
    }

    #[test]
    fn the_sort_is_what_magento_sends() {
        assert_eq!(
            sort(Some("-price"), &[], "price_0_1").unwrap()[0],
            json!({"price_0_1": {"order": "desc"}})
        );
        assert!(sort(Some("color"), &[], "price_0_1").is_err());
    }
}
