//! A shop on Magento's data.
//!
//! The catalog is read from the database by the `magento` library, at the addresses that Magento gives its pages.
//! What changes something (the cart, the order, the login) is done by Magento itself through its GraphQL, so carts,
//! customers and orders are Magento's, with its rules, taxes and e-mails. Without `MAGENTO_GRAPHQL_URL` the shop is a catalog.
mod account_pages;
mod accounts;
mod cart_pages;
mod carts;
mod catalog;
mod checkout_pages;
mod content;
mod forms;
mod listing_query;
mod magento_api;
mod pages;
mod payments;
mod problem;
mod security;
mod view;
mod visit;
mod visitor;

pub use accounts::Accounts;
pub use carts::Carts;
pub use catalog::{Catalog, Route, Wanted};
pub use listing_query::Filters;
pub use magento_api::{MagentoApi, Who};
pub use payments::{Payment, Payments};
pub use problem::{Done, Problem};
pub use view::View;
pub use visit::Visit;
pub use visitor::Visitor;

use axum::extract::{Path, State};
use axum::http::header::{CACHE_CONTROL, CONTENT_TYPE};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use magento::Magento;
use std::sync::Arc;

#[derive(Debug, Clone)]
pub struct Settings {
    /// Magento's own GraphQL, `https://shop.example/graphql`: without it there is a catalog, but no cart and no login.
    pub magento_url: String,
    /// `https://shop.example`, for canonical links and the sitemap.
    pub public_url: String,
    /// The code of the store view; the default one without it.
    pub store: String,
    /// A folder with `templates/` and `static/` of your own.
    pub theme: String,
    /// Cookies only over HTTPS.
    pub secure_cookie: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Settings {
            magento_url: String::new(),
            public_url: String::new(),
            store: String::new(),
            theme: String::new(),
            secure_cookie: true,
        }
    }
}

impl Settings {
    /// `MAGENTO_GRAPHQL_URL`, `STOREFRONT_URL`, `STOREFRONT_STORE`, `STOREFRONT_THEME` and `STOREFRONT_SECURE_COOKIE=0`
    pub fn from_env() -> Self {
        let text = |name: &str| std::env::var(name).unwrap_or_default();
        Settings {
            magento_url: text("MAGENTO_GRAPHQL_URL"),
            public_url: text("STOREFRONT_URL").trim_end_matches('/').to_string(),
            store: text("STOREFRONT_STORE"),
            theme: text("STOREFRONT_THEME"),
            secure_cookie: text("STOREFRONT_SECURE_COOKIE") != "0",
        }
    }
}

/// Everything that a request needs. `carts` and `accounts` are `None` without Magento's address.
pub struct Shop {
    pub magento: Arc<Magento>,
    pub settings: Settings,
    pub catalog: Catalog,
    pub view: View,
    pub payments: Payments,
    pub carts: Option<Carts>,
    pub accounts: Option<Accounts>,
}

impl Shop {
    pub fn new(magento: Arc<Magento>, settings: Settings) -> Result<Arc<Shop>, String> {
        let api = (!settings.magento_url.is_empty())
            .then(|| Arc::new(MagentoApi::new(&settings.magento_url)));
        Ok(Self::with(magento, settings, api, Payments::offline())?)
    }

    /// `api`: who does what Magento has to do; `payments`: the ways to pay that this shop handles.
    pub fn with(
        magento: Arc<Magento>,
        settings: Settings,
        api: Option<Arc<MagentoApi>>,
        payments: Payments,
    ) -> Result<Arc<Shop>, String> {
        let theme =
            Some(std::path::Path::new(&settings.theme)).filter(|_| !settings.theme.is_empty());
        // without the key a customer would see the prices of guests and pay others
        let has_key = magento.options.crypt_key.is_some();
        Ok(Arc::new(Shop {
            catalog: Catalog::new(magento.clone()),
            view: View::new(theme)?,
            carts: api.clone().map(|api| Carts::new(api, magento.clone())),
            accounts: api.filter(|_| has_key).map(Accounts::new),
            payments,
            magento,
            settings,
        }))
    }
}

/// The pages of the shop. It takes every address that nothing else has: those are Magento's addresses.
pub fn router(shop: Arc<Shop>) -> Router {
    Router::new()
        .route("/", get(pages::home))
        .route("/catalogsearch/result", get(pages::search))
        .route("/catalogsearch/result/", get(pages::search))
        .route("/robots.txt", get(pages::robots))
        .route("/sitemap.xml", get(pages::sitemap))
        .route("/storefront/static/{*name}", get(file))
        .merge(cart_pages::routes())
        .merge(checkout_pages::routes())
        .merge(account_pages::routes())
        .fallback(pages::any_address)
        .layer(axum::middleware::from_fn_with_state(
            shop.clone(),
            visit::frame,
        ))
        .layer(axum::middleware::from_fn(security::guard))
        .with_state(shop)
}

/// A file of the theme. Its address changes with the file, so browsers keep it for a year.
async fn file(State(shop): State<Arc<Shop>>, Path(name): Path<String>) -> Response {
    match shop.view.file(&name) {
        Some(file) => (
            [
                (CONTENT_TYPE, file.kind),
                (CACHE_CONTROL, "public, max-age=31536000, immutable"),
            ],
            file.body.clone(),
        )
            .into_response(),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}
