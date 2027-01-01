//! Plugin configuration validation and Draft 2020-12 JSON Schema trait.

use std::collections::{BTreeMap, HashMap};

use serde_json::{Map, Value, json};

use crate::error::ConfigError;

/// Configuration contract implemented by plugin config structs (or derived via
/// `#[derive(PluginConfig)]`).
pub trait PluginConfig: Send + Sync + 'static {
    /// Validates the configuration before lifecycle admission.
    fn validate(&self) -> Result<(), ConfigError> {
        Ok(())
    }

    /// Constructs a default configuration when no config bytes are provided.
    fn empty_config() -> Result<Self, String>
    where
        Self: Sized,
    {
        Err("plugin configuration is required".to_owned())
    }

    /// Emits a Draft 2020-12 JSON Schema describing this configuration type.
    #[must_use]
    fn json_schema() -> Value {
        json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "type": "object",
            "additionalProperties": false
        })
    }
}

impl PluginConfig for () {
    fn empty_config() -> Result<Self, String> {
        Ok(())
    }

    fn json_schema() -> Value {
        json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "type": "null"
        })
    }
}

/// Trait mapping Rust field types to Draft 2020-12 JSON Schema definitions.
///
/// Consumed by `#[derive(PluginConfig)]` so schema generation relies on the
/// Rust type system rather than brittle macro AST string matching.
pub trait JsonSchemaType {
    /// Whether fields of this type are required unless marked `#[serde(default)]`.
    const IS_REQUIRED: bool = true;

    /// Returns the JSON Schema fragment for this type.
    #[must_use]
    fn schema() -> Value;

    /// Returns the structural object schema fragment used when this type is
    /// embedded via `#[serde(flatten)]`.
    #[must_use]
    fn flattened_schema() -> Value {
        Self::schema()
    }
}

/// Merges a flattened object schema fragment into `base` (Draft 2020-12).
///
/// Merges `properties`, deduplicates `required`, combines `additionalProperties`,
/// and rejects non-object fragments or duplicate property names.
pub fn merge_flattened_schema(
    base: &mut Map<String, Value>,
    ext: Value,
) -> Result<(), ConfigError> {
    let Value::Object(ext_map) = ext else {
        return Err(ConfigError::message(
            "flattened schema must be a JSON object",
        ));
    };
    if let Some(ty) = ext_map.get("type")
        && ty.as_str() != Some("object")
    {
        return Err(ConfigError::message(
            "flattened schema must have type \"object\"",
        ));
    }

    if let Some(ext_props_val) = ext_map.get("properties") {
        let Value::Object(ext_props) = ext_props_val else {
            return Err(ConfigError::message(
                "flattened schema `properties` must be an object",
            ));
        };
        let base_props = base
            .entry("properties".to_owned())
            .or_insert_with(|| Value::Object(Map::new()));
        let Value::Object(base_props_map) = base_props else {
            return Err(ConfigError::message(
                "base schema `properties` must be an object",
            ));
        };
        for (k, v) in ext_props {
            if base_props_map.contains_key(k) {
                return Err(ConfigError::field(
                    k.clone(),
                    "duplicate field name in flattened schema",
                ));
            }
            base_props_map.insert(k.clone(), v.clone());
        }
    }

    if let Some(ext_req_val) = ext_map.get("required")
        && let Value::Array(ext_req) = ext_req_val
    {
        let base_req = base
            .entry("required".to_owned())
            .or_insert_with(|| Value::Array(Vec::new()));
        if let Value::Array(base_req_arr) = base_req {
            for item in ext_req {
                if !base_req_arr.contains(item) {
                    base_req_arr.push(item.clone());
                }
            }
        }
    }

    if let Some(ext_add) = ext_map.get("additionalProperties") {
        match (base.get("additionalProperties"), ext_add) {
            (None, _) => {
                base.insert("additionalProperties".to_owned(), ext_add.clone());
            }
            (Some(Value::Bool(false)), _) => {}
            (Some(Value::Bool(true)), Value::Bool(false)) => {
                base.insert("additionalProperties".to_owned(), Value::Bool(false));
            }
            _ => {}
        }
    }

    Ok(())
}

impl JsonSchemaType for bool {
    fn schema() -> Value {
        json!({ "type": "boolean" })
    }
}

macro_rules! impl_int_schema {
    ($($ty:ty),* $(,)?) => {
        $(
            impl JsonSchemaType for $ty {
                fn schema() -> Value {
                    json!({ "type": "integer" })
                }
            }
        )*
    };
}

impl_int_schema!(i8, i16, i32, i64, isize, u8, u16, u32, u64, usize);

impl JsonSchemaType for f32 {
    fn schema() -> Value {
        json!({ "type": "number" })
    }
}

impl JsonSchemaType for f64 {
    fn schema() -> Value {
        json!({ "type": "number" })
    }
}

impl JsonSchemaType for String {
    fn schema() -> Value {
        json!({ "type": "string" })
    }
}

impl JsonSchemaType for std::path::PathBuf {
    fn schema() -> Value {
        json!({ "type": "string" })
    }
}

impl<T: JsonSchemaType> JsonSchemaType for Option<T> {
    const IS_REQUIRED: bool = false;

    fn schema() -> Value {
        json!({
            "anyOf": [
                T::schema(),
                { "type": "null" }
            ]
        })
    }

    fn flattened_schema() -> Value {
        T::flattened_schema()
    }
}

impl<T: JsonSchemaType> JsonSchemaType for Box<T> {
    const IS_REQUIRED: bool = T::IS_REQUIRED;

    fn schema() -> Value {
        T::schema()
    }

    fn flattened_schema() -> Value {
        T::flattened_schema()
    }
}

impl<T: JsonSchemaType> JsonSchemaType for Vec<T> {
    fn schema() -> Value {
        json!({
            "type": "array",
            "items": T::schema()
        })
    }
}

impl<V: JsonSchemaType, S> JsonSchemaType for HashMap<String, V, S> {
    fn schema() -> Value {
        json!({
            "type": "object",
            "additionalProperties": V::schema()
        })
    }
}

impl<V: JsonSchemaType> JsonSchemaType for BTreeMap<String, V> {
    fn schema() -> Value {
        json!({
            "type": "object",
            "additionalProperties": V::schema()
        })
    }
}

impl JsonSchemaType for Value {
    fn schema() -> Value {
        Value::Object(Map::new())
    }
}

impl<T: ?Sized> JsonSchemaType for std::sync::Arc<T> {
    const IS_REQUIRED: bool = false;

    fn schema() -> Value {
        json!({ "type": "object" })
    }
}

impl JsonSchemaType for str {
    fn schema() -> Value {
        json!({ "type": "string" })
    }
}

impl<T: JsonSchemaType> JsonSchemaType for [T] {
    fn schema() -> Value {
        json!({
            "type": "array",
            "items": T::schema()
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FlattenedSchemaMergeCase {
        name: &'static str,
        base: Value,
        ext: Value,
        expect_ok: bool,
        expected_props: &'static [&'static str],
        expected_required: &'static [&'static str],
    }

    #[test]
    fn flattened_schema_merge_table() {
        let cases = [
            FlattenedSchemaMergeCase {
                name: "merge-disjoint-and-dedup-required",
                base: json!({
                    "type": "object",
                    "properties": { "a": { "type": "string" } },
                    "required": ["a"],
                    "additionalProperties": true
                }),
                ext: json!({
                    "type": "object",
                    "properties": { "b": { "type": "integer" } },
                    "required": ["a", "b"],
                    "additionalProperties": false
                }),
                expect_ok: true,
                expected_props: &["a", "b"],
                expected_required: &["a", "b"],
            },
            FlattenedSchemaMergeCase {
                name: "reject-non-object-fragment",
                base: json!({ "type": "object", "properties": {} }),
                ext: json!({ "type": "string" }),
                expect_ok: false,
                expected_props: &[],
                expected_required: &[],
            },
            FlattenedSchemaMergeCase {
                name: "reject-duplicate-field-name",
                base: json!({
                    "type": "object",
                    "properties": { "dup": { "type": "string" } }
                }),
                ext: json!({
                    "type": "object",
                    "properties": { "dup": { "type": "integer" } }
                }),
                expect_ok: false,
                expected_props: &[],
                expected_required: &[],
            },
        ];

        for case in cases {
            let mut base_map = case.base.as_object().cloned().unwrap();
            let res = merge_flattened_schema(&mut base_map, case.ext);
            assert_eq!(res.is_ok(), case.expect_ok, "case `{}` failed", case.name);
            if case.expect_ok {
                let props = base_map["properties"].as_object().unwrap();
                for &p in case.expected_props {
                    assert!(
                        props.contains_key(p),
                        "missing prop `{p}` in `{}`",
                        case.name
                    );
                }
                let req = base_map["required"].as_array().unwrap();
                assert_eq!(req.len(), case.expected_required.len());
                for &r in case.expected_required {
                    assert!(req.iter().any(|v| v.as_str() == Some(r)));
                }
                assert_eq!(base_map["additionalProperties"], json!(false));
            }
        }
    }

    #[test]
    fn empty_config_table() {
        assert!(<() as PluginConfig>::empty_config().is_ok());

        struct RequiredCfg;
        impl PluginConfig for RequiredCfg {}
        assert!(RequiredCfg::empty_config().is_err());

        assert_eq!(
            <Option<String> as JsonSchemaType>::flattened_schema(),
            json!({ "type": "string" })
        );
        assert_eq!(
            <Box<i32> as JsonSchemaType>::flattened_schema(),
            json!({ "type": "integer" })
        );
    }
}
