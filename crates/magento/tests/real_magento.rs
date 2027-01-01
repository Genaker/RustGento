//! With a real Magento that keeps its cache in Redis: a whole answer is kept there under the tags of its
//! products. Magento saves something of a product and clears the product's tag: the answer is gone.
//! Nobody tells the application, and it asks nobody. Skipped without
//!
//!     COMPARE_MYSQL_URL=mysql://user:pass@host:3306/magento   the database of that Magento
//!     MAGENTO_GRAPHQL_URL=http://host/graphql
//!     MAGENTO_CACHE_REDIS=redis://host:6379/0   MAGENTO_CACHE_PREFIX=...   MAGENTO_CACHE_FORMAT=symfony|zend
use magento::{Db, Magento, Meter, Options, Parts, Value};
use std::time::Duration;

/// A product with its reviews, and the number of queries that it took.
async fn product(shop: &Magento) -> (Vec<Value>, usize) {
    let work = async {
        let store = shop.stores().get(None).await.unwrap().unwrap();
        let parts = Parts {
            rating: true,
            reviews: true,
            ..Parts::with_attributes(&["url_key"])
        };
        let skus = ["24-MB01".to_string()];
        shop.products().by_sku(&skus, &store, &parts).await.unwrap()
    };
    let (found, parts) = Meter::of(work).await;
    (
        found,
        parts.iter().filter(|part| part.kind == "sql").count(),
    )
}

async fn ask(url: &str, query: &str) -> Value {
    let body = serde_json::json!({ "query": query });
    let answer = reqwest::Client::new().post(url).json(&body).send().await;
    let answer: Value = answer.unwrap().json().await.unwrap();
    assert!(answer.get("errors").is_none(), "Magento: {answer}");
    answer
}

#[tokio::test]
async fn magento_itself_says_what_it_has_changed() {
    let setting = |name: &str| std::env::var(name).ok().filter(|value| !value.is_empty());
    let (Some(database), Some(magento), Some(redis)) = (
        setting("COMPARE_MYSQL_URL"),
        setting("MAGENTO_GRAPHQL_URL"),
        setting("MAGENTO_CACHE_REDIS"),
    ) else {
        eprintln!(
            "skipped: COMPARE_MYSQL_URL, MAGENTO_GRAPHQL_URL and MAGENTO_CACHE_REDIS are not set"
        );
        return;
    };
    let prefix = setting("MAGENTO_CACHE_PREFIX").unwrap_or_default();
    let format = setting("MAGENTO_CACHE_FORMAT").unwrap_or_else(|| "symfony".to_string());
    let db = Db::connect(&database, Duration::from_secs(5))
        .await
        .unwrap();
    let options = Options {
        memory_seconds: Some(3600),
        ..Options::default()
    };
    let mut shop = Magento::new(db, options);
    shop.use_cache_of_magento(&redis, &prefix, &format)
        .await
        .unwrap();

    let (_, tags) = magento::Tags::of(product(&shop)).await;
    assert!(tags.iter().any(|tag| tag.starts_with("CAT_P_")), "{tags:?}");
    shop.keep_page("the page of the bag", "the answer".into(), tags)
        .await;
    let other = vec!["CAT_P_999999".to_string()];
    shop.keep_page("another page", "another answer".into(), other)
        .await;
    assert_eq!(
        shop.page("the page of the bag").await.as_deref(),
        Some("the answer")
    );

    // a visitor writes a review: Magento saves it and clears the tag of the product
    let ratings = ask(
        &magento,
        "{ productReviewRatingsMetadata { items { id values { value_id } } } }",
    )
    .await;
    let ratings: Vec<String> = ratings["data"]["productReviewRatingsMetadata"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|rating| {
            let value = rating["values"][4]["value_id"].as_str().unwrap();
            format!(
                r#"{{id: "{}", value_id: "{value}"}}"#,
                rating["id"].as_str().unwrap()
            )
        })
        .collect();
    let review = format!(
        r#"mutation {{ createProductReview(input: {{sku: "24-MB01", nickname: "Rust", summary: "Good bag",
            text: "It holds everything.", ratings: [{}]}}) {{ review {{ nickname }} }} }}"#,
        ratings.join(", ")
    );
    ask(&magento, &review).await;

    assert_eq!(
        shop.page("the page of the bag").await,
        None,
        "Magento took the answer away"
    );
    assert_eq!(
        shop.page("another page").await.as_deref(),
        Some("another answer")
    );
}
