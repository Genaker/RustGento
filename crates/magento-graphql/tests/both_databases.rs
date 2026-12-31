//! Magento's GraphQL on the demo store: MySQL and Postgres give the same answer,
//! and the answer has what the store has. Skipped without the databases:
//!
//!     COMPARE_MYSQL_URL=mysql://user:pass@host:3306/magento
//!     COMPARE_POSTGRES_URL=postgres://user:pass@host:5432/magento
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
            magento::Options {
                opensearch_url: None,
                crypt_key: None,
            },
        )));
        let mut answers = Vec::new();
        for query in QUERIES {
            for url in [
                "joust-duffle-bag.html",
                "gear/bags.html",
                "about-us",
                "nothing-here",
            ] {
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
        magento::Options {
            opensearch_url: None,
            crypt_key: None,
        },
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
