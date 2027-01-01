![RustGento](RustGento.jpeg)

# gogento-rust

[![Tests](https://github.com/Genaker/RustGento/actions/workflows/tests.yml/badge.svg)](https://github.com/Genaker/RustGento/actions/workflows/tests.yml)

**Works with MySQL and [Postgres](#postgres--postgento).**

**Magento's GraphQL and a whole shop in Rust.** `/graphql` answers the catalog queries of Magento's own schema from the
database, with the same answers as Magento, and the storefront shows the catalog, search, cart, checkout and the
customer's account as plain HTML pages. See [Magento's GraphQL](#magentos-graphql) and [The storefront](#the-storefront).

Under them, a Rust-native Magento catalog API: a REST + GraphQL server backed by a
flattened EAV (entity-attribute-value) read model, a high-throughput bulk
CSV product importer, and an HMAC-gated realtime price/inventory API. Built
on `axum`, `sqlx`, and `async-graphql` against a Magento
database on MySQL or [Postgres](#postgres--postgento).

## Why this exists

Magento's catalog is modeled as EAV: a product's attributes (name, price,
description, ...) live as rows in per-type value tables
(`catalog_product_entity_{varchar,int,decimal,text,datetime}`), keyed by
`(entity_id, attribute_id, store_id)`, rather than as columns on one row.
Reading a product means joining across five tables plus stock and category
links; writing a CSV of products means resolving SKUs to entity IDs and
fanning attribute values out across those same five tables in bulk. This
project implements that whole read/write path natively in Rust: a typed
entity layer over the real schema, an attribute-flattening layer that turns
those joins into one JSON map per product, a concurrent batched-upsert import
pipeline, and REST/GraphQL/realtime APIs on top.

## What's here

- **`database`** — the connection pool of MySQL or Postgres and the
  differences between them
- **`entity`** — typed structs over the live Magento schema (CE/`entity_id`
  schema; see [Known limitations](#known-limitations))
- **`config`** — env-driven configuration, database pool construction
- **`repository`** — EAV attribute flattening, batched DB fetch/CRUD, an
  in-process flat-result cache, category tree construction
- **`import`** — CSV → EAV bulk import pipeline: SKU resolution, new-entity
  insertion (with its own `type_id` per row, so configurable/bundle/
  downloadable products aren't silently created as "simple"), per-backend-type
  value bucketing with validation, concurrent batched upserts across all five
  value tables plus stock, price-index, on-the-fly categories, tier/group
  pricing, related/up-sell/cross-sell/grouped product links, image gallery
  (with proper entity linking), custom options, downloadable links/samples,
  bundle options/selections, and configurable super-attributes/links
- **`api-rest`** — REST endpoints for products/categories/stock, HTTP Basic
  or API-key auth, per-request timing headers, gzip
- **`api-graphql`** — a full GraphQL schema: paginated product/category
  search, category tree, Venia-storefront-compatible queries
  (`magentoProducts`/`magentoCategories` with base64 entity UIDs),
  multi-source store-ID resolution (header, GraphQL variable, or query
  param)
- **`magento`** — a library with one struct per feature of Magento: stores, attributes, prices of a customer group,
  stock, pictures, categories, products of every type, variants, reviews, CMS, URL rewrites, search and customer
  tokens. Everything is read in batches, on MySQL and Postgres alike. A product is a `Product` struct (`products().read(...)`): typed
  fields for what every product has, the values of the attributes by their codes beside them; `load(...)` gives the
  same as JSON objects, for templates
- **`magento-graphql`** — Magento's own GraphQL schema on `/graphql`, answered by the library
- **`storefront`** — the shop: catalog, search, cart, checkout and account, see [The storefront](#the-storefront)
- **`api-realtime`** — a small HMAC-signed API for price/inventory lookups
  meant for latency-sensitive callers (checkout, cart) that don't want the
  overhead of a full GraphQL round trip
- **`web`** — the first, catalog-only pages, kept behind `STOREFRONT=classic`: a homepage (hero slider, live
  catalog stats), category listing with pagination, product detail with
  breadcrumbs/gallery/price-index table, and full-text product search
  (SKU + name) -- plus a desktop dropdown menu and mobile slide-out menu,
  both built from the same cached category tree. Built on `askama`
  (compile-time-checked templates -- a template referencing a field the
  page struct doesn't have fails `cargo build`, not a live request) plus
  an `/image/webp` resize-and-reencode proxy (jpeg/png/webp, letterboxed
  to an exact box when both dimensions are given, disk-cached)
- **`bin/import_cli.rs`** (`gogento-import`) — standalone CLI for
  benchmarking/running the bulk importer outside the server process
- **`src/main.rs`** (`gogento-server`) — the HTTP server: all four layers
  (REST/GraphQL/realtime/web) merged into one `axum::Router`, plus static
  asset serving

Verified end-to-end against a live MySQL instance: full REST CRUD lifecycle,
every query in the GraphQL schema, the HMAC-gated realtime endpoint
(signature cross-checked against an independent Python HMAC implementation,
not just self-consistently), and the category/product pages rendering real
data with working pagination, breadcrumbs, and image resizing.

## Running the server

```bash
cp .env.example .env   # point MYSQL_HOST/PORT at your MySQL instance, or see "Postgres / PostGento"
cargo build --release --bin gogento-server
./target/release/gogento-server

# REST
curl -u admin:secret 'http://localhost:8080/api/products/flat?limit=5'

# GraphQL
curl -X POST -H 'Content-Type: application/json' \
  -d '{"query":"query { products(pageSize:5){ items { sku name } } }"}' \
  http://localhost:8080/graphql

# Realtime
curl 'http://localhost:8080/api/realtime/stock?sku=<sku>'
```

## Magento's GraphQL

`POST /graphql` (and `GET /graphql?query=`) takes the queries that a Magento storefront sends and answers them from the
database, without PHP:

| Query | What it gives |
|---|---|
| `products` | search by text, filters, sort, pages, `aggregations` (the filters of layered navigation), `sort_fields`; simple, configurable (options and variants), grouped, bundle, virtual and downloadable products with prices of the customer's group, stock, pictures, categories, reviews, related and up-sell products |
| `categories`, `categoryList` | the category tree with breadcrumbs and product counts |
| `route` | what a URL is: a product, a category, a CMS page or a redirect |
| `cmsPage`, `cmsBlocks` | CMS content |
| `storeConfig`, `availableStores`, `currency` | the store views and their currencies |

The headers are Magento's: `Store` for the store view, `Authorization: Bearer` with a customer token for the prices of
the customer's group (needs `MAGENTO_CRYPT_KEY`), `Content-Currency`.

RustGento answers only what it answers exactly as Magento does. A query is validated against Magento's schema, and
only the selected fields are computed. Everything else is said openly, never guessed:

- a mutation or a field that is not answered here (cart, checkout, customer) gets `{"errors": ...}` and the header
  `x-rustgento-left`; with `MAGENTO_FALLBACK=1` and `MAGENTO_GRAPHQL_URL` such a request is passed to Magento and its
  answer is returned, so one address serves the whole schema;
- a query that is not valid in Magento's schema goes to RustGento's own schema (`products`, `categoryTree`,
  `magentoProducts`, ...), as before.

The answers were compared field by field with a second implementation that was itself checked against a real Magento:
207 questions (every product type, filters, sorts, pages, search, routes, CMS, store views), 0 differences, on MySQL and
on Postgres.

## The storefront

A shop of plain HTML pages on the root of the server: home page, categories with filters, sort and pages, search,
product pages (simple, configurable with swatches of options, grouped), CMS pages, `robots.txt` and `sitemap.xml`,
cart with coupons, a checkout of two steps, login, registration and the customer's orders.

- **The catalog comes from [memory](#the-catalog-in-memory), the database and Magento's search index** (OpenSearch or Elasticsearch, as Magento
  itself) through the `magento` library, a page takes a few queries and no PHP.
- **Cart, checkout and account go through Magento's own GraphQL** (`MAGENTO_GRAPHQL_URL`), so prices, taxes, cart
  rules, stock and orders are Magento's, and the order appears in Magento's admin as any other. Without the address
  the shop is a catalog without a cart.
- **Payments**: the offline methods (check or money order, bank transfer, cash on delivery, free). Another method is
  one implementation of the `Payment` trait given to `Shop::with`.
- **The pages are small**: one stylesheet of 9 KB, HTMX and a script of 3 KB. Every form works without JavaScript.
- **A theme of your own**: `STOREFRONT_THEME` is a folder with `templates/` and `static/`; a file there replaces the
  built-in one of the same name (templates are [MiniJinja](https://github.com/mitsuhiko/minijinja), read at start).
- **Security**: cookies are `HttpOnly` and `SameSite=Lax`, a form sent from another site is refused, the order is
  placed only for the total that the customer has seen, and a customer token is checked with Magento's key.

```bash
MAGENTO_GRAPHQL_URL=https://shop.example/graphql MAGENTO_CRYPT_KEY=... STOREFRONT_URL=https://new.shop.example \
  OPENSEARCH_URL=http://127.0.0.1:9200 ./target/release/gogento-server
```

### How fast the pages are

The same page from Magento's own Luma theme (the open source build Mage-OS, on MySQL) and from RustGento. One Mac, the
demo store with 2,046 products, Magento in production mode on php-fpm with opcache and 8 processes and without full
page cache, RustGento as one release build without a page cache, with [the catalog in memory](#the-catalog-in-memory).
The time is the median of 11 requests. "Pages per second": how many pages the server sends in a second while 8 visitors
ask at once.

| MySQL 8.4 | Luma | RustGento | | Luma, pages per second | RustGento, pages per second | Luma HTML | RustGento HTML |
|---|---|---|---|---|---|---|---|
| Home page | 56 ms | 1 ms | 56x | 95/s | 3,335/s | 108 KB | 7 KB |
| Category, 12 products and filters | 202 ms | 3 ms | 67x | 23/s | 864/s | 241 KB | 20 KB |
| Category with a filter | 315 ms | 2 ms | 157x | 16/s | 1,328/s | 241 KB | 14 KB |
| Configurable product | 135 ms | 2 ms | 67x | 37/s | 1,174/s | 105 KB | 13 KB |
| Search | 221 ms | 3 ms | 74x | 18/s | 1,197/s | 184 KB | 17 KB |
| CMS page | 53 ms | under 1 ms | | 102/s | 6,439/s | 35 KB | 3 KB |

| RustGento on Postgres | | Pages per second |
|---|---|---|
| Home page | 1 ms | 3,337/s |
| Category, 12 products and filters | 3 ms | 1,049/s |
| Category with a filter | 2 ms | 1,401/s |
| Configurable product | 2 ms | 1,235/s |
| Search | 3 ms | 1,105/s |
| CMS page | under 1 ms | 7,426/s |

## The catalog in memory

Rust is the application, the database gives persistence. What the `magento` library reads of a product or a category
(all its attributes, prices of a customer group, stock, pictures, variants, links, reviews, addresses, the options of
attributes) stays in the memory of the process, by id, as in a key-value store. A request takes from the memory what is
there and asks the database, in one query for each kind of data, only for the ids that are not. Search and filters
stay with OpenSearch; the same question to it is answered from the memory too. Cart, checkout and customers stay with
Magento and are never kept. Prices and stock are read from the database every time, see below; the table was
measured before that.

Where the time of one request goes, before and after (MySQL, the fifth request, milliseconds; in brackets the number
of queries):

| | Database before | Search before | Rust | Total before | Database now | Total now |
|---|---|---|---|---|---|---|
| Page: category with filters | 11.9 (14) | 12.1 | 3.1 | 27.2 | 0 | 3 |
| Page: configurable product | 16.0 (35) | | 2.4 | 18.4 | 0 | 2.0 |
| Page: simple product | 7.8 (23) | | 1.4 | 9.3 | 0 | 1.2 |
| GraphQL: product by SKU, everything | 12.4 (28) | | 2.3 | 14.8 | 0.4 (1) | 2.7 |
| GraphQL: 12 products of a category and filters | 9.7 (10) | 3.3 | 2.5 | 15.5 | 0 | 2.5 |
| GraphQL: category tree | 4.2 (8) | | 2.0 | 6.1 | 0 | 1.7 |
| GraphQL: `route` | 2.3 (6) | | 0.2 | 2.5 | 0 | 0.2 |

No query was slow: each took 0.3 to 0.8 ms, but a product page sent 35 of them one after another. Rust itself was
never the slow part.

### The whole answer in the Redis cache of Magento

With `MAGENTO_CACHE_REDIS` a whole answer is kept in the Redis cache of Magento: a page of the shop or an answer of
GraphQL is made once and then given from there. It is the full page cache of Laragento and NodeJento, for the pages
and for GraphQL alike.

**Magento itself takes away what it has changed.** Nobody asks Magento or its database "anything new?". Every answer
is written the way Magento writes its own entries, under the tags of all that it is made of: the products
(`CAT_P_12`), the categories (`CAT_C_5`, `CAT_C_P_5`) and the CMS pages (`CMS_P_2`) that were read to make it. When
Magento saves one of them it clears that tag and deletes the answer together with its own entries; the next visitor
gets a new one, made from the database. Magento needs no module and no Varnish for it, only the same Redis, the same
database of it and the `id_prefix` of `app/etc/env.php`.

Redis itself knows nothing of tags. Magento keeps them there as lists: for every tag, the ids of the entries that
have it; to clear a tag it reads the list and deletes what is in it. RustGento adds the id of its answer to those
lists of Magento, and that is all: Magento does the rest. One class knows how Magento's cache looks in Redis, in
both of its formats: `MagentoRedisCache` (`crates/magento/src/magento_redis_cache.rs`). The tags of a request are
gathered by `Tags`, and `src/page_cache.rs` keeps and gives the answers.

**Only what is the same for every visitor is kept.** A guest's pages are, with the number in the cart as a part of
the key; GraphQL without a token is, by its question, store and currency. Never kept: a customer who is logged in
(the prices of the group), the cart, the checkout, the account, a mutation, an answer with an error, with a new
cookie or with a message for this visitor. The header `x-rustgento-cache` says `HIT` or `MISS`.

Pages a second with 8 visitors at once, MySQL (a kept answer takes 0.4 ms, of which 0.3 ms is Redis):

| Page | Made from the database | Catalog in the memory of Rust | Whole answer from Magento's Redis |
|---|---|---|---|
| Home | 290 (19 ms) | 3,800 (1 ms) | 7,260 |
| Category | 120 (35 ms) | 1,230 (3 ms) | 7,420 |
| Category with a filter | 210 (22 ms) | 1,700 (3 ms) | 6,740 |
| Configurable product | 250 (30 ms) | 1,660 (2 ms) | 7,140 |
| Search | 90 (25 ms) | 1,400 (3 ms) | 6,830 |
| CMS page | 2,960 (2 ms) | 7,010 | 7,980 |

The middle column was measured while prices and stock were still kept; they are read from the database now (see
below), so a page made without the cache of whole answers costs a few queries more than there.

### Products and categories, by Magento's tags too

What is read of one product or one category (attributes, pictures, variants, links, reviews, addresses) is kept as
an entry of its own as well: `CAT_P_12` holds product 12, under the tag `CAT_P_12`. A page that Magento has taken
away is then made again mostly from these entries, and a page that cannot be kept at all (a customer who is logged
in, a cart with goods) does not read the whole product from the database. Magento takes such an entry away with
the same tag as the pages.

**Prices and stock are never kept as data.** They are read from the database for every answer that is made; they
are inside a kept whole answer only, which Magento takes away when the product is saved. Search, filters and
category listings are asked of OpenSearch; cart, checkout and customers stay with Magento.

`MAGENTO_CATALOG_CACHE` says where these entries live:

| Value | |
|---|---|
| `redis` | In the Redis cache of Magento, by tags; shared by all processes and servers. The default when `MAGENTO_CACHE_REDIS` is set |
| `process` | In the memory of the Rust process (the `moka` library), for `MAGENTO_MEMORY_SECONDS`; all threads of the server share it, another server has its own. The default without Redis. Magento cannot take anything away from there, so with whole answers in Redis a page can be made again from data up to that many seconds old |
| `none` | Nowhere: every answer that is made reads the database |

`MAGENTO_PAGE_CACHE=0` switches the whole answers off and leaves the rest: for a shop that changes so often that
kept pages would not live.

A configurable product page, MySQL, 8 visitors at once:

| | Pages a second | One page | Queries | Redis reads |
|---|---|---|---|---|
| Whole answer from Magento's Redis | 7,450 | 0.5 ms | 0 | 1 |
| No whole answers, catalog in Magento's Redis | 305 | 17.5 ms | 21 | 14 |
| No Redis, catalog in the process | 550 | 9.2 ms | 13 | 0 |

The queries that are left are the prices, the stock and what belongs to the page and not to one product.

An HTMX part of a page is kept under a key of its own, with the same tags as the page. What is not kept as a whole
answer: a GraphQL answer with `errors`, an answer that was
made of nothing with a tag (Magento could never take it away). A kept answer comes back with all its headers.
Redis gets 0.3 s to answer; when it does not, the answer is made from the database.

One thing to know: between reading the database and writing the entry there are some milliseconds. When Magento
saves the product exactly then, the old answer stays until `MAGENTO_CACHE_SECONDS` or the next save.

For a shop without a Redis cache there is also `MAGENTO_MEMORY_CHECK_SECONDS`: one query to the database that
often, and the memory starts again when Magento has saved something. It is off by default.

| Variable | Default | |
|---|---|---|
| `DB_MAX_CONNECTIONS` | `25` | How many queries run on the database at the same time, for all requests together. The queries of one answer that do not wait for each other run side by side; one that finds no free connection waits A request keeps the connection it has used until it is answered, so its next query does not wait for a new one; when every connection is taken it gives its own back after each query. |
| `MAGENTO_CACHE_REDIS` | unset | `redis://host:6379/0`: the Redis and the database of it where Magento keeps its cache. With it whole answers (pages, GraphQL) and the data of products and categories are kept there under Magento's tags, and Magento itself takes away what it has changed |
| `MAGENTO_CACHE_PREFIX` | empty | `id_prefix` of the cache in Magento's `app/etc/env.php` |
| `MAGENTO_CACHE_FORMAT` | `symfony` | `symfony` for new versions of Magento, `zend` for 2.4.8 and older |
| `MAGENTO_CACHE_SECONDS` | `3600` | How long an entry stays there when Magento does not take it away earlier |
| `MAGENTO_PAGE_CACHE` | on with `MAGENTO_CACHE_REDIS` | `0`: no whole answers |
| `MAGENTO_CATALOG_CACHE` | `redis` with `MAGENTO_CACHE_REDIS`, else `process` | `redis`, `process` or `none`: where the data of products and categories is kept |
| `MAGENTO_MEMORY_SECONDS` | `60` | How long data stays in the memory of the process (settings, stores, attributes always; the catalog with `process`); `0` switches it off |
| `MAGENTO_MEMORY_CHECK_SECONDS` | `0` | For a shop without a Redis cache: how often the database is asked whether Magento has changed; `0`: not at all |
| `MAGENTO_MEMORY_WARM` | unset | `1` reads the whole catalog of the default store view into the memory at the start: the demo store's 2,046 products take 0.6 s and about 32 MB (the process grows from 9 MB to 41 MB) |

`/graphql` and every page of the shop answer with a `Server-Timing` header: `sql`, `search`, `cache`, `magento` and `rust` in
milliseconds, with the number of queries. `RUSTGENTO_PROFILE=1` adds the header `x-rustgento-parts` with every query
and its time.

## Configuration

| Variable | Default | Purpose |
|---|---|---|
| `DB_DRIVER` | `mysql` | `mysql` or `postgres` |
| `MYSQL_HOST` / `MYSQL_PORT` / `MYSQL_USER` / `MYSQL_PASS` / `MYSQL_DB` | `localhost` / `3306` / `magento` / `magento` / `magento` | MySQL connection |
| `POSTGRES_HOST` / `POSTGRES_PORT` / `POSTGRES_USER` / `POSTGRES_PASS` / `POSTGRES_DB` | `localhost` / `5432` / `magento` / `magento` / `magento` | Postgres connection, with `DB_DRIVER=postgres` |
| `PORT` | `8080` | HTTP listen port |
| `AUTH_TYPE` | `basic` | `basic` (uses `API_USER`/`API_PASS`) or `key` (uses `API_KEY`, checked via `X-API-Key` or `Authorization: Bearer`) |
| `PRODUCT_FLAT_CACHE` | `on` | Set to `off` to bypass the in-process flattened-product cache entirely (useful for benchmarking cold-path latency) |
| `MAGENTO_CRYPT_KEY` | unset | Magento's `crypt/key` from `app/etc/env.php`: checks customer tokens (prices of the customer's group, login in the storefront) and signs the realtime API's endpoint; when unset, there is no login and that endpoint's signature check is skipped |
| `OPENSEARCH_URL` | unset | Magento's OpenSearch or Elasticsearch, the one that Magento indexes, for categories, search and filters; without the variable the address in Magento's settings is used |
| `MAGENTO_GRAPHQL_URL` | unset | Magento's own `/graphql`: the storefront's cart, checkout and account, and the fallback of `/graphql` |
| `MAGENTO_FALLBACK` | unset | `1`: `/graphql` passes to Magento what it does not answer itself |
| `STOREFRONT` | unset | `classic` shows the first, catalog-only pages instead of the shop |
| `STOREFRONT_URL` | unset | The public address of the shop, for canonical links and the sitemap |
| `STOREFRONT_STORE` | default store view | The code of the store view that the shop shows |
| `STOREFRONT_THEME` | built-in | A folder with `templates/` and `static/` of your own |
| `STOREFRONT_SECURE_COOKIE` | on | `0` allows cookies over plain HTTP, for a computer of a developer |
| `RUST_LOG` | unset | Standard `tracing`/`env_logger`-style log-level filter |

## Postgres / PostGento

RustGento also reads and writes a Magento database on Postgres, as created by
PostGento. MySQL stays the default.

### Start Postgres

Any Postgres 16 or newer will do. To start one in Docker:

```bash
docker run -d --name magento-postgres \
  -e POSTGRES_USER=magento -e POSTGRES_PASSWORD=magento -e POSTGRES_DB=magento \
  -p 127.0.0.1:5432:5432 -v magento-postgres:/var/lib/postgresql postgres:18-alpine

docker exec magento-postgres pg_isready -U magento   # "accepting connections"
```

The database is empty now. Magento creates its tables there when you install it with
[PostGento](https://github.com/Genaker/postgento), the module that runs Magento on Postgres. If you already have such
a store, skip this step and use its address.

To try the server without Magento, fill the empty database with the sample
products of [GoGento](https://github.com/Genaker/GoGento#start-postgres)
(`go run ./cmd/seed`).

### Connect RustGento

```bash
DB_DRIVER=postgres      # mysql is the default
POSTGRES_HOST=localhost
POSTGRES_PORT=5432
POSTGRES_USER=magento
POSTGRES_PASS=magento
POSTGRES_DB=magento
```

`DB_DRIVER` is read by the server and by `gogento-import`, whose `--driver
mysql|postgres` option overrides it (the importer takes its settings from the
environment only, not from `.env`). The SQL is written once: the `database`
crate holds the pool of either database and everything they do differently
(placeholders, upserts, new ids, column types).

```bash
API_USER=admin API_PASS=secret cargo run --release --bin gogento-server
curl -u admin:secret 'http://localhost:8080/api/products/flat?limit=5'
```

### What was tested

Tested on Postgres 18 and MySQL 8.4 with the same demo store (2,046 products,
Community Edition):

- The REST, GraphQL and realtime APIs and the storefront pages give the same
  answers on both databases.
- `gogento-import` writes the same rows on both, for new products and when it
  updates them: attributes, stock, index prices, tier prices, categories,
  gallery rows and configurable links; on Postgres also with
  `--pg-write-mode copy`.
- Creating, updating and deleting a product and the stock import over REST.

What to know:

- The import of product links, custom options, downloadable products and
  bundles needs the simplified tables that GoGento's `cmd/seed` creates. It
  fails on the tables of a real Magento store, on MySQL and on Postgres alike.
- Search ignores case on both databases, but only MySQL also ignores accents:
  `é` finds `e` there and not on Postgres.
- Dates are read and written in UTC, as Magento stores them.

`tests/compare_databases.rs` reads both databases and compares the answers. It
is skipped unless both are named:

```bash
COMPARE_MYSQL_URL=mysql://magento:magento@127.0.0.1:3306/magento \
COMPARE_POSTGRES_URL=postgres://magento:magento@127.0.0.1:5432/magento \
  cargo test --test compare_databases
```

With `COMPARE_IMPORT=1` it also imports products into both and compares the
rows. That writes, so use copies.

`sql/postgres_schema.sql` creates only the core import tables, for trying the
importer without a Magento database:

```bash
docker run -d --name gogento-postgres \
  -e POSTGRES_USER=magento -e POSTGRES_PASSWORD=magento -e POSTGRES_DB=magento \
  -p 5435:5432 postgres:16-alpine
docker exec -i gogento-postgres psql -U magento -d magento < sql/postgres_schema.sql

POSTGRES_HOST=127.0.0.1 POSTGRES_PORT=5435 \
  cargo run --bin gogento-import -- --driver postgres --file fixtures/synthetic_products.csv
```

## API overview

**REST** (under `/api`, Basic/key-authenticated except the two paths below):

| Method | Path | |
|---|---|---|
| GET | `/health` | unauthenticated |
| GET | `/api/products` | unauthenticated; `?limit=` |
| GET, POST | `/api/products`, `/api/products/{id}` | list/get unauthenticated by ID only; create/update/delete require auth |
| GET | `/api/products/flat`, `/api/products/full`, `/api/products/flat/{ids}` | flattened attribute view, auth required |
| GET | `/api/categories`, `/api/category/{id}`, `/api/category/{ids}/flat`, `/api/category/tree` | |
| GET | `/api/category/cache`, `/api/category/cache/{id}` | introspects the in-process category cache |
| POST | `/api/stock/import` | bulk JSON stock upsert |
| GET | `/api/realtime/price`, `/stock`, `/tier-prices`, `/price-inventory` | the last is HMAC-gated when `MAGENTO_CRYPT_KEY` is set |

**GraphQL** (`/graphql`, unauthenticated, playground at `/playground`): Magento's schema, see
[Magento's GraphQL](#magentos-graphql). RustGento's own schema answers on the same address: `products`, `product`, `categories`, `category`, `categoryTree`,
`magentoCategories`, `magentoProducts`, plus stubbed `search` and
`_extension` fields kept for schema-shape completeness.

## Running the import benchmark

```bash
cargo build --release --bin gogento-import
./target/release/gogento-import --file path/to/products.csv --batch-size 500
```

Reports rows processed, EAV/stock/price row counts, and a
processing-time/DB-time/total-time breakdown.

## Testing

```bash
cargo test --workspace
```

GitHub runs all tests for every push and pull request (`.github/workflows/tests.yml`): on MySQL 8.4, on Postgres 18, and a
comparison of both, with the same Magento demo store in each. The store can be downloaded for tests on your computer:
[demo-store](https://github.com/Genaker/postgento/releases/tag/demo-store).

Magento's GraphQL and the storefront have their own tests on that demo store (`COMPARE_MYSQL_URL` and
`COMPARE_POSTGRES_URL`, skipped without them): every query on both databases with the same answer, and the whole shop,
from a category with filters to the number of the order, with a small Magento of the test in place of the real one.
The memory has its own: what was read once is not read again, the answers are the same with and without it, a saved
product empties it, and after the warm-up 300 products are loaded without one query.

A second job on GitHub installs a real Magento 2.4.9 on the demo store (`tests/magento/install.sh`) and runs the same
tests against it (`MAGENTO_GRAPHQL_URL`, `MAGENTO_CRYPT_KEY`): the answers of `/graphql` must be Magento's own, and a
guest and a new customer buy in the Rust shop while Magento takes the orders.

Unit tests cover all pure logic (CSV parsing, EAV flattening, stock/price
value bucketing and validation, pagination math, HMAC signing). DB-touching
integration tests connect to a live database seeded by GoGento — default
`mysql://magento:magento@127.0.0.1:3309/magento`, overridable via
`GOGENTO_TEST_DATABASE_URL` (a `postgres://` URL runs them on Postgres) — and skip gracefully (not fail) if that database
isn't reachable, so `cargo test` still passes in an environment with no
MySQL available.

If the dev MySQL instance was seeded via GoGento's `cmd/seed` (GORM
`AutoMigrate`), run `sql/mysql_restore_upsert_keys.sql` against it once
afterward — `AutoMigrate` doesn't create the `unq_entity_attr_store` /
`unq_product_stock` unique keys this project's `ON DUPLICATE KEY UPDATE`
upserts rely on to update in place instead of inserting a duplicate row on
re-import, and their absence only surfaces as a test failure or duplicate
data on a second import, not a missing-table error.

REST/GraphQL/realtime handlers are tested the same way but through their
actual routers: `tower::ServiceExt::oneshot` for REST/realtime, `Schema::execute`
for GraphQL — full request/response round trips against the live DB, not
mocks. Coverage includes CRUD lifecycles, auth skip-list behavior (including
once nested under the full app), cache warm/cold paths, pagination edge
cases, and the HMAC gate's accept/reject paths.

Coverage (`cargo llvm-cov --workspace`, with the dev database up): **96.0%
regions, 96.9% functions, 97.9% lines** across 238 tests. The remainder is
almost entirely `?`-propagated `sqlx::Error` branches inside DB calls that
only trigger on an actual connection/query failure mid-operation — not
reachable without deliberately breaking the database mid-test, and not
mocked here since mocking sqlx's wire protocol wouldn't meaningfully test
anything beyond what the pure-logic tests already cover.

## Benchmark: bulk product import, Rust vs. an equivalent Go/Echo/GORM service

Same MySQL instance, same 1000-row/13-attribute-column CSV
(`sku,name,meta_title,url_key,description,short_description,color,size,status,price,weight,special_price,special_from_date,special_to_date`),
`--batch-size 500`, 10 runs each with the target rows deleted between runs so
every run is a fresh insert rather than an update.

| | Go service | This project |
|---|---|---|
| Min | 208ms | 188ms |
| Median | 247ms | 243ms |
| Max | 428ms | 427ms |
| Rate (median) | ~4,050 products/sec | ~4,110 products/sec |

Effectively tied, with this project a hair ahead. It wasn't originally: an
earlier version of this benchmark had this project's median at 386ms against
Go's 234ms, because every batched upsert was issued as its own
auto-committed statement — each chunk was a separate implicit transaction,
so a 1000-row/7-table import paid for several transaction commits (and their
fsyncs) per table instead of one. Wrapping each flush function's chunks in a
single explicit transaction (`pool.begin()` / `tx.commit()` around the whole
batch, instead of `execute()` straight against the pool per chunk) removed
that overhead and roughly halved this project's DB time.

The same fix was then found to be missing on the Go reference side too — its
raw-SQL EAV upsert and its GORM `CreateInBatches` calls for stock/price/
gallery all had the identical one-transaction-per-batch pattern — and
applying it there dropped Go's median from 288ms to 247ms. With the same
optimization on both sides, the two are within noise of each other; both
implementations remain almost entirely DB-round-trip-bound (this project's
own breakdown: 1.5-3ms in-memory processing vs. the rest in DB calls, for
1000 products / 13,000 EAV rows across 5 tables + attribute lookup + SKU
resolution + entity insert), and the wide per-run spread (188-428ms on
either side) reflects that round-trip variance far more than any remaining
algorithmic difference between the two.

**Memory usage on the same benchmark**: `/usr/bin/time -l` around each
binary/process, same 1000-row/13-attribute CSV. PHP has three variants in
`bench/`: plain PDO (no framework), Magento bootstrapped but still writing
via this project's own PDO code, and Magento's own `Model::save()` per row
(no bulk API — the way someone scripting against Magento directly would
write it). Three more languages joined later, each targeting the same real
Magento database the Magento-targeting PHP rows use: Laravel, in the
sibling [laragento](https://github.com/Genaker/laragento) repo — a real
Laravel 11 app whose `magmi:import` Artisan command batch-upserts via
Eloquent's own `DB::table(...)->upsert(...)`; Python, in the sibling
[PyGento](https://github.com/Genaker/PyGento) repo — `import_products.py`,
batch-upserting via SQLAlchemy Core's `insert().on_duplicate_key_update()`;
and Node.js, in the sibling [nodejento](https://github.com/Genaker/nodejento)
repo — `import_products.js`, batch-upserting via Sequelize's
`Model.bulkCreate(rows, {updateOnDuplicate: [...]})`, which compiles to the
same one-multi-row-`INSERT ... ON DUPLICATE KEY UPDATE`-per-chunk shape as
everywhere else in this family.

**All eight rows below now target the same database.** Go, Rust, and
plain PDO originally ran against a separate, leaner synthetic schema
(`gogento-mysql`: no FK constraints, no pre-existing rows) rather than the
real Magento sample-data DB (`mage-postgres_mysql_1`: FK constraints on
every EAV table, 17,500+ existing rows) the other five already used —
an apples-to-oranges gap in the original table. All three were re-pointed
at the real DB (`MYSQL_HOST=127.0.0.1 MYSQL_PORT=3308`, same `.env`
convention every implementation already shares) and re-measured there
(5 runs each, median reported) — both Go's and Rust's importers already
resolved every `attribute_id` dynamically via `eav_attribute` rather than
hardcoding one, so no code changes were needed, just a different
connection target. This is a disposable, test-only database, so pointing
more benchmarks at it and writing/deleting `BENCH-STD-*` rows freely is
fine:

| | Bootstrap | Import (1000 rows) | Max RSS |
|---|---|---|---|
| Go, raw SQL (`--raw-sql`) | — | ~2.4s | ~15.2 MB |
| Go, default (GORM `CreateInBatches`) | — | ~2.4s | ~15.4 MB |
| Rust | — | ~2.3s | ~8.4 MB |
| PHP, plain PDO | — | ~4.3s | 24.2 MB |
| PHP, Magento bootstrap + PDO | ~0.38s | ~5.4s | 37.3 MB |
| Laravel, Eloquent `upsert()` (laragento) | — | ~6.9s | 47.5 MB |
| Node.js, Sequelize `bulkCreate` upsert (nodejento) | — | ~6.9s | ~90 MB |
| Python, SQLAlchemy Core `upsert` (PyGento) | — | ~7.7s | 46.9 MB |
| PHP, Magento model (`::save()`) | ~1.5s | ~135.4s | 70.0 MB |

**The two Magento-bootstrap rows above were re-measured, and the
original numbers turned out to be wrong in a more serious way than
session-to-session noise.** This Magento install's `app/etc/env.php` had
its actual **database connection** (not just its Redis cache) pointed at
a Postgres container via a custom `Morozov\PgCompat` compatibility
adapter — a `di.xml` preference that unconditionally substitutes
`Magento\Framework\DB\Adapter\Pdo\Mysql` regardless of what `env.php`
says. The Postgres container had been stopped for hours, so the
bootstrap benchmark was silently failing before this pass; whatever
session originally produced "0.32s / 2.90s" and "0.25s / 120.6s" was
running Magento's bootstrap against Postgres, not the MySQL instance
every other row in this table uses — never a valid comparison, not even
before accounting for noise. Fixed for this measurement by temporarily
disabling `Morozov_PgCompat` and pointing `env.php` at
`mage-postgres_mysql_1` directly, taking the numbers, then restoring
both files from a pre-edit backup and re-enabling the module — this
project's actual active work (per its own most recent commit) is
building that Postgres adapter, and this benchmark has no business
leaving it altered. Bootstrap cost roughly doubled (0.32s → 0.38s
bootstrap alone is close, but total import time moved 2.90s → 5.4s and
120.6s → 135.4s) — plausibly just this session's generally heavier DB
load (see the correction above), but the two numbers are at least now
verified to be measuring the same database engine as everything else.

With everything on one database engine, the real shape is: Rust, both
Go modes, and plain PDO (~2.3-4.3s) — raw SQL or a thin GORM/sqlx layer —
form one tier; Magento's own bootstrap+PDO joins closer to the second
tier at ~5.4s; the three ORM-tier batched-upsert implementations
(Laravel, Node, PyGento, ~6.9-7.7s) cluster together regardless of
language; and `Model::save()`'s per-row full-object-lifecycle path
(~135.4s) is in a class of its own, ~25-60x slower than anything batched.

The interesting result isn't a clean "ORMs are slow" story, though: Go's
own ORM (GORM) shows **no tax at all** — `db.Clauses(clause.OnConflict{...}).CreateInBatches(...)`
lands within noise of hand-written raw SQL on both time and memory,
confirmed with 5 repeated runs. But Laravel, Node, and PyGento's ORMs
are all ~3x slower doing the same logical operation, despite each one
independently confirmed (via query logs, not assumption) to compile down
to the same single batched `INSERT ... ON DUPLICATE KEY UPDATE`
per chunk that GORM and raw SQL use — no N+1 queries hiding anywhere.
So the gap isn't "has an ORM" vs. "doesn't" — it's something specific to
how Sequelize/Eloquent/SQLAlchemy execute a batch upsert that GORM's
implementation doesn't share. That's not yet isolated to a root cause,
and it's called out here as an open question rather than a tidy
explanation forced onto data that doesn't support one.

Node originally showed ~155MB here: `Models/init-models.js` eagerly
`require()`s and `sequelize.define()`s all 347 sequelize-auto-generated
model files (every Magento core table, not just the 7 this importer
touches) on every CLI invocation, a cost Laravel and PyGento don't pay
since they only load the handful of models their importer actually
touches. Fixed in nodejento via a `getLiteModels()` path that defines only
the needed tables directly from their individual model files, skipping
`init-models.js`'s full graph and association wiring — measured at ~20ms
vs ~1,330ms in isolation (~65x), which is what dropped Max RSS from ~155MB
to ~90MB. Full detail and the isolated-timing table are in nodejento's own
README. (nodejento's web storefront, by contrast, is a long-lived process
that genuinely benefits from loading the full model graph once and reusing
it — it still uses the original `getModels()`, deliberately.)

The Magento-model row is the odd one out on purpose: it isn't "Magento is
slow," it's what one full load/validate/persist per row costs relative to
bypassing that abstraction with batched raw SQL — the exact tradeoff this
project's Go and Rust reimplementations exist to explore. The Laravel and
PyGento rows sit between the two PHP-on-real-Magento numbers for the same
reason: both are properly batched (unlike `Model::save()`), so they avoid
that 41x-scale penalty almost entirely, but each ORM's query-builder
layer is still measurably heavier than hand-rolled PDO on the identical
statement shape against the identical database.

**A correction, left in deliberately**: an earlier version of this table
had PyGento at 8.68s — nearly 2x Laravel's number. That comparison was
wrong, not because of a code bug, but a measurement one: the two numbers
were captured in separate sessions against the same shared, real,
actively-used MySQL instance, and this instance's load varies a lot
run to run (confirmed directly: three back-to-back Laravel/PyGento pairs,
run immediately after each other with the host otherwise idle, landed at
4.29s/4.55s median — within ~6%, not 2x). A `general_log`-driven check
of the actual SQL also confirmed PyGento's batching was never the
problem: `insert(table).values(chunk).on_duplicate_key_update(...)`
compiles to one genuine multi-row `INSERT ... ON DUPLICATE KEY UPDATE`
per chunk, same as everywhere else in this benchmark family, not N
separate statements. The lesson: on a shared database, "measure once,
each language on its own turn" produces numbers that *look* precise but
aren't comparable — only back-to-back, same-session runs are. See each
script's own header comment in `bench/` (and laragento's/PyGento's own
READMEs) for full methodology and caveats (schema differences, indexer
mode, run counts).

**The table above reflects that lesson applied a second time.** When
nodejento was added (2026-08-27), Laravel and PyGento were re-measured
in the same session immediately before and after nodejento's runs (3
runs each, host otherwise idle, no Time Machine/Spotlight activity),
rather than reusing the ~4.4s/~4.5s numbers from the earlier session —
and this session's host/DB load was simply heavier: all three landed at
6.9-7.7s, roughly 50-70% slower across the board than the original
measurement, with their *relative order* (Laravel and Node effectively
tied, PyGento a bit behind) the only thing that held up. The ~4.4s/~4.5s
numbers were real for their session, just not for this one — which is
the whole point: absolute import times on this shared real-Magento
database are only meaningful compared against numbers from the same
sitting, never against a table from a different day.

## Performance: MySQL vs. Postgres, 10k products / 40 attributes

A larger, wider-schema run of the same importer against both drivers: a
10,000-row CSV across 40 attribute columns (10 varchar, 8 text, 10 int, 8
decimal, 4 datetime — roughly double the original benchmark's column count),
`--batch-size 500`, 3 runs each with every `PERF10K-*` row deleted across all
seven core tables between runs so every run is a fresh insert. Same host,
same importer binary, one driver flag different.

| | MySQL | Postgres (batched `INSERT ... ON CONFLICT`) | Postgres (`COPY` + merge) |
|---|---|---|---|
| Run 1 | 3.31s | 5.90s | 4.39s |
| Run 2 | 2.90s | 5.71s | 3.89s |
| Run 3 | 3.33s | 8.87s | 4.15s |
| Median | 3.31s | 5.90s | 4.15s |
| Rate (median) | ~3,020 products/sec | ~1,695 products/sec | ~2,410 products/sec |

Both databases end up with byte-identical data in every column (spot-checked
directly: matching `name`/`price` for the same SKUs in both), and produce
the exact same row counts every run — 10,000 entities, 369,000 EAV rows
split identically across backend types (100k varchar, 100k int, 75k decimal,
80k text, 14k datetime).

**Why the first Postgres number was slow, and how `pg.rs` fixes it**: the
initial Postgres path used the same strategy as the MySQL path — batched
multi-row `INSERT ... ON CONFLICT DO UPDATE`, chunked at `--batch-size`.
Isolating that specific clause (`EXPLAIN ANALYZE` on 5,000 fresh rows, zero
actual conflicts) showed it costing **57% more than a plain `INSERT`** in
Postgres (166ms → 260ms), against roughly **0% overhead** for MySQL's
`ON DUPLICATE KEY UPDATE` on the same rows (21ms → 13ms, within noise).
Postgres implements `ON CONFLICT` via *speculative insertion* — every row
optimistically inserts into the unique index, then checks whether that just
collided, backing out to an `UPDATE` only if it did — so you pay for the
conflict-arbiter machinery on every row even when nothing ever conflicts,
which is exactly this benchmark's shape (a deliberate fresh-insert test).

`crates/import/src/pg.rs` implements both strategies side by side as
`PgWriteMode::Insert` (the batched `ON CONFLICT` approach just described)
and `PgWriteMode::Copy`: `COPY FROM STDIN` streams every row (no chunking
limit — one `COPY` per table, not one per `--batch-size` chunk) into a
per-transaction, `ON COMMIT DROP` temporary table with no indexes or
constraints to check at all, then a single set-based
`INSERT ... SELECT ... ON CONFLICT` merges it into the real table. The
conflict-arbiter cost still applies to that one merge statement, but only
once, instead of once per chunked round trip — which is most of why this
beats even the plain-`INSERT` baseline from the `EXPLAIN ANALYZE` test
above. Net effect end-to-end: median time dropped from 5.90s to 4.15s
(**~30% faster**), cutting MySQL's lead from ~1.8x to **~1.25x**.

**`Insert` is the default**, not `Copy` — despite being slower. It's the
simpler, longer-exercised code path (no temporary tables, no `COPY`
protocol handshake to get right), so it's the safer choice whenever
correctness matters more than the last ~30% of throughput; `Copy` is an
explicit opt-in for when it doesn't. Select it via `gogento-import
--driver postgres --pg-write-mode copy` (or `PgWriteMode::Copy` when
calling `import_products_pg` directly) — both modes have their own
create/reimport/upsert-correctness test in `pg.rs`, not just the default.

**Fairness caveat, stated plainly**: this comparison is *not* apples-to-apples
on durability. `gogento-postgres` was created with `fsync=off`,
`full_page_writes=off`, and `synchronous_commit=off` — durability-relaxed
settings — while `gogento-mysql` runs with MySQL's out-of-the-box InnoDB
durability (`fsync` on, `innodb_flush_log_at_trx_commit=1`, binary logging
on). That's the opposite of a thumb on the scale for MySQL: even with
Postgres's durability guarantees turned down, MySQL was still faster on this
workload. A true apples-to-apples run would need both engines at matching
durability levels; take the ~1.25x figure as directional, not precise.

Also note the `COPY` path only covers the 5 EAV value-table flushes (369,000
of this benchmark's ~379,000 total rows) — entity creation still uses
`INSERT ... RETURNING sku, entity_id` (10,000 rows; RETURNING is how this
path gets IDs back without MySQL's `LAST_INSERT_ID()`), and stock/price
still use batched `INSERT ... ON CONFLICT` (0 rows in this fixture, so
untested at this scale either way). The remaining ~1.25x gap is plausibly
still partly attributable to those two paths, plus Postgres's inherently
larger per-tuple MVCC overhead (heap tuples carry xmin/xmax/ctid/infomask
bookkeeping InnoDB's row format doesn't) — neither was isolated with its own
`EXPLAIN ANALYZE` test the way the `ON CONFLICT` cost was.

Why Postgres runs with fsync off at all: this Docker Desktop environment
(an old 20.10.2 install) hit a real `PANIC: could not fsync file ... I/O
error` crash in `gogento-postgres` under sustained WAL-checkpoint write
pressure during an earlier 100,000-row/40-attribute attempt at this same
benchmark — reproduced twice, including once against a freshly created named
volume, so it wasn't specific to the container's writable layer. Disabling
fsync on this disposable, no-real-data benchmark container was the practical
workaround. `gogento-mysql` hit its own unrelated crash during that same
100k-row attempt (`InnoDB: [FATAL] fsync() returned EIO`) triggered by the
*host* disk actually filling up (Docker Desktop's VM disk had grown to 28GB
against a nearly-full host disk) mid-write — a genuine host resource issue,
not a Postgres- or MySQL-specific flaw. That combination of crashes is the
direct reason this benchmark uses 10k products rather than the originally
attempted 100k: the smaller size stays well clear of both failure modes on
this particular machine.

Reproducing this needs 40 seeded `eav_attribute` rows in both databases
(not just the 13 `fixtures/synthetic_products.csv` seeds) and a wider CSV
fixture — neither is checked in, same as the original 1000-row Go-vs-Rust
benchmark's CSV isn't:

```bash
# Seed the 40 attributes both drivers' import runs need (idempotent, safe
# to re-run against a container that already has some or all of them):
docker exec -i gogento-mysql mysql -umagento -pmagento magento < sql/mysql_seed_attributes.sql
# sql/postgres_schema.sql already seeds all 40 for a fresh Postgres instance.

# Generate a 10k-row/40-column CSV (same shape as
# fixtures/synthetic_products.csv, just wider and taller) and run both:
POSTGRES_HOST=127.0.0.1 POSTGRES_PORT=5435 \
  cargo run --release --bin gogento-import -- --driver postgres --file perf_10k_products.csv --batch-size 500
cargo run --release --bin gogento-import -- --driver mysql --file perf_10k_products.csv --batch-size 500
```

## Known limitations

- **CE schema only.** Magento Enterprise's staging/versioning schema
  (`row_id`-keyed EAV tables) isn't supported; there's no runtime
  CE/EE detection, unlike a typical Magento-adjacent Go service.
- **Tier pricing is import-only.** The bulk importer writes real tier/group
  pricing to `catalog_product_entity_tier_price`, but the realtime
  `/tier-prices` endpoint hasn't been wired up to read it yet and still
  always returns an empty list.
- **Cart, checkout and customers need Magento.** The storefront sends them to Magento's GraphQL, and `/graphql`
  answers the catalog queries only (the rest with `MAGENTO_FALLBACK=1`).
- **The storefront has no card payments yet**, and no address book, wish list, compare or forgotten password pages.
- **No cron, extension registry, or RBAC enforcement.** These exist as
  scaffolding elsewhere but aren't part of this project's scope.
- **No image file download.** Gallery import writes and links the DB rows
  correctly, but doesn't fetch/store the actual image files a CSV's
  `image`/`small_image`/`thumbnail` URLs point at.
- **No sales module or Redis-backed caching.** Order management and the
  Redis cache layer some Magento-adjacent services use aren't implemented
  here — caching is a simple in-process, per-store map with no TTL or
  eviction.
- **The REST API and RustGento's own GraphQL schema show a flat product**: variants of a configurable product, bundle
  selections and grouped products are in Magento's schema on `/graphql` and in the storefront.
