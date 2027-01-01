//! The whole answer, kept in the Redis cache of Magento: a page of the shop or an answer of GraphQL is
//! made once and then given from there, until Magento saves a product or a category that it is made of
//! and takes it away. Only what is the same for every visitor is kept: a customer who is logged in, the
//! cart, the checkout and the account always get a fresh answer.

use axum::body::{to_bytes, Body, Bytes};
use axum::extract::{Request, State};
use axum::http::{header, request::Parts, HeaderMap, HeaderName, HeaderValue, Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use magento::{Magento, Tags};
use std::sync::Arc;

/// `x-rustgento-cache: HIT` on an answer from the cache, `MISS` on one that was made and kept.
const HEADER: &str = "x-rustgento-cache";
/// A question or an answer that is larger is not kept.
const LARGEST: usize = 2_000_000;
/// These always depend on the visitor.
const NEVER: [&str; 5] = ["/checkout", "/customer", "/static", "/api", "/health"];
/// These belong to one delivery of the answer, not to the answer.
const NOT_KEPT: [&str; 6] = [
    "set-cookie",
    "server-timing",
    "content-length",
    "transfer-encoding",
    "connection",
    HEADER,
];

pub async fn page_cache(
    State(shop): State<Arc<Magento>>,
    request: Request,
    next: Next,
) -> Response {
    if !shop.keeps_pages() {
        return next.run(request).await;
    }
    let (parts, body) = request.into_parts();
    let graphql = parts.uri.path() == "/graphql";
    let Ok(body) = to_bytes(body, LARGEST).await else {
        return StatusCode::PAYLOAD_TOO_LARGE.into_response();
    };
    let key = key(&parts, &body);
    let request = Request::from_parts(parts, Body::from(body));
    let Some(key) = key else {
        return next.run(request).await;
    };
    if let Some(kept) = shop.page(&key).await.and_then(|kept| from_kept(&kept)) {
        return kept;
    }
    let (response, tags) = Tags::of(next.run(request)).await;
    // what is made of nothing that Magento knows, Magento would never take away
    if tags.is_empty() || !same_for_everyone(&response) {
        return response;
    }
    let (mut parts, body) = response.into_parts();
    let Ok(body) = to_bytes(body, LARGEST).await else {
        return StatusCode::INTERNAL_SERVER_ERROR.into_response();
    };
    let text = std::str::from_utf8(&body).ok();
    if let Some(text) = text.filter(|text| !(graphql && has_errors(text))) {
        let kept = to_keep(&parts.headers, text);
        shop.keep_page(&key, kept, tags).await;
        parts
            .headers
            .insert(HEADER, HeaderValue::from_static("MISS"));
    }
    Response::from_parts(parts, Body::from(body))
}

/// All that the answer depends on, or `None` for what is not kept.
fn key(request: &Parts, body: &Bytes) -> Option<String> {
    let headers = &request.headers;
    let text = |name: &str| {
        headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .unwrap_or("")
    };
    let path = request.uri.path();
    let address = request
        .uri
        .path_and_query()
        .map_or(path, |address| address.as_str());
    if path == "/graphql" {
        let question = std::str::from_utf8(body).ok()?;
        let asks = request.method == Method::POST || request.method == Method::GET;
        // a customer gets the prices of the group, and a mutation changes something
        if !asks || headers.contains_key(header::AUTHORIZATION) || question.contains("mutation") {
            return None;
        }
        let (store, currency) = (text("store"), text("content-currency"));
        return Some(format!("graphql|{store}|{currency}|{address}|{question}"));
    }
    if request.method != Method::GET || NEVER.iter().any(|never| path.starts_with(never)) {
        return None;
    }
    // a customer who is logged in and a message for this visitor are not for everyone
    if cookie(headers, "token").is_some() || cookie(headers, "notice").is_some() {
        return None;
    }
    // the number in the cart is on the page
    let quantity = cookie(headers, "quantity").unwrap_or_default();
    // a piece of a page for HTMX has the address of the page, so it gets a key of its own
    let kind = if headers.contains_key("hx-request") {
        "piece"
    } else {
        "page"
    };
    Some(format!("{kind}|{}|{address}|{quantity}", text("host")))
}

fn cookie(headers: &HeaderMap, name: &str) -> Option<String> {
    let all = headers.get_all(header::COOKIE).into_iter();
    all.filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(';'))
        .filter_map(|one| one.trim().split_once('='))
        .find(|(known, value)| *known == name && !value.is_empty())
        .map(|(_, value)| value.to_string())
}

/// An answer that is right for the next visitor too.
fn same_for_everyone(response: &Response) -> bool {
    let headers = response.headers();
    // "private" is said to browsers: what a page has of the visitor is in the key. "no-store" is a piece
    // of a page for one visitor, or an answer for a customer.
    let browsers = headers
        .get(header::CACHE_CONTROL)
        .and_then(|value| value.to_str().ok());
    response.status() == StatusCode::OK
        && !headers.contains_key(header::SET_COOKIE)
        && !headers.contains_key(magento_graphql::LEFT)
        && !browsers.is_some_and(|value| value.contains("no-store"))
}

/// An answer of GraphQL that says what went wrong: the next one may be right.
fn has_errors(answer: &str) -> bool {
    let answer = serde_json::from_str::<serde_json::Value>(answer);
    answer.map_or(true, |answer| answer.get("errors").is_some())
}

/// The answer as it is kept: its text with its headers, as those of the shop's security.
fn to_keep(headers: &HeaderMap, text: &str) -> String {
    let kept = headers.iter().filter_map(|(name, value)| {
        let value = value.to_str().ok()?;
        (!NOT_KEPT.contains(&name.as_str())).then(|| [name.as_str(), value])
    });
    let kept: Vec<[&str; 2]> = kept.collect();
    serde_json::json!({"headers": kept, "body": text}).to_string()
}

fn from_kept(kept: &str) -> Option<Response> {
    let kept: serde_json::Value = serde_json::from_str(kept).ok()?;
    // only the headers that were kept: the type of the answer is one of them
    let mut response = Response::new(Body::from(kept["body"].as_str()?.to_string()));
    let headers = response.headers_mut();
    for header in kept["headers"].as_array()? {
        let name = HeaderName::from_bytes(header[0].as_str()?.as_bytes()).ok()?;
        headers.append(name, HeaderValue::from_str(header[1].as_str()?).ok()?);
    }
    headers.insert(HEADER, HeaderValue::from_static("HIT"));
    Some(response)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn asked(method: &str, address: &str, headers: &[(&str, &str)], body: &str) -> Option<String> {
        let mut request = Request::builder().method(method).uri(address);
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let (parts, _) = request.body(Body::empty()).unwrap().into_parts();
        key(&parts, &Bytes::from(body.to_string()))
    }

    #[test]
    fn only_what_is_the_same_for_every_visitor_is_kept() {
        let page = "/joust-duffle-bag.html";
        let guest = asked("GET", page, &[("host", "shop.test")], "");
        assert_eq!(
            guest.as_deref(),
            Some("page|shop.test|/joust-duffle-bag.html|")
        );
        let with_cart = asked("GET", page, &[("cookie", "cart=abc; quantity=2")], "");
        assert_eq!(with_cart.as_deref(), Some("page||/joust-duffle-bag.html|2"));
        assert_eq!(
            asked("GET", page, &[("cookie", "quantity=2; token=abc")], ""),
            None
        );
        assert_eq!(asked("GET", page, &[("cookie", "notice=Added")], ""), None);
        let piece = asked("GET", page, &[("hx-request", "true")], "");
        assert_eq!(piece.as_deref(), Some("piece||/joust-duffle-bag.html|"));
        assert_eq!(asked("POST", page, &[], ""), None);
        for never in [
            "/checkout/cart",
            "/customer/account",
            "/static/shop.css",
            "/api/products",
        ] {
            assert_eq!(asked("GET", never, &[], ""), None, "{never}");
        }
    }

    #[test]
    fn graphql_of_a_guest_is_kept_by_its_question_and_store() {
        let question = r#"{"query":"{ products(search: \"bag\") { total_count } }"}"#;
        let first = asked("POST", "/graphql", &[("store", "default")], question).unwrap();
        let other = asked("POST", "/graphql", &[("store", "german")], question).unwrap();
        assert_ne!(first, other);
        let customer = [("authorization", "Bearer abc")];
        assert_eq!(asked("POST", "/graphql", &customer, question), None);
        let mutation = r#"{"query":"mutation { createGuestCart { cart { id } } }"}"#;
        assert_eq!(asked("POST", "/graphql", &[], mutation), None);
        assert!(has_errors(
            r#"{"errors":[{"message":"Internal server error"}]}"#
        ));
        assert!(has_errors(
            r#"{"data":{"products":null},"errors":[{"message":"x"}]}"#
        ));
        assert!(has_errors("not json"));
        assert!(!has_errors(r#"{"data":{"products":{"total_count":3}}}"#));
    }

    #[test]
    fn an_answer_with_a_cookie_or_an_error_is_not_kept() {
        let answer = |status: StatusCode, header: Option<(&str, &str)>| {
            let mut response = (status, "ok").into_response();
            if let Some((name, value)) = header {
                let name = HeaderName::from_bytes(name.as_bytes()).unwrap();
                response
                    .headers_mut()
                    .insert(name, HeaderValue::from_str(value).unwrap());
            }
            same_for_everyone(&response)
        };
        assert!(answer(StatusCode::OK, None));
        assert!(!answer(StatusCode::NOT_FOUND, None));
        assert!(!answer(StatusCode::OK, Some(("set-cookie", "cart=abc"))));
        assert!(!answer(
            StatusCode::OK,
            Some(("x-rustgento-left", "mutation"))
        ));
        assert!(!answer(
            StatusCode::OK,
            Some(("cache-control", "private, no-store"))
        ));
        assert!(answer(
            StatusCode::OK,
            Some(("cache-control", "private, no-cache"))
        ));
    }

    #[test]
    fn a_kept_answer_comes_back_with_its_headers() {
        let mut headers = HeaderMap::new();
        for (name, value) in [
            ("content-type", "text/html; charset=utf-8"),
            ("cache-control", "private, no-cache"),
            ("content-security-policy", "default-src 'self'"),
            ("server-timing", "sql;dur=3"),
            ("content-length", "3"),
        ] {
            let name = HeaderName::from_bytes(name.as_bytes()).unwrap();
            headers.insert(name, HeaderValue::from_static(value));
        }
        let response = from_kept(&to_keep(&headers, "<p>")).unwrap();
        let again = response.headers();
        assert_eq!(again[header::CONTENT_TYPE], "text/html; charset=utf-8");
        assert_eq!(again[header::CACHE_CONTROL], "private, no-cache");
        assert_eq!(again["content-security-policy"], "default-src 'self'");
        assert_eq!(again[HEADER], "HIT");
        assert!(!again.contains_key("server-timing"));
        assert!(!again.contains_key("content-length"));
        assert!(from_kept("not json").is_none());
    }
}
