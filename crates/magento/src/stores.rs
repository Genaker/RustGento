use crate::{args, Error, Fields, Magento, Result, Row, REMEMBERED};
use std::collections::HashMap;
use std::sync::Arc;

/// A store view, with the customer group whose prices are shown.
#[derive(Debug, Clone, PartialEq)]
pub struct Store {
    pub store_id: i64,
    pub website_id: i64,
    pub group_id: i64,
    pub code: String,
    pub name: String,
    pub sort_order: i64,
    pub root_category_id: i64,
    pub group_code: String,
    pub group_name: String,
    pub website_code: String,
    pub website_name: String,
    /// The store view a visitor gets without choosing one.
    pub is_default: bool,
    /// The first store view of its store (group).
    pub is_default_of_group: bool,
    pub customer_group_id: i64,
}

type Settings = HashMap<(String, i64, String), Option<String>>;

const SYMBOLS: [(&str, &str); 9] = [
    ("USD", "$"),
    ("EUR", "€"),
    ("GBP", "£"),
    ("UAH", "UAH"),
    ("JPY", "¥"),
    ("CAD", "CA$"),
    ("AUD", "A$"),
    ("PLN", "PLN"),
    ("CHF", "CHF"),
];

/// Store views and the settings of the admin.
pub struct Stores<'a>(pub &'a Magento);

impl Stores<'_> {
    pub async fn all(&self) -> Result<Arc<Vec<Store>>> {
        let load = async {
            let rows = self
                .0
                .db
                .select(
                    "SELECT s.store_id, s.website_id, s.group_id, s.code, s.name, s.sort_order, g.root_category_id, g.default_store_id,
                            g.code AS group_code, g.name AS group_name, w.code AS website_code, w.name AS website_name,
                            w.default_group_id, w.is_default
                     FROM store s JOIN store_group g ON g.group_id = s.group_id JOIN store_website w ON w.website_id = s.website_id
                     WHERE s.is_active = 1 AND s.store_id > 0 ORDER BY s.sort_order, s.name",
                    args! {},
                )
                .await?;
            Ok(rows.iter().map(store).collect::<Vec<_>>())
        };
        self.0.cache.remember("stores", REMEMBERED, load).await
    }

    /// A store view by its code, the default one without it; `None` when there is no such.
    pub async fn get(&self, code: Option<&str>) -> Result<Option<Store>> {
        let all = self.all().await?;
        Ok(all
            .iter()
            .find(|store| code.map_or(store.is_default, |code| store.code == code))
            .cloned())
    }

    /// A setting of the store view, else of its website, else the default
    /// one. Settings of `app/etc/env.php` are not seen.
    pub async fn config(&self, path: &str, store: &Store) -> Result<Option<String>> {
        let settings = self.settings().await?;
        for (scope, id) in [
            ("stores", store.store_id),
            ("websites", store.website_id),
            ("default", 0),
        ] {
            if let Some(value) = settings.get(&(scope.to_string(), id, path.to_string())) {
                return Ok(value.clone());
            }
        }
        Ok(None)
    }

    pub async fn config_or(&self, path: &str, store: &Store, default: &str) -> Result<String> {
        Ok(self
            .config(path, store)
            .await?
            .unwrap_or_else(|| default.to_string()))
    }

    pub async fn is_on(&self, path: &str, store: &Store) -> Result<bool> {
        Ok(self.config(path, store).await?.as_deref() == Some("1"))
    }

    async fn settings(&self) -> Result<Arc<Settings>> {
        let load = async {
            let rows = self
                .0
                .db
                .select(
                    "SELECT scope, scope_id, path, value FROM core_config_data",
                    args! {},
                )
                .await?;
            Ok(rows
                .iter()
                .map(|row| {
                    (
                        (
                            row.text("scope").to_string(),
                            row.int("scope_id"),
                            row.text("path").to_string(),
                        ),
                        row.value("value").as_str().map(String::from),
                    )
                })
                .collect::<Settings>())
        };
        self.0.cache.remember("config", REMEMBERED, load).await
    }

    /// What the prices are shown in. Converted prices and prices with tax are not worked out.
    pub async fn currency(&self, store: &Store) -> Result<String> {
        let base = self
            .config_or("currency/options/base", store, "USD")
            .await?;
        if self
            .config_or("currency/options/default", store, "USD")
            .await?
            != base
        {
            return Err(Error::not_answered("converted prices"));
        }
        if self.config_or("tax/display/type", store, "1").await? != "1"
            || self
                .is_on("tax/calculation/price_includes_tax", store)
                .await?
        {
            return Err(Error::not_answered("prices with tax"));
        }
        Ok(base)
    }

    pub async fn symbol(&self, code: &str, store: &Store) -> Result<String> {
        let own = self
            .config("currency/options/customsymbol", store)
            .await?
            .unwrap_or_default();
        let own: serde_json::Value = serde_json::from_str(&own).unwrap_or_default();
        if let Some(symbol) = own.opt_text(code) {
            return Ok(symbol.to_string());
        }
        Ok(SYMBOLS
            .iter()
            .find(|(known, _)| *known == code)
            .map_or(code, |(_, symbol)| symbol)
            .to_string())
    }

    /// currency => how many of it one unit of `base` is
    pub async fn rates(&self, base: &str) -> Result<HashMap<String, f64>> {
        let rows = self
            .0
            .db
            .select(
                "SELECT currency_to, rate FROM directory_currency_rate WHERE currency_from = :base",
                args! {base: base},
            )
            .await?;
        Ok(rows
            .iter()
            .map(|row| (row.text("currency_to").to_string(), row.real("rate")))
            .collect())
    }
}

fn store(row: &Row) -> Store {
    let text = |name: &str| row.text(name).to_string();
    let first_of_group = row.int("store_id") == row.int("default_store_id");
    Store {
        store_id: row.int("store_id"),
        website_id: row.int("website_id"),
        group_id: row.int("group_id"),
        code: text("code"),
        name: text("name"),
        sort_order: row.int("sort_order"),
        root_category_id: row.int("root_category_id"),
        group_code: text("group_code"),
        group_name: text("group_name"),
        website_code: text("website_code"),
        website_name: text("website_name"),
        is_default: row.int("is_default") == 1
            && row.int("group_id") == row.int("default_group_id")
            && first_of_group,
        is_default_of_group: first_of_group,
        customer_group_id: 0,
    }
}
