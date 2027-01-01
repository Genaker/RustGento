//! The memory of the application on the demo store, on both databases: what
//! was read once is not read again, the answers are the same with and
//! without it, and a change in Magento empties it. Skipped without
//!
//!     COMPARE_MYSQL_URL=mysql://user:pass@host:3306/magento
//!     COMPARE_POSTGRES_URL=postgres://user:pass@host:5432/magento
use magento::{args, Db, Magento, Meter, Options, Parts, Value};
use std::time::Duration;

async fn databases() -> Option<Vec<Db>> {
    let (Ok(mysql), Ok(postgres)) = (
        std::env::var("COMPARE_MYSQL_URL"),
        std::env::var("COMPARE_POSTGRES_URL"),
    ) else {
        eprintln!("skipped: COMPARE_MYSQL_URL and COMPARE_POSTGRES_URL are not set");
        return None;
    };
    let mut found = Vec::new();
    for url in [mysql, postgres] {
        let db = Db::connect(&url, Duration::from_secs(5)).await;
        found.push(db.unwrap_or_else(|e| panic!("cannot connect: {e}")));
    }
    Some(found)
}

fn shop(db: Db, seconds: u64) -> Magento {
    let options = Options {
        memory_seconds: Some(seconds),
        ..Options::default()
    };
    Magento::new(db, options)
}

/// How many queries asked for what is kept. The prices and the stock are never kept, they are read from the
/// database every time; what is read from the cache of Magento is not a query.
fn kept_data(parts: &[magento::Part]) -> usize {
    let now = |what: &str| what.contains("price") || what.contains("stock");
    let queries = parts.iter().filter(|part| part.kind == "sql");
    queries.filter(|part| !now(&part.what)).count()
}

/// Everything that a product page shows.
fn page() -> Parts {
    let card = || Some(Box::new(Parts::with_attributes(&["small_image"])));
    Parts {
        rating: true,
        tiers: true,
        gallery: true,
        reviews: true,
        categories: true,
        variants: card(),
        items: card(),
        related: card(),
        upsell: card(),
        ..Parts::with_attributes(&["description", "url_key", "meta_title"])
    }
}

/// A configurable, a grouped and a simple product, by their SKUs, with the number of queries that it took.
async fn products(shop: &Magento) -> (Vec<Value>, usize) {
    let work = async {
        let store = shop.stores().get(None).await.unwrap().unwrap();
        let skus = ["MH01", "24-WG085_Group", "24-MB01"].map(String::from);
        let products = shop.products().by_sku(&skus, &store, &page()).await;
        let root = [store.root_category_id];
        let tree = shop.categories().load(&root, &store, 3, &[]).await;
        let urls = shop.urls().find("gear/bags.html", &store).await.unwrap();
        (products.unwrap(), tree.unwrap().len(), urls)
    };
    let ((products, _, _), parts) = Meter::of(work).await;
    // what is read from the cache of Magento is not a query
    (products, kept_data(&parts))
}

#[tokio::test]
async fn what_was_read_once_is_not_read_again() {
    let Some(databases) = databases().await else {
        return;
    };
    for db in databases {
        let name = db.driver().name();
        let (kept, direct) = (shop(db.clone(), 60), shop(db, 0));
        let (first, queries) = products(&kept).await;
        assert_eq!(first.len(), 3, "{name}");
        assert!(queries > 10, "{name}: {queries} queries the first time");
        let (second, queries) = products(&kept).await;
        assert_eq!(
            queries, 1,
            "{name}: only the ids of the SKUs are asked again"
        );
        assert_eq!(first, second, "{name}");
        assert!(kept.remembered() > 0);

        let (without, queries) = products(&direct).await;
        assert!(
            queries > 10,
            "{name}: without the memory every request reads the database"
        );
        assert_eq!(
            first, without,
            "{name}: the same products with and without the memory"
        );
        assert_eq!(direct.remembered(), 0);
    }
}

#[tokio::test]
async fn a_change_in_magento_empties_the_memory() {
    let Some(databases) = databases().await else {
        return;
    };
    for db in databases {
        let name = db.driver().name();
        let kept = shop(db.clone(), 3600);
        assert!(
            !kept.refresh().await.unwrap(),
            "{name}: the first look only notes the state"
        );
        products(&kept).await;
        assert!(
            !kept.refresh().await.unwrap(),
            "{name}: nothing has changed"
        );
        assert_eq!(products(&kept).await.1, 1, "{name}");

        // Magento saves a product: the time of its last change moves on
        let touch = |time: &str| {
            format!("UPDATE catalog_product_entity SET updated_at = '{time}' WHERE sku = '24-MB01'")
        };
        let before = "SELECT CAST(updated_at AS CHAR(19)) AS time FROM catalog_product_entity WHERE sku = '24-MB01'";
        let before = db.one(before, args! {}).await.unwrap().unwrap()["time"].clone();
        db.select(&touch("2037-01-01 00:00:00"), args! {})
            .await
            .unwrap();
        let changed = kept.refresh().await;
        db.select(&touch(before.as_str().unwrap()), args! {})
            .await
            .unwrap();
        assert!(changed.unwrap(), "{name}: the change is seen");
        assert_eq!(kept.remembered(), 0, "{name}");
        assert!(
            products(&kept).await.1 > 10,
            "{name}: the database is read again"
        );
    }
}

#[tokio::test]
async fn the_whole_catalog_in_the_memory() {
    let Some(databases) = databases().await else {
        return;
    };
    for db in databases {
        let name = db.driver().name();
        let kept = shop(db, 3600);
        let store = kept.stores().get(None).await.unwrap().unwrap();
        let products = kept.warm(&store).await.unwrap();
        assert!(products > 2000, "{name}: {products} products");
        assert!(kept.remembered() > products, "{name}");
        let work = async {
            let ids: Vec<i64> = (1..=300).collect();
            let found = kept.products().load(&ids, &store, &page()).await.unwrap();
            let addresses = kept.urls().of("product", &ids, &store).await.unwrap();
            (found.len(), addresses.len())
        };
        let ((found, addresses), parts) = Meter::of(work).await;
        assert!(
            found > 50 && addresses > 50,
            "{name}: {found} products, {addresses} addresses"
        );
        assert_eq!(
            kept_data(&parts),
            0,
            "{name}: only the prices and the stock are read from the database"
        );
        assert!(
            parts.len() < 25,
            "{name}: {} queries for 300 products",
            parts.len()
        );
    }
}

/// What Magento does in its Redis cache when it clears a tag, in the format of new and of older versions:
/// it deletes the entries that are listed under the tag and under its own general tags.
async fn magento_clears(redis: &mut redis::aio::MultiplexedConnection, format: &str, tag: &str) {
    let (list, entry) = match format {
        "zend" => ("zc:ti:rgt_", "zc:k:"),
        _ => ("cache:tags:rgt_", "rgt_:"),
    };
    let lists = [tag, "MAGE", "FPC"].map(|tag| format!("{list}{tag}"));
    let ids: Vec<String> = redis::cmd("SINTER")
        .arg(&lists)
        .query_async(redis)
        .await
        .unwrap();
    assert!(!ids.is_empty(), "{format}: nothing is listed under {tag}");
    let names: Vec<String> = ids.iter().map(|id| format!("{entry}{id}")).collect();
    let _: i64 = redis::cmd("DEL")
        .arg(&names)
        .query_async(redis)
        .await
        .unwrap();
}

/// Takes the entries of this test out of Redis.
async fn tidy(redis: &mut redis::aio::MultiplexedConnection) {
    for pattern in [
        "rgt_:*",
        "zc:k:rgt_*",
        "zc:ti:rgt_*",
        "cache:tags:rgt_*",
        "cache:id_tags:rgt_*",
    ] {
        let names: Vec<String> = redis::cmd("KEYS")
            .arg(pattern)
            .query_async(redis)
            .await
            .unwrap();
        if !names.is_empty() {
            let _: i64 = redis::cmd("DEL")
                .arg(&names)
                .query_async(redis)
                .await
                .unwrap();
        }
    }
    let tags: Vec<String> = redis::cmd("SMEMBERS")
        .arg("zc:tags")
        .query_async(redis)
        .await
        .unwrap();
    let ours: Vec<&String> = tags.iter().filter(|tag| tag.starts_with("rgt_")).collect();
    if !ours.is_empty() {
        let _: i64 = redis::cmd("SREM")
            .arg("zc:tags")
            .arg(&ours)
            .query_async(redis)
            .await
            .unwrap();
    }
}

/// A whole answer is kept in the Redis cache of Magento under the tags of what it is made of. Magento saves
/// one of those products and clears its tag there: the answer is gone, the answers of other products stay.
/// Nobody asks whether something has changed. Needs `COMPARE_REDIS_URL`.
#[tokio::test]
async fn magento_takes_away_the_answers_of_what_it_has_changed() {
    let (Some(databases), Ok(url)) = (databases().await, std::env::var("COMPARE_REDIS_URL")) else {
        eprintln!("skipped: COMPARE_REDIS_URL is not set");
        return;
    };
    let client = redis::Client::open(url.as_str()).unwrap();
    let mut redis = client.get_multiplexed_async_connection().await.unwrap();
    for db in databases {
        for format in ["symfony", "zend"] {
            let name = format!("{} {format}", db.driver().name());
            tidy(&mut redis).await;
            let mut kept = shop(db.clone(), 3600);
            assert_eq!(
                kept.page("a page").await,
                None,
                "{name}: no cache, no answer"
            );
            kept.use_cache_of_magento(&url, "rgt_", format)
                .await
                .unwrap();
            assert!(
                kept.memory().is_zero(),
                "{name}: a new answer is made from the database"
            );

            let ((read, first), tags) = magento::Tags::of(products(&kept)).await;
            // the products themselves are kept there too, each under its tag
            let again = products(&kept).await.1;
            assert!(again < first / 2, "{name}: {again} queries after {first}");
            let id = read[2]["id"].as_i64().unwrap();
            assert!(tags.contains(&format!("CAT_P_{id}")), "{name}: {tags:?}");
            assert!(
                tags.iter().any(|tag| tag.starts_with("CAT_C_")),
                "{name}: {tags:?}"
            );
            kept.keep_page("a page", "the answer".into(), tags).await;
            let other = vec!["CAT_P_999999".to_string()];
            kept.keep_page("another page", "another answer".into(), other)
                .await;
            assert_eq!(
                kept.page("a page").await.as_deref(),
                Some("the answer"),
                "{name}"
            );

            magento_clears(&mut redis, format, &format!("CAT_P_{id}")).await;
            assert_eq!(
                kept.page("a page").await,
                None,
                "{name}: Magento took it away"
            );
            let after = products(&kept).await.1;
            assert!(
                after > again,
                "{name}: the product is read from the database again"
            );
            assert_eq!(products(&kept).await.1, again, "{name}: and kept again");
            let stayed = kept.page("another page").await;
            assert_eq!(stayed.as_deref(), Some("another answer"), "{name}");
        }
    }
    tidy(&mut redis).await;
}

/// A request asks its questions on the connection it already has, and many requests at once, each
/// with questions side by side, all get their answers.
#[tokio::test]
async fn a_request_keeps_its_connection_between_its_queries() {
    let Some(databases) = databases().await else {
        return;
    };
    for db in databases {
        let name = db.driver().name();
        let sql = match db.driver() {
            magento::Driver::MySql => "SELECT CONNECTION_ID() AS id",
            magento::Driver::Postgres => "SELECT pg_backend_pid() AS id",
        };
        let twice = magento::Kept::during(async {
            let first = db.select(sql, &[]).await.unwrap();
            let second = db.select(sql, &[]).await.unwrap();
            (format!("{first:?}"), format!("{second:?}"))
        })
        .await;
        assert_eq!(
            twice.0, twice.1,
            "{name}: the second query went to another connection"
        );

        let requests = (0..60).map(|_| {
            let db = db.clone();
            tokio::spawn(magento::Kept::during(async move {
                let (a, b, c) = tokio::join!(
                    db.select(sql, &[]),
                    db.select(sql, &[]),
                    db.select(sql, &[])
                );
                let after = db.select(sql, &[]).await;
                a.is_ok() && b.is_ok() && c.is_ok() && after.is_ok()
            }))
        });
        for request in requests.collect::<Vec<_>>() {
            assert!(
                request.await.unwrap(),
                "{name}: a query of a request failed"
            );
        }
    }
}
