//! REST/GraphQL server binary: connect to the database, build the router (REST
//! under `/api`, GraphQL at `/graphql`, both timing-instrumented), and serve.

mod page_cache;

use std::net::SocketAddr;
use std::sync::Arc;

/// The answers are built from many small JSON values; this allocator gives and takes them back
/// faster than the system's.
#[global_allocator]
static ALLOCATOR: mimalloc::MiMalloc = mimalloc::MiMalloc;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt::init();
    config::load_dotenv();

    let db_config = config::DatabaseConfig::from_env()?;
    let pool = db_config.build_pool().await?;
    tracing::info!("connected to {db_config}");

    let rest_state = api_rest::state::AppState::new(pool.clone()).await?;

    let graphql_context = api_graphql::context::GraphQLContext {
        pool,
        product_cache: Arc::new(repository::FlatCache::new()),
        category_cache: Arc::new(repository::FlatCache::new()),
        product_code_map: Arc::new(
            repository::product_db::load_attribute_code_map(&rest_state.pool).await?,
        ),
        category_meta: Arc::new(
            repository::category_db::load_attribute_meta(&rest_state.pool).await?,
        ),
        product_flat_cache_enabled: rest_state.product_flat_cache_enabled,
    };

    // Realtime endpoints: mounted at /api/realtime but, as a deliberate
    // simplification, outside the standard basic/key `/api` auth layer --
    // wiring one shared auth middleware across independent crates with
    // different `State` types isn't worth it here, since the endpoints'
    // actual distinguishing feature is their own HMAC gate (skipped
    // entirely when MAGENTO_CRYPT_KEY is unset).
    let realtime_state = api_realtime::RealtimeState {
        pool: rest_state.pool.clone(),
        crypt_key: std::env::var("MAGENTO_CRYPT_KEY").unwrap_or_default(),
    };
    let realtime_router =
        axum::Router::new().nest("/api/realtime", api_realtime::router(realtime_state));

    // `/graphql` is Magento's schema, answered from the database by the
    // `magento` library. A query that is not valid in Magento's schema goes
    // to RustGento's own schema, as before.
    let mut shop = magento::Magento::new(rest_state.pool.clone(), magento::Options::from_env());
    cache_of_magento(&mut shop).await;
    let shop = Arc::new(shop);
    let cached = shop.clone();
    memory(shop.clone());
    let graphql_router = magento_graphql::router(
        shop.clone(),
        magento_graphql::Options::from_env(),
        Some(api_graphql::router(graphql_context)),
    );

    // The shop itself, at the root: catalog and search from the database,
    // cart, checkout and account through Magento. `STOREFRONT=classic` keeps
    // the first, catalog-only pages of the `web` crate instead.
    let pages = if std::env::var("STOREFRONT").is_ok_and(|which| which == "classic") {
        web::router(web::WebState::new(rest_state.pool.clone()).await?)
    } else {
        let settings = storefront::Settings::from_env();
        storefront::router(storefront::Shop::new(shop, settings).map_err(anyhow::Error::msg)?)
    };
    let web_router = pages.nest_service("/static", tower_http::services::ServeDir::new("assets"));

    // GraphQL is mounted unauthenticated at the root, sitting outside the
    // `/api` auth group. All these routers are already fully-stated
    // (`Router<()>`), so they merge cleanly despite coming from independent
    // crates with their own state types.
    let shop_router = graphql_router
        .merge(web_router)
        .layer(axum::middleware::from_fn_with_state(
            cached,
            page_cache::page_cache,
        ))
        .layer(axum::middleware::from_fn(timing));
    let app = api_rest::build_router(rest_state)
        .merge(realtime_router)
        .merge(shop_router);

    let port = config::app_port();
    let addr = SocketAddr::from(([0, 0, 0, 0], port));
    tracing::info!("gogento-rust server listening on :{port}");

    let listener = tokio::net::TcpListener::bind(addr).await?;
    axum::serve(listener, app).await?;

    Ok(())
}

/// `Server-Timing` on `/graphql` and on the pages of the shop: how long the
/// database, the search engine and Magento took, and Rust itself. With
/// `RUSTGENTO_PROFILE=1` the header `x-rustgento-parts` lists every query.
async fn timing(
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let started = std::time::Instant::now();
    let (mut response, parts) = magento::Meter::of(magento::Kept::during(next.run(request))).await;
    let header = magento::server_timing(&parts, started.elapsed());
    let headers = response.headers_mut();
    if let Ok(value) = header.parse() {
        headers.insert("server-timing", value);
    }
    if std::env::var("RUSTGENTO_PROFILE").is_ok_and(|on| on == "1") {
        let list: Vec<String> = parts
            .iter()
            .map(|part| {
                let ms = part.time.as_secs_f64() * 1000.0;
                format!("{ms:.1} {} {}", part.kind, part.what)
            })
            .collect();
        let list: String = list
            .join(" | ")
            .chars()
            .filter(|sign| sign.is_ascii() && !sign.is_ascii_control())
            .take(7000)
            .collect();
        if let Ok(value) = list.parse() {
            headers.insert("x-rustgento-parts", value);
        }
    }
    response
}

/// `MAGENTO_CACHE_REDIS=redis://host:6379/0`: the Redis cache of Magento. With
/// it whole answers are kept there, see `page_cache`, under Magento's tags,
/// and Magento itself takes away the answers of what it has changed. `MAGENTO_CACHE_PREFIX`: `id_prefix` of Magento's
/// app/etc/env.php; `MAGENTO_CACHE_FORMAT`: `symfony` (default) or `zend`.
async fn cache_of_magento(shop: &mut magento::Magento) {
    let setting = |name: &str| std::env::var(name).ok().filter(|value| !value.is_empty());
    let Some(url) = setting("MAGENTO_CACHE_REDIS") else {
        return;
    };
    let prefix = setting("MAGENTO_CACHE_PREFIX").unwrap_or_default();
    let format = setting("MAGENTO_CACHE_FORMAT").unwrap_or_else(|| "symfony".to_string());
    match shop.use_cache_of_magento(&url, &prefix, &format).await {
        Ok(()) => tracing::info!("whole answers are kept in the Redis cache of Magento"),
        Err(problem) => tracing::warn!("the Redis cache of Magento is not used: {problem}"),
    }
}

/// Keeps the catalog in the memory of the application true to Magento, and
/// with `MAGENTO_MEMORY_WARM=1` reads the whole catalog into it at the start.
/// `MAGENTO_MEMORY_CHECK_SECONDS` (0: not at all): how often the database is
/// asked whether Magento has changed, for a shop whose Magento has no Redis
/// cache.
fn memory(shop: Arc<magento::Magento>) {
    if shop.memory().is_zero() {
        return;
    }
    let number = |name: &str, or: u64| {
        let value = std::env::var(name).ok();
        value.and_then(|value| value.parse().ok()).unwrap_or(or)
    };
    let every = number("MAGENTO_MEMORY_CHECK_SECONDS", 0);
    if every > 0 {
        let shop = shop.clone();
        tokio::spawn(async move { shop.watch(std::time::Duration::from_secs(every)).await });
    }
    if number("MAGENTO_MEMORY_WARM", 0) == 1 {
        tokio::spawn(async move {
            let started = std::time::Instant::now();
            let store = match shop.stores().get(None).await {
                Ok(Some(store)) => store,
                _ => return tracing::warn!("the memory is not filled: no default store view"),
            };
            match shop.warm(&store).await {
                Ok(products) => tracing::info!(
                    "{products} products are in the memory after {:.1} s, {} ids in all",
                    started.elapsed().as_secs_f64(),
                    shop.remembered()
                ),
                Err(problem) => tracing::warn!("the memory is not filled: {problem}"),
            }
        });
    }
}
