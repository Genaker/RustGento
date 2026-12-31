//! The types of Magento's schema, read from `schema.graphql`.
use async_graphql_parser::types::{BaseType, Type, TypeKind, TypeSystemDefinition};
use serde_json::Value;
use std::collections::HashMap;

pub const SDL: &str = include_str!("../schema.graphql");
const SCALARS: [&str; 5] = ["String", "Int", "Float", "Boolean", "ID"];

pub struct Argument {
    pub name: String,
    pub ty: Type,
    pub default: Option<Value>,
}

pub struct Field {
    pub ty: Type,
    pub arguments: Vec<Argument>,
}

enum Kind {
    /// a scalar or an enum: a value
    Leaf,
    /// what a query sends
    Input,
    /// a type or an interface: it has fields
    Composite {
        fields: HashMap<String, Field>,
        implements: Vec<String>,
    },
}

pub struct Schema {
    types: HashMap<String, Kind>,
}

impl Schema {
    /// Magento's schema. The text is part of the program, so a mistake in it is found by the tests.
    pub fn magento() -> Self {
        Self::read(SDL).expect("schema.graphql")
    }

    pub fn read(sdl: &str) -> Result<Self, String> {
        let document =
            async_graphql_parser::parse_schema(sdl).map_err(|problem| problem.to_string())?;
        let mut types: HashMap<String, Kind> = SCALARS
            .iter()
            .map(|name| (name.to_string(), Kind::Leaf))
            .collect();
        for definition in document.definitions {
            let TypeSystemDefinition::Type(definition) = definition else {
                continue;
            };
            let kind = match definition.node.kind {
                TypeKind::Scalar | TypeKind::Enum(_) => Kind::Leaf,
                TypeKind::InputObject(_) => Kind::Input,
                TypeKind::Object(object) => composite(object.fields, object.implements)?,
                TypeKind::Interface(interface) => {
                    composite(interface.fields, interface.implements)?
                }
                TypeKind::Union(_) => return Err("a union".into()),
            };
            types.insert(definition.node.name.node.to_string(), kind);
        }
        let schema = Schema { types };
        schema.check()?;
        Ok(schema)
    }

    /// Every type that a field names is in the schema.
    fn check(&self) -> Result<(), String> {
        for (name, kind) in &self.types {
            let Kind::Composite { fields, implements } = kind else {
                continue;
            };
            let used = fields.values().flat_map(|field| {
                std::iter::once(&field.ty)
                    .chain(field.arguments.iter().map(|argument| &argument.ty))
            });
            for ty in used.map(named).chain(implements.iter().map(String::as_str)) {
                if !self.types.contains_key(ty) {
                    return Err(format!("{name} uses {ty}, which is not in the schema"));
                }
            }
        }
        Ok(())
    }

    pub fn field(&self, ty: &str, name: &str) -> Option<&Field> {
        match self.types.get(ty)? {
            Kind::Composite { fields, .. } => fields.get(name),
            _ => None,
        }
    }

    pub fn fields(&self, ty: &str) -> Vec<&str> {
        match self.types.get(ty) {
            Some(Kind::Composite { fields, .. }) => fields.keys().map(String::as_str).collect(),
            _ => Vec::new(),
        }
    }

    pub fn is_composite(&self, ty: &str) -> bool {
        matches!(self.types.get(ty), Some(Kind::Composite { .. }))
    }

    /// `SimpleProduct` is a `ProductInterface`, and a `SimpleProduct`.
    pub fn is_a(&self, ty: &str, wanted: &str) -> bool {
        ty == wanted
            || matches!(self.types.get(ty), Some(Kind::Composite { implements, .. }) if implements.iter().any(|name| name == wanted))
    }
}

fn composite(
    fields: Vec<async_graphql_parser::Positioned<async_graphql_parser::types::FieldDefinition>>,
    implements: Vec<async_graphql_parser::Positioned<async_graphql_value::Name>>,
) -> Result<Kind, String> {
    let mut found = HashMap::new();
    for field in fields {
        let field = field.node;
        let mut arguments = Vec::new();
        for argument in field.arguments {
            let argument = argument.node;
            let default = argument
                .default_value
                .map(|value| value.node.into_json())
                .transpose()
                .map_err(|problem| problem.to_string())?;
            arguments.push(Argument {
                name: argument.name.node.to_string(),
                ty: argument.ty.node,
                default,
            });
        }
        found.insert(
            field.name.node.to_string(),
            Field {
                ty: field.ty.node,
                arguments,
            },
        );
    }
    Ok(Kind::Composite {
        fields: found,
        implements: implements
            .into_iter()
            .map(|name| name.node.to_string())
            .collect(),
    })
}

/// `[Money!]!` => `Money`
pub fn named(ty: &Type) -> &str {
    match &ty.base {
        BaseType::Named(name) => name.as_str(),
        BaseType::List(inside) => named(inside),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_schema_of_magento_is_read() {
        let schema = Schema::magento();
        assert!(schema.is_composite("ConfigurableProduct"));
        assert!(!schema.is_composite("ProductStockStatus"));
        assert!(schema.is_a("ConfigurableProduct", "ProductInterface"));
        assert!(!schema.is_a("SimpleProduct", "ConfigurableProduct"));
        let products = schema.field("Query", "products").unwrap();
        let size = products
            .arguments
            .iter()
            .find(|argument| argument.name == "pageSize")
            .unwrap();
        assert_eq!(size.default, Some(Value::from(20)));
        assert_eq!(
            named(&schema.field("Products", "items").unwrap().ty),
            "ProductInterface"
        );
        assert!(schema.field("SimpleProduct", "variants").is_none());
    }

    #[test]
    fn a_type_that_is_not_there_is_a_mistake() {
        assert!(Schema::read("type Query { one: Missing }").is_err());
    }
}
