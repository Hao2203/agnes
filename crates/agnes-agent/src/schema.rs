//! JSON Schema generation and sanitizing for structured outputs.
//!
//! Anthropic structured outputs accept a subset of JSON Schema: every object
//! must be closed with `additionalProperties: false`, and numeric, string, and
//! array constraints are rejected. `schemars` emits a richer schema, so every
//! generated or user-supplied schema passes through [`sanitize`] before being
//! sent to a provider.

use schemars::JsonSchema;
use serde_json::Value;

/// Keywords Anthropic structured outputs rejects or does not define.
const UNSUPPORTED: &[&str] = &[
    "$schema",
    "$id",
    "$comment",
    "minimum",
    "maximum",
    "exclusiveMinimum",
    "exclusiveMaximum",
    "multipleOf",
    "minLength",
    "maxLength",
    "pattern",
    "minItems",
    "maxItems",
    "uniqueItems",
    "contains",
    "minContains",
    "maxContains",
    "prefixItems",
    "minProperties",
    "maxProperties",
    "propertyNames",
    "dependentRequired",
    "dependentSchemas",
    "if",
    "then",
    "else",
    "not",
];

/// Builds a sanitized schema describing `T`.
pub(crate) fn for_type<T: JsonSchema>() -> Result<Value, serde_json::Error> {
    let schema = schemars::schema_for!(T);
    let mut value = serde_json::to_value(schema)?;
    sanitize(&mut value);
    Ok(value)
}

/// Removes unsupported constraints, closes every object, and rewrites `oneOf`
/// as `anyOf` so the schema is accepted by Anthropic structured outputs.
pub(crate) fn sanitize(value: &mut Value) {
    let Value::Object(map) = value else {
        return;
    };
    for key in UNSUPPORTED {
        map.remove(*key);
    }
    if let Some(one_of) = map.remove("oneOf") {
        map.entry("anyOf").or_insert(one_of);
    }
    for key in ["properties", "patternProperties", "$defs", "definitions"] {
        if let Some(Value::Object(children)) = map.get_mut(key) {
            for child in children.values_mut() {
                sanitize(child);
            }
        }
    }
    for key in ["items", "additionalProperties"] {
        if let Some(child) = map.get_mut(key) {
            sanitize(child);
        }
    }
    for key in ["allOf", "anyOf"] {
        if let Some(Value::Array(children)) = map.get_mut(key) {
            for child in children {
                sanitize(child);
            }
        }
    }
    let is_object =
        map.get("type").and_then(Value::as_str) == Some("object") || map.contains_key("properties");
    if is_object {
        map.insert("additionalProperties".to_owned(), Value::Bool(false));
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::sanitize;

    #[test]
    fn strips_unsupported_keywords_and_closes_objects() {
        let mut schema = json!({
            "type": "object",
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "properties": {
                "age": {"type": "integer", "minimum": 0, "maximum": 120},
                "tags": {
                    "type": "array",
                    "items": {"type": "string", "minLength": 1}
                }
            },
            "required": ["age"]
        });
        sanitize(&mut schema);
        assert_eq!(
            schema,
            json!({
                "type": "object",
                "properties": {
                    "age": {"type": "integer"},
                    "tags": {
                        "type": "array",
                        "items": {"type": "string"}
                    }
                },
                "required": ["age"],
                "additionalProperties": false
            })
        );
    }

    #[test]
    fn closes_nested_objects_in_defs() {
        let mut schema = json!({
            "$defs": {
                "Inner": {
                    "type": "object",
                    "properties": {"x": {"type": "string"}}
                }
            }
        });
        sanitize(&mut schema);
        assert_eq!(
            schema["$defs"]["Inner"]["additionalProperties"],
            json!(false)
        );
    }

    #[test]
    fn rewrites_one_of_as_any_of() {
        let mut schema = json!({
            "oneOf": [{"type": "string"}, {"type": "integer"}]
        });
        sanitize(&mut schema);
        assert_eq!(
            schema,
            json!({"anyOf": [{"type": "string"}, {"type": "integer"}]})
        );
    }
}
