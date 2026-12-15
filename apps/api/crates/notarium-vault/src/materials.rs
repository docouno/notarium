//! One-way publication of the accepted schema and explicitly bound Skill notes.

use std::{collections::BTreeMap, fmt::Write};

use notarium_core::{
    DomainError,
    error::PortError,
    query::{FieldSchema, FieldType, ScalarType},
};

mod publication;
pub use publication::{MaterialError, ReservedConflict, ReservedConflictKind, ReservedMaterials};

pub const FIELDS_SCHEMA_PATH: &str = ".notarium/fields/schema.yaml";

fn scalar_name(scalar: ScalarType) -> &'static str {
    match scalar {
        ScalarType::String => "string",
        ScalarType::Bool => "bool",
        ScalarType::Number => "number",
        ScalarType::Date => "date",
        ScalarType::Timestamp => "timestamp",
    }
}

fn yaml_key(key: &str) -> String {
    let simple = key.as_bytes().first().is_some_and(u8::is_ascii_lowercase)
        && key
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'_')
        && !matches!(
            key,
            "null" | "true" | "false" | "yes" | "no" | "on" | "off" | "y" | "n"
        );
    if simple {
        key.into()
    } else {
        // JSON supplies the double-quoted scalar syntax. Escape characters
        // that YAML reserves or older readers may treat as line breaks.
        let quoted = serde_json::to_string(key).expect("serializing a string cannot fail");
        let mut yaml = String::with_capacity(quoted.len());
        for ch in quoted.chars() {
            match ch {
                '\u{7f}'..='\u{9f}' | '\u{2028}' | '\u{2029}' | '\u{fffe}' | '\u{ffff}' => {
                    write!(yaml, "\\u{:04x}", u32::from(ch)).unwrap();
                }
                _ => yaml.push(ch),
            }
        }
        yaml
    }
}

pub fn schema_yaml(fields: &BTreeMap<String, FieldSchema>) -> String {
    if fields.is_empty() {
        return "version: 1\nfields: {}\n".into();
    }
    let mut yaml = String::from("version: 1\nfields:\n");
    for (key, field) in fields {
        let (kind, items) = match field.kind {
            FieldType::Scalar(scalar) => (scalar_name(scalar), None),
            FieldType::List(scalar) => ("list", Some(scalar_name(scalar))),
            FieldType::Map => ("map", None),
        };
        writeln!(yaml, "  {}:\n    type: {kind}", yaml_key(key)).unwrap();
        if let Some(items) = items {
            writeln!(yaml, "    items: {items}").unwrap();
        }
        writeln!(yaml, "    nullable: {}", field.nullable).unwrap();
    }
    yaml
}

fn no_access(error: &PortError) -> bool {
    matches!(
        error,
        PortError::Domain(DomainError::ResourceNotFound | DomainError::AccessDenied)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exports_the_typed_descriptor_in_stable_order() {
        let fields = BTreeMap::from([(
            "due".into(),
            FieldSchema {
                kind: FieldType::Scalar(ScalarType::Date),
                nullable: true,
            },
        )]);
        assert_eq!(
            schema_yaml(&fields),
            "version: 1\nfields:\n  due:\n    type: date\n    nullable: true\n"
        );
        let mut fields = fields;
        fields.insert(
            "owner:\n\"name\"".into(),
            FieldSchema {
                kind: FieldType::Map,
                nullable: false,
            },
        );
        fields.insert(
            "true".into(),
            FieldSchema {
                kind: FieldType::List(ScalarType::Timestamp),
                nullable: true,
            },
        );
        assert_eq!(
            schema_yaml(&fields),
            concat!(
                "version: 1\nfields:\n  due:\n    type: date\n    nullable: true\n",
                "  \"owner:\\n\\\"name\\\"\":\n    type: map\n    nullable: false\n",
                "  \"true\":\n    type: list\n    items: timestamp\n    nullable: true\n",
            )
        );
        assert_eq!(schema_yaml(&BTreeMap::new()), "version: 1\nfields: {}\n");
    }
}
