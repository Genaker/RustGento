//! Shared test-only helper for connecting to a live MySQL (or Postgres) instance --
//! mirrors `import::test_support` (see that module's docs for rationale).

use database::Db;
use std::time::Duration;

const DEFAULT_TEST_DATABASE_URL: &str = "mysql://magento:magento@127.0.0.1:3309/magento";
const PROBE_TIMEOUT: Duration = Duration::from_secs(3);

pub async fn test_pool() -> Option<Db> {
    let url = std::env::var("GOGENTO_TEST_DATABASE_URL")
        .unwrap_or_else(|_| DEFAULT_TEST_DATABASE_URL.to_string());
    match Db::connect(&url, PROBE_TIMEOUT).await {
        Ok(pool) => Some(pool),
        Err(e) => {
            eprintln!("skipping: cannot connect to test database at {url}: {e}");
            None
        }
    }
}
