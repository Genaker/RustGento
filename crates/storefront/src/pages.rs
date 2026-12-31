//! The pages of the catalog, at the addresses that Magento gives them.
use crate::catalog::Wanted;
use crate::content::without_tags;
use crate::listing_query::{number, Filters};
use crate::problem::{Done, Problem};
use crate::view::{fixed, with_query};
use crate::Visit;
use axum::http::header::{CONTENT_TYPE, LOCATION};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use magento::{json, Fields, Value};
use std::collections::HashSet;

const SIZES: [i64; 3] = [12, 24, 36];
const UNSORTED: [&str; 2] = ["relevance", "position"];

pub async fn home(visit: Visit) -> Done {
    let (catalog, store) = (&visit.shop.catalog, &visit.by.store);
    let page = catalog.home(store).await?;
    let newest = catalog
        .listing(
            store,
            Wanted {
                page: 1,
                size: 8,
                ..Wanted::default()
            },
        )
        .await?;
    let values = json!({"page": page, "newest": newest["items"]});
    visit.page("home.html", values).await
}

pub async fn search(visit: Visit) -> Done {
    let text: String = visit
        .query
        .get("q")
        .map_or("", |text| text.trim())
        .chars()
        .take(128)
        .collect();
    if text.is_empty() {
        return Ok(visit.redirect(StatusCode::FOUND, "/"));
    }
    let mut values = listing_of(&visit, None, Some(text.clone())).await?;
    values["text"] = text.into();
    visit.page("search.html", values).await
}

pub async fn robots(visit: Visit) -> Response {
    let base = &visit.base;
    format!("User-agent: *\nDisallow: /checkout\nDisallow: /customer\nDisallow: /catalogsearch\nDisallow: /api\nSitemap: {base}/sitemap.xml\n").into_response()
}

pub async fn sitemap(visit: Visit) -> Done {
    let addresses = visit.shop.catalog.addresses(&visit.by.store).await?;
    let urls: String = addresses
        .iter()
        .map(|path| {
            format!(
                "<url><loc>{}</loc></url>",
                html_escape::encode_text(&format!("{}{path}", visit.base))
            )
        })
        .collect();
    let xml = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?><urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">{urls}</urlset>"#
    );
    Ok(([(CONTENT_TYPE, "application/xml")], xml).into_response())
}

/// Any other address: a product, a category or a page of the admin.
pub async fn any_address(visit: Visit) -> Done {
    let (catalog, store) = (&visit.shop.catalog, &visit.by.store);
    let path = visit.path.trim_start_matches('/').to_string();
    if path.trim_matches('/').is_empty() || path.len() > 255 {
        return Err(Problem::NotFound);
    }
    let Some(route) = catalog.route(&path, store).await? else {
        // a CMS page without an address of its own
        let page = catalog
            .page(store, path.trim_matches('/'))
            .await?
            .ok_or(Problem::NotFound)?;
        return visit.page("page.html", json!({"page": page})).await;
    };
    if route.redirect != 0 {
        let to = if visit.query.is_empty() {
            route.url
        } else {
            with_query(&route.url, &visit.query)
        };
        let status = StatusCode::from_u16(route.redirect as u16).unwrap_or(StatusCode::FOUND);
        return Ok((status, [(LOCATION, to)]).into_response());
    }
    match route.kind.as_deref() {
        Some("product") => {
            let product = catalog
                .product(route.id, store)
                .await?
                .ok_or(Problem::NotFound)?;
            let values = json!({"product_data": product_data(&product, &visit.base), "crumbs_data": crumbs_data(&product["home"], product.text("name"), &visit.base), "product": product});
            visit.page("product.html", values).await
        }
        Some("category") => {
            let category = catalog
                .category(route.id, store)
                .await?
                .ok_or(Problem::NotFound)?;
            let mut values = listing_of(&visit, Some(route.id), None).await?;
            values["crumbs_data"] =
                crumbs_data(&category["breadcrumbs"], category.text("name"), &visit.base);
            values["category"] = category;
            visit.page("category.html", values).await
        }
        Some("cms-page") => {
            let page = catalog
                .page_by_id(store, route.id)
                .await?
                .ok_or(Problem::NotFound)?;
            visit.page("page.html", json!({"page": page})).await
        }
        _ => Err(Problem::NotFound),
    }
}

/// Magento's parameters: `?p=2&product_list_order=price&product_list_dir=desc&product_list_limit=24&color=49&price=10-20`
async fn listing_of(visit: &Visit, category: Option<i64>, text: Option<String>) -> Done<Value> {
    let (query, store) = (&visit.query, &visit.by.store);
    let is_down = query
        .get("product_list_dir")
        .is_some_and(|direction| direction == "desc");
    let sort = query
        .get("product_list_order")
        .filter(|sort| !sort.is_empty())
        .map(|sort| {
            if is_down {
                format!("-{sort}")
            } else {
                sort.clone()
            }
        });
    let size = Some(number(query, "product_list_limit", SIZES[0]))
        .filter(|size| SIZES.contains(size))
        .unwrap_or(SIZES[0]);
    let filters = Filters::of(query);
    let layers: HashSet<String> = visit
        .shop
        .magento
        .search()
        .layers(store)
        .await?
        .into_iter()
        .map(|layer| layer.code)
        .collect();
    let chosen: Vec<String> = filters
        .codes()
        .filter(|code| layers.contains(*code))
        .map(str::to_string)
        .collect();
    let wanted = Wanted {
        category,
        text,
        filters,
        sort,
        page: number(query, "p", 1),
        size,
        with_filters: true,
    };
    let mut listing = visit.shop.catalog.listing(store, wanted).await?;
    let (page, pages) = (listing.int("page"), listing.int("pages"));
    if page > pages.max(1) {
        return Err(Problem::NotFound);
    }
    let sort = listing.text("sort").to_string();
    listing["now"] = match sort.trim_start_matches('-') {
        "" => listing["sorts"][0]["value"].clone(),
        name => name.into(),
    };
    listing["is_down"] = sort.starts_with('-').into();
    listing["numbers"] = ((page - 2).max(1)..=(page + 2).min(pages)).collect();
    let all = listing["filters"].as_array().cloned().unwrap_or_default();
    listing["open_filters"] = all
        .iter()
        .filter(|filter| !chosen.iter().any(|code| code == filter.text("code")))
        .cloned()
        .collect();
    let chosen: Vec<Value> = chosen
        .iter()
        .map(|code| json!({"code": code, "names": names_of(&all, code, &query[code])}))
        .collect();
    Ok(json!({"listing": listing, "sizes": SIZES, "chosen": chosen, "unsorted": UNSORTED}))
}

/// "Red, Blue" for `color=49,50`; the value itself when the filter is not shown any more.
fn names_of(filters: &[Value], code: &str, value: &str) -> String {
    let values: Vec<&str> = value.split(',').collect();
    let options = filters
        .iter()
        .find(|filter| filter.text("code") == code)
        .and_then(|filter| filter["options"].as_array());
    let names: Vec<&str> = options
        .into_iter()
        .flatten()
        .filter(|option| values.contains(&option.text("value")))
        .map(|option| option.text("label"))
        .collect();
    if names.is_empty() {
        value.to_string()
    } else {
        names.join(", ")
    }
}

/// For search engines: where the page is in the shop.
fn crumbs_data(links: &Value, here: &str, base: &str) -> Value {
    let mut items = vec![
        json!({"@type": "ListItem", "position": 1, "name": "Home", "item": format!("{base}/")}),
    ];
    for link in links.as_array().into_iter().flatten() {
        items.push(json!({"@type": "ListItem", "position": items.len() + 1, "name": link["name"], "item": format!("{base}{}", link.text("url"))}));
    }
    items.push(json!({"@type": "ListItem", "position": items.len() + 1, "name": here}));
    json!({"@context": "https://schema.org", "@type": "BreadcrumbList", "itemListElement": items})
}

/// For search engines: the product, its price and its rating.
fn product_data(product: &Value, base: &str) -> Value {
    let (price, url) = (&product["price"], format!("{base}{}", product.text("url")));
    let availability = if product["in_stock"] == true {
        "InStock"
    } else {
        "OutOfStock"
    };
    let mut data = json!({
        "@context": "https://schema.org", "@type": "Product", "name": product["name"], "sku": product["sku"],
        "description": without_tags(product.text("description")),
        "image": product["gallery"].as_array().into_iter().flatten().map(|picture| picture["url"].clone()).collect::<Vec<_>>(),
        "offers": {"@type": "Offer", "price": fixed(price.real("final")), "priceCurrency": price["currency"],
                   "availability": format!("https://schema.org/{availability}"), "url": url},
    });
    if product.int("review_count") > 0 {
        let rating = (product.real("rating") / 20.0 * 10.0).round() / 10.0;
        data["aggregateRating"] = json!({"@type": "AggregateRating", "ratingValue": rating, "reviewCount": product["review_count"]});
    }
    data
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_names_of_chosen_filters() {
        let filters = [
            json!({"code": "color", "options": [{"value": "49", "label": "Black"}, {"value": "50", "label": "Blue"}, {"value": "51", "label": "Red"}]}),
        ];
        assert_eq!(names_of(&filters, "color", "49,51"), "Black, Red");
        assert_eq!(names_of(&filters, "color", "77"), "77");
        assert_eq!(names_of(&filters, "price", "10-20"), "10-20");
    }

    #[test]
    fn data_for_search_engines() {
        let crumbs = crumbs_data(
            &json!([{"name": "Gear", "url": "/gear.html"}]),
            "Bags",
            "https://shop.test",
        );
        assert_eq!(
            crumbs["itemListElement"][1],
            json!({"@type": "ListItem", "position": 2, "name": "Gear", "item": "https://shop.test/gear.html"})
        );
        assert_eq!(
            crumbs["itemListElement"][2],
            json!({"@type": "ListItem", "position": 3, "name": "Bags"})
        );
        let product = json!({"name": "Bag", "sku": "b", "url": "/bag.html", "description": "<p>Good</p>", "in_stock": true, "gallery": [{"url": "http://m/a.jpg"}],
                             "price": {"final": 34.0, "currency": "USD"}, "rating": 87.0, "review_count": 3});
        let data = product_data(&product, "https://shop.test");
        assert_eq!(data["offers"]["price"], "34.00");
        assert_eq!(data["description"], "Good");
        assert_eq!(data["aggregateRating"]["ratingValue"], 4.4);
        assert_eq!(data["offers"]["availability"], "https://schema.org/InStock");
    }
}
