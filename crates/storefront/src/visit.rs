//! One request to the shop: who asks, what for, and the answer in the frame of the shop.
use crate::problem::{Done, Problem};
use crate::view::with_query;
use crate::visitor::Visitor;
use crate::{Accounts, Carts, Shop, Who};
use axum::extract::{FromRequestParts, Query, Request, State};
use axum::http::header::{CACHE_CONTROL, CONTENT_TYPE, HOST, LOCATION};
use axum::http::request::Parts;
use axum::http::{HeaderMap, StatusCode, Uri};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use magento::{json, Error, Fields, Value};
use std::collections::BTreeMap;
use std::sync::Arc;

pub const LOGIN: &str = "/customer/account/login";
const HTML: &str = "text/html; charset=utf-8";

pub struct Visit {
    pub shop: Arc<Shop>,
    pub by: Visitor,
    pub path: String,
    pub query: BTreeMap<String, String>,
    /// The address of the shop, without a slash at the end.
    pub base: String,
    /// HTMX asks for a piece of the page.
    pub is_htmx: bool,
}

impl FromRequestParts<Arc<Shop>> for Visit {
    type Rejection = Problem;

    async fn from_request_parts(parts: &mut Parts, shop: &Arc<Shop>) -> Done<Visit> {
        Visit::new(shop, &parts.uri, &parts.headers).await
    }
}

impl Visit {
    pub async fn new(shop: &Arc<Shop>, uri: &Uri, headers: &HeaderMap) -> Done<Visit> {
        let text = |name: &str| headers.get(name).and_then(|value| value.to_str().ok());
        let base = match shop.settings.public_url.as_str() {
            "" => format!(
                "{}://{}",
                text("x-forwarded-proto").unwrap_or("http"),
                text(HOST.as_str()).unwrap_or("localhost")
            ),
            own => own.to_string(),
        };
        Ok(Visit {
            by: Visitor::of(shop, headers).await?,
            shop: shop.clone(),
            path: uri.path().to_string(),
            query: Query::<BTreeMap<String, String>>::try_from_uri(uri)
                .map(|query| query.0)
                .unwrap_or_default(),
            base,
            is_htmx: headers.contains_key("hx-request"),
        })
    }

    pub async fn page(self, name: &str, values: Value) -> Done {
        self.page_with(StatusCode::OK, name, values).await
    }

    /// A page in the frame of the shop: the menu, the footer and the message for the visitor.
    pub async fn page_with(mut self, status: StatusCode, name: &str, values: Value) -> Done {
        let (shop, store) = (self.shop.clone(), self.by.store.clone());
        let stores = shop.magento.stores();
        let currency = stores.currency(&store).await?;
        shop.view
            .learn(&currency, &stores.symbol(&currency, &store).await?);
        let shop_name = stores
            .config("general/store_information/name", &store)
            .await?
            .filter(|name| !name.is_empty())
            .unwrap_or(store.group_name.clone());
        let mut all = json!({
            "menu": *shop.catalog.menu(&store).await?,
            "footer": *shop.catalog.block("footer_links_block", &store).await?,
            "notice": self.by.notice(),
            "shop_name": shop_name,
            "language": stores.config_or("general/locale/code", &store, "en_US").await?.replace('_', "-"),
        });
        self.merge(&mut all, values);
        let html = shop.view.render(name, &all)?;
        Ok(self.by.finish(
            (
                status,
                [(CONTENT_TYPE, HTML), (CACHE_CONTROL, "private, no-cache")],
                html,
            )
                .into_response(),
        ))
    }

    /// A piece of a page, for HTMX.
    pub fn part(self, name: &str, values: Value) -> Done {
        let mut all = json!({});
        self.merge(&mut all, values);
        let html = self.shop.view.render(name, &all)?;
        Ok(self
            .by
            .finish(([(CONTENT_TYPE, HTML), (CACHE_CONTROL, "no-store")], html).into_response()))
    }

    fn merge(&self, all: &mut Value, values: Value) {
        let magento_url = self
            .shop
            .settings
            .magento_url
            .trim_end_matches('/')
            .trim_end_matches("/graphql");
        let common = json!({
            "visitor": {"token": self.by.token.is_some(), "quantity": self.by.quantity},
            "base": self.base, "path": self.path, "query": self.query,
            "has_cart": self.shop.carts.is_some(), "has_login": self.shop.accounts.is_some(), "magento_url": magento_url,
        });
        for (name, value) in [common, values]
            .into_iter()
            .filter_map(|one| one.as_object().cloned())
            .flatten()
        {
            all[name] = value;
        }
    }

    /// To another page, after a form.
    pub fn go(self, path: &str) -> Response {
        self.by
            .finish((StatusCode::SEE_OTHER, [(LOCATION, path)]).into_response())
    }

    pub fn redirect(self, status: StatusCode, path: &str) -> Response {
        self.by.finish((status, [(LOCATION, path)]).into_response())
    }

    /// This address with its parameters.
    pub fn here(&self) -> String {
        with_query(&self.path, &self.query)
    }

    pub fn who(&self) -> Who {
        Who {
            store: self.by.store.clone(),
            token: self.by.token.clone(),
        }
    }

    pub fn carts(&self) -> Done<&Carts> {
        self.shop.carts.as_ref().ok_or(Problem::NotFound)
    }

    pub fn accounts(&self) -> Done<&Accounts> {
        self.shop.accounts.as_ref().ok_or(Problem::NotFound)
    }

    pub async fn setting(&self, path: &str, default: &str) -> Done<String> {
        Ok(self
            .shop
            .magento
            .stores()
            .config_or(path, &self.by.store, default)
            .await?)
    }

    /// The cart, or `None` when there is none or it was already ordered.
    pub async fn cart(&mut self) -> Done<Option<Value>> {
        let Some(id) = self.by.cart_id.clone() else {
            return Ok(None);
        };
        let found = match self.carts()?.get(&id, &self.who()).await {
            Ok(cart) => Some(cart),
            Err(problem) if problem.is_gone() => None,
            Err(problem) => return Err(problem),
        };
        self.by.keep(found.as_ref());
        Ok(found)
    }

    /// Into the cart; into a new one when there is none any more.
    pub async fn add(&mut self, items: Vec<Value>) -> Done<Value> {
        let who = self.who();
        let id = match self.cart().await? {
            Some(cart) => cart.text("id").to_string(),
            None => self.carts()?.create(&who).await?,
        };
        let cart = self.carts()?.add(&id, items, &who).await?;
        self.by.keep(Some(&cart));
        Ok(cart)
    }

    pub async fn login(&mut self, email: &str, password: &str) -> Done<()> {
        let shop = self.shop.clone();
        let token = self
            .accounts()?
            .login(email, password, &self.by.store)
            .await?;
        let guest_cart = self.by.cart_id.clone();
        let store = match shop
            .magento
            .customers()
            .store_for(&self.by.store, Some(&format!("Bearer {token}")))
            .await
        {
            Err(Error::NotAnswered(reason)) => {
                tracing::error!("a token that Magento gave is not good here ({reason}): is MAGENTO_CRYPT_KEY the key of this Magento?");
                return Err(Problem::refused(
                    "Logging in does not work now. Please try again later.",
                ));
            }
            store => store?,
        };
        self.by.sign_in(&token, store);
        let (carts, who) = (self.carts()?, self.who());
        let cart = match guest_cart {
            Some(id) => match carts.merge(&id, &who).await {
                // the guest's cart is gone or cannot be merged
                Err(Problem::Refused { .. }) => carts.of_customer(&who).await?,
                merged => merged?,
            },
            None => carts.of_customer(&who).await?,
        };
        self.by.keep(Some(&cart));
        Ok(())
    }

    /// The browser forgets the token whatever Magento says.
    pub async fn logout(&mut self) {
        if let (Ok(accounts), true) = (self.accounts(), self.by.token.is_some()) {
            if let Err(problem) = accounts.logout(&self.who()).await {
                tracing::warn!("logout: {problem}");
            }
        }
        self.by.forget();
    }
}

/// Shows a problem as a page of the shop; when that is what broke, without the frame.
pub async fn frame(State(shop): State<Arc<Shop>>, request: Request, next: Next) -> Response {
    let (uri, headers) = (request.uri().clone(), request.headers().clone());
    let response = next.run(request).await;
    let Some(problem) = response.extensions().get::<Problem>().cloned() else {
        return response;
    };
    if problem.is_login() {
        return (StatusCode::SEE_OTHER, [(LOCATION, LOGIN)]).into_response();
    }
    let (title, text) = match &problem {
        Problem::NotFound => (
            "Page not found",
            "The page has moved, or it was never here.".to_string(),
        ),
        Problem::Refused { message, .. } => ("This did not work", message.clone()),
        Problem::Down(_) | Problem::NotAnswered(_) => {
            tracing::error!("{} {}: {problem}", uri.path(), problem.status());
            (
                "Back in a moment",
                "The shop cannot show this page now. Please try again.".to_string(),
            )
        }
    };
    let page = match Visit::new(&shop, &uri, &headers).await {
        Ok(visit) => {
            visit
                .page_with(
                    problem.status(),
                    "error.html",
                    json!({"title": title, "text": text}),
                )
                .await
        }
        Err(problem) => Err(problem),
    };
    page.unwrap_or_else(|broken| {
        tracing::error!("the error page: {broken}");
        (
            problem.status(),
            [(CONTENT_TYPE, HTML)],
            format!(
                "<!doctype html><title>{title}</title><h1>{title}</h1><p>{}</p>",
                html_escape::encode_text(&text)
            ),
        )
            .into_response()
    })
}
