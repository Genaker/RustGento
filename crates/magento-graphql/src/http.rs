//! `POST` or `GET /graphql`, as Magento has it.
use crate::{Failure, GraphQL, Visitor};
use axum::body::{Body, Bytes};
use axum::extract::{Query, State};
use axum::http::{header, HeaderMap, HeaderValue, Request, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use magento::{json, Magento, Value};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tower::ServiceExt;

/// The header that tells why a request was not answered here.
pub const LEFT: &str = "x-rustgento-left";

#[derive(Debug, Clone, Default)]
pub struct Options {
    /// Magento's own GraphQL: `https://shop.example/graphql`
    pub magento_url: Option<String>,
    /// Send what is not answered here to Magento, and give its answer.
    pub fallback: bool,
}

impl Options {
    /// `MAGENTO_GRAPHQL_URL` and `MAGENTO_FALLBACK=1`
    pub fn from_env() -> Self {
        Options {
            magento_url: std::env::var("MAGENTO_GRAPHQL_URL")
                .ok()
                .filter(|url| !url.is_empty()),
            fallback: std::env::var("MAGENTO_FALLBACK").is_ok_and(|value| value == "1"),
        }
    }
}

struct Server {
    graphql: GraphQL,
    options: Options,
    /// answers the queries that are not of Magento's schema, and shows the playground
    other: Option<Router>,
    http: reqwest::Client,
}

/// `/graphql` with Magento's schema. `other`: a router with its own `/graphql` for every query that is not valid in Magento's.
pub fn router(magento: Arc<Magento>, options: Options, other: Option<Router>) -> Router {
    let http = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .unwrap_or_default();
    let has_other = other.is_some();
    let server = Arc::new(Server {
        graphql: GraphQL::new(magento),
        options,
        other,
        http,
    });
    let mut router = Router::new().route(
        "/graphql",
        get(asked_in_the_address).post(asked_in_the_body),
    );
    if has_other {
        router = router.route("/playground", get(playground));
    }
    router.with_state(server)
}

async fn asked_in_the_body(
    State(server): State<Arc<Server>>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    match serde_json::from_slice::<Value>(&body) {
        Ok(request) if request.is_object() => server.respond(request, &headers).await,
        _ => errors(StatusCode::BAD_REQUEST, "The request is not JSON"),
    }
}

async fn asked_in_the_address(
    State(server): State<Arc<Server>>,
    headers: HeaderMap,
    Query(mut asked): Query<HashMap<String, String>>,
) -> Response {
    let Some(query) = asked.remove("query") else {
        return match &server.other {
            Some(other) => ask(other, Request::get("/graphql").body(Body::empty())).await,
            None => errors(StatusCode::OK, "Query is missing"),
        };
    };
    let variables = asked
        .remove("variables")
        .filter(|variables| !variables.is_empty());
    let Ok(variables) = variables.map_or(Ok(Value::Null), |variables| {
        serde_json::from_str::<Value>(&variables)
    }) else {
        return errors(StatusCode::BAD_REQUEST, "The request is not JSON");
    };
    server.respond(json!({"query": query, "variables": variables, "operationName": asked.remove("operationName")}), &headers).await
}

async fn playground(State(server): State<Arc<Server>>) -> Response {
    match &server.other {
        Some(other) => ask(other, Request::get("/playground").body(Body::empty())).await,
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

impl Server {
    async fn respond(&self, request: Value, headers: &HeaderMap) -> Response {
        let text = |name: &str| headers.get(name).and_then(|value| value.to_str().ok());
        let visitor = Visitor {
            store: text("store"),
            authorization: text("authorization"),
            currency: text("content-currency"),
        };
        match self.graphql.answer(&request, visitor).await {
            Ok(data) => {
                let mut response = json_response(StatusCode::OK, json!({"data": data}).to_string());
                if visitor.authorization.is_some() {
                    // a cache in front does not know the customer's group
                    response.headers_mut().insert(
                        header::CACHE_CONTROL,
                        HeaderValue::from_static("private, no-store"),
                    );
                }
                response
            }
            Err(Failure::Invalid(message)) => match &self.other {
                Some(other) => {
                    ask(
                        other,
                        Request::post("/graphql")
                            .header(header::CONTENT_TYPE, "application/json")
                            .body(Body::from(request.to_string())),
                    )
                    .await
                }
                None => errors(StatusCode::OK, &message),
            },
            Err(Failure::Left(reason)) => self.leave(&request, visitor, &reason).await,
            Err(Failure::Internal(problem)) => {
                // what went wrong inside stays in the log
                tracing::error!("GraphQL: {problem}");
                errors(StatusCode::OK, "Internal server error")
            }
        }
    }

    /// Magento's own answer when it is allowed, or an error without data.
    async fn leave(&self, request: &Value, visitor: Visitor<'_>, reason: &str) -> Response {
        let mut response = match self
            .options
            .magento_url
            .as_deref()
            .filter(|_| self.options.fallback)
        {
            Some(url) => self
                .ask_magento(url, request, visitor)
                .await
                .unwrap_or_else(|problem| {
                    tracing::warn!("Magento did not answer: {problem}");
                    errors(StatusCode::BAD_GATEWAY, "Magento did not answer")
                }),
            None => errors(StatusCode::OK, reason),
        };
        let reason =
            HeaderValue::from_str(reason).unwrap_or(HeaderValue::from_static("not answered"));
        response.headers_mut().insert(LEFT, reason);
        response
    }

    async fn ask_magento(
        &self,
        url: &str,
        request: &Value,
        visitor: Visitor<'_>,
    ) -> Result<Response, reqwest::Error> {
        let mut asked = self.http.post(url).json(request);
        for (name, value) in [
            ("Store", visitor.store),
            ("Authorization", visitor.authorization),
            ("Content-Currency", visitor.currency),
        ] {
            if let Some(value) = value {
                asked = asked.header(name, value);
            }
        }
        let answered = asked.send().await?;
        let status =
            StatusCode::from_u16(answered.status().as_u16()).unwrap_or(StatusCode::BAD_GATEWAY);
        Ok(json_response(status, answered.text().await?))
    }
}

async fn ask(other: &Router, request: axum::http::Result<Request<Body>>) -> Response {
    match request {
        Ok(request) => other.clone().oneshot(request).await.into_response(),
        Err(_) => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
    }
}

fn json_response(status: StatusCode, body: String) -> Response {
    (status, [(header::CONTENT_TYPE, "application/json")], body).into_response()
}

fn errors(status: StatusCode, message: &str) -> Response {
    json_response(
        status,
        json!({"errors": [{"message": message}]}).to_string(),
    )
}
