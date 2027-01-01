//! Magento read from its database the way a shopper sees it: one struct per
//! feature of Magento, each with its tables and its rules.
//!
//! ```ignore
//! let magento = Magento::new(db, Options::from_env());
//! let store = magento.stores().get(None).await?.unwrap();
//! let target = magento.urls().find("gear/bags.html", &store).await?;
//! let products = magento.products().load(&[1, 2], &store, &Parts::default()).await?;
//! ```
//!
//! A method that reads a table takes a list of ids and is one query, however
//! long the list is. What Magento would answer in a way that is not
//! reproduced here is [`Error::NotAnswered`], never a guess.

mod attributes;
mod cache;
mod catalog_search;
mod categories;
mod cms;
mod customers;
mod images;
mod magento_redis_cache;
mod prices;
mod products;
mod reviews;
mod stock;
mod stores;
mod tags;
mod urls;
mod variants;

pub use attributes::{Attribute, Attributes, Entity};
pub use catalog_search::{CatalogSearch, Found, Search, SearchServer};
pub use categories::Categories;
pub use cms::Cms;
pub use customers::Customers;
pub use database::{server_timing, Kept, Meter, Part};
pub use images::{Images, ROLES};
pub use prices::{money, Prices};
pub use products::{Cost, Parts, Price, Product, Products, Variant};
pub use reviews::Reviews;
pub use stock::Stock;
pub use stores::{Store, Stores};
pub use tags::Tags;
pub use urls::{Target, Urls};
pub use variants::Variants;

pub use database::{args, Arg, Db, Driver, Fields, Row};
pub use serde_json::{json, Map, Value};

use base64::Engine;
use std::collections::HashSet;
use std::hash::Hash;
use std::time::Duration;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// It is not known how Magento would answer this: said instead of a wrong answer.
    #[error("not answered: {0}")]
    NotAnswered(String),
    /// A search text that is left to Magento; the visitor can look for other words.
    #[error("not answered: search text")]
    SearchText,
    #[error(transparent)]
    Database(#[from] sqlx::Error),
}

impl Error {
    pub fn not_answered(reason: impl Into<String>) -> Self {
        Error::NotAnswered(reason.into())
    }
}

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, Clone, Default)]
pub struct Options {
    /// The search engine of the shop; without it the address of Magento's settings is used.
    pub opensearch_url: Option<String>,
    /// `crypt/key` of Magento's app/etc/env.php: with it the tokens of customers are checked.
    pub crypt_key: Option<String>,
    /// For how many seconds what was read from the database stays in the memory of the application;
    /// 0: nothing is kept, every request reads the database. Without a value: 60.
    pub memory_seconds: Option<u64>,
    /// Where the data of products and categories is kept: `redis` (the Redis cache of Magento, under its
    /// tags: shared by every server), `process` (the cache of this process, shared by its threads, for
    /// `memory_seconds`) or `none`. Without a value: `redis` where that cache is used, `process` otherwise.
    /// The prices and the stock are never kept.
    pub catalog_cache: Option<String>,
    /// Whether whole answers (pages, answers of GraphQL) are kept in the Redis cache of Magento. Without a
    /// value: yes, where that cache is used.
    pub page_cache: Option<bool>,
    /// For how many seconds an entry stays in the Redis cache of Magento when Magento does not take it
    /// away earlier. Without a value: an hour.
    pub cache_seconds: Option<u64>,
}

/// Where the data of products and categories is kept.
#[derive(PartialEq)]
enum Catalog {
    /// In the Redis cache of Magento, under Magento's tags: Magento takes away what it has changed.
    Redis,
    /// In the memory of the application, for a time.
    Memory,
    Nowhere,
}

impl Options {
    pub fn from_env() -> Self {
        Options {
            opensearch_url: std::env::var("OPENSEARCH_URL")
                .ok()
                .filter(|url| !url.is_empty()),
            crypt_key: std::env::var("MAGENTO_CRYPT_KEY")
                .ok()
                .filter(|key| !key.is_empty()),
            memory_seconds: std::env::var("MAGENTO_MEMORY_SECONDS")
                .ok()
                .and_then(|seconds| seconds.parse().ok()),
            catalog_cache: std::env::var("MAGENTO_CATALOG_CACHE")
                .ok()
                .filter(|value| !value.is_empty()),
            page_cache: std::env::var("MAGENTO_PAGE_CACHE")
                .ok()
                .filter(|value| !value.is_empty())
                .map(|value| value == "1"),
            cache_seconds: std::env::var("MAGENTO_CACHE_SECONDS")
                .ok()
                .and_then(|seconds| seconds.parse().ok()),
        }
    }
}

pub struct Magento {
    pub db: Db,
    pub options: Options,
    cache: cache::Cache,
    http: reqwest::Client,
    /// The mark of Magento's data when the memory was last compared with it.
    version: std::sync::Mutex<Option<String>>,
    /// The Redis cache of Magento, see [`Magento::use_cache_of_magento`].
    shared: Option<magento_redis_cache::MagentoRedisCache>,
}

/// How long settings, stores and attributes are remembered.
const REMEMBERED: Duration = Duration::from_secs(60);

impl Magento {
    pub fn new(db: impl Into<Db>, options: Options) -> Self {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(2))
            .timeout(Duration::from_secs(5));
        Magento {
            db: db.into(),
            options,
            cache: cache::Cache::default(),
            version: std::sync::Mutex::new(None),
            shared: None,
            http: http.build().expect("an HTTP client"),
        }
    }

    /// What `make` gave for this key during the last `time`: for what is the same for every visitor.
    pub async fn remember<T, F>(
        &self,
        key: &str,
        time: Duration,
        make: F,
    ) -> Result<std::sync::Arc<T>>
    where
        T: Send + Sync + 'static,
        F: std::future::Future<Output = Result<T>>,
    {
        self.cache.remember(key, time, make).await
    }
    /// How long the data of products and categories stays in the memory.
    pub fn memory(&self) -> Duration {
        let seconds = self.options.memory_seconds.unwrap_or(60);
        Duration::from_secs(if self.catalog() == Catalog::Memory {
            seconds
        } else {
            0
        })
    }

    /// id => what `load` gives for it; only the ids that are not in the memory are loaded, in one call.
    pub(crate) async fn by_ids<T, F, L>(
        &self,
        space: String,
        ids: &[i64],
        load: L,
    ) -> Result<std::collections::HashMap<i64, T>>
    where
        T: Clone + Send + Sync + 'static,
        L: FnOnce(Vec<i64>) -> F,
        F: std::future::Future<Output = Result<std::collections::HashMap<i64, T>>>,
    {
        self.cache.by_ids(&space, ids, self.memory(), load).await
    }

    /// [`Magento::by_ids`] for what belongs to a product: the answer that is made of it has the product's
    /// tag, and in the Redis cache of Magento the data itself is kept under that tag too.
    pub(crate) async fn of_products<T, F, L>(
        &self,
        space: String,
        ids: &[i64],
        load: L,
    ) -> Result<std::collections::HashMap<i64, T>>
    where
        T: Clone + Send + Sync + serde::Serialize + serde::de::DeserializeOwned + 'static,
        L: FnOnce(Vec<i64>) -> F,
        F: std::future::Future<Output = Result<std::collections::HashMap<i64, T>>>,
    {
        for id in ids {
            Tags::add(format!("CAT_P_{id}"));
        }
        self.tagged("CAT_P", space, ids, load).await
    }

    /// What changes with every order and every rule, the prices and the stock of products: always read from
    /// the database, never kept as data. The answer that is made of it has the product's tag.
    pub(crate) async fn now_of_products<T, F, L>(
        &self,
        _space: String,
        ids: &[i64],
        load: L,
    ) -> Result<std::collections::HashMap<i64, T>>
    where
        L: FnOnce(Vec<i64>) -> F,
        F: std::future::Future<Output = Result<std::collections::HashMap<i64, T>>>,
    {
        for id in ids {
            Tags::add(format!("CAT_P_{id}"));
        }
        load(ids.to_vec()).await
    }

    /// [`Magento::by_ids`] for what belongs to a category, with the tags of the category and of its list
    /// of products.
    pub(crate) async fn of_categories<T, F, L>(
        &self,
        space: String,
        ids: &[i64],
        load: L,
    ) -> Result<std::collections::HashMap<i64, T>>
    where
        T: Clone + Send + Sync + serde::Serialize + serde::de::DeserializeOwned + 'static,
        L: FnOnce(Vec<i64>) -> F,
        F: std::future::Future<Output = Result<std::collections::HashMap<i64, T>>>,
    {
        for id in ids {
            Tags::add(format!("CAT_C_{id}"));
            Tags::add(format!("CAT_C_P_{id}"));
        }
        self.tagged("CAT_C", space, ids, load).await
    }

    /// id => what `load` gives for it, from the Redis cache of Magento: one call reads all the ids, `load`
    /// gets those that are not there, and they are written under Magento's tag `{tag}_{id}`. Nobody has to
    /// clear them: Magento does, with its own entries. Where the catalog is not kept there: [`Magento::by_ids`].
    async fn tagged<T, F, L>(
        &self,
        tag: &str,
        space: String,
        ids: &[i64],
        load: L,
    ) -> Result<std::collections::HashMap<i64, T>>
    where
        T: Clone + Send + Sync + serde::Serialize + serde::de::DeserializeOwned + 'static,
        L: FnOnce(Vec<i64>) -> F,
        F: std::future::Future<Output = Result<std::collections::HashMap<i64, T>>>,
    {
        let Some(shared) = self
            .shared
            .as_ref()
            .filter(|_| self.catalog() == Catalog::Redis)
        else {
            return self.by_ids(space, ids, load).await;
        };
        if ids.is_empty() {
            return Ok(std::collections::HashMap::new());
        }
        let mut asked: Vec<i64> = ids.to_vec();
        asked.sort_unstable();
        asked.dedup();
        let key = |id: &i64| format!("{space} {id}");
        let keys: Vec<String> = asked.iter().map(key).collect();
        let kept = shared.read(&keys).await.unwrap_or_else(|problem| {
            tracing::warn!("the cache of Magento does not answer: {problem}");
            vec![None; keys.len()]
        });
        let mut found = std::collections::HashMap::with_capacity(asked.len());
        let mut missing = Vec::new();
        for (id, value) in asked.iter().zip(kept) {
            // an entry says what the database has for the id, or that it has nothing
            match value.and_then(|value| serde_json::from_str::<Option<T>>(&value).ok()) {
                Some(Some(value)) => {
                    found.insert(*id, value);
                }
                Some(None) => {}
                None => missing.push(*id),
            }
        }
        if missing.is_empty() {
            return Ok(found);
        }
        let loaded = load(missing.clone()).await?;
        let entries: Vec<magento_redis_cache::Entry> = missing
            .iter()
            .map(|id| magento_redis_cache::Entry {
                key: key(id),
                value: serde_json::to_string(&loaded.get(id)).unwrap_or_else(|_| "null".into()),
                tags: vec![format!("{tag}_{id}")],
            })
            .collect();
        let seconds = self.options.cache_seconds.unwrap_or(3600);
        if let Err(problem) = shared.write(&entries, seconds).await {
            tracing::warn!("the cache of Magento takes no entry: {problem}");
        }
        found.extend(loaded);
        Ok(found)
    }

    /// Where the data of products and categories is kept: `MAGENTO_CATALOG_CACHE`.
    fn catalog(&self) -> Catalog {
        match (self.options.catalog_cache.as_deref(), self.shared.is_some()) {
            (Some("process" | "memory"), _) => Catalog::Memory,
            (Some("none"), _) => Catalog::Nowhere,
            (_, true) => Catalog::Redis,
            (_, false) => Catalog::Memory,
        }
    }

    /// Keeps whole answers (a page, an answer of GraphQL) in the Redis cache of Magento, see
    /// `MagentoRedisCache`: Magento itself takes away the answers that are made of what it has changed.
    /// `url`: the Redis and the database of it that Magento's cache uses; `prefix`: `id_prefix` of
    /// app/etc/env.php; `format`: `symfony` (new versions of Magento) or `zend`.
    pub async fn use_cache_of_magento(
        &mut self,
        url: &str,
        prefix: &str,
        format: &str,
    ) -> std::result::Result<(), String> {
        let cache = magento_redis_cache::MagentoRedisCache::connect(url, prefix, format).await?;
        self.shared = Some(cache);
        Ok(())
    }

    /// Whether whole answers are kept, see [`Magento::use_cache_of_magento`]; `MAGENTO_PAGE_CACHE=0` says no.
    pub fn keeps_pages(&self) -> bool {
        self.shared.is_some() && self.options.page_cache != Some(false)
    }

    /// The answer that was kept for this key, if Magento has not taken it away. `key`: all that the answer
    /// depends on: the address, the store, what the visitor has.
    pub async fn page(&self, key: &str) -> Option<String> {
        let kept = self.shared.as_ref()?.read(&[page_key(key)]).await;
        kept.unwrap_or_else(|problem| {
            tracing::warn!("the cache of Magento does not answer: {problem}");
            Vec::new()
        })
        .pop()
        .flatten()
    }

    /// Keeps an answer under the tags of what it is made of, see [`Tags::of`].
    pub async fn keep_page(&self, key: &str, value: String, tags: Vec<String>) {
        let Some(shared) = &self.shared else { return };
        let entry = magento_redis_cache::Entry {
            key: page_key(key),
            value,
            tags,
        };
        let seconds = self.options.cache_seconds.unwrap_or(3600);
        if let Err(problem) = shared.write(&[entry], seconds).await {
            tracing::warn!("the cache of Magento takes no entry: {problem}");
        }
    }

    /// What `load` gives for this key, from the memory when it is there.
    pub(crate) async fn by_key<T, F>(&self, key: &str, load: F) -> Result<std::sync::Arc<T>>
    where
        T: Send + Sync + 'static,
        F: std::future::Future<Output = Result<T>>,
    {
        self.cache.remember(key, self.memory(), load).await
    }

    /// A mark that is another one after Magento has saved a product, a category, a CMS page or block, a setting
    /// or an address, and after its indexers have run. One small query.
    pub async fn version(&self) -> Result<String> {
        let text = self.text_type();
        let latest = |column: &str, table: &str| {
            format!("(SELECT CAST(MAX({column}) AS {text}) FROM {table})")
        };
        let sql = format!(
            "SELECT {} AS products, {} AS categories, {} AS pages, {} AS blocks, {} AS settings, {} AS indexers,
                    {} AS addresses, (SELECT CAST(SUM(version_id) AS {text}) FROM mview_state) AS changes",
            latest("updated_at", "catalog_product_entity"),
            latest("updated_at", "catalog_category_entity"),
            latest("update_time", "cms_page"),
            latest("update_time", "cms_block"),
            latest("updated_at", "core_config_data"),
            latest("updated", "indexer_state"),
            latest("url_rewrite_id", "url_rewrite"),
        );
        let row = self.db.one(&sql, args! {}).await?.unwrap_or_default();
        Ok(serde_json::Value::Object(row).to_string())
    }

    /// Compares the memory with Magento and empties it when Magento has changed since the last call.
    /// `true`: it was emptied.
    pub async fn refresh(&self) -> Result<bool> {
        let now = self.version().await?;
        let before = self.version.lock().unwrap().replace(now.clone());
        let changed = before.is_some_and(|before| before != now);
        if changed {
            self.forget();
        }
        Ok(changed)
    }

    /// Keeps the memory true to Magento: [`Magento::refresh`] every `every`, for as long as the application runs.
    pub async fn watch(&self, every: Duration) {
        loop {
            match self.refresh().await {
                Ok(true) => tracing::info!("Magento has changed: the memory starts again"),
                Ok(false) => {}
                Err(problem) => {
                    // what cannot be compared is not trusted
                    tracing::warn!("the memory could not be compared with Magento: {problem}");
                    self.forget();
                }
            }
            tokio::time::sleep(every).await;
        }
    }

    /// Reads the whole catalog of a store view into the memory: every product with all that a page shows of it,
    /// the categories and the addresses. Gives the number of products.
    pub async fn warm(&self, store: &Store) -> Result<usize> {
        let rows = self
            .db
            .select(
                "SELECT product_id FROM catalog_product_website WHERE website_id = :website ORDER BY product_id",
                args! {website: store.website_id},
            )
            .await?;
        let ids: Vec<i64> = rows.iter().map(|row| row.int("product_id")).collect();
        let card = || {
            Some(Box::new(Parts {
                rating: true,
                ..Parts::default()
            }))
        };
        let everything = Parts {
            rating: true,
            tiers: true,
            gallery: true,
            reviews: true,
            categories: true,
            variants: card(),
            items: card(),
            related: card(),
            upsell: card(),
            crosssell: card(),
            ..Parts::default()
        };
        for some in ids.chunks(500) {
            self.products().load_any(some, store, &everything).await?;
            self.urls().of("product", some, store).await?;
        }
        let tree = self
            .categories()
            .load(&[store.root_category_id], store, 20, &[])
            .await?;
        let mut categories = Vec::new();
        let mut open: Vec<&Value> = tree.values().collect();
        while let Some(one) = open.pop() {
            categories.push(one.int("id"));
            open.extend(one["children"].as_array().into_iter().flatten());
        }
        self.urls().of("category", &categories, store).await?;
        Ok(ids.len())
    }

    /// How many ids of products, categories and their parts are in the memory.
    pub fn remembered(&self) -> usize {
        self.cache.size()
    }

    pub fn customers(&self) -> Customers<'_> {
        Customers(self)
    }
    pub fn stores(&self) -> Stores<'_> {
        Stores(self)
    }
    pub fn attributes(&self) -> Attributes<'_> {
        Attributes(self)
    }
    pub fn urls(&self) -> Urls<'_> {
        Urls(self)
    }
    pub fn prices(&self) -> Prices<'_> {
        Prices(self)
    }
    pub fn stock(&self) -> Stock<'_> {
        Stock(self)
    }
    pub fn images(&self) -> Images<'_> {
        Images(self)
    }
    pub fn categories(&self) -> Categories<'_> {
        Categories(self)
    }
    pub fn products(&self) -> Products<'_> {
        Products(self)
    }
    pub fn variants(&self) -> Variants<'_> {
        Variants(self)
    }
    pub fn reviews(&self) -> Reviews<'_> {
        Reviews(self)
    }
    pub fn cms(&self) -> Cms<'_> {
        Cms(self)
    }
    pub fn search(&self) -> CatalogSearch<'_> {
        CatalogSearch(self)
    }
    pub fn search_server(&self) -> SearchServer<'_> {
        SearchServer(self)
    }

    /// Forgets what was remembered of the settings, the stores and the attributes.
    pub fn forget(&self) {
        self.cache.clear();
    }

    /// The type to cast a value to text.
    pub(crate) fn text_type(&self) -> &'static str {
        match self.db.driver() {
            Driver::MySql => "CHAR",
            Driver::Postgres => "TEXT",
        }
    }

    pub(crate) async fn has_table(&self, name: &str) -> Result<bool> {
        let key = format!("table {name}");
        let found = self
            .cache
            .remember(&key, REMEMBERED, async {
                let schema = match self.db.driver() {
                    Driver::MySql => "DATABASE()",
                    Driver::Postgres => "CURRENT_SCHEMA()",
                };
                let sql = format!("SELECT 1 AS found FROM information_schema.tables WHERE table_schema = {schema} AND table_name = :name");
                Ok(!self.db.select(&sql, args! {name: name}).await?.is_empty())
            })
            .await?;
        Ok(*found)
    }
}

/// Names are saved with HTML entities: `Band&trade;` is `Band™`.
pub fn plain(value: &str) -> String {
    html_escape::decode_html_entities(value).into_owned()
}

/// Magento's public ids.
pub fn uid(value: impl ToString) -> String {
    base64::engine::general_purpose::STANDARD.encode(value.to_string())
}

/// The number of a public id.
pub fn id_of_uid(uid: &str) -> Option<i64> {
    let bytes = base64::engine::general_purpose::STANDARD.decode(uid).ok()?;
    String::from_utf8(bytes).ok()?.parse().ok()
}

/// The values in their order, each once.
pub fn unique<T: Clone + Eq + Hash>(values: impl IntoIterator<Item = T>) -> Vec<T> {
    let mut seen = HashSet::new();
    values
        .into_iter()
        .filter(|value| seen.insert(value.clone()))
        .collect()
}

/// The key of a whole answer in the cache: short, whatever the address is.
fn page_key(key: &str) -> String {
    use sha2::Digest;
    let hash = sha2::Sha256::digest(key.as_bytes());
    let hex: String = hash
        .iter()
        .take(16)
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!("page {hex}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_ids_and_lists() {
        assert_eq!(plain("Band&trade; &amp; more"), "Band™ & more");
        assert_eq!(
            (uid(42), id_of_uid("NDI="), id_of_uid("?")),
            ("NDI=".to_string(), Some(42), None)
        );
        assert_eq!(unique([3, 1, 3, 2, 1]), [3, 1, 2]);
    }
}
