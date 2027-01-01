use crate::{args, unique, Error, Fields, Magento, Result, Row, Store};
use std::collections::HashMap;

/// Where an address leads.
#[derive(Debug, Clone, PartialEq)]
pub struct Target {
    pub path: String,
    /// 301 or 302 when the visitor must go to `path`, otherwise 0.
    pub code: i64,
    /// `product`, `category` or `cms-page`
    pub kind: Option<String>,
    pub id: i64,
}

const REDIRECTS: [i64; 2] = [301, 302];

/// The addresses of the shop (`url_rewrite`).
pub struct Urls<'a>(pub &'a Magento);

impl Urls<'_> {
    /// `None`: there is no such address.
    pub async fn find(&self, url: &str, store: &Store) -> Result<Option<Target>> {
        let key = format!("url {} {url}", store.store_id);
        let found = self
            .0
            .by_key(&key, self.find_in_database(url, store))
            .await?;
        Ok((*found).clone())
    }

    async fn find_in_database(&self, url: &str, store: &Store) -> Result<Option<Target>> {
        if url.contains("://") || url.starts_with("//") {
            return Err(Error::not_answered("absolute URL"));
        }
        let (path, query) = url
            .split_once('?')
            .map_or((url, None), |(path, query)| (path, Some(query)));
        let path = path
            .split('#')
            .next()
            .unwrap_or_default()
            .trim_start_matches('/');
        let home = self
            .0
            .stores()
            .config_or("web/default/cms_home_page", store, "home")
            .await?;
        let path = if path.is_empty() {
            home.split('|').next().unwrap_or("home").to_string()
        } else {
            path.to_string()
        };
        let first = match self.row(&path, store).await? {
            Some(row) => row,
            None => match self.by_target(&path, store).await? {
                Some(row) => row,
                None => return Ok(None),
            },
        };
        let (mut row, mut code, mut ended) = (first.clone(), 0, false);
        for _ in 0..20 {
            if !REDIRECTS.contains(&row.int("redirect_type")) {
                ended = true;
                break;
            }
            if code == 0 {
                code = row.int("redirect_type");
            }
            match self.row(row.text("target_path"), store).await? {
                Some(following) => row = following,
                None => {
                    ended = true;
                    break;
                }
            }
        }
        if !ended {
            return Err(Error::not_answered("redirects without an end"));
        }
        let asked = first.text("request_path");
        if code == 0 && asked.trim_end_matches('/') == path.trim_end_matches('/') && asked != path {
            code = 301; // only the last slash differs
        }
        let to = if REDIRECTS.contains(&row.int("redirect_type")) {
            row.text("target_path")
        } else {
            row.text("request_path")
        }
        .to_string();
        if row.int("entity_id") == 0 {
            if let Some(known) = self.by_target(row.text("target_path"), store).await? {
                row = known;
            }
        }
        let id = row.int("entity_id");
        Ok(Some(Target {
            path: query.map_or(to.clone(), |query| format!("{to}?{query}")),
            code,
            kind: (id != 0).then(|| row.text("entity_type").to_string()),
            id,
        }))
    }

    /// id => the address of a product, category or CMS page (`product`, `category`, `cms-page`)
    pub async fn of(&self, kind: &str, ids: &[i64], store: &Store) -> Result<HashMap<i64, String>> {
        let space = format!("urls {kind} {}", store.store_id);
        let load = |ids: Vec<i64>| async move { self.of_ids(kind, &ids, store).await };
        match kind {
            "product" => self.0.of_products(space, ids, load).await,
            "category" => self.0.of_categories(space, ids, load).await,
            _ => self.0.by_ids(space, ids, load).await,
        }
    }

    async fn of_ids(&self, kind: &str, ids: &[i64], store: &Store) -> Result<HashMap<i64, String>> {
        if ids.is_empty() {
            return Ok(HashMap::new());
        }
        let rows = self
            .0
            .db
            .select(
                "SELECT entity_id, request_path FROM url_rewrite WHERE entity_type = :type AND entity_id IN :ids AND store_id = :store
                 AND redirect_type = 0 AND metadata IS NULL ORDER BY url_rewrite_id DESC",
                args! {type: kind, ids: ids, store: store.store_id},
            )
            .await?;
        Ok(rows
            .iter()
            .map(|row| (row.int("entity_id"), row.text("request_path").to_string()))
            .collect())
    }

    /// The addresses of the products a shopper finds in the catalog, the oldest first.
    pub async fn of_products_in_catalog(&self, store: &Store, limit: i64) -> Result<Vec<String>> {
        let index = self.0.categories().index_table(store).await?;
        let sql = format!(
            "SELECT u.request_path FROM url_rewrite u WHERE u.entity_type = 'product' AND u.store_id = :store AND u.redirect_type = 0
             AND u.metadata IS NULL AND EXISTS (SELECT 1 FROM {index} i
                 WHERE i.product_id = u.entity_id AND i.store_id = :store AND i.visibility IN (2, 4))
             ORDER BY u.entity_id LIMIT :limit"
        );
        let rows = self
            .0
            .db
            .select(&sql, args! {store: store.store_id, limit: limit})
            .await?;
        Ok(rows
            .iter()
            .map(|row| row.text("request_path").to_string())
            .collect())
    }

    async fn row(&self, path: &str, store: &Store) -> Result<Option<Row>> {
        let decoded = decode(path);
        let paths =
            unique([path, decoded.as_str()].iter().flat_map(|one| {
                ["", "/"].map(|end| format!("{}{end}", one.trim_end_matches('/')))
            }));
        let rows = self
            .0
            .db
            .select(
                "SELECT * FROM url_rewrite WHERE request_path IN :paths AND store_id = :store ORDER BY url_rewrite_id",
                args! {paths: paths, store: store.store_id},
            )
            .await?;
        Ok(rows
            .into_iter()
            .min_by_key(|row| row.text("request_path") != path))
    }

    async fn by_target(&self, path: &str, store: &Store) -> Result<Option<Row>> {
        let sql = "SELECT * FROM url_rewrite WHERE target_path = :path AND store_id = :store ORDER BY url_rewrite_id LIMIT 1";
        Ok(self
            .0
            .db
            .one(sql, args! {path: path, store: store.store_id})
            .await?)
    }
}

/// `%20` and `+` of an address as text.
fn decode(path: &str) -> String {
    let bytes = path.as_bytes();
    let (mut out, mut at) = (Vec::with_capacity(bytes.len()), 0);
    while at < bytes.len() {
        let hex = bytes
            .get(at + 1..at + 3)
            .and_then(|hex| std::str::from_utf8(hex).ok())
            .and_then(|hex| u8::from_str_radix(hex, 16).ok());
        match (bytes[at], hex) {
            (b'%', Some(byte)) => {
                out.push(byte);
                at += 3;
            }
            (sign, _) => {
                out.push(if sign == b'+' { b' ' } else { sign });
                at += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    #[test]
    fn an_address_is_decoded() {
        assert_eq!(super::decode("a%20b+c%2Fd"), "a b c/d");
        assert_eq!(super::decode("100%"), "100%");
    }
}
