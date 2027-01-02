use aws_lc_rs::digest::{SHA256, digest};
use base64::{Engine, prelude::BASE64_STANDARD};
use serde_json::{Map, Value};
use std::borrow::Cow;

/// Checks a file, as `resources/read` returned it, against the entry of the skill it belongs to.
/// For SKILL.md that includes the frontmatter.
pub fn verify_skill_file(skill: &Value, contents: &Value) -> Result<(), String> {
    let uri = &contents["uri"];
    let bytes = match (&contents["text"], &contents["blob"]) {
        (Value::String(text), _) => Cow::Borrowed(text.as_bytes()),
        (_, Value::String(blob)) => {
            let bytes = BASE64_STANDARD.decode(blob);
            Cow::Owned(bytes.map_err(|e| format!("its content is not Base64: {e}"))?)
        }
        _ => return Err("the server returned no content".into()),
    };
    if let Value::Array(files) = &skill["resources"] {
        let file = files.iter().find(|file| &file["uri"] == uri);
        let file = file.ok_or("the skill does not list it")?;
        if file["size"].as_u64() != Some(bytes.len() as u64) {
            return Err(format!(
                "it has {} bytes instead of {}",
                bytes.len(),
                file["size"]
            ));
        }
        let hash = digest(&SHA256, &bytes);
        let hash: String = hash.as_ref().iter().map(|b| format!("{b:02x}")).collect();
        if file["digest"].as_str() != Some(&format!("sha256:{hash}")) {
            return Err("its digest is different".into());
        }
    }
    if uri == &skill["uri"] {
        let text = str::from_utf8(&bytes).map_err(|_| "SKILL.md is not UTF-8 text")?;
        let (written, promised) = (frontmatter(text)?, &skill["frontmatter"]);
        if !same(&Value::Object(written), promised) {
            return Err("its frontmatter is different".into());
        }
    }
    Ok(())
}

fn frontmatter(text: &str) -> Result<Map<String, Value>, String> {
    let missing = "SKILL.md has no frontmatter";
    let mut lines = text.split_inclusive('\n');
    let start = lines
        .next()
        .filter(|line| line.trim_end() == "---")
        .ok_or(missing)?;
    let mut end = start.len();
    for line in lines {
        if line.trim_end() == "---" {
            let yaml = &text[start.len()..end];
            return yaml_serde::from_str(yaml).map_err(|e| format!("the frontmatter is not valid: {e}"));
        }
        end += line.len();
    }
    Err(missing.into())
}

/// Equal as JSON, where `1` and `1.0` are the same number.
fn same(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(a), Value::Number(b)) => a == b || a.as_f64() == b.as_f64(),
        (Value::Array(a), Value::Array(b)) => a.len() == b.len() && a.iter().zip(b).all(|(a, b)| same(a, b)),
        (Value::Object(a), Value::Object(b)) => {
            a.len() == b.len()
                && a.iter()
                    .all(|(key, value)| b.get(key).is_some_and(|other| same(value, other)))
        }
        _ => a == b,
    }
}

#[cfg(test)]
mod tests {
    use super::verify_skill_file;
    use serde_json::{Value, json};

    const URI: &str = "skill://a/SKILL.md";

    fn check(text: &str, frontmatter: Value) -> Result<(), String> {
        let skill = json!({"uri": URI, "frontmatter": frontmatter, "resources": "dynamic"});
        verify_skill_file(&skill, &json!({"uri": URI, "text": text}))
    }

    #[test]
    fn frontmatter_is_compared_as_data() {
        let text = "---\r\nname: a\r\ndescription: >-\r\n  two\r\n  lines\r\nmetadata: {n: 1, on: [x]}\r\n---\r\nbody";
        let mut promised =
            json!({"name": "a", "description": "two lines", "metadata": {"on": ["x"], "n": 1.0}});
        assert_eq!(check(text, promised.clone()), Ok(()));
        promised["allowed-tools"] = json!("bash");
        assert_eq!(check(text, promised), Err("its frontmatter is different".into()));
        assert_eq!(
            check("---\nname: a\n", json!({})),
            Err("SKILL.md has no frontmatter".into())
        );
    }

    #[test]
    fn a_file_has_to_match_its_size_and_digest() {
        let digest = "sha256:ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
        let skill = json!({"uri": URI, "resources": [{"uri": "skill://a/b", "digest": digest, "size": 3}]});
        let read = |file: Value| verify_skill_file(&skill, &file);
        assert_eq!(read(json!({"uri": "skill://a/b", "text": "abc"})), Ok(()));
        assert_eq!(read(json!({"uri": "skill://a/b", "blob": "YWJj"})), Ok(()));
        assert!(read(json!({"uri": "skill://a/b", "text": "abd"})).is_err());
        assert!(read(json!({"uri": "skill://a/b", "text": "abcd"})).is_err());
        assert!(read(json!({"uri": "skill://a/c", "text": "abc"})).is_err());
    }
}
