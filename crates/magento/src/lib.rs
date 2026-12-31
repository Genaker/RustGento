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
mod prices;
mod products;
mod reviews;
mod stock;
mod stores;
mod urls;
mod variants;

pub use attributes::{Attribute, Attributes, Entity};
pub use catalog_search::{CatalogSearch, Found, Search, SearchServer};
pub use categories::Categories;
pub use cms::Cms;
pub use customers::Customers;
pub use images::{Images, ROLES};
pub use prices::{money, Prices};
pub use products::{Parts, Products};
pub use reviews::Reviews;
pub use stock::Stock;
pub use stores::{Store, Stores};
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
        }
    }
}

pub struct Magento {
    pub db: Db,
    pub options: Options,
    cache: cache::Cache,
    http: reqwest::Client,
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
