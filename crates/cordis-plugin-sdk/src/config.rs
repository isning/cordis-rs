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
