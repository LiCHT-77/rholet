use jsonschema::{
    ValidationError,
    error::{TypeKind, ValidationErrorKind},
    paths::LocationSegment,
};
use serde_json::Value;

/// Checks tool input against its schema, in JSON Schema 2020-12 unless `$schema` names another
/// draft. References outside the schema are an error, because following them would let whoever
/// wrote the schema choose what this process fetches.
pub fn validate(schema: &Value, value: &Value) -> Result<(), String> {
    validate_as("input", schema, value)
}

pub fn validate_as(what: &str, schema: &Value, value: &Value) -> Result<(), String> {
    let validator =
        jsonschema::validator_for(schema).map_err(|e| format!("the schema cannot be used: {e}"))?;
    validator.validate(value).map_err(|e| explain(what, &e))
}

fn explain(what: &str, error: &ValidationError) -> String {
    let mut at = what.to_owned();
    for segment in error.instance_path() {
        match segment {
            LocationSegment::Property(name) => at.push_str(&format!(".{name}")),
            LocationSegment::Index(index) => at.push_str(&format!("[{index}]")),
        }
    }
    match error.kind() {
        ValidationErrorKind::Type { kind } => {
            let names: Vec<_> = match kind {
                TypeKind::Single(name) => vec![name.to_string()],
                TypeKind::Multiple(names) => names.iter().map(|n| n.to_string()).collect(),
            };
            format!("{at} must be of type {}", names.join(" or "))
        }
        ValidationErrorKind::Enum { options } => format!("{at} must be one of {options}"),
        ValidationErrorKind::Minimum { limit } => format!("{at} must be at least {limit}"),
        ValidationErrorKind::MinLength { limit } => format!("{at} must have at least {limit} characters"),
        ValidationErrorKind::Required { property } => {
            format!("{at}.{} is required", property.as_str().unwrap_or_default())
        }
        ValidationErrorKind::AdditionalProperties { unexpected }
        | ValidationErrorKind::UnevaluatedProperties { unexpected } => {
            format!("{at}.{} is not known", unexpected.join(", "))
        }
        _ => format!("{at}: {}", error.masked()),
    }
}

#[cfg(test)]
mod tests {
    use super::validate;
    use serde_json::{Value, json};
    use std::fs;

    #[test]
    fn names_the_offending_field() {
        let schema = json!({
            "type": "object",
            "required": ["path"],
            "additionalProperties": false,
            "properties": {
                "path": {"type": "string", "minLength": 1},
                "limit": {"type": "integer", "minimum": 1},
                "tags": {"type": "array", "items": {"enum": ["a", "b"]}},
            },
        });
        let error = |value: Value| validate(&schema, &value).unwrap_err();
        assert_eq!(
            validate(&schema, &json!({"path": "x", "limit": 2.0, "tags": ["a"]})),
            Ok(())
        );
        assert_eq!(error(json!([])), "input must be of type object");
        assert_eq!(error(json!({})), "input.path is required");
        assert_eq!(
            error(json!({"path": ""})),
            "input.path must have at least 1 characters"
        );
        assert_eq!(
            error(json!({"path": "x", "limit": 0})),
            "input.limit must be at least 1"
        );
        assert_eq!(
            error(json!({"path": "x", "limit": 1.5})),
            "input.limit must be of type integer"
        );
        assert_eq!(
            error(json!({"path": "x", "tags": ["c"]})),
            r#"input.tags[0] must be one of ["a","b"]"#
        );
        assert_eq!(error(json!({"path": "x", "y": 1})), "input.y is not known");
    }

    #[test]
    fn applies_the_whole_2020_12_vocabulary() {
        let schema = json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "type": "object",
            "$defs": {"port": {"type": "integer", "maximum": 65535}},
            "properties": {
                "port": {"$ref": "#/$defs/port"},
                "pair": {"prefixItems": [{"type": "string"}, {"type": "number"}], "items": false},
            },
            "oneOf": [{"required": ["port"]}, {"required": ["pair"]}],
            "unevaluatedProperties": false,
        });
        let error = |value: Value| validate(&schema, &value).unwrap_err();
        assert_eq!(validate(&schema, &json!({"port": 80})), Ok(()));
        assert!(error(json!({"port": 70000})).starts_with("input.port: "));
        assert_eq!(
            error(json!({"pair": ["a", "b"]})),
            "input.pair[1] must be of type number"
        );
        assert!(error(json!({})).starts_with("input: "));
        assert_eq!(error(json!({"port": 1, "z": 1})), "input.z is not known");
    }

    #[test]
    fn a_reference_outside_the_schema_is_not_followed() {
        let file = tempfile::NamedTempFile::new().unwrap();
        fs::write(file.path(), "{}").unwrap();
        for target in [
            "http://127.0.0.1:9/schema.json".to_owned(),
            format!("file://{}", file.path().display()),
        ] {
            let schema = json!({"type": "object", "properties": {"a": {"$ref": target}}});
            let error = validate(&schema, &json!({"a": 1})).unwrap_err();
            assert!(error.starts_with("the schema cannot be used"), "{error}");
        }
    }

    #[test]
    fn a_recursive_schema_ends() {
        let schema = json!({"properties": {"child": {"$ref": "#"}, "name": {"type": "string"}}});
        assert_eq!(
            validate(&schema, &json!({"child": {"child": {"name": 1}}})).unwrap_err(),
            "input.child.child.name must be of type string"
        );
        let _ = validate(&json!({"$ref": "#"}), &json!({}));
    }
}
