use crate::{args, plain, Error, Fields, Magento, Result, Row, Store};
use serde_json::Value;
use std::collections::HashMap;

pub const ROLES: [&str; 3] = ["image", "small_image", "thumbnail"];

pub struct Images<'a>(pub &'a Magento);

impl Images<'_> {
    /// The folder of the pictures, https before http.
    pub async fn base_url(&self, store: &Store) -> Result<String> {
        let stores = self.0.stores();
        for scheme in ["secure", "unsecure"] {
            let media = stores
                .config(&format!("web/{scheme}/base_media_url"), store)
                .await?
                .filter(|url| !url.is_empty());
            let base = stores
                .config(&format!("web/{scheme}/base_url"), store)
                .await?
                .filter(|url| !url.is_empty());
            if let Some(url) = media
                .or(base.map(|base| format!("{base}media/")))
                .filter(|url| !url.contains("{{"))
            {
                return Ok(url);
            }
        }
        Err(Error::not_answered("base URL of the shop"))
    }

    /// The picture in Magento's image cache, where its GraphQL sends: the
    /// folder is a hash of the picture's settings.
    pub async fn cached(&self, file: Option<&str>, store: &Store) -> Result<String> {
        let Some(file) = file.filter(|file| !file.is_empty() && *file != "no_selection") else {
            return Err(Error::not_answered("placeholder picture"));
        };
        let stores = self.0.stores();
        if stores
            .config("design/watermark/small_image_image", store)
            .await?
            .is_some_and(|image| !image.is_empty())
        {
            return Err(Error::not_answered("watermark"));
        }
        let quality = stores
            .config_or("system/upload_configuration/jpeg_quality", store, "80")
            .await?;
        let quality: i64 = quality.parse().unwrap_or(80);
        let settings = format!("h:empty_w:empty_rgb255,255,255_r:empty_q:{quality}_proportional_frame_transparency_doconstrainonly");
        Ok(format!(
            "{}catalog/product/cache/{:x}{file}",
            self.base_url(store).await?,
            md5::compute(settings)
        ))
    }

    /// id => `[{file, label, position, disabled, type}]`; a label that was never set is null
    pub async fn galleries(&self, ids: &[i64], store: &Store) -> Result<HashMap<i64, Vec<Row>>> {
        let space = format!("galleries {}", store.store_id);
        let load = |ids: Vec<i64>| async move { self.galleries_of(&ids, store).await };
        self.0.of_products(space, ids, load).await
    }

    async fn galleries_of(&self, ids: &[i64], store: &Store) -> Result<HashMap<i64, Vec<Row>>> {
        let mut found: HashMap<i64, Vec<Row>> = ids.iter().map(|id| (*id, Vec::new())).collect();
        if ids.is_empty() {
            return Ok(found);
        }
        let rows = self
            .0
            .db
            .select(
                "SELECT l.entity_id, g.value AS file, g.media_type AS type, COALESCE(s.label, d.label) AS label,
                        COALESCE(s.position, d.position) AS position, COALESCE(s.disabled, d.disabled) AS disabled
                 FROM catalog_product_entity_media_gallery_value_to_entity l
                 JOIN catalog_product_entity_media_gallery g ON g.value_id = l.value_id
                 LEFT JOIN catalog_product_entity_media_gallery_value s ON s.value_id = g.value_id AND s.entity_id = l.entity_id
                   AND s.store_id = :store
                 LEFT JOIN catalog_product_entity_media_gallery_value d ON d.value_id = g.value_id AND d.entity_id = l.entity_id
                   AND d.store_id = 0
                 WHERE l.entity_id IN :ids AND g.disabled = 0 ORDER BY position, g.value_id",
                args! {ids: ids, store: store.store_id},
            )
            .await?;
        for mut row in rows {
            let id = row.int("entity_id");
            row.remove("entity_id");
            row.insert("disabled".into(), Value::Bool(row.int("disabled") == 1));
            if let Some(label) = row.opt_text("label").map(plain) {
                row.insert("label".into(), Value::String(label));
            }
            found.entry(id).or_default().push(row);
        }
        Ok(found)
    }
}
