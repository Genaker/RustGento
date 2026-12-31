//! Reads the same Magento store from MySQL and from Postgres and expects the
//! same answers. Needs both databases, and is skipped without them:
//!
//!     COMPARE_MYSQL_URL=mysql://user:pass@host:3306/magento
//!     COMPARE_POSTGRES_URL=postgres://user:pass@host:5432/magento
//!
//! The import test writes to both, so it also asks for `COMPARE_IMPORT=1`:
//! give it copies.

use api_graphql::context::GraphQLContext;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use base64::Engine;
use database::Db;
use http_body_util::BodyExt;
use import::{import_products, import_products_pg, ImportOptions, PgWriteMode};
use repository::{category_db, product_db, FlatCache};
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;
use tower::ServiceExt;

async fn databases() -> Option<[Db; 2]> {
    let (Ok(mysql), Ok(postgres)) = (
        std::env::var("COMPARE_MYSQL_URL"),
        std::env::var("COMPARE_POSTGRES_URL"),
    ) else {
        eprintln!("skipped: COMPARE_MYSQL_URL and COMPARE_POSTGRES_URL are not set");
        return None;
    };
    let mut pools = Vec::new();
    for url in [mysql, postgres] {
        pools.push(
            Db::connect(&url, Duration::from_secs(5))
                .await
                .unwrap_or_else(|e| panic!("cannot connect: {e}")),
        );
    }
    let pools: [Db; 2] = pools.try_into().ok().unwrap();
    assert_eq!(
        pools.each_ref().map(|p| p.driver().name()),
        ["MySQL", "Postgres"]
    );
    Some(pools)
}

/// All routes of the server on one database, without its caches.
async fn server(pool: &Db) -> Router {
    let rest = api_rest::state::AppState {
        product_flat_cache_enabled: false,
        ..api_rest::state::AppState::new(pool).await.unwrap()
    };
    let graphql = GraphQLContext {
        pool: pool.clone(),
        product_cache: Arc::new(FlatCache::new()),
        category_cache: Arc::new(FlatCache::new()),
        product_code_map: Arc::new(product_db::load_attribute_code_map(pool).await.unwrap()),
        category_meta: Arc::new(category_db::load_attribute_meta(pool).await.unwrap()),
        product_flat_cache_enabled: false,
    };
    let realtime = api_realtime::RealtimeState {
        pool: pool.clone(),
        crypt_key: String::new(),
    };
    api_rest::build_router(rest)
        .merge(api_graphql::router(graphql))
        .nest("/api/realtime", api_realtime::router(realtime))
        .merge(web::router(web::WebState::new(pool).await.unwrap()))
}

async fn send(
    server: &Router,
    method: &str,
    uri: &str,
    body: Option<&Value>,
) -> (StatusCode, String) {
    let request = Request::builder()
        .method(method)
        .uri(uri)
        .header("Authorization", basic_auth())
        .header("Content-Type", "application/json")
        .body(body.map_or(Body::empty(), |b| Body::from(b.to_string())))
        .unwrap();
    let response = server.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8(bytes.to_vec()).unwrap())
}

/// The credentials the server reads from the environment, `:` when unset.
fn basic_auth() -> String {
    let [user, pass] = ["API_USER", "API_PASS"].map(|name| std::env::var(name).unwrap_or_default());
    format!(
        "Basic {}",
        base64::engine::general_purpose::STANDARD.encode(format!("{user}:{pass}"))
    )
}

/// Removes what differs between two installations of the same store: when it
/// was installed and in which order the products were put into categories.
fn normalized(value: &mut Value) {
    match value {
        Value::Object(map) => {
            for key in ["created_at", "updated_at", "request_duration_ms"] {
                map.remove(key);
            }
            if let Some(Value::Array(ids)) = map.get_mut("category_ids") {
                ids.sort_by_key(|id| id.to_string());
            }
            map.values_mut().for_each(normalized);
        }
        Value::Array(items) => items.iter_mut().for_each(normalized),
        _ => {}
    }
}

#[derive(Default)]
struct Comparison {
    compared: usize,
    different: Vec<String>,
}

impl Comparison {
    fn add(&mut self, what: &str, mysql: String, postgres: String) {
        self.compared += 1;
        if mysql != postgres {
            let at = mysql
                .bytes()
                .zip(postgres.bytes())
                .take_while(|(a, b)| a == b)
                .count()
                .saturating_sub(40);
            let part = |s: &str| {
                String::from_utf8_lossy(s.as_bytes().get(at..).unwrap_or_default())
                    .chars()
                    .take(200)
                    .collect::<String>()
            };
            self.different.push(format!(
                "{what}\n  MySQL    {}\n  Postgres {}",
                part(&mysql),
                part(&postgres)
            ));
        }
    }

    async fn request(
        &mut self,
        servers: &[Router; 2],
        uri: &str,
        body: Option<Value>,
    ) -> StatusCode {
        let method = if body.is_some() { "POST" } else { "GET" };
        let mut answers = Vec::new();
        for server in servers {
            let (status, text) = send(server, method, uri, body.as_ref()).await;
            assert!(!status.is_server_error(), "{uri}: {status} {text}");
            let text = match serde_json::from_str::<Value>(&text) {
                Ok(mut json) => {
                    assert!(json.get("errors").is_none(), "{uri}: {text}");
                    normalized(&mut json);
                    json.to_string()
                }
                Err(_) => text,
            };
            answers.push((status, text));
        }
        let status = answers[0].0;
        let [mysql, postgres] = [0, 1].map(|i| format!("{} {}", answers[i].0, answers[i].1));
        self.add(
            &format!("{uri} {}", body.unwrap_or_default()),
            mysql,
            postgres,
        );
        status
    }

    fn finish(self, what: &str) {
        println!(
            "{what}: {} compared, {} different",
            self.compared,
            self.different.len()
        );
        assert!(self.compared > 0, "{what}: nothing to compare");
        let first = self
            .different
            .iter()
            .take(5)
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            self.different.is_empty(),
            "{what}: {} of {} differ\n{first}",
            self.different.len(),
            self.compared
        );
    }
}

async fn ids_and_skus(pool: &Db) -> (Vec<u64>, Vec<String>) {
    let ids = pool
        .query("SELECT entity_id FROM catalog_product_entity ORDER BY entity_id")
        .fetch_scalars()
        .await
        .unwrap();
    let skus = pool
        .query("SELECT sku FROM catalog_product_entity ORDER BY entity_id")
        .fetch_scalars()
        .await
        .unwrap();
    (ids, skus)
}

async fn category_ids(pool: &Db) -> Vec<u64> {
    pool.query("SELECT entity_id FROM catalog_category_entity ORDER BY entity_id")
        .fetch_scalars()
        .await
        .unwrap()
}

#[tokio::test]
async fn rest_answers_are_the_same() {
    let Some(pools) = databases().await else {
        return;
    };
    let servers = [server(&pools[0]).await, server(&pools[1]).await];
    let mut comparison = Comparison::default();

    for uri in [
        "/health",
        "/api/products",
        "/api/products?limit=7",
        "/api/products/flat",
        "/api/products/full?store_id=1&limit=100",
        "/api/products/0",
        "/api/categories",
        "/api/categories/full",
        "/api/category/tree",
        "/api/category/0",
    ] {
        comparison.request(&servers, uri, None).await;
    }
    for id in ids_and_skus(&pools[0]).await.0 {
        let status = comparison
            .request(&servers, &format!("/api/products/{id}"), None)
            .await;
        assert_eq!(status, StatusCode::OK);
    }
    for id in category_ids(&pools[0]).await {
        comparison
            .request(&servers, &format!("/api/category/{id}"), None)
            .await;
        comparison
            .request(&servers, &format!("/api/category/{id}/flat"), None)
            .await;
    }
    comparison.finish("REST");
}

#[tokio::test]
async fn realtime_answers_are_the_same() {
    let Some(pools) = databases().await else {
        return;
    };
    let servers = [server(&pools[0]).await, server(&pools[1]).await];
    let mut comparison = Comparison::default();

    let encoded = |sku: &str| sku.bytes().map(|b| format!("%{b:02X}")).collect::<String>();
    for sku in ids_and_skus(&pools[0]).await.1 {
        for endpoint in ["price", "stock", "price-inventory"] {
            comparison
                .request(
                    &servers,
                    &format!("/api/realtime/{endpoint}?sku={}", encoded(&sku)),
                    None,
                )
                .await;
        }
        // MySQL finds a SKU whatever its case is.
        comparison
            .request(
                &servers,
                &format!("/api/realtime/stock?sku={}", encoded(&sku.to_lowercase())),
                None,
            )
            .await;
    }
    comparison.finish("realtime");
}

#[tokio::test]
async fn graphql_answers_are_the_same() {
    let Some(pools) = databases().await else {
        return;
    };
    let servers = [server(&pools[0]).await, server(&pools[1]).await];
    let mut comparison = Comparison::default();

    const PRODUCT: &str = "{entity_id sku name price final_price url_key image short_description description is_in_stock qty type_id category_ids media_gallery{value_id value media_type disabled}}";
    const MAGENTO_PRODUCT: &str =
        "{items{__typename uid sku name url_key} total_count page_info{total_pages}}";
    let mut queries = vec![
        format!("{{products(pageSize: 100000) {{items{PRODUCT} total_count page_info{{total_pages}}}}}}"),
        format!("{{products(pageSize: 9, currentPage: 3) {{items{PRODUCT} total_count page_info{{total_pages}}}}}}"),
        format!("{{magentoProducts(pageSize: 100000) {MAGENTO_PRODUCT}}}"),
        "{categories{entity_id name}}".to_string(),
        "{categoryTree{entity_id name}}".to_string(),
    ];
    for id in category_ids(&pools[0]).await {
        queries.push(format!("{{category(id: \"{id}\") {{entity_id name}}}}"));
    }
    for query in queries {
        comparison
            .request(&servers, "/graphql", Some(json!({ "query": query })))
            .await;
    }
    comparison.finish("GraphQL");
}

#[tokio::test]
async fn storefront_pages_are_the_same() {
    let Some(pools) = databases().await else {
        return;
    };
    let servers = [server(&pools[0]).await, server(&pools[1]).await];
    let mut comparison = Comparison::default();

    let mut pages = Vec::new();
    for (server, driver) in servers.iter().zip(["MySQL", "Postgres"]) {
        let (status, html) = send(server, "GET", "/", None).await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            html.contains(&format!(">{driver}</span>")),
            "the home page names the database"
        );
        pages.push(html.replace(&format!(">{driver}</span>"), "></span>"));
    }
    let [mysql, postgres] = pages.try_into().unwrap();
    comparison.add("/", mysql, postgres);

    for id in category_ids(&pools[0]).await {
        comparison
            .request(&servers, &format!("/category/{id}"), None)
            .await;
        comparison
            .request(&servers, &format!("/category/{id}?p=2&limit=5"), None)
            .await;
    }
    for q in [
        "bag",
        "BAG",
        "yoga",
        "100%25",
        "a_b",
        "%5C",
        "o%27neil",
        "sample-sku",
        "nothing+like+this",
    ] {
        comparison
            .request(&servers, &format!("/search?q={q}"), None)
            .await;
        comparison
            .request(&servers, &format!("/search?q={q}&p=2&limit=5"), None)
            .await;
    }
    comparison.finish("storefront");
}

const PREFIX: &str = "RUSTGENTO-COMPARE-";
const COLUMNS: &str = "sku,type_id,name,url_key,description,short_description,status,visibility,price,special_price,special_from_date,weight,color,\
    qty,is_in_stock,min_qty,manage_stock,price_index,tier_prices,categories,image,configurable_attributes,configurable_variations";

/// `run` changes the values, so that a second import updates every product.
fn import_csv(run: u32) -> String {
    let mut csv = format!("{COLUMNS}\n");
    for i in 0..600u32 {
        let price = f64::from(i * 7 + run) / 3.0;
        let special = if i % 3 == 0 {
            format!("{:.2}", price / 2.0)
        } else {
            String::new()
        };
        let special_from = if i % 3 == 0 {
            format!("2026-0{run}-15 10:20:30")
        } else {
            String::new()
        };
        let color = if i % 4 == 0 {
            (100 + run).to_string()
        } else {
            String::new()
        };
        csv.push_str(&format!(
            "{PREFIX}{i:04},simple,\"Товар \"\"{i}\"\", run {run}\",rustgento-compare-{i},\"<p>It's {i}\\{run} % _ ’ 😀</p>\n<p>two lines</p>\",\
             ,{status},4,{price:.4},{special},{special_from},{weight:.3},{color},\
             {qty}.5,{in_stock},{run},1,{price:.4},all:{run}5:{price:.2}|1:10:7.505,\"Default Category/RustGento Compare/Sub {sub}\",/r/g/{i}-{run}.jpg,,\n",
            status = 1 + i % 2,
            weight = f64::from(i) / 8.0,
            qty = i * run,
            in_stock = u32::from(i % 5 != 0),
            sub = i % 7,
        ));
    }
    // The same SKU twice in a file: the last row wins.
    csv.push_str(&format!("{PREFIX}0001,simple,Repeated {run},rustgento-compare-1,,,1,4,5.5,,,1,,3,1,0,1,5.5,all:{run}5:4.44,,,,\n"));
    csv.push_str(&format!(
        "{PREFIX}CONF,configurable,Configurable {run},rustgento-compare-conf,,,1,4,,,,,,0,1,0,1,,,,,color,\"{PREFIX}0001,{PREFIX}0002,{PREFIX}000{}\"\n",
        2 + run
    ));
    csv
}

/// The rows of the imported products in every table the importer writes, with
/// SKUs, codes and names in place of ids that the two databases give out.
async fn imported_rows(pool: &Db) -> Vec<(&'static str, Vec<String>)> {
    let value_rows = |table: &str| {
        format!(
            "SELECT CONCAT_WS('|', e.sku, a.attribute_code, v.store_id, COALESCE(CONCAT(v.value, ''), 'NULL')) FROM catalog_product_entity_{table} v \
             JOIN catalog_product_entity e ON e.entity_id = v.entity_id JOIN eav_attribute a ON a.attribute_id = v.attribute_id WHERE e.sku LIKE ?"
        )
    };
    let queries = [
        ("entity", "SELECT CONCAT_WS('|', sku, type_id, attribute_set_id, has_options, required_options) FROM catalog_product_entity e WHERE sku LIKE ?".to_string()),
        ("varchar", value_rows("varchar")),
        ("int", value_rows("int")),
        ("decimal", value_rows("decimal")),
        ("text", value_rows("text")),
        ("datetime", value_rows("datetime")),
        (
            "stock",
            "SELECT CONCAT_WS('|', e.sku, s.stock_id, s.website_id, s.qty, s.is_in_stock, s.manage_stock, s.use_config_manage_stock, s.min_qty, s.min_sale_qty, s.max_sale_qty) \
             FROM cataloginventory_stock_item s JOIN catalog_product_entity e ON e.entity_id = s.product_id WHERE e.sku LIKE ?"
                .to_string(),
        ),
        (
            "price index",
            "SELECT CONCAT_WS('|', e.sku, p.customer_group_id, p.website_id, p.tax_class_id, p.price, p.final_price, p.min_price, p.max_price) \
             FROM catalog_product_index_price p JOIN catalog_product_entity e ON e.entity_id = p.entity_id WHERE e.sku LIKE ?"
                .to_string(),
        ),
        (
            "tier price",
            "SELECT CONCAT_WS('|', e.sku, t.all_groups, t.customer_group_id, t.qty, t.value, t.website_id) \
             FROM catalog_product_entity_tier_price t JOIN catalog_product_entity e ON e.entity_id = t.entity_id WHERE e.sku LIKE ?"
                .to_string(),
        ),
        (
            "category",
            "SELECT CONCAT_WS('|', e.sku, n.value, c.level, c.position, c.children_count, l.position) FROM catalog_category_product l \
             JOIN catalog_product_entity e ON e.entity_id = l.product_id JOIN catalog_category_entity c ON c.entity_id = l.category_id \
             JOIN catalog_category_entity_varchar n ON n.entity_id = c.entity_id \
             JOIN eav_attribute a ON a.attribute_id = n.attribute_id AND a.attribute_code = 'name' WHERE e.sku LIKE ?"
                .to_string(),
        ),
        (
            "gallery",
            "SELECT CONCAT_WS('|', e.sku, g.attribute_id, g.value, g.media_type, g.disabled) FROM catalog_product_entity_media_gallery g \
             JOIN catalog_product_entity_media_gallery_value_to_entity l ON l.value_id = g.value_id JOIN catalog_product_entity e ON e.entity_id = l.entity_id WHERE e.sku LIKE ?"
                .to_string(),
        ),
        (
            "configurable link",
            "SELECT CONCAT_WS('|', p.sku, e.sku) FROM catalog_product_super_link l JOIN catalog_product_entity e ON e.entity_id = l.product_id \
             JOIN catalog_product_entity p ON p.entity_id = l.parent_id WHERE p.sku LIKE ?"
                .to_string(),
        ),
        (
            "configurable attribute",
            "SELECT CONCAT_WS('|', e.sku, a.attribute_code, s.position) FROM catalog_product_super_attribute s \
             JOIN catalog_product_entity e ON e.entity_id = s.product_id JOIN eav_attribute a ON a.attribute_id = s.attribute_id WHERE e.sku LIKE ?"
                .to_string(),
        ),
    ];
    let mut result = Vec::new();
    for (name, sql) in queries {
        let mut rows: Vec<String> = pool
            .query(sql)
            .bind(&format!("{PREFIX}%"))
            .fetch_scalars()
            .await
            .unwrap_or_else(|e| panic!("{name}: {e}"));
        rows.sort_unstable();
        result.push((name, rows));
    }
    result
}

async fn remove_imported(pool: &Db) {
    pool.query(
        "DELETE FROM catalog_product_entity_media_gallery WHERE value_id IN (SELECT l.value_id \
         FROM catalog_product_entity_media_gallery_value_to_entity l JOIN catalog_product_entity e ON e.entity_id = l.entity_id WHERE e.sku LIKE ?)",
    )
    .bind(&format!("{PREFIX}%"))
    .execute()
    .await
    .unwrap();
    for table in ["cataloginventory_stock_item", "catalog_product_index_price"] {
        let id = if table == "cataloginventory_stock_item" {
            "product_id"
        } else {
            "entity_id"
        };
        pool.query(format!("DELETE FROM {table} WHERE {id} IN (SELECT entity_id FROM catalog_product_entity WHERE sku LIKE ?)"))
            .bind(&format!("{PREFIX}%"))
            .execute()
            .await
            .unwrap();
    }
    pool.query("DELETE FROM catalog_product_entity WHERE sku LIKE ?")
        .bind(&format!("{PREFIX}%"))
        .execute()
        .await
        .unwrap();
    pool.query("DELETE FROM catalog_category_entity WHERE entity_id IN (SELECT entity_id FROM catalog_category_entity_varchar WHERE value LIKE 'Sub _' OR value = 'RustGento Compare')")
        .execute()
        .await
        .unwrap();
}

#[tokio::test]
async fn writes_store_the_same_rows() {
    let Some(pools) = databases().await else {
        return;
    };
    if std::env::var("COMPARE_IMPORT").is_err() {
        eprintln!("skipped: COMPARE_IMPORT is not set, and this test writes to both databases");
        return;
    }

    for write_mode in [PgWriteMode::Insert, PgWriteMode::Copy] {
        for pool in &pools {
            remove_imported(pool).await;
        }
        for run in [1, 2] {
            let mut results = Vec::new();
            for pool in &pools {
                let csv = std::io::Cursor::new(import_csv(run));
                let result = match pool {
                    Db::MySql(_) => import_products(pool, csv, ImportOptions::default()).await,
                    Db::Postgres(pg) => {
                        import_products_pg(pg, csv, ImportOptions::default(), write_mode).await
                    }
                }
                .unwrap_or_else(|e| panic!("{} run {run}: {e}", pool.driver().name()));
                assert_eq!(
                    (result.created, result.updated),
                    if run == 1 { (601, 0) } else { (0, 601) },
                    "{}",
                    pool.driver().name()
                );
                assert!(result.warnings.is_empty(), "{:?}", result.warnings);
                results.push(imported_rows(pool).await);
            }
            let mut comparison = Comparison::default();
            for ((table, mysql), (_, postgres)) in results[0].iter().zip(&results[1]) {
                println!("{write_mode:?} run {run} {table}: {} rows", mysql.len());
                assert!(!mysql.is_empty(), "{table}: nothing imported");
                assert_eq!(mysql.len(), postgres.len(), "{table}");
                for (a, b) in mysql.iter().zip(postgres) {
                    comparison.add(table, a.clone(), b.clone());
                }
            }
            comparison.finish(&format!("imported rows, {write_mode:?}, run {run}"));
        }
    }

    // The REST writes: stock import, then create, update and delete.
    let mut states = Vec::new();
    for pool in &pools {
        let server = server(pool).await;
        let mut log = Vec::new();
        let stock = json!({ "items": [
            { "sku": format!("{PREFIX}0003"), "qty": 12.25, "is_in_stock": 1, "min_sale_qty": 2 },
            { "sku": format!("{PREFIX}0004"), "qty": 0, "is_in_stock": 0 },
            { "sku": format!("{PREFIX}0003"), "qty": 13.5 },
            { "sku": "no-such-sku", "qty": 1 },
        ]});
        log.push(send(&server, "POST", "/api/stock/import", Some(&stock)).await);

        let product = |sku: &str| json!({ "attribute_set_id": 4, "type_id": "simple", "sku": format!("{PREFIX}{sku}") });
        let (status, body) = send(&server, "POST", "/api/products", Some(&product("REST"))).await;
        assert_eq!(status, StatusCode::CREATED, "{body}");
        let id = serde_json::from_str::<Value>(&body).unwrap()["product"]["entity_id"]
            .as_u64()
            .unwrap();
        let uri = format!("/api/products/{id}");
        log.push(send(&server, "PUT", &uri, Some(&product("REST-2"))).await);
        log.push(send(&server, "PUT", &uri, Some(&product("REST-2"))).await);
        log.push(send(&server, "GET", &uri, None).await);
        log.push(send(&server, "DELETE", &uri, None).await);
        log.push(send(&server, "DELETE", &uri, None).await);
        assert_eq!(
            log.iter()
                .map(|(status, _)| status.as_u16())
                .collect::<Vec<_>>(),
            [200, 200, 200, 200, 204, 404],
            "{log:?}"
        );

        let log: Vec<String> = log
            .into_iter()
            .map(|(status, text)| {
                let mut json = serde_json::from_str(&text).unwrap_or(Value::Null);
                normalized(&mut json);
                format!("{status} {json}")
                    .replace(&format!("\"entity_id\":{id}"), "\"entity_id\":0")
            })
            .collect();
        states.push((log, imported_rows(pool).await));
        remove_imported(pool).await;
    }
    assert_eq!(states[0], states[1]);
}
