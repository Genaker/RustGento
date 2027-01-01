use crate::{args, unique, Arg, Fields, Magento, Result, Row, Store};
use std::collections::HashMap;

/// CMS pages and blocks. The content has Magento's own directives,
/// `{{widget ...}}`, and is not rendered here.
pub struct Cms<'a>(pub &'a Magento);

impl Cms<'_> {
    /// An active page by its identifier; the one of the store view before the one for all.
    pub async fn page(&self, identifier: &str, store: &Store) -> Result<Option<Row>> {
        let key = format!("cms page {} {identifier}", store.store_id);
        let load = self.one_page("p.identifier = :key", identifier.into(), store);
        let page = (*self.0.by_key(&key, load).await?).clone();
        if let Some(page) = &page {
            crate::Tags::add(format!("CMS_P_{}", page.int("page_id")));
        }
        Ok(page)
    }

    pub async fn page_by_id(&self, id: i64, store: &Store) -> Result<Option<Row>> {
        let key = format!("cms page id {} {id}", store.store_id);
        let load = self.one_page("p.page_id = :key", id.into(), store);
        let page = (*self.0.by_key(&key, load).await?).clone();
        if let Some(page) = &page {
            crate::Tags::add(format!("CMS_P_{}", page.int("page_id")));
        }
        Ok(page)
    }

    async fn one_page(&self, by: &str, key: Arg, store: &Store) -> Result<Option<Row>> {
        let sql = format!(
            "SELECT p.* FROM cms_page p JOIN cms_page_store s ON s.page_id = p.page_id
             WHERE {by} AND p.is_active = 1 AND s.store_id IN (0, :store) ORDER BY s.store_id DESC LIMIT 1"
        );
        Ok(self
            .0
            .db
            .one(&sql, &[("key", key), ("store", store.store_id.into())])
            .await?)
    }

    /// identifier => the block
    pub async fn blocks(
        &self,
        identifiers: &[String],
        store: &Store,
    ) -> Result<HashMap<String, Row>> {
        if identifiers.is_empty() {
            return Ok(HashMap::new());
        }
        let rows = self
            .0
            .db
            .select(
                "SELECT b.block_id, b.identifier, b.title, b.content FROM cms_block b JOIN cms_block_store s ON s.block_id = b.block_id
                 WHERE b.identifier IN :identifiers AND b.is_active = 1 AND s.store_id IN (0, :store) ORDER BY s.store_id",
                args! {identifiers: unique(identifiers.iter().cloned()), store: store.store_id},
            )
            .await?;
        Ok(rows
            .into_iter()
            .map(|row| (row.text("identifier").to_string(), row))
            .collect())
    }
}
