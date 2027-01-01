//! What a query asks for: read once, checked against the schema, and used
//! twice. `Selected` tells the library what to read, the nodes cut the
//! answer to exactly the asked fields.
use crate::schema::{self, named, Schema};
use crate::Failure;
use async_graphql_parser::types::{
    BaseType, Directive, DocumentOperations, ExecutableDocument, Field, OperationType, Selection,
    SelectionSet, Type,
};
use async_graphql_parser::Positioned;
use async_graphql_value::{ConstValue, Name};
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::sync::LazyLock;

const MAX_DEPTH: usize = 15;
const MAX_LENGTH: usize = 20_000;

/// A field of the answer.
#[derive(Debug)]
pub struct Node {
    /// the name in the answer: the alias, or the name of the field
    pub key: String,
    pub name: String,
    /// asked only of this type: `... on ConfigurableProduct`
    pub on: Option<String>,
    /// `None` for `__typename`
    pub ty: Option<Type>,
    pub args: Map<String, Value>,
    pub children: Vec<Node>,
}

/// The fields under a field, those of fragments too, with their arguments.
#[derive(Debug, Default)]
pub struct Selected {
    pub args: Map<String, Value>,
    pub fields: BTreeMap<String, Selected>,
}

static NOTHING: LazyLock<Selected> = LazyLock::new(Selected::default);

impl Selected {
    pub fn of(nodes: &[Node]) -> Result<Selected, Failure> {
        let mut selected = Selected::default();
        selected.add(nodes)?;
        Ok(selected)
    }

    fn add(&mut self, nodes: &[Node]) -> Result<(), Failure> {
        for node in nodes.iter().filter(|node| node.ty.is_some()) {
            let field = match self.fields.get_mut(&node.name) {
                Some(field) if field.args != node.args => {
                    return Err(Failure::left(
                        "a field asked twice with different arguments",
                    ))
                }
                Some(field) => field,
                None => self.fields.entry(node.name.clone()).or_insert(Selected {
                    args: node.args.clone(),
                    fields: BTreeMap::new(),
                }),
            };
            field.add(&node.children)?;
        }
        Ok(())
    }

    pub fn has(&self, name: &str) -> bool {
        self.fields.contains_key(name)
    }

    /// The fields under `name`; nothing when it is not asked for.
    pub fn get(&self, name: &str) -> &Selected {
        self.fields.get(name).unwrap_or(&NOTHING)
    }
}

/// The fields of `Query` that the request asks for.
pub fn plan(
    schema: &Schema,
    query: &str,
    operation: Option<&str>,
    variables: &Map<String, Value>,
) -> Result<Vec<Node>, Failure> {
    if query.len() > MAX_LENGTH {
        return Err(Failure::left("a query as long as this"));
    }
    let document = async_graphql_parser::parse_query(query)
        .map_err(|problem| Failure::Invalid(problem.to_string()))?;
    let operation = match (
        &document.operations,
        operation.filter(|name| !name.is_empty()),
    ) {
        (DocumentOperations::Single(one), _) => Some(&one.node),
        (DocumentOperations::Multiple(some), Some(name)) => some
            .iter()
            .find(|(known, _)| known.as_str() == name)
            .map(|(_, one)| &one.node),
        (DocumentOperations::Multiple(some), None) if some.len() == 1 => {
            some.values().next().map(|one| &one.node)
        }
        _ => None,
    };
    let Some(operation) = operation else {
        return Err(Failure::Invalid(
            "Must provide operation name if query contains multiple operations.".into(),
        ));
    };
    if operation.ty != OperationType::Query {
        return Err(Failure::left("a mutation"));
    }
    let mut variables = variables.clone();
    for definition in &operation.variable_definitions {
        let name = definition.node.name.node.as_str();
        if let (None, Some(default)) = (variables.get(name), &definition.node.default_value) {
            variables.insert(name.to_string(), json_of(default.node.clone())?);
        }
    }
    let reader = Reader {
        schema,
        document: &document,
        variables: &variables,
    };
    let mut nodes = Vec::new();
    reader.read(&operation.selection_set.node, "Query", None, 0, &mut nodes)?;
    Ok(nodes)
}

struct Reader<'a> {
    schema: &'a Schema,
    document: &'a ExecutableDocument,
    variables: &'a Map<String, Value>,
}

impl Reader<'_> {
    fn read(
        &self,
        set: &SelectionSet,
        parent: &str,
        on: Option<&str>,
        depth: usize,
        nodes: &mut Vec<Node>,
    ) -> Result<(), Failure> {
        if depth > MAX_DEPTH {
            return Err(Failure::left("a query as deep as this"));
        }
        for item in &set.items {
            match &item.node {
                Selection::Field(field) => {
                    if self.is_shown(&field.node.directives)? {
                        merge(nodes, self.field(&field.node, parent, on, depth)?)?;
                    }
                }
                Selection::FragmentSpread(spread) => {
                    let name = spread.node.fragment_name.node.as_str();
                    let Some((_, fragment)) = self
                        .document
                        .fragments
                        .iter()
                        .find(|(known, _)| known.as_str() == name)
                    else {
                        return Err(Failure::Invalid(format!("Unknown fragment \"{name}\".")));
                    };
                    if self.is_shown(&spread.node.directives)? {
                        let condition = fragment.node.type_condition.node.on.node.as_str();
                        self.read(
                            &fragment.node.selection_set.node,
                            parent,
                            self.narrowed(on, Some(condition), parent)?,
                            depth + 1,
                            nodes,
                        )?;
                    }
                }
                Selection::InlineFragment(fragment) => {
                    if self.is_shown(&fragment.node.directives)? {
                        let condition = fragment
                            .node
                            .type_condition
                            .as_ref()
                            .map(|condition| condition.node.on.node.as_str());
                        self.read(
                            &fragment.node.selection_set.node,
                            parent,
                            self.narrowed(on, condition, parent)?,
                            depth + 1,
                            nodes,
                        )?;
                    }
                }
            }
        }
        Ok(())
    }

    /// The type that the fields of a fragment are asked of.
    fn narrowed<'b>(
        &self,
        on: Option<&'b str>,
        condition: Option<&'b str>,
        parent: &str,
    ) -> Result<Option<&'b str>, Failure> {
        let Some(condition) = condition else {
            return Ok(on);
        };
        if !self.schema.is_composite(condition) {
            return Err(Failure::Invalid(format!("Unknown type \"{condition}\".")));
        }
        // `... on SimpleProduct { ... on ProductInterface {` is still about simple products
        let is_wider = condition == parent || on.is_some_and(|on| self.schema.is_a(on, condition));
        Ok(if is_wider { on } else { Some(condition) })
    }

    fn field(
        &self,
        field: &Field,
        parent: &str,
        on: Option<&str>,
        depth: usize,
    ) -> Result<Node, Failure> {
        let name = field.name.node.as_str();
        let key = field
            .alias
            .as_ref()
            .map_or(name, |alias| alias.node.as_str())
            .to_string();
        let owner = on.unwrap_or(parent);
        let mut node = Node {
            key,
            name: name.to_string(),
            on: on.map(str::to_string),
            ty: None,
            args: Map::new(),
            children: Vec::new(),
        };
        if name == "__typename" {
            return Ok(node);
        }
        if name.starts_with("__") {
            return Err(Failure::left("a question about the schema"));
        }
        let Some(definition) = self.schema.field(owner, name) else {
            return Err(Failure::Invalid(format!(
                "Cannot query field \"{name}\" on type \"{owner}\"."
            )));
        };
        node.args = self.arguments(field, definition, owner)?;
        let inside = named(&definition.ty);
        let asked = &field.selection_set.node;
        if self.schema.is_composite(inside) {
            if asked.items.is_empty() {
                return Err(Failure::Invalid(format!(
                    "Field \"{name}\" of type \"{inside}\" must have a selection of subfields."
                )));
            }
            self.read(asked, inside, None, depth + 1, &mut node.children)?;
        } else if !asked.items.is_empty() {
            return Err(Failure::Invalid(format!("Field \"{name}\" must not have a selection since type \"{inside}\" has no subfields.")));
        }
        node.ty = Some(definition.ty.clone());
        Ok(node)
    }

    fn arguments(
        &self,
        field: &Field,
        definition: &schema::Field,
        owner: &str,
    ) -> Result<Map<String, Value>, Failure> {
        let field_name = field.name.node.as_str();
        let mut args = Map::new();
        for (name, value) in &field.arguments {
            let name = name.node.as_str();
            if !definition
                .arguments
                .iter()
                .any(|argument| argument.name == name)
            {
                return Err(Failure::Invalid(format!(
                    "Unknown argument \"{name}\" on field \"{owner}.{field_name}\"."
                )));
            }
            args.insert(name.to_string(), self.value(&value.node)?);
        }
        for argument in &definition.arguments {
            match args.get(&argument.name).filter(|value| !value.is_null()) {
                Some(value) => check(value, &argument.ty, &argument.name)?,
                None => match &argument.default {
                    Some(default) => {
                        args.insert(argument.name.clone(), default.clone());
                    }
                    None if !argument.ty.nullable => {
                        let name = &argument.name;
                        return Err(Failure::Invalid(format!("Field \"{field_name}\" argument \"{name}\" of type \"{}\" is required.", argument.ty)));
                    }
                    None => {}
                },
            }
        }
        Ok(args)
    }

    /// A value of the query as JSON, with the variables put in.
    fn value(&self, value: &async_graphql_value::Value) -> Result<Value, Failure> {
        let known = |name: Name| -> Result<ConstValue, Failure> {
            let value = self
                .variables
                .get(name.as_str())
                .cloned()
                .unwrap_or(Value::Null);
            ConstValue::from_json(value).map_err(|problem| Failure::Invalid(problem.to_string()))
        };
        json_of(value.clone().into_const_with(known)?)
    }

    /// `@skip(if:)` and `@include(if:)`
    fn is_shown(&self, directives: &[Positioned<Directive>]) -> Result<bool, Failure> {
        let mut shown = true;
        for directive in directives {
            let name = directive.node.name.node.as_str();
            let condition = directive
                .node
                .arguments
                .iter()
                .find(|(argument, _)| argument.node.as_str() == "if");
            let condition = condition
                .map(|(_, value)| self.value(&value.node))
                .transpose()?
                .and_then(|value| value.as_bool());
            match (name, condition) {
                ("skip", Some(skip)) => shown &= !skip,
                ("include", Some(include)) => shown &= include,
                _ => return Err(Failure::Invalid(format!("Unknown directive \"@{name}\"."))),
            }
        }
        Ok(shown)
    }
}

fn json_of(value: ConstValue) -> Result<Value, Failure> {
    value
        .into_json()
        .map_err(|problem| Failure::Invalid(problem.to_string()))
}

/// The same field asked twice is one field with the fields of both.
fn merge(nodes: &mut Vec<Node>, node: Node) -> Result<(), Failure> {
    let Some(same) = nodes
        .iter_mut()
        .find(|known| known.key == node.key && known.on == node.on)
    else {
        nodes.push(node);
        return Ok(());
    };
    if same.name != node.name || same.args != node.args {
        return Err(Failure::Invalid(format!(
            "Fields \"{}\" conflict because they are different fields or have different arguments.",
            node.key
        )));
    }
    for child in node.children {
        merge(&mut same.children, child)?;
    }
    Ok(())
}

/// An argument of a simple type has a value of that type.
fn check(value: &Value, ty: &Type, name: &str) -> Result<(), Failure> {
    let BaseType::Named(wanted) = &ty.base else {
        return Ok(());
    };
    let fits = match wanted.as_str() {
        "Int" => value.is_i64(),
        "Float" => value.is_number(),
        "String" => value.is_string(),
        "Boolean" => value.is_boolean(),
        _ => true,
    };
    if fits {
        Ok(())
    } else {
        Err(Failure::Invalid(format!(
            "Argument \"{name}\" has invalid value {value}. Expected type \"{wanted}\"."
        )))
    }
}

/// The data cut to what was asked, in the types of the schema.
pub fn answer(schema: &Schema, data: &Value, ty: &Type, node: &Node) -> Result<Value, Failure> {
    if data.is_null() {
        return if ty.nullable {
            Ok(Value::Null)
        } else {
            Err(Failure::Internal(format!("no value for {}", node.key)))
        };
    }
    match &ty.base {
        BaseType::List(inside) => match data {
            Value::Array(items) => items
                .iter()
                .map(|item| answer(schema, item, inside, node))
                .collect(),
            _ => Err(Failure::Internal(format!("{} is not a list", node.key))),
        },
        BaseType::Named(name) if schema.is_composite(name) => {
            object(schema, data, name, &node.children)
        }
        BaseType::Named(name) => leaf(name, data)
            .ok_or_else(|| Failure::Internal(format!("{} is not {name}: {data}", node.key))),
    }
}

pub fn object(schema: &Schema, data: &Value, ty: &str, nodes: &[Node]) -> Result<Value, Failure> {
    let Some(fields) = data.as_object() else {
        return Err(Failure::Internal(format!("{ty} is not an object")));
    };
    let concrete = fields
        .get("__typename")
        .and_then(Value::as_str)
        .unwrap_or(ty);
    let mut found = Map::new();
    for node in nodes {
        if node
            .on
            .as_deref()
            .is_some_and(|on| !schema.is_a(concrete, on))
        {
            continue;
        }
        let value = match &node.ty {
            None => Value::String(concrete.to_string()),
            Some(ty) => answer(
                schema,
                fields.get(&node.name).unwrap_or(&Value::Null),
                ty,
                node,
            )?,
        };
        found.insert(node.key.clone(), value);
    }
    Ok(Value::Object(found))
}

fn leaf(ty: &str, data: &Value) -> Option<Value> {
    Some(match (ty, data) {
        ("Int", Value::Number(number)) => number
            .as_i64()
            .or_else(|| {
                number
                    .as_f64()
                    .filter(|real| real.fract() == 0.0)
                    .map(|real| real as i64)
            })?
            .into(),
        ("Int", Value::Bool(flag)) => i64::from(*flag).into(),
        ("Int", Value::String(text)) => text.parse::<i64>().ok()?.into(),
        ("Float", Value::Number(number)) => number.as_f64()?.into(),
        ("Float", Value::String(text)) => text.parse::<f64>().ok()?.into(),
        ("String" | "ID", Value::String(_)) => data.clone(),
        ("String" | "ID", Value::Number(number)) => number.to_string().into(),
        ("Boolean", Value::Bool(_)) => data.clone(),
        ("Boolean", Value::Number(number)) => (number.as_f64()? != 0.0).into(),
        ("Int" | "Float" | "String" | "ID" | "Boolean", _) => return None,
        _ => data.clone(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn asked(query: &str, variables: Value) -> Result<Vec<Node>, Failure> {
        plan(
            &Schema::magento(),
            query,
            None,
            variables.as_object().unwrap(),
        )
    }

    #[test]
    fn fragments_aliases_and_variables_are_read() {
        let query = "query($size: Int = 5, $with: Boolean!) { found: products(search: \"bag\", pageSize: $size) {
            items { sku ...More ... on ConfigurableProduct { variants { product { sku } } } } total_count @include(if: $with) } }
            fragment More on ProductInterface { name items: sku }";
        let nodes = asked(query, json!({"with": false})).unwrap();
        assert_eq!(
            (nodes[0].key.as_str(), nodes[0].name.as_str()),
            ("found", "products")
        );
        assert_eq!(
            nodes[0].args,
            *json!({"search": "bag", "pageSize": 5, "currentPage": 1})
                .as_object()
                .unwrap()
        );
        assert_eq!(nodes[0].children.len(), 1);
        let items = &nodes[0].children[0].children;
        assert_eq!(
            items
                .iter()
                .map(|node| node.key.as_str())
                .collect::<Vec<_>>(),
            ["sku", "name", "items", "variants"]
        );
        assert_eq!(items[3].on.as_deref(), Some("ConfigurableProduct"));
        let selected = Selected::of(&nodes).unwrap();
        assert!(selected
            .get("products")
            .get("items")
            .get("variants")
            .get("product")
            .has("sku"));
        assert!(!selected.get("products").has("total_count"));
    }

    #[test]
    fn what_magento_does_not_have_is_not_valid() {
        let invalid = |query: &str| matches!(asked(query, json!({})), Err(Failure::Invalid(_)));
        assert!(invalid("{ products(search: \"a\") { items { colour } } }"));
        assert!(invalid("{ products(search: \"a\") { items } }"));
        assert!(invalid(
            "{ products(search: \"a\", first: 1) { total_count } }"
        ));
        assert!(invalid(
            "{ products(search: \"a\", pageSize: \"many\") { total_count } }"
        ));
        assert!(invalid("{ route { relative_url } }"));
        assert!(invalid(
            "{ products(search: \"a\") { items { ...Missing } } }"
        ));
        assert!(invalid("{ products(search: \"a\") { items { ... on SimpleProduct { variants { product { sku } } } } } }"));
        assert!(invalid("{ storeConfig { code { deeper } } }"));
        assert!(invalid("{ storeConfig { code "));
    }

    #[test]
    fn a_mutation_and_a_question_about_the_schema_are_left() {
        let left = |query: &str| matches!(asked(query, json!({})), Err(Failure::Left(_)));
        assert!(left("mutation { createEmptyCart }"));
        assert!(left("{ __schema { types { name } } }"));
        assert!(left(&format!(
            "{{ storeConfig {{ code }} }} #{}",
            "x".repeat(MAX_LENGTH)
        )));
        let deep =
            "{ categoryList { ".to_string() + &"children { ".repeat(20) + "id" + &" }".repeat(22);
        assert!(left(&deep));
    }

    #[test]
    fn the_answer_has_what_was_asked_in_the_types_of_the_schema() {
        let schema = Schema::magento();
        let query = "{ products(search: \"a\") { n: total_count items { __typename id uid ... on ConfigurableProduct { variants { attributes { code } } }
            rating_summary price_range { minimum_price { final_price { value } } } } } }";
        let nodes = plan(&schema, query, None, &Map::new()).unwrap();
        let data = json!({"total_count": 2.0, "secret": 1, "items": [
            {"__typename": "SimpleProduct", "id": 1, "uid": 7, "rating_summary": 80, "variants": [{"attributes": []}],
             "price_range": {"minimum_price": {"final_price": {"value": 34, "currency": "USD"}}}},
            {"__typename": "ConfigurableProduct", "id": "2", "uid": "Mg==", "rating_summary": 0, "variants": [{"attributes": [{"code": "color", "label": "Color"}]}],
             "price_range": {"minimum_price": {"final_price": {"value": 5.5}}}}]});
        let found = answer(&schema, &data, nodes[0].ty.as_ref().unwrap(), &nodes[0]).unwrap();
        assert_eq!(
            found,
            json!({"n": 2, "items": [
            {"__typename": "SimpleProduct", "id": 1, "uid": "7", "rating_summary": 80.0, "price_range": {"minimum_price": {"final_price": {"value": 34.0}}}},
            {"__typename": "ConfigurableProduct", "id": 2, "uid": "Mg==", "variants": [{"attributes": [{"code": "color"}]}], "rating_summary": 0.0,
             "price_range": {"minimum_price": {"final_price": {"value": 5.5}}}}]})
        );
        assert_eq!(found.to_string().matches("34.0").count(), 1);
    }

    #[test]
    fn a_value_that_must_be_there_and_is_not_is_an_error() {
        let schema = Schema::magento();
        let nodes = plan(
            &schema,
            "{ products(search: \"a\") { items { uid } } }",
            None,
            &Map::new(),
        )
        .unwrap();
        let found = answer(
            &schema,
            &json!({"items": [{"__typename": "SimpleProduct"}]}),
            nodes[0].ty.as_ref().unwrap(),
            &nodes[0],
        );
        assert!(matches!(found, Err(Failure::Internal(_))));
    }
}
