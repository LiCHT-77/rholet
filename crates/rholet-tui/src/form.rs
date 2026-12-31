use crate::editor::Editor;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use rholet_protocol::{
    Elicitation, ElicitationAction, ElicitationId, ElicitationMode, REQUIRED_ALTERNATIVE_META,
    validate_content,
};
use serde_json::{Map, Value};
use std::collections::BTreeSet;

#[derive(Clone)]
pub struct Choice {
    pub value: String,
    pub title: String,
    pub description: String,
}

pub enum Control {
    Text {
        editor: Editor,
        kind: TextKind,
    },
    Boolean {
        value: Option<bool>,
    },
    Select {
        options: Vec<Choice>,
        cursor: usize,
        selected: Option<usize>,
    },
    MultiSelect {
        options: Vec<Choice>,
        cursor: usize,
        selected: BTreeSet<usize>,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum TextKind {
    String,
    Number,
    Integer,
}

pub struct Field {
    pub key: String,
    pub title: String,
    pub description: String,
    pub required: bool,
    pub control: Control,
}

pub struct Form {
    pub id: ElicitationId,
    pub mode: ElicitationMode,
    pub fields: Vec<Field>,
    pub focus: usize,
    pub action: usize,
    pub error: Option<String>,
}

#[derive(Clone, Copy)]
pub enum FormKey {
    Ignored,
    Handled,
    Submit,
    Open,
    Decline,
    Cancel,
}

const FORM_ACTIONS: &[(&str, FormKey)] = &[
    ("Submit", FormKey::Submit),
    ("Decline", FormKey::Decline),
    ("Cancel", FormKey::Cancel),
];
const URL_ACTIONS: &[(&str, FormKey)] = &[
    ("Open in browser", FormKey::Open),
    ("I opened it myself", FormKey::Submit),
    ("Decline", FormKey::Decline),
    ("Cancel", FormKey::Cancel),
];

fn choices(object: &Map<String, Value>) -> Vec<Choice> {
    if let Some(values) = object.get("enum").and_then(Value::as_array) {
        return values
            .iter()
            .filter_map(Value::as_str)
            .map(|value| Choice {
                value: value.into(),
                title: value.into(),
                description: String::new(),
            })
            .collect();
    }
    object
        .get("oneOf")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|option| {
            Some(Choice {
                value: option.get("const")?.as_str()?.into(),
                title: option.get("title")?.as_str()?.into(),
                description: option
                    .get("description")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .into(),
            })
        })
        .collect()
}

fn array_choices(object: &Map<String, Value>) -> Vec<Choice> {
    let Some(items) = object.get("items").and_then(Value::as_object) else {
        return Vec::new();
    };
    if let Some(values) = items.get("enum").and_then(Value::as_array) {
        return values
            .iter()
            .filter_map(Value::as_str)
            .map(|value| Choice {
                value: value.into(),
                title: value.into(),
                description: String::new(),
            })
            .collect();
    }
    items
        .get("anyOf")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|option| {
            Some(Choice {
                value: option.get("const")?.as_str()?.into(),
                title: option.get("title")?.as_str()?.into(),
                description: option
                    .get("description")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .into(),
            })
        })
        .collect()
}

impl Form {
    pub fn new(elicitation: &Elicitation) -> Self {
        let schema = match &elicitation.mode {
            ElicitationMode::Form { requested_schema } => requested_schema,
            ElicitationMode::Url { .. } => &Value::Null,
        };
        let required: BTreeSet<&str> = schema
            .get("required")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        let mut fields = Vec::new();
        if let Some(properties) = schema.get("properties").and_then(Value::as_object) {
            for (key, property) in properties {
                let object = property.as_object().cloned().unwrap_or_default();
                let title = object
                    .get("title")
                    .and_then(Value::as_str)
                    .unwrap_or(key)
                    .to_owned();
                let description = object
                    .get("description")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned();
                let control = match object.get("type").and_then(Value::as_str) {
                    Some("boolean") => Control::Boolean {
                        value: object.get("default").and_then(Value::as_bool),
                    },
                    Some("array") => {
                        let options = array_choices(&object);
                        let selected = object
                            .get("default")
                            .and_then(Value::as_array)
                            .into_iter()
                            .flatten()
                            .filter_map(Value::as_str)
                            .filter_map(|value| options.iter().position(|option| option.value == value))
                            .collect();
                        Control::MultiSelect {
                            options,
                            cursor: 0,
                            selected,
                        }
                    }
                    Some("number") => Control::Text {
                        editor: editor_with_default(&object),
                        kind: TextKind::Number,
                    },
                    Some("integer") => Control::Text {
                        editor: editor_with_default(&object),
                        kind: TextKind::Integer,
                    },
                    _ => {
                        let options = choices(&object);
                        if options.is_empty() {
                            Control::Text {
                                editor: editor_with_default(&object),
                                kind: TextKind::String,
                            }
                        } else {
                            let selected = object
                                .get("default")
                                .and_then(Value::as_str)
                                .and_then(|value| options.iter().position(|option| option.value == value));
                            Control::Select {
                                options,
                                cursor: selected.unwrap_or(0),
                                selected,
                            }
                        }
                    }
                };
                let alternative_required = object
                    .get("_meta")
                    .and_then(Value::as_object)
                    .and_then(|meta| meta.get(REQUIRED_ALTERNATIVE_META))
                    .and_then(Value::as_str)
                    .is_some();
                fields.push(Field {
                    key: key.clone(),
                    title,
                    description,
                    required: required.contains(key.as_str()) || alternative_required,
                    control,
                });
            }
        }
        Self {
            id: elicitation.id.clone(),
            mode: elicitation.mode.clone(),
            fields,
            focus: 0,
            action: 0,
            error: None,
        }
    }

    pub fn actions(&self) -> &'static [(&'static str, FormKey)] {
        match self.mode {
            ElicitationMode::Form { .. } => FORM_ACTIONS,
            ElicitationMode::Url { .. } => URL_ACTIONS,
        }
    }

    fn move_focus(&mut self, direction: isize) {
        let len = self.fields.len() + 1;
        self.focus = (self.focus as isize + direction).rem_euclid(len as isize) as usize;
        self.error = None;
    }

    pub fn focused_text(&mut self) -> Option<&mut Editor> {
        match self.fields.get_mut(self.focus).map(|field| &mut field.control) {
            Some(Control::Text { editor, .. }) => Some(editor),
            _ => None,
        }
    }

    pub fn key(&mut self, key: KeyEvent) -> FormKey {
        let control = key.modifiers.contains(KeyModifiers::CONTROL);
        match key.code {
            KeyCode::Esc => return FormKey::Cancel,
            KeyCode::Tab | KeyCode::Down => {
                self.move_focus(1);
                return FormKey::Handled;
            }
            KeyCode::BackTab | KeyCode::Up => {
                self.move_focus(-1);
                return FormKey::Handled;
            }
            _ => {}
        }
        if self.focus == self.fields.len() {
            match key.code {
                KeyCode::Left => {
                    self.action = self.action.saturating_sub(1);
                    self.error = None;
                }
                KeyCode::Right => {
                    self.action = (self.action + 1).min(self.actions().len() - 1);
                    self.error = None;
                }
                KeyCode::Enter => return self.actions()[self.action].1,
                _ => return FormKey::Ignored,
            }
            return FormKey::Handled;
        }
        let Some(field) = self.fields.get_mut(self.focus) else {
            return FormKey::Ignored;
        };
        match &mut field.control {
            Control::Text { editor, .. } => match key.code {
                KeyCode::Enter if key.modifiers.is_empty() => FormKey::Submit,
                KeyCode::Char(c) if control => {
                    match c {
                        'a' => editor.home(),
                        'e' => editor.end(),
                        'b' => editor.left(),
                        'f' => editor.right(),
                        'd' => editor.delete(),
                        'h' => editor.backspace(),
                        'w' => editor.delete_word(),
                        'u' => editor.delete_to_line_start(),
                        'k' => editor.delete_to_line_end(),
                        _ => return FormKey::Ignored,
                    }
                    FormKey::Handled
                }
                KeyCode::Char(c) if !control => {
                    editor.insert(c.encode_utf8(&mut [0; 4]));
                    FormKey::Handled
                }
                KeyCode::Backspace => {
                    editor.backspace();
                    FormKey::Handled
                }
                KeyCode::Delete => {
                    editor.delete();
                    FormKey::Handled
                }
                KeyCode::Left => {
                    editor.left();
                    FormKey::Handled
                }
                KeyCode::Right => {
                    editor.right();
                    FormKey::Handled
                }
                KeyCode::Home => {
                    editor.home();
                    FormKey::Handled
                }
                KeyCode::End => {
                    editor.end();
                    FormKey::Handled
                }
                _ => FormKey::Ignored,
            },
            _ if control && matches!(key.code, KeyCode::Char(_)) => FormKey::Ignored,
            Control::Boolean { value } => match key.code {
                KeyCode::Enter if key.modifiers.is_empty() => FormKey::Submit,
                KeyCode::Left | KeyCode::Char('h') => {
                    *value = Some(false);
                    FormKey::Handled
                }
                KeyCode::Right | KeyCode::Char('l') => {
                    *value = Some(true);
                    FormKey::Handled
                }
                KeyCode::Char(' ') => {
                    *value = Some(!value.unwrap_or(false));
                    FormKey::Handled
                }
                KeyCode::Char('y') => {
                    *value = Some(true);
                    FormKey::Handled
                }
                KeyCode::Char('n') => {
                    *value = Some(false);
                    FormKey::Handled
                }
                _ => FormKey::Ignored,
            },
            Control::Select {
                options,
                cursor,
                selected,
            } => match key.code {
                KeyCode::Enter if key.modifiers.is_empty() => FormKey::Submit,
                KeyCode::Left => {
                    *cursor = cursor.saturating_sub(1);
                    FormKey::Handled
                }
                KeyCode::Right => {
                    *cursor = (*cursor + 1).min(options.len().saturating_sub(1));
                    FormKey::Handled
                }
                KeyCode::Char(' ') => {
                    *selected = if *selected == Some(*cursor) {
                        None
                    } else {
                        Some(*cursor)
                    };
                    FormKey::Handled
                }
                KeyCode::Char(c) if c.is_ascii_digit() && c != '0' => {
                    let index = c.to_digit(10).unwrap() as usize - 1;
                    if index < options.len() {
                        *cursor = index;
                        *selected = Some(index);
                    }
                    FormKey::Handled
                }
                _ => FormKey::Ignored,
            },
            Control::MultiSelect {
                options,
                cursor,
                selected,
            } => match key.code {
                KeyCode::Enter if key.modifiers.is_empty() => FormKey::Submit,
                KeyCode::Left => {
                    *cursor = cursor.saturating_sub(1);
                    FormKey::Handled
                }
                KeyCode::Right => {
                    *cursor = (*cursor + 1).min(options.len().saturating_sub(1));
                    FormKey::Handled
                }
                KeyCode::Char(' ') => {
                    if !selected.insert(*cursor) {
                        selected.remove(cursor);
                    }
                    FormKey::Handled
                }
                KeyCode::Char(c) if c.is_ascii_digit() && c != '0' => {
                    let index = c.to_digit(10).unwrap() as usize - 1;
                    if index < options.len() {
                        *cursor = index;
                        if !selected.insert(index) {
                            selected.remove(&index);
                        }
                    }
                    FormKey::Handled
                }
                _ => FormKey::Ignored,
            },
        }
    }

    pub fn submission(&self) -> Result<ElicitationAction, String> {
        let ElicitationMode::Form { requested_schema } = &self.mode else {
            return Ok(ElicitationAction::Accept { content: None });
        };
        let mut content = Map::new();
        for field in &self.fields {
            match &field.control {
                Control::Text { editor, kind } => {
                    let text = editor.text();
                    if text.trim().is_empty() {
                        continue;
                    }
                    let value = match kind {
                        TextKind::String => Value::String(text.to_owned()),
                        TextKind::Number => text
                            .trim()
                            .parse::<f64>()
                            .map(Value::from)
                            .map_err(|_| format!("{} must be a number", field.title))?,
                        TextKind::Integer => text
                            .trim()
                            .parse::<i64>()
                            .map(Value::from)
                            .map_err(|_| format!("{} must be an integer", field.title))?,
                    };
                    content.insert(field.key.clone(), value);
                }
                Control::Boolean { value } => {
                    if let Some(value) = value {
                        content.insert(field.key.clone(), Value::Bool(*value));
                    }
                }
                Control::Select {
                    options, selected, ..
                } => {
                    if let Some(selected) = selected {
                        content.insert(field.key.clone(), Value::String(options[*selected].value.clone()));
                    }
                }
                Control::MultiSelect {
                    options, selected, ..
                } => {
                    if !selected.is_empty() {
                        content.insert(
                            field.key.clone(),
                            Value::Array(
                                selected
                                    .iter()
                                    .map(|index| Value::String(options[*index].value.clone()))
                                    .collect(),
                            ),
                        );
                    }
                }
            }
        }
        let value = Value::Object(content);
        validate_content(requested_schema, &value)
            .map_err(|error| {
                let field = error
                    .strip_prefix("content.")
                    .or_else(|| error.strip_prefix("content: "));
                field.unwrap_or(&error).to_owned()
            })?;
        let Value::Object(content) = value else {
            unreachable!("content is built as an object")
        };
        Ok(ElicitationAction::accept(content.into_iter().collect()))
    }
}

fn editor_with_default(object: &Map<String, Value>) -> Editor {
    let mut editor = Editor::default();
    if let Some(default) = object.get("default") {
        if let Some(text) = default.as_str() {
            editor.set(text);
        } else if default.is_number() {
            editor.set(default.to_string());
        }
    }
    editor
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn form(properties: Value) -> Form {
        form_requiring(properties, json!([]))
    }

    fn form_requiring(properties: Value, required: Value) -> Form {
        Form::new(&Elicitation {
            id: "e".into(),
            call_id: None,
            message: "Need input".into(),
            mode: ElicitationMode::Form {
                requested_schema: json!({"type": "object", "properties": properties, "required": required}),
            },
            created_at: 0,
        })
    }

    fn press(form: &mut Form, code: KeyCode) -> FormKey {
        form.key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    fn press_control(form: &mut Form, c: char) -> FormKey {
        form.key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL))
    }

    fn type_text(form: &mut Form, text: &str) {
        for c in text.chars() {
            press(form, KeyCode::Char(c));
        }
    }

    fn content(form: &Form) -> Value {
        serde_json::to_value(form.submission().unwrap()).unwrap()["content"].clone()
    }

    #[test]
    fn control_keys_do_not_answer_a_choice() {
        for property in [
            json!({"type": "boolean"}),
            json!({"type": "string", "enum": ["x", "y"]}),
            json!({"type": "array", "items": {"type": "string", "enum": ["x", "y"]}}),
        ] {
            let mut form = form(json!({"a": property}));
            for c in ['h', 'l', 'y', 'n', ' ', '1'] {
                assert!(matches!(press_control(&mut form, c), FormKey::Ignored), "{c}");
            }
            assert_eq!(content(&form), json!({}), "{property}");
        }
    }

    #[test]
    fn validation_errors_name_the_field() {
        for key in ["content", "page_content", "note"] {
            let mut form = form(json!({key: {"type": "string", "minLength": 3}}));
            type_text(&mut form, "ab");
            assert_eq!(
                form.submission().unwrap_err(),
                format!("{key}: must have at least 3 characters")
            );
        }
        let form = form_requiring(json!({"note": {"type": "string"}}), json!(["note"]));
        assert_eq!(form.submission().unwrap_err(), "note is required");
    }
}
