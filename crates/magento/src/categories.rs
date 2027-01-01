use crate::{args, plain, unique, Entity, Error, Fields, Magento, Result, Row, Store};
use serde_json::{json, Map, Value};
use std::collections::HashMap;

const CODES: [&str; 12] = [
    "name",
    "is_active",
    "include_in_menu",
    "url_key",
    "url_path",
    "display_mode",
    "is_anchor",
    "page_layout",
    "image",
    "landing_page",
    "meta_title",
    "meta_description",
];
const KEPT: [&str; 8] = [
    "url_key",
    "url_path",
    "display_mode",
    "page_layout",
    "image",
    "landing_page",
    "meta_title",
    "meta_description",
];

pub struct Categories<'a>(pub &'a Magento);

impl Categories<'_> {
    /// id => the category, with `children` for as many levels as `depth`
    /// says and with `parents` from the top. For each level two queries,
    /// however many categories there are. `more`: other values to read,
    /// `["description"]`.
    pub async fn load(
        &self,
        ids: &[i64],
        store: &Store,
        depth: usize,
        more: &[&str],
    ) -> Result<HashMap<i64, Value>> {
        self.check(store).await?;
        let codes: Vec<&str> = CODES.iter().chain(more).copied().collect();
        let mut nodes: HashMap<i64, Map<String, Value>> = HashMap::new();
        let mut children: HashMap<i64, Vec<i64>> = HashMap::new();
        let mut above = HashMap::new();
        let mut rows = self.rows(&unique(ids.iter().copied()), "entity_id").await?;
        for step in 0..=depth {
            let own: Vec<i64> = rows.iter().map(|row| row.int("entity_id")).collect();
            // the categories above the first level come with the same query
            let parents: Vec<i64> = if step == 0 {
                unique(rows.iter().flat_map(path).filter(|id| !own.contains(id)))
                    .into_iter()
                    .collect()
            } else {
                Vec::new()
            };
            let wanted: Vec<i64> = own.iter().chain(&parents).copied().collect();
            let mut values = self
                .0
                .attributes()
                .values(&wanted, &codes, store.store_id, Entity::Category)
                .await?;
            for row in &rows {
                let id = row.int("entity_id");
                let own_values = values.remove(&id).unwrap_or_default();
                let mut node = category(row, &own_values);
                for code in more {
                    node.insert(
                        code.to_string(),
                        own_values
                            .get(*code)
                            .cloned()
                            .map_or(Value::Null, Value::String),
                    );
                }
                if step > 0 && node["is_active"] == true {
                    // a category that was asked together with its parent comes on two levels
                    let known = children.entry(row.int("parent_id")).or_default();
                    if !known.contains(&id) {
                        known.push(id);
                    }
                }
                nodes.insert(id, node);
            }
            above.extend(
                parents
                    .into_iter()
                    .filter_map(|id| Some((id, values.remove(&id)?))),
            );
            if step == depth || rows.is_empty() {
                break;
            }
            for id in &own {
                children.entry(*id).or_default();
            }
            rows = self.rows(&own, "parent_id").await?;
        }
        add_parents(&mut nodes, &above);
        Ok(unique(ids.iter().copied())
            .into_iter()
            .filter(|id| nodes.contains_key(id))
            .map(|id| (id, assemble(id, &nodes, &children)))
            .collect())
    }

    pub fn is_in(&self, category: &Value, store: &Store) -> bool {
        let path: Vec<i64> = category["path"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_i64)
            .collect();
        path.starts_with(&[1, store.root_category_id])
            || category.int("id") == store.root_category_id
    }

    async fn check(&self, store: &Store) -> Result<()> {
        let stores = self.0.stores();
        let permissions = stores
            .is_on("catalog/magento_catalogpermissions/enabled", store)
            .await?;
        if permissions
            || stores
                .is_on("btob/website_configuration/sharedcatalog_active", store)
                .await?
        {
            return Err(Error::not_answered("catalog permissions"));
        }
        Ok(())
    }

    /// The categories with these ids (`column`: `entity_id`) or under them (`parent_id`), in the order of the admin.
    async fn rows(&self, ids: &[i64], column: &'static str) -> Result<Vec<Row>> {
        let load = |ids: Vec<i64>| async move {
            let sql = format!(
                "SELECT entity_id, parent_id, path, level, position FROM catalog_category_entity WHERE {column} IN :ids"
            );
            let mut found: HashMap<i64, Vec<Row>> = HashMap::new();
            for row in self.0.db.select(&sql, args! {ids: ids}).await? {
                found.entry(row.int(column)).or_default().push(row);
            }
            Ok(found)
        };
        let space = format!("categories by {column}");
        // the children of a category are not under its tag: they stay for the time of the memory
        let found = match column {
            "entity_id" => self.0.of_categories(space, ids, load).await?,
            _ => self.0.by_ids(space, ids, load).await?,
        };
        let mut rows: Vec<Row> = found.into_values().flatten().collect();
        rows.sort_by_key(|row| (row.int("position"), row.int("entity_id")));
        Ok(rows)
    }

    /// id => how many products a visitor sees in it
    pub async fn product_counts(&self, ids: &[i64], store: &Store) -> Result<HashMap<i64, i64>> {
        let space = format!("category counts {}", store.store_id);
        let load = |ids: Vec<i64>| async move { self.product_counts_of(&ids, store).await };
        self.0.by_ids(space, ids, load).await
    }

    async fn product_counts_of(&self, ids: &[i64], store: &Store) -> Result<HashMap<i64, i64>> {
        let mut found: HashMap<i64, i64> = ids.iter().map(|id| (*id, 0)).collect();
        if ids.is_empty() {
            return Ok(found);
        }
        let stock = if self.0.stock().shows_sold_out(store).await? {
            ""
        } else {
            " JOIN cataloginventory_stock_status s ON s.product_id = i.product_id AND s.stock_status = 1"
        };
        let sql = format!(
            "SELECT i.category_id, COUNT(DISTINCT i.product_id) AS total FROM {index} i{stock}
             WHERE i.category_id IN :ids AND i.store_id = :store AND i.visibility IN (2, 4) GROUP BY i.category_id",
            index = self.index_table(store).await?
        );
        for row in self
            .0
            .db
            .select(&sql, args! {ids: ids, store: store.store_id})
            .await?
        {
            found.insert(row.int("category_id"), row.int("total"));
        }
        Ok(found)
    }

    /// product id => the ids of its categories
    pub async fn of_products(&self, ids: &[i64], store: &Store) -> Result<HashMap<i64, Vec<i64>>> {
        let space = format!("categories of products {}", store.store_id);
        let load = |ids: Vec<i64>| async move { self.of_products_of(&ids, store).await };
        self.0.of_products(space, ids, load).await
    }

    async fn of_products_of(&self, ids: &[i64], store: &Store) -> Result<HashMap<i64, Vec<i64>>> {
        let mut found: HashMap<i64, Vec<i64>> = ids.iter().map(|id| (*id, Vec::new())).collect();
        if ids.is_empty() {
            return Ok(found);
        }
        let sql = format!(
            "SELECT DISTINCT product_id, category_id FROM {index} WHERE product_id IN :ids AND store_id = :store
             AND category_id NOT IN (SELECT root_category_id FROM store_group) ORDER BY product_id, category_id",
            index = self.index_table(store).await?
        );
        for row in self
            .0
            .db
            .select(&sql, args! {ids: ids, store: store.store_id})
            .await?
        {
            found
                .entry(row.int("product_id"))
                .or_default()
                .push(row.int("category_id"));
        }
        Ok(found)
    }

    pub async fn index_table(&self, store: &Store) -> Result<String> {
        let own = format!("catalog_category_product_index_store{}", store.store_id);
        Ok(if self.0.has_table(&own).await? {
            own
        } else {
            "catalog_category_product_index".to_string()
        })
    }
}

fn path(row: &Row) -> Vec<i64> {
    let ids: Vec<i64> = row
        .text("path")
        .split('/')
        .filter_map(|id| id.parse().ok())
        .collect();
    ids.get(2..ids.len().saturating_sub(1))
        .unwrap_or_default()
        .to_vec()
}

fn category(row: &Row, values: &HashMap<String, String>) -> Map<String, Value> {
    let text = |code: &str| values.get(code).cloned().map_or(Value::Null, Value::String);
    let path: Vec<i64> = row
        .text("path")
        .split('/')
        .filter_map(|id| id.parse().ok())
        .collect();
    let mut node = Map::new();
    node.insert("id".into(), row.int("entity_id").into());
    node.insert("path".into(), json!(path));
    node.insert("level".into(), row.int("level").into());
    node.insert("position".into(), row.int("position").into());
    node.insert(
        "name".into(),
        values
            .get("name")
            .map(|name| plain(name))
            .map_or(Value::Null, Value::String),
    );
    node.insert(
        "is_active".into(),
        (values.get("is_active").map(String::as_str) == Some("1")).into(),
    );
    node.insert(
        "in_menu".into(),
        (values.get("include_in_menu").map_or("1", String::as_str) == "1").into(),
    );
    node.insert(
        "is_anchor".into(),
        values
            .get("is_anchor")
            .and_then(|flag| flag.parse::<i64>().ok())
            .map_or(Value::Null, Value::from),
    );
    node.insert("children".into(), Value::Null);
    for code in KEPT {
        node.insert(code.into(), text(code));
    }
    node
}

fn add_parents(
    nodes: &mut HashMap<i64, Map<String, Value>>,
    above: &HashMap<i64, HashMap<String, String>>,
) {
    let mut known: HashMap<i64, Value> = above
        .iter()
        .map(|(id, one)| {
            let text = |code: &str| one.get(code).cloned().map_or(Value::Null, Value::String);
            let active = one.get("is_active").map(String::as_str) == Some("1");
            let name = one.get("name").map(|name| plain(name));
            (*id, json!({"id": id, "name": name, "url_key": text("url_key"), "url_path": text("url_path"), "is_active": active}))
        })
        .collect();
    for (id, node) in nodes.iter() {
        let keys = ["id", "name", "url_key", "url_path", "is_active"];
        known.insert(
            *id,
            Value::Object(
                keys.iter()
                    .map(|key| (key.to_string(), node[*key].clone()))
                    .collect(),
            ),
        );
    }
    for node in nodes.values_mut() {
        let path: Vec<i64> = node["path"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_i64)
            .collect();
        let parents: Vec<Value> = path
            .iter()
            .enumerate()
            .filter(|(level, _)| *level >= 2 && *level + 1 < path.len())
            .filter_map(|(level, id)| {
                let one = known.get(id).filter(|one| one["is_active"] == true)?;
                Some(json!({"id": one["id"], "name": one["name"], "url_key": one["url_key"], "url_path": one["url_path"], "level": level}))
            })
            .collect();
        node.insert("parents".into(), Value::Array(parents));
    }
}

fn assemble(
    id: i64,
    nodes: &HashMap<i64, Map<String, Value>>,
    children: &HashMap<i64, Vec<i64>>,
) -> Value {
    let mut node = nodes[&id].clone();
    if let Some(ids) = children.get(&id) {
        node.insert(
            "children".into(),
            Value::Array(
                ids.iter()
                    .map(|child| assemble(*child, nodes, children))
                    .collect(),
            ),
        );
    }
    Value::Object(node)
}
