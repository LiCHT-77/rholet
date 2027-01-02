//! Validation for the form-mode elicitation subset shared by ACP v1 and v2.

use serde_json::{Map, Value};
use std::fmt;

const OBJECT_KEYS: &[&str] = &["type", "title", "description", "properties", "required", "_meta"];
const STRING_KEYS: &[&str] = &[
    "type",
    "title",
    "description",
    "minLength",
    "maxLength",
    "format",
    "default",
    "enum",
    "oneOf",
    "_meta",
];
const NUMBER_KEYS: &[&str] = &[
    "type",
    "title",
    "description",
    "minimum",
    "maximum",
    "default",
    "_meta",
];
const BOOLEAN_KEYS: &[&str] = &["type", "title", "description", "default", "_meta"];
const ARRAY_KEYS: &[&str] = &[
    "type",
    "title",
    "description",
    "minItems",
    "maxItems",
    "items",
    "default",
    "_meta",
];
const ITEMS_KEYS: &[&str] = &["type", "enum", "anyOf", "_meta"];
const OPTION_KEYS: &[&str] = &["const", "title", "description", "_meta"];
const FORMATS: &[&str] = &["email", "uri", "date", "date-time"];

/// `_meta` key marking a field satisfied either by itself or by a companion free-text field.
pub const REQUIRED_ALTERNATIVE_META: &str = "rholet:required-alternative";

fn error(path: &str, message: impl fmt::Display) -> String {
    format!("{path}: {message}")
}

fn as_object<'a>(value: &'a Value, path: &str) -> Result<&'a Map<String, Value>, String> {
    value.as_object().ok_or_else(|| error(path, "must be an object"))
}

fn keys(object: &Map<String, Value>, allowed: &[&str], path: &str) -> Result<(), String> {
    for key in object.keys() {
        if !allowed.contains(&key.as_str()) {
            return Err(error(path, format!("unsupported key {key}")));
        }
    }
    Ok(())
}

fn string<'a>(object: &'a Map<String, Value>, key: &str, path: &str) -> Result<Option<&'a str>, String> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) => Ok(Some(value)),
        _ => Err(error(path, format!("{key} must be a string"))),
    }
}

fn number_value(object: &Map<String, Value>, key: &str, path: &str) -> Result<Option<f64>, String> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_f64()
            .map(Some)
            .ok_or_else(|| error(path, format!("{key} must be a number"))),
    }
}

fn boolean(object: &Map<String, Value>, key: &str, path: &str) -> Result<(), String> {
    match object.get(key) {
        None | Some(Value::Null | Value::Bool(_)) => Ok(()),
        _ => Err(error(path, format!("{key} must be a boolean"))),
    }
}

fn strings<'a>(
    object: &'a Map<String, Value>,
    key: &str,
    path: &str,
) -> Result<Option<Vec<&'a str>>, String> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(values)) => values
            .iter()
            .map(|value| {
                value
                    .as_str()
                    .ok_or_else(|| error(path, format!("{key} must contain only strings")))
            })
            .collect::<Result<Vec<_>, _>>()
            .map(Some),
        _ => Err(error(path, format!("{key} must be an array of strings"))),
    }
}

fn non_negative_u64(object: &Map<String, Value>, key: &str, path: &str) -> Result<Option<u64>, String> {
    match object.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(value) => value
            .as_u64()
            .map(Some)
            .ok_or_else(|| error(path, format!("{key} must be a non-negative integer"))),
    }
}

fn contains_pattern(value: &Value) -> bool {
    match value {
        Value::Object(object) => object
            .iter()
            .any(|(key, value)| key != "_meta" && (key == "pattern" || contains_pattern(value))),
        Value::Array(values) => values.iter().any(contains_pattern),
        _ => false,
    }
}

/// Puts a space before every word of identifiers such as `accessToken` and `APIToken`.
fn split_camel_case(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::new();
    for (i, c) in chars.iter().enumerate() {
        let after_capital = i > 0 && chars[i - 1].is_ascii_uppercase();
        let before_small = chars.get(i + 1).is_some_and(char::is_ascii_lowercase);
        if c.is_ascii_uppercase() && (!after_capital || before_small) {
            out.push(' ');
        }
        out.push(*c);
    }
    out
}

fn secretish(text: &str) -> bool {
    names_secret(text)
        || text
            .split(|c: char| !c.is_ascii_alphanumeric())
            .map(split_camel_case)
            .any(|words| words.trim().contains(' ') && names_secret(&words))
}

fn names_secret(text: &str) -> bool {
    let normalized: String = text
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .collect();
    let words: Vec<_> = normalized.split('_').filter(|word| !word.is_empty()).collect();
    if words.iter().any(|word| {
        matches!(
            *word,
            "password" | "passphrase" | "secret" | "credential" | "credentials" | "apikey"
        )
    }) || (words.contains(&"api") && words.contains(&"key"))
        || (words.contains(&"private") && words.contains(&"key"))
    {
        return true;
    }
    if !words.contains(&"token") {
        return false;
    }
    if words.iter().any(|word| {
        matches!(
            *word,
            "access"
                | "refresh"
                | "auth"
                | "authentication"
                | "api"
                | "bearer"
                | "personal"
                | "session"
                | "oauth"
                | "jwt"
                | "pat"
        )
    }) {
        return true;
    }
    !words.iter().any(|word| {
        matches!(
            *word,
            "budget"
                | "budgets"
                | "limit"
                | "limits"
                | "count"
                | "cost"
                | "usage"
                | "quota"
                | "context"
                | "size"
        )
    })
}

fn required_alternative(object: &Map<String, Value>) -> Option<&str> {
    object
        .get("_meta")
        .and_then(Value::as_object)?
        .get(REQUIRED_ALTERNATIVE_META)
        .and_then(Value::as_str)
}

fn common_text(object: &Map<String, Value>, path: &str) -> Result<(), String> {
    string(object, "title", path)?;
    string(object, "description", path)?;
    for key in ["title", "description"] {
        if let Some(text) = string(object, key, path)?
            && secretish(text)
        {
            return Err(error(
                path,
                "form mode must not request passwords, tokens, keys, or other credentials",
            ));
        }
    }
    Ok(())
}

fn titled_options(object: &Map<String, Value>, key: &str, path: &str) -> Result<Option<Vec<String>>, String> {
    let Some(options) = object.get(key) else {
        return Ok(None);
    };
    let options = options
        .as_array()
        .ok_or_else(|| error(path, format!("{key} must be an array")))?;
    if options.is_empty() {
        return Err(error(path, format!("{key} must not be empty")));
    }
    let mut out = Vec::new();
    for option in options {
        let option = as_object(option, path)?;
        keys(option, OPTION_KEYS, path)?;
        let value =
            string(option, "const", path)?.ok_or_else(|| error(path, "an option needs a const string"))?;
        string(option, "title", path)?.ok_or_else(|| error(path, "an option needs a title string"))?;
        string(option, "description", path)?;
        out.push(value.to_owned());
    }
    Ok(Some(out))
}

fn validate_enum(object: &Map<String, Value>, path: &str) -> Result<(), String> {
    let untitled = strings(object, "enum", path)?;
    let titled = titled_options(object, "oneOf", path)?;
    if untitled.is_some() && titled.is_some() {
        return Err(error(path, "enum and oneOf cannot both be present"));
    }
    if untitled.is_some_and(|values| values.is_empty()) {
        return Err(error(path, "enum must not be empty"));
    }
    Ok(())
}

fn validate_items(object: &Map<String, Value>, path: &str) -> Result<Vec<String>, String> {
    let path = &format!("{path}.items");
    let items = object
        .get("items")
        .ok_or_else(|| error(path, "array properties need items"))?;
    let items = as_object(items, path)?;
    keys(items, ITEMS_KEYS, path)?;
    if items.get("type").is_some_and(|type_| type_ != "string") {
        return Err(error(path, "items.type must be string"));
    }
    let untitled = strings(items, "enum", path)?;
    let titled = if let Some(any_of) = items.get("anyOf") {
        let mut wrapper = Map::new();
        wrapper.insert("oneOf".into(), any_of.clone());
        titled_options(&wrapper, "oneOf", path)?
    } else {
        None
    };
    let typed = items.contains_key("type");
    if !typed && untitled.is_some() {
        return Err(error(path, "items.enum needs items.type string"));
    }
    if typed && untitled.is_none() {
        return Err(error(path, "string items need enum"));
    }
    if let Some(values) = untitled {
        if values.is_empty() {
            return Err(error(path, "items.enum must not be empty"));
        }
        return Ok(values.into_iter().map(str::to_owned).collect());
    }
    titled.ok_or_else(|| error(path, "items need enum or anyOf"))
}

fn validate_string_property(property: &Map<String, Value>, path: &str) -> Result<(), String> {
    keys(property, STRING_KEYS, path)?;
    let min = non_negative_u64(property, "minLength", path)?;
    let max = non_negative_u64(property, "maxLength", path)?;
    if min.is_some() && max.is_some() && min > max {
        return Err(error(path, "minLength cannot exceed maxLength"));
    }
    if let Some(format) = string(property, "format", path)?
        && !FORMATS.contains(&format)
    {
        return Err(error(path, "format is outside the v1/v2 common subset"));
    }
    string(property, "default", path)?;
    validate_enum(property, path)
}

fn validate_number_property(type_: &str, property: &Map<String, Value>, path: &str) -> Result<(), String> {
    keys(property, NUMBER_KEYS, path)?;
    let minimum = number_value(property, "minimum", path)?;
    let maximum = number_value(property, "maximum", path)?;
    if minimum.is_some() && maximum.is_some() && minimum > maximum {
        return Err(error(path, "minimum cannot exceed maximum"));
    }
    match (type_, property.get("default")) {
        (_, None | Some(Value::Null)) => {}
        ("number", Some(value)) if value.is_number() => {}
        ("integer", Some(value)) if value.as_i64().is_some() => {}
        _ => return Err(error(path, "default has the wrong type")),
    }
    Ok(())
}

fn validate_integer_bounds(property: &Map<String, Value>, path: &str) -> Result<(), String> {
    for key in ["minimum", "maximum"] {
        if let Some(value) = property.get(key).and_then(Value::as_f64)
            && value.fract() != 0.0
        {
            return Err(error(path, format!("{key} must be an integer")));
        }
    }
    Ok(())
}

fn validate_array_property(property: &Map<String, Value>, path: &str) -> Result<(), String> {
    keys(property, ARRAY_KEYS, path)?;
    let min = non_negative_u64(property, "minItems", path)?;
    let max = non_negative_u64(property, "maxItems", path)?;
    if min.is_some() && max.is_some() && min > max {
        return Err(error(path, "minItems cannot exceed maxItems"));
    }
    let default = strings(property, "default", path)?.unwrap_or_default();
    let allowed = validate_items(property, path)?;
    if default
        .iter()
        .any(|value| !allowed.iter().any(|option| option == value))
    {
        return Err(error(path, "default contains a value outside items"));
    }
    Ok(())
}

fn validate_property(name: &str, property: &Value) -> Result<(), String> {
    let path = &format!("properties.{name}");
    if secretish(name) {
        return Err(error(
            path,
            "form mode must not request passwords, tokens, keys, or other credentials",
        ));
    }
    let property = as_object(property, path)?;
    common_text(property, path)?;
    if contains_pattern(&Value::Object(property.clone())) {
        return Err(error(path, "pattern is outside the v1/v2 common subset"));
    }
    let type_ = property
        .get("type")
        .and_then(Value::as_str)
        .ok_or_else(|| error(path, "type is required"))?;
    match type_ {
        "string" => validate_string_property(property, path),
        "number" => validate_number_property(type_, property, path),
        "integer" => {
            validate_number_property(type_, property, path)?;
            validate_integer_bounds(property, path)
        }
        "boolean" => {
            keys(property, BOOLEAN_KEYS, path)?;
            boolean(property, "default", path)
        }
        "array" => validate_array_property(property, path),
        _ => Err(error(path, format!("unsupported type {type_}"))),
    }
}

/// Rejects form text that tries to collect credentials. Form mode is not a secret input channel.
pub fn validate_message(message: &str) -> Result<(), String> {
    if secretish(message) {
        return Err(error(
            "message",
            "form mode must not request passwords, tokens, keys, or other credentials",
        ));
    }
    Ok(())
}

/// Returns the address in the exact form a browser would open, so that what the user reads is what
/// opens: hosts outside ASCII become Punycode and control characters are gone.
pub fn normalize_url(url: &str) -> Result<String, String> {
    let url = url::Url::parse(url).map_err(|e| error("url", e))?;
    if !matches!(url.scheme(), "http" | "https") {
        return Err(error("url", "only http and https addresses can be opened"));
    }
    Ok(url.into())
}

/// Checks that a requested form schema stays within the stable subset understood by both ACP v1
/// and v2 clients. In particular `pattern` is intentionally unsupported because v2 removed it.
pub fn validate_schema(schema: &Value) -> Result<(), String> {
    let root = as_object(schema, "schema")?;
    keys(root, OBJECT_KEYS, "schema")?;
    if root.get("type").and_then(Value::as_str) != Some("object") {
        return Err(error("schema", "type must be object"));
    }
    common_text(root, "schema")?;
    let properties = root
        .get("properties")
        .ok_or_else(|| error("schema", "properties is required"))?;
    let properties = as_object(properties, "schema.properties")?;
    for (name, property) in properties {
        validate_property(name, property)?;
    }
    let required = strings(root, "required", "schema")?.unwrap_or_default();
    for name in &required {
        if !properties.contains_key(*name) {
            return Err(error("schema.required", format!("{name} is not a property")));
        }
    }
    for (name, property) in properties {
        let property = as_object(property, "schema.properties")?;
        if let Some(alternative) = required_alternative(property) {
            if required.contains(&name.as_str()) {
                return Err(error(
                    "schema.required",
                    format!("{name} cannot also require an alternative"),
                ));
            }
            if !properties.contains_key(alternative) {
                return Err(error(
                    "schema.properties",
                    format!("{alternative} is not a property"),
                ));
            }
        }
    }
    Ok(())
}

fn enum_values(property: &Map<String, Value>) -> Vec<String> {
    if let Some(values) = property.get("enum").and_then(Value::as_array) {
        return values
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect();
    }
    property
        .get("oneOf")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|option| option.get("const").and_then(Value::as_str))
        .map(str::to_owned)
        .collect()
}

fn array_values(property: &Map<String, Value>) -> Vec<String> {
    let Some(items) = property.get("items").and_then(Value::as_object) else {
        return Vec::new();
    };
    if let Some(values) = items.get("enum").and_then(Value::as_array) {
        return values
            .iter()
            .filter_map(Value::as_str)
            .map(str::to_owned)
            .collect();
    }
    items
        .get("anyOf")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|option| option.get("const").and_then(Value::as_str))
        .map(str::to_owned)
        .collect()
}

fn validate_string_value(property: &Map<String, Value>, value: &Value, path: &str) -> Result<(), String> {
    let text = value.as_str().ok_or_else(|| error(path, "must be a string"))?;
    let len = text.chars().count() as u64;
    if non_negative_u64(property, "minLength", path)?.is_some_and(|min| len < min) {
        return Err(error(
            path,
            format!("must have at least {} characters", property["minLength"]),
        ));
    }
    if non_negative_u64(property, "maxLength", path)?.is_some_and(|max| len > max) {
        return Err(error(
            path,
            format!("must have at most {} characters", property["maxLength"]),
        ));
    }
    let allowed = enum_values(property);
    if !allowed.is_empty() && !allowed.iter().any(|option| option == text) {
        return Err(error(path, "is not one of the offered choices"));
    }
    Ok(())
}

fn validate_number_value(property: &Map<String, Value>, value: &Value, path: &str) -> Result<(), String> {
    let number = value.as_f64().ok_or_else(|| error(path, "must be a number"))?;
    if number_value(property, "minimum", path)?.is_some_and(|min| number < min) {
        return Err(error(path, "is below its minimum"));
    }
    if number_value(property, "maximum", path)?.is_some_and(|max| number > max) {
        return Err(error(path, "is above its maximum"));
    }
    Ok(())
}

fn validate_integer_value(property: &Map<String, Value>, value: &Value, path: &str) -> Result<(), String> {
    let integer = value.as_i64().ok_or_else(|| error(path, "must be an integer"))?;
    if number_value(property, "minimum", path)?.is_some_and(|min| (integer as f64) < min) {
        return Err(error(path, "is below its minimum"));
    }
    if number_value(property, "maximum", path)?.is_some_and(|max| (integer as f64) > max) {
        return Err(error(path, "is above its maximum"));
    }
    Ok(())
}

fn validate_array_value(property: &Map<String, Value>, value: &Value, path: &str) -> Result<(), String> {
    let values = value
        .as_array()
        .ok_or_else(|| error(path, "must be an array of strings"))?;
    if values.iter().any(|value| !value.is_string()) {
        return Err(error(path, "must be an array of strings"));
    }
    let len = values.len() as u64;
    if non_negative_u64(property, "minItems", path)?.is_some_and(|min| len < min) {
        return Err(error(path, "has too few items"));
    }
    if non_negative_u64(property, "maxItems", path)?.is_some_and(|max| len > max) {
        return Err(error(path, "has too many items"));
    }
    let allowed = array_values(property);
    if !allowed.is_empty()
        && values
            .iter()
            .filter_map(Value::as_str)
            .any(|value| !allowed.iter().any(|option| option == value))
    {
        return Err(error(path, "contains a value outside the offered choices"));
    }
    Ok(())
}

fn validate_value(name: &str, property: &Value, value: &Value) -> Result<(), String> {
    let path = &format!("content.{name}");
    let property = as_object(property, path)?;
    match property.get("type").and_then(Value::as_str) {
        Some("string") => validate_string_value(property, value, path),
        Some("number") => validate_number_value(property, value, path),
        Some("integer") => validate_integer_value(property, value, path),
        Some("boolean") if value.is_boolean() => Ok(()),
        Some("boolean") => Err(error(path, "must be a boolean")),
        Some("array") => validate_array_value(property, value, path),
        _ => Err(error(path, "has no supported schema")),
    }
}

/// Validates accepted form content against a schema already accepted by [`validate_schema`].
/// Unknown additional content properties are left to the requester, as ordinary JSON Schema does.
pub fn validate_content(schema: &Value, content: &Value) -> Result<(), String> {
    let root = as_object(schema, "schema")?;
    let properties = as_object(&root["properties"], "schema.properties")?;
    let content = as_object(content, "content")?;
    if let Some(required) = root.get("required").and_then(Value::as_array) {
        for name in required.iter().filter_map(Value::as_str) {
            if !content.contains_key(name) {
                return Err(error("content", format!("{name} is required")));
            }
        }
    }
    for (name, property) in properties {
        let Some(alternative) = property
            .as_object()
            .and_then(|property| required_alternative(property))
        else {
            continue;
        };
        let filled = |key: &str| {
            content.get(key).is_some_and(|value| match value {
                Value::String(text) => !text.trim().is_empty(),
                Value::Array(values) => !values.is_empty(),
                Value::Null => false,
                _ => true,
            })
        };
        if !filled(name) && !filled(alternative) {
            return Err(error("content", format!("{name} or {alternative} is required")));
        }
    }
    for (name, value) in content {
        if let Some(property) = properties.get(name) {
            validate_value(name, property, value)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{normalize_url, validate_content, validate_message, validate_schema};
    use serde_json::{Value, json};

    fn schema() -> Value {
        json!({
            "type": "object",
            "properties": {
                "choice": {"type": "string", "oneOf": [{"const": "a", "title": "A"}]},
                "other": {"type": "string", "minLength": 1},
                "many": {"type": "array", "items": {"type": "string", "enum": ["x", "y"]}},
                "titled": {"type": "array", "items": {"anyOf": [{"const": "u", "title": "U"}]}},
                "count": {"type": "integer", "minimum": 1, "maximum": 3},
                "ok": {"type": "boolean"}
            },
            "required": ["choice"]
        })
    }

    #[test]
    fn accepts_the_common_subset_and_validates_content() {
        let schema = schema();
        validate_schema(&schema).unwrap();
        validate_content(
            &schema,
            &json!({"choice": "a", "many": ["x"], "titled": ["u"], "count": 2, "ok": true, "extra": 1}),
        )
        .unwrap();
        assert!(
            validate_content(&schema, &json!({}))
                .unwrap_err()
                .contains("required")
        );
        assert!(
            validate_content(&schema, &json!({"choice": "b"}))
                .unwrap_err()
                .contains("choices")
        );
        assert!(
            validate_content(&schema, &json!({"choice": "a", "count": 4}))
                .unwrap_err()
                .contains("maximum")
        );
    }

    #[test]
    fn a_form_may_ask_only_for_confirmation() {
        let schema = json!({"type": "object", "properties": {}});
        validate_schema(&schema).unwrap();
        validate_content(&schema, &json!({})).unwrap();
    }

    #[test]
    fn an_address_is_shown_the_way_a_browser_opens_it() {
        assert_eq!(
            normalize_url("https://\u{430}pple.com/a\n?b=1").unwrap(),
            "https://xn--pple-43d.com/a?b=1"
        );
        for rejected in [
            "javascript:alert(1)",
            "file:///etc/passwd",
            "/relative",
            "https://",
        ] {
            assert!(normalize_url(rejected).is_err(), "{rejected}");
        }
    }

    #[test]
    fn rejects_pattern_and_credentials() {
        let mut schema = schema();
        schema["properties"]["other"]["pattern"] = json!("^x$");
        assert!(validate_schema(&schema).unwrap_err().contains("pattern"));

        let schema = json!({"type": "object", "properties": {"api_key": {"type": "string"}}});
        assert!(validate_schema(&schema).unwrap_err().contains("credentials"));
        assert!(
            validate_message("Enter the API token")
                .unwrap_err()
                .contains("credentials")
        );
        assert!(
            validate_message("Enter your token")
                .unwrap_err()
                .contains("credentials")
        );
        validate_message("Should the token budget be 4000 or 8000?").unwrap();

        let schema = json!({"type": "object", "properties": {"pattern": {"type": "string"}}});
        validate_schema(&schema).unwrap();
        let schema = json!({"type": "object", "properties": {"token_budget": {"type": "integer"}}});
        validate_schema(&schema).unwrap();
        let schema = json!({"type": "object", "properties": {"token": {"type": "string"}}});
        assert!(validate_schema(&schema).unwrap_err().contains("credentials"));
    }

    #[test]
    fn a_required_alternative_accepts_the_companion_answer() {
        let schema = json!({
            "type": "object",
            "properties": {
                "choice": {
                    "type": "string",
                    "enum": ["a", "b"],
                    "_meta": {"rholet:required-alternative": "choice_custom"}
                },
                "choice_custom": {"type": "string"}
            }
        });
        validate_schema(&schema).unwrap();
        validate_content(&schema, &json!({"choice_custom": "custom"})).unwrap();
        validate_content(&schema, &json!({"choice": "a"})).unwrap();
        for unanswered in [
            json!({}),
            json!({"choice": null}),
            json!({"choice_custom": " \n"}),
            json!({"choice": []}),
        ] {
            assert_eq!(
                validate_content(&schema, &unanswered),
                Err("content: choice or choice_custom is required".into()),
                "{unanswered}"
            );
        }
    }

    fn property(property: Value) -> Result<(), String> {
        validate_schema(&json!({"type": "object", "properties": {"x": property}}))
    }

    fn answer(property: Value, value: Value) -> Result<(), String> {
        validate_content(
            &json!({"type": "object", "properties": {"x": property}}),
            &json!({"x": value}),
        )
    }

    #[test]
    fn a_form_outside_the_common_subset_names_the_offending_part() {
        let pattern = "properties.x: pattern is outside the v1/v2 common subset";
        for (rejected, reason) in [
            (json!({"type": "string", "pattern": "^x$"}), pattern),
            (
                json!({"type": "array", "items": {"anyOf": [{"const": "a", "title": "A", "pattern": "^x$"}]}}),
                pattern,
            ),
            (
                json!({"type": "string", "minItems": 1}),
                "properties.x: unsupported key minItems",
            ),
            (
                json!({"type": "string", "description": 1}),
                "properties.x: description must be a string",
            ),
            (
                json!({"type": "string", "title": "Your password"}),
                "properties.x: form mode must not request passwords, tokens, keys, or other credentials",
            ),
            (
                json!({"type": "string", "format": "ipv4"}),
                "properties.x: format is outside the v1/v2 common subset",
            ),
            (
                json!({"type": "string", "enum": []}),
                "properties.x: enum must not be empty",
            ),
            (
                json!({"type": "string", "enum": ["a"], "oneOf": [{"const": "a", "title": "A"}]}),
                "properties.x: enum and oneOf cannot both be present",
            ),
            (
                json!({"type": "boolean", "default": "yes"}),
                "properties.x: default must be a boolean",
            ),
            (
                json!({"type": "number", "default": "1"}),
                "properties.x: default has the wrong type",
            ),
            (
                json!({"type": "integer", "default": 1.5}),
                "properties.x: default has the wrong type",
            ),
            (
                json!({"type": "integer", "minimum": 0.5}),
                "properties.x: minimum must be an integer",
            ),
            (
                json!({"type": "array"}),
                "properties.x.items: array properties need items",
            ),
            (
                json!({"type": "array", "items": {"type": "string", "enum": []}}),
                "properties.x.items: items.enum must not be empty",
            ),
            (
                json!({"type": "array", "items": {"type": "string", "enum": ["a"]}, "default": ["a", "b"]}),
                "properties.x: default contains a value outside items",
            ),
        ] {
            assert_eq!(property(rejected.clone()), Err(reason.into()), "{rejected}");
        }
        for accepted in [
            json!({"type": "string", "_meta": {"pattern": "^x$"}}),
            json!({"type": "string", "format": "date-time"}),
            json!({"type": "boolean", "default": true}),
            json!({"type": "boolean", "default": null}),
            json!({"type": "number", "default": 1.5, "minimum": 0.5}),
            json!({"type": "integer", "default": 2, "minimum": 1}),
            json!({"type": "array", "items": {"type": "string", "enum": ["a", "b"]}, "default": ["a", "b"]}),
            json!({"type": "array", "items": {"anyOf": [{"const": "a", "title": "A"}]}, "default": ["a"]}),
        ] {
            assert_eq!(property(accepted.clone()), Ok(()), "{accepted}");
        }
    }

    #[test]
    fn items_of_a_type_other_than_string_are_rejected() {
        assert_eq!(
            property(json!({"type": "array", "items": {"type": 5, "enum": ["a"]}})),
            Err("properties.x.items: items.type must be string".into())
        );
    }

    #[test]
    fn a_range_may_be_a_single_value_but_not_empty() {
        let items = json!({"type": "string", "enum": ["a"]});
        let range = |type_: &str, low: &str, high: &str, min: u64, max: u64| {
            let mut schema = json!({"type": type_, low: min, high: max});
            if type_ == "array" {
                schema["items"] = items.clone();
            }
            property(schema)
        };
        for (type_, low, high) in [
            ("string", "minLength", "maxLength"),
            ("number", "minimum", "maximum"),
            ("integer", "minimum", "maximum"),
            ("array", "minItems", "maxItems"),
        ] {
            assert_eq!(range(type_, low, high, 1, 2), Ok(()), "{type_}");
            assert_eq!(range(type_, low, high, 2, 2), Ok(()), "{type_}");
            assert_eq!(
                range(type_, low, high, 3, 2),
                Err(format!("properties.x: {low} cannot exceed {high}"))
            );
        }
    }

    #[test]
    fn answers_may_reach_their_limits_but_not_pass_them() {
        let text = json!({"type": "string", "minLength": 2, "maxLength": 3});
        let number = json!({"type": "number", "minimum": 0.5, "maximum": 1.5});
        let integer = json!({"type": "integer", "minimum": -1, "maximum": 3});
        let list = json!({"type": "array", "minItems": 2, "maxItems": 3,
            "items": {"type": "string", "enum": ["a", "b", "c", "d"]}});
        for (schema, accepted) in [
            (&text, json!("日本")),
            (&text, json!("日本語")),
            (&number, json!(0.5)),
            (&number, json!(1)),
            (&number, json!(1.5)),
            (&integer, json!(-1)),
            (&integer, json!(3)),
            (&list, json!(["a", "b"])),
            (&list, json!(["a", "b", "c"])),
        ] {
            assert_eq!(answer(schema.clone(), accepted.clone()), Ok(()), "{accepted}");
        }
        for (schema, rejected, reason) in [
            (&text, json!("日"), "must have at least 2 characters"),
            (&text, json!("日本語で"), "must have at most 3 characters"),
            (&number, json!(0.4), "is below its minimum"),
            (&number, json!(1.6), "is above its maximum"),
            (&number, json!("1"), "must be a number"),
            (&integer, json!(-2), "is below its minimum"),
            (&integer, json!(4), "is above its maximum"),
            (&integer, json!(1.5), "must be an integer"),
            (&list, json!(["a"]), "has too few items"),
            (&list, json!(["a", "b", "c", "d"]), "has too many items"),
            (
                &list,
                json!(["a", "z"]),
                "contains a value outside the offered choices",
            ),
            (&list, json!(["a", 1]), "must be an array of strings"),
        ] {
            assert_eq!(
                answer(schema.clone(), rejected.clone()),
                Err(format!("content.x: {reason}")),
                "{rejected}"
            );
        }
    }

    #[test]
    fn credentials_are_recognized_however_the_name_is_written() {
        for name in [
            "apiKey",
            "APIKey",
            "myAPIKey",
            "apikey",
            "api-key",
            "privateKey",
            "clientSecret",
            "userPassword",
            "passPhrase",
            "accessToken",
            "APIToken",
            "oauth2Token",
        ] {
            let schema = json!({"type": "object", "properties": {name: {"type": "string"}}});
            assert!(
                validate_schema(&schema).is_err_and(|error| error.contains("credentials")),
                "{name}"
            );
            let question = format!("What is your {name}?");
            assert!(validate_message(&question).is_err(), "{question}");
        }
        for question in [
            "Which API should the plugin call?",
            "Which key should the list be sorted by?",
            "Should the repository be private?",
            "What should maxTokenCount be?",
            "Should the API expose the tokenCount field?",
            "Is this Token Budget enough?",
            "Which API returns the sortKey?",
        ] {
            assert_eq!(validate_message(question), Ok(()), "{question}");
        }
    }
}
