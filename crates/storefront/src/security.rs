//! Refuses forms that another site sends in the name of a visitor, and adds the security headers.
//!
//! The browser itself says where a request comes from (Sec-Fetch-Site, Origin), so the pages need no tokens in their forms.
use axum::extract::Request;
use axum::http::header::{
    HeaderName, CONTENT_SECURITY_POLICY, HOST, ORIGIN, REFERRER_POLICY, X_CONTENT_TYPE_OPTIONS,
};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};

/// The texts of the admin have styles inside, scripts come only from our own files.
const POLICY: &str = "default-src 'self'; script-src 'self'; form-action 'self'; style-src 'self' 'unsafe-inline'; img-src * data:; \
    media-src *; font-src 'self' data:; frame-src https:; object-src 'none'; base-uri 'self'; frame-ancestors 'self'";
const HEADERS: [(HeaderName, &str); 3] = [
    (X_CONTENT_TYPE_OPTIONS, "nosniff"),
    (REFERRER_POLICY, "strict-origin-when-cross-origin"),
    (CONTENT_SECURITY_POLICY, POLICY),
];

pub async fn guard(request: Request, next: Next) -> Response {
    let is_safe = matches!(
        *request.method(),
        Method::GET | Method::HEAD | Method::OPTIONS
    );
    if !is_safe && !is_own(request.headers()) {
        return (
            StatusCode::FORBIDDEN,
            "This form was sent from another site",
        )
            .into_response();
    }
    let mut response = next.run(request).await;
    for (name, value) in HEADERS {
        response
            .headers_mut()
            .entry(name)
            .or_insert(HeaderValue::from_static(value));
    }
    response
}

fn is_own(headers: &HeaderMap) -> bool {
    let text = |name: &HeaderName| headers.get(name).and_then(|value| value.to_str().ok());
    if let Some(site) = text(&HeaderName::from_static("sec-fetch-site")) {
        return site == "same-origin" || site == "none";
    }
    // an old browser, or no browser at all: that one has no cookies of a visitor
    match text(&ORIGIN) {
        None | Some("") => true,
        Some(origin) => origin.split_once("://").map(|(_, host)| host) == text(&HOST),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn headers(pairs: &[(&'static str, &'static str)]) -> HeaderMap {
        pairs
            .iter()
            .map(|(name, value)| {
                (
                    HeaderName::from_static(name),
                    HeaderValue::from_static(value),
                )
            })
            .collect()
    }

    #[test]
    fn a_form_of_another_site_is_not_ours() {
        assert!(is_own(&headers(&[("sec-fetch-site", "same-origin")])));
        assert!(is_own(&headers(&[("sec-fetch-site", "none")])));
        assert!(!is_own(&headers(&[
            ("sec-fetch-site", "cross-site"),
            ("origin", "http://shop.test"),
            ("host", "shop.test")
        ])));
        assert!(!is_own(&headers(&[("sec-fetch-site", "same-site")])));
        assert!(is_own(&headers(&[])));
        assert!(is_own(&headers(&[
            ("origin", "https://shop.test"),
            ("host", "shop.test")
        ])));
        assert!(!is_own(&headers(&[
            ("origin", "https://evil.test"),
            ("host", "shop.test")
        ])));
    }
}
