use crate::{args, Fields, Magento, Result, Row, REMEMBERED};
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Entity {
    Product,
    Category,
}

impl Entity {
    pub fn table(&self) -> &'static str {
        match self {
            Entity::Product => "catalog_product_entity",
            Entity::Category => "catalog_category_entity",
        }
    }

    fn type_id(&self) -> i64 {
        match self {
            Entity::Category => 3,
            Entity::Product => 4,
        }
    }
}

const BACKENDS: [&str; 5] = ["varchar", "int", "decimal", "text", "datetime"];

#[derive(Debug, Clone, Default)]
pub struct Attribute {
    pub id: i64,
    pub code: String,
    pub backend: String,
    pub input: String,
    pub label: String,
    /// 1: in the layered navigation, 2: also the options without products
    pub is_filterable: i64,
    pub is_searchable: bool,
    pub is_filterable_in_search: bool,
    pub is_visible_in_advanced_search: bool,
    pub search_weight: i64,
    pub used_for_sort_by: bool,
    pub position: i64,
}

/// id => {code: value}
pub type Values = HashMap<i64, HashMap<String, String>>;

/// Values of products and categories, which Magento keeps in five tables by their type.
pub struct Attributes<'a>(pub &'a Magento);

impl Attributes<'_> {
    /// The attributes in the order of their ids.
    pub async fn all(&self, entity: Entity) -> Result<Arc<Vec<Attribute>>> {
        let load = async {
            let rows = self
                .0
                .db
                .select(
                    "SELECT a.attribute_id AS id, a.attribute_code AS code, a.backend_type AS backend, a.frontend_input AS input,
                            a.frontend_label AS label, c.is_filterable, c.is_searchable, c.is_filterable_in_search,
                            c.is_visible_in_advanced_search, c.search_weight, c.used_for_sort_by, c.position
                     FROM eav_attribute a LEFT JOIN catalog_eav_attribute c ON c.attribute_id = a.attribute_id
                     WHERE a.entity_type_id = :type ORDER BY a.attribute_id",
                    args! {type: entity.type_id()},
                )
                .await?;
            Ok(rows.iter().map(attribute).collect::<Vec<_>>())
        };
        self.0
            .cache
            .remember(&format!("attributes {}", entity.table()), REMEMBERED, load)
            .await
    }

    pub async fn get(&self, code: &str, entity: Entity) -> Result<Option<Attribute>> {
        Ok(self
            .all(entity)
            .await?
            .iter()
            .find(|one| one.code == code)
            .cloned())
    }

    /// id => {code: value}, as text; the value of the store view before the
    /// default one. One query for all.
    pub async fn values(
        &self,
        ids: &[i64],
        codes: &[&str],
        store_id: i64,
        entity: Entity,
    ) -> Result<Values> {
        if self.0.memory().is_zero() {
            return self.values_of(ids, codes, store_id, entity).await;
        }
        // the memory keeps every attribute of a product or a category together: whatever is asked later is there
        let space = format!("values {} {store_id}", entity.table());
        let load = |ids: Vec<i64>| async move {
            let known = self.all(entity).await?;
            let all: Vec<&str> = known.iter().map(|one| one.code.as_str()).collect();
            let values = self.values_of(&ids, &all, store_id, entity).await?;
            Ok(values
                .into_iter()
                .map(|(id, values)| (id, Arc::new(values)))
                .collect())
        };
        let kept: HashMap<i64, Arc<HashMap<String, String>>> = match entity {
            Entity::Product => self.0.of_products(space, ids, load).await?,
            Entity::Category => self.0.of_categories(space, ids, load).await?,
        };
        Ok(kept
            .into_iter()
            .map(|(id, values)| {
                let asked = codes
                    .iter()
                    .filter_map(|code| Some((code.to_string(), values.get(*code)?.clone())));
                (id, asked.collect())
            })
            .collect())
    }

    async fn values_of(
        &self,
        ids: &[i64],
        codes: &[&str],
        store_id: i64,
        entity: Entity,
    ) -> Result<Values> {
        let mut found: Values = ids.iter().map(|id| (*id, HashMap::new())).collect();
        let known = self.all(entity).await?;
        let mut tables: BTreeMap<&str, Vec<&Attribute>> = BTreeMap::new();
        for one in known.iter().filter(|one| {
            codes.contains(&one.code.as_str()) && BACKENDS.contains(&one.backend.as_str())
        }) {
            tables.entry(one.backend.as_str()).or_default().push(one);
        }
        if ids.is_empty() || tables.is_empty() {
            return Ok(found);
        }
        // the ids are numbers of the database, so they are written into the SQL: one statement for the five tables
        let list = |ids: &mut dyn Iterator<Item = i64>| {
            ids.map(|id| id.to_string()).collect::<Vec<_>>().join(",")
        };
        let entities = list(&mut ids.iter().copied());
        let parts: Vec<String> = tables
            .iter()
            .map(|(backend, some)| {
                format!(
                    "SELECT entity_id, attribute_id, store_id, CAST(value AS {text}) AS value FROM {table}_{backend}
                     WHERE entity_id IN ({entities}) AND attribute_id IN ({attributes}) AND store_id IN (0, {store_id})",
                    text = self.0.text_type(),
                    table = entity.table(),
                    attributes = list(&mut some.iter().map(|one| one.id)),
                )
            })
            .collect();
        let mut rows = self
            .0
            .db
            .select(&parts.join(" UNION ALL "), args! {})
            .await?;
        rows.sort_by_key(|row| row.int("store_id"));
        let names: HashMap<i64, &str> = tables
            .values()
            .flatten()
            .map(|one| (one.id, one.code.as_str()))
            .collect();
        for row in &rows {
            let (Some(values), Some(code)) = (
                found.get_mut(&row.int("entity_id")),
                names.get(&row.int("attribute_id")),
            ) else {
                continue;
            };
            match row.value("value").as_str() {
                Some(value) => values.insert(code.to_string(), value.to_string()),
                None => values.remove(*code),
            };
        }
        Ok(found)
    }

    /// attribute id => its name in the store view, where it has one of its own
    pub async fn labels(&self, store_id: i64) -> Result<Arc<HashMap<i64, String>>> {
        let load = async {
            let rows = self
                .0
                .db
                .select(
                    "SELECT attribute_id, value FROM eav_attribute_label WHERE store_id = :store",
                    args! {store: store_id},
                )
                .await?;
            Ok(rows
                .iter()
                .filter_map(|row| {
                    Some((row.int("attribute_id"), row.opt_text("value")?.to_string()))
                })
                .collect::<HashMap<_, _>>())
        };
        self.0
            .cache
            .remember(&format!("labels {store_id}"), REMEMBERED, load)
            .await
    }

    /// The options `{id, attribute_id, label, sort_order, swatch_type, swatch}` in the order of the admin.
    pub async fn options(&self, attribute_ids: &[i64], store_id: i64) -> Result<Vec<Row>> {
        let load = |ids: Vec<i64>| async move {
            let mut found: HashMap<i64, Vec<Row>> = HashMap::new();
            for row in self.options_of(&ids, store_id).await? {
                found.entry(row.int("attribute_id")).or_default().push(row);
            }
            Ok(found)
        };
        let space = format!("options {store_id}");
        let found = self.0.by_ids(space, attribute_ids, load).await?;
        let mut rows: Vec<Row> = found.into_values().flatten().collect();
        rows.sort_by_key(|row| (row.int("sort_order"), row.int("id")));
        Ok(rows)
    }

    async fn options_of(&self, attribute_ids: &[i64], store_id: i64) -> Result<Vec<Row>> {
        if attribute_ids.is_empty() {
            return Ok(Vec::new());
        }
        Ok(self
            .0
            .db
            .select(
                "SELECT o.option_id AS id, o.attribute_id, o.sort_order, COALESCE(vs.value, vd.value) AS label,
                        COALESCE(ss.type, sd.type) AS swatch_type, COALESCE(ss.value, sd.value) AS swatch
                 FROM eav_attribute_option o
                 LEFT JOIN eav_attribute_option_value vs ON vs.option_id = o.option_id AND vs.store_id = :store
                 LEFT JOIN eav_attribute_option_value vd ON vd.option_id = o.option_id AND vd.store_id = 0
                 LEFT JOIN eav_attribute_option_swatch ss ON ss.option_id = o.option_id AND ss.store_id = :store
                 LEFT JOIN eav_attribute_option_swatch sd ON sd.option_id = o.option_id AND sd.store_id = 0
                 WHERE o.attribute_id IN :ids ORDER BY o.sort_order, o.option_id",
                args! {ids: attribute_ids, store: store_id},
            )
            .await?)
    }
}

fn attribute(row: &Row) -> Attribute {
    Attribute {
        id: row.int("id"),
        code: row.text("code").to_string(),
        backend: row.text("backend").to_string(),
        input: row.text("input").to_string(),
        label: row.text("label").to_string(),
        is_filterable: row.int("is_filterable"),
        is_searchable: row.int("is_searchable") == 1,
        is_filterable_in_search: row.int("is_filterable_in_search") == 1,
        is_visible_in_advanced_search: row.int("is_visible_in_advanced_search") == 1,
        search_weight: row.int("search_weight"),
        used_for_sort_by: row.int("used_for_sort_by") == 1,
        position: row.int("position"),
    }
}
