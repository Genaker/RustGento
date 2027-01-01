//! Magento's GraphQL on the demo store: MySQL and Postgres give the same answer,
//! and the answer has what the store has. Skipped without the databases:
//!
//!     COMPARE_MYSQL_URL=mysql://user:pass@host:3306/magento
//!     COMPARE_POSTGRES_URL=postgres://user:pass@host:5432/magento
//!
//! With `MAGENTO_GRAPHQL_URL`, the address of a real Magento on the MySQL database,
//! the same answers are compared with Magento's own.
use database::Db;
use magento_graphql::{Failure, GraphQL, Visitor};
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;

const QUERIES: &[&str] = &[
    "{ storeConfig { store_code base_currency_code default_display_currency_code locale root_category_uid store_name website_code } }",
    "{ currency { base_currency_code default_display_currency_code available_currency_codes } availableStores { store_code store_name } }",
    "{ categories(filters: {ids: {in: [\"2\", \"3\"]}}) { total_count items { uid name url_path product_count children { name url_key children { name } } } } }",
    "{ categoryList(filters: {ids: {eq: \"4\"}}) { name url_path breadcrumbs { category_name category_url_path } product_count } }",
    "{ products(filter: {sku: {in: [\"24-MB01\", \"MH01\", \"24-WG085_Group\"]}}, sort: {name: ASC}) { total_count items { __typename sku name url_key stock_status
        price_range { minimum_price { regular_price { value currency } final_price { value } discount { amount_off percent_off } } maximum_price { final_price { value } } }
        small_image { url label } media_gallery { url position } categories { name url_path } description { html } rating_summary review_count
        ... on ConfigurableProduct { configurable_options { attribute_code label values { uid label } } variants { attributes { code label uid } product { sku stock_status } } }
        ... on GroupedProduct { items { product { sku name } } }
        related_products { sku } upsell_products { sku } } } }",
    "{ products(filter: {category_id: {eq: \"4\"}, price: {from: \"20\", to: \"40\"}}, pageSize: 5, currentPage: 2, sort: {price: DESC}) { total_count page_info { current_page page_size total_pages } items { sku } aggregations { attribute_code label count options { label value count } } sort_fields { default options { label value } } } }",
    "{ products(search: \"duffle\", pageSize: 50) { total_count items { sku } } }",
    "query($url: String!) { route(url: $url) { __typename relative_url redirect_code type ... on SimpleProduct { sku } ... on CategoryTree { uid name } ... on CmsPage { identifier title } } }",
    "{ cmsPage(identifier: \"about-us\") { identifier title content_heading meta_description } cmsBlocks(identifiers: [\"footer_links_block\"]) { items { identifier title } } }",
];

const URLS: [&str; 4] = [
    "joust-duffle-bag.html",
    "gear/bags.html",
    "about-us",
    "nothing-here",
];

async fn answers() -> Option<[Vec<Value>; 2]> {
    let (Ok(mysql), Ok(postgres)) = (
        std::env::var("COMPARE_MYSQL_URL"),
        std::env::var("COMPARE_POSTGRES_URL"),
    ) else {
        eprintln!("skipped: COMPARE_MYSQL_URL and COMPARE_POSTGRES_URL are not set");
        return None;
    };
    let mut found = Vec::new();
    for url in [mysql, postgres] {
        let db = Db::connect(&url, Duration::from_secs(5))
            .await
            .unwrap_or_else(|e| panic!("cannot connect: {e}"));
        let name = db.driver().name();
        let server = GraphQL::new(Arc::new(magento::Magento::new(
            db,
            magento::Options::from_env(),
        )));
        let mut answers = Vec::new();
        for query in QUERIES {
            for url in URLS {
                let request = json!({"query": query, "variables": {"url": url}});
                let visitor = Visitor {
                    store: None,
                    authorization: None,
                    currency: None,
                };
                answers.push(
                    server
                        .answer(&request, visitor)
                        .await
                        .unwrap_or_else(|failure| panic!("{name}: {failure}\n{query}")),
                );
                if !query.contains("$url") {
                    break;
                }
            }
        }
        found.push(answers);
    }
    found.try_into().ok()
}

#[tokio::test]
async fn both_databases_answer_the_same() {
    let Some([mysql, postgres]) = answers().await else {
        return;
    };
    for (index, (mysql, postgres)) in mysql.iter().zip(&postgres).enumerate() {
        assert_eq!(
            without_host(mysql),
            without_host(postgres),
            "answer {index}"
        );
    }
    let found = serde_json::to_string(&mysql).unwrap();
    for part in [
        "\"sku\":\"24-MB01\"",
        "Joust Duffle Bag",
        "ConfigurableProduct",
        "GroupedProduct",
        "\"attribute_code\":\"price\"",
        "\"relative_url\":\"gear/bags.html\"",
        "About us",
    ] {
        assert!(found.contains(part), "{part} is not in the answers");
    }
    assert_eq!(mysql[0]["storeConfig"]["store_code"], "default");
    assert!(
        mysql[6]["products"]["total_count"].as_i64().unwrap() > 0,
        "search without a search server"
    );
    assert_eq!(*mysql.last().unwrap(), postgres.last().unwrap().clone());
}

#[tokio::test]
async fn what_is_not_answered_here_is_said() {
    let Ok(url) = std::env::var("COMPARE_POSTGRES_URL") else {
        eprintln!("skipped: COMPARE_MYSQL_URL and COMPARE_POSTGRES_URL are not set");
        return;
    };
    let db = Db::connect(&url, Duration::from_secs(5))
        .await
        .unwrap_or_else(|e| panic!("cannot connect: {e}"));
    let server = GraphQL::new(Arc::new(magento::Magento::new(
        db,
        magento::Options::from_env(),
    )));
    let ask = |query: &'static str| {
        let server = &server;
        async move {
            server
                .answer(
                    &json!({"query": query}),
                    Visitor {
                        store: None,
                        authorization: None,
                        currency: None,
                    },
                )
                .await
        }
    };
    assert!(matches!(
        ask("mutation { createGuestCart { cart { id } } }").await,
        Err(Failure::Left(_))
    ));
    assert!(matches!(
        ask("{ products(search: \"bag\") { nothing } }").await,
        Err(Failure::Invalid(_))
    ));
    assert!(matches!(ask("{ products(").await, Err(Failure::Invalid(_))));
}

/// Two shops of one catalog differ in the address of their pictures.
fn without_host(answer: &Value) -> String {
    let text = answer.to_string();
    let mut parts = text.split("/media/");
    let first = parts.next().unwrap_or_default().to_string();
    parts.fold(first, |mut kept, part| {
        kept.truncate(kept.rfind("http").unwrap_or(kept.len()));
        kept + "/media/" + part
    })
}

#[tokio::test]
async fn the_same_as_magento() {
    let Ok(magento) = std::env::var("MAGENTO_GRAPHQL_URL") else {
        eprintln!("skipped: MAGENTO_GRAPHQL_URL is not set");
        return;
    };
    let Some([mysql, _]) = answers().await else {
        return;
    };
    let http = reqwest::Client::new();
    let mut mine = mysql.iter();
    for query in QUERIES {
        for url in URLS {
            let request = json!({"query": query, "variables": {"url": url}});
            let sent = http.post(&magento).json(&request).send().await;
            let theirs: Value = sent.expect("Magento answers").json().await.expect("JSON");
            assert!(
                theirs["errors"].is_null(),
                "Magento: {}\n{query}",
                theirs["errors"]
            );
            assert_eq!(
                sorted(mine.next().unwrap()),
                sorted(&theirs["data"]),
                "{query} with {url}"
            );
            if !query.contains("$url") {
                break;
            }
        }
    }
}

/// The answer with the filters and their options in one order (Magento gives them in the order of its search
/// engine's answer), and every number as a float: `52` of PHP is `52.0` here, one number in JSON.
fn sorted(answer: &Value) -> Value {
    let mut answer = answer.clone();
    let filters = answer.pointer_mut("/products/aggregations");
    if let Some(filters) = filters.and_then(Value::as_array_mut) {
        for filter in filters.iter_mut() {
            if let Some(options) = filter["options"].as_array_mut() {
                options.sort_by_key(|option| option["value"].to_string());
            }
        }
        filters.sort_by_key(|filter| filter["attribute_code"].to_string());
    }
    floats(&mut answer);
    answer
}

fn floats(value: &mut Value) {
    match value {
        Value::Number(number) => *value = json!(number.as_f64()),
        Value::Array(items) => items.iter_mut().for_each(floats),
        Value::Object(fields) => fields.values_mut().for_each(floats),
        _ => {}
    }
}

/// A query is read once and kept by its text: the same text with other variables is another
/// request, and the second time the answer is the same as the first.
#[tokio::test]
async fn a_query_kept_read_is_answered_for_its_own_variables() {
    let Ok(url) = std::env::var("COMPARE_POSTGRES_URL") else {
        eprintln!("skipped: COMPARE_MYSQL_URL and COMPARE_POSTGRES_URL are not set");
        return;
    };
    let db = Db::connect(&url, Duration::from_secs(5))
        .await
        .unwrap_or_else(|e| panic!("cannot connect: {e}"));
    let server = GraphQL::new(Arc::new(magento::Magento::new(
        db,
        magento::Options::from_env(),
    )));
    let query =
        "query($sku: String!) { products(filter: {sku: {eq: $sku}}) { items { sku name } } }";
    let mut names = Vec::new();
    for sku in ["24-MB01", "MH01", "24-MB01", "MH01"] {
        let visitor = Visitor {
            store: None,
            authorization: None,
            currency: None,
        };
        let request = json!({"query": query, "variables": {"sku": sku}});
        let found = server.answer(&request, visitor).await.unwrap();
        assert_eq!(found["products"]["items"][0]["sku"], sku);
        names.push(found["products"]["items"][0]["name"].clone());
    }
    assert_ne!(names[0], names[1]);
    assert_eq!(names[..2], names[2..]);
}
