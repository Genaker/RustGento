//! cargo run -p magento --example try -- mysql://... | postgres://...
use magento::{Fields, Magento, Options, Parts, Search};
use std::time::{Duration, Instant};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let url = std::env::args().nth(1).expect("the URL of the database");
    let m = Magento::new(
        magento::Db::connect(&url, Duration::from_secs(5)).await?,
        Options::from_env(),
    );
    let store = m.stores().get(None).await?.expect("a default store");
    println!(
        "store {} website {} root {}",
        store.code, store.website_id, store.root_category_id
    );
    let begun = Instant::now();
    println!("route {:?}", m.urls().find("gear/bags.html", &store).await?);
    println!(
        "route {:?}",
        m.urls().find("joust-duffle-bag.html", &store).await?
    );
    let menu = m
        .categories()
        .load(&[store.root_category_id], &store, 2, &[])
        .await?;
    let top: Vec<&str> = menu[&store.root_category_id]["children"]
        .as_array()
        .unwrap()
        .iter()
        .map(|one| one.text("name"))
        .collect();
    println!("menu {top:?}");
    let found = m
        .search()
        .find(
            &store,
            &Search {
                categories: vec![4],
                with_filters: true,
                ..Search::default()
            },
        )
        .await?;
    println!(
        "category 4: {} products, first {:?}, filters {:?}",
        found.total,
        found.ids,
        found
            .filters
            .iter()
            .map(|f| f.text("code"))
            .collect::<Vec<_>>()
    );
    let parts = Parts {
        rating: true,
        gallery: true,
        variants: Some(Box::default()),
        related: Some(Box::default()),
        ..Parts::with_attributes(&["url_key"])
    };
    let products = m.products().load(&found.ids, &store, &parts).await?;
    for one in products.iter().take(3) {
        println!(
            "  {} {} {} {} gallery {} related {}",
            one.int("id"),
            one.text("sku"),
            one.text("type"),
            one["price"],
            one["gallery"].as_array().map_or(0, Vec::len),
            one["related"].as_array().map_or(0, Vec::len)
        );
    }
    let text = m
        .search()
        .find(
            &store,
            &Search {
                text: Some("yoga pants".into()),
                ..Search::default()
            },
        )
        .await?;
    let hoodie = m
        .products()
        .by_sku(&["MH01".to_string()], &store, &parts)
        .await?;
    println!(
        "search: {} found; MH01 variants {} options {:?}",
        text.total,
        hoodie[0]["variants"].as_array().map_or(0, Vec::len),
        hoodie[0]["options"]
            .as_array()
            .unwrap()
            .iter()
            .map(|o| o.text("code"))
            .collect::<Vec<_>>()
    );
    println!("MH01 price {}", hoodie[0]["price"]);
    println!(
        "cms {:?} in {:?}",
        m.cms()
            .page("home", &store)
            .await?
            .map(|page| page.text("title").to_string()),
        begun.elapsed()
    );
    Ok(())
}
