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
    (products, parts.len())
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
        let asked: Vec<&str> = parts.iter().map(|part| part.what.as_str()).collect();
        assert!(
            asked.is_empty(),
            "{name}: the database was asked: {asked:#?}"
        );
    }
}
