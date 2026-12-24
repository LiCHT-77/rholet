use serde_json::Value;

pub fn validate(schema: &Value, value: &Value) -> Result<(), String> {
    check(schema, value, "input")
}

fn is_type(name: &str, value: &Value) -> bool {
    match name {
        "object" => value.is_object(),
        "array" => value.is_array(),
        "string" => value.is_string(),
        "boolean" => value.is_boolean(),
        "null" => value.is_null(),
        "number" => value.is_number(),
        "integer" => value.as_f64().is_some_and(|n| n.fract() == 0.0),
        _ => true,
    }
}

fn check(schema: &Value, value: &Value, at: &str) -> Result<(), String> {
    let names: Vec<&str> = match &schema["type"] {
        Value::String(name) => vec![name],
        Value::Array(names) => names.iter().filter_map(Value::as_str).collect(),
        _ => vec![],
    };
    if !names.is_empty() && !names.iter().any(|name| is_type(name, value)) {
        return Err(format!("{at} must be of type {}", names.join(" or ")));
    }
    if let Some(allowed) = schema["enum"].as_array()
        && !allowed.contains(value)
    {
        return Err(format!("{at} must be one of {}", schema["enum"]));
    }
    if let (Some(min), Some(n)) = (schema["minimum"].as_f64(), value.as_f64())
        && n < min
    {
        return Err(format!("{at} must be at least {min}"));
    }
    if let (Some(min), Some(text)) = (schema["minLength"].as_u64(), value.as_str())
        && (text.chars().count() as u64) < min
    {
        return Err(format!("{at} must have at least {min} characters"));
    }
    if let Some(object) = value.as_object() {
        for name in schema["required"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
        {
            if !object.contains_key(name) {
                return Err(format!("{at}.{name} is required"));
            }
        }
        for (name, value) in object {
            match schema["properties"].get(name) {
                Some(property) => check(property, value, &format!("{at}.{name}"))?,
                None if schema["additionalProperties"] == false => {
                    return Err(format!("{at}.{name} is not known"));
                }
                None => {}
            }
        }
    }
    if let (Some(items), Some(values)) = (schema.get("items"), value.as_array()) {
        for (i, value) in values.iter().enumerate() {
            check(items, value, &format!("{at}[{i}]"))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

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
}
