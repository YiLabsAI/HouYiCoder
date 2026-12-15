//! Tests for the form-to-answer transformation the bridge applies.

use super::*;
use serde_json::json;

fn question_input() -> Value {
    json!({
        "questions": [{
            "question": "Which database?",
            "header": "Storage",
            "options": [
                {"label": "sqlite", "description": "a single file"},
                {"label": "postgres", "description": "a server"}
            ],
            "multiSelect": false
        }]
    })
}

#[test]
fn test_answer_fills_map() {
    let mut content = BTreeMap::new();
    content.insert("Which database?".to_string(), json!("sqlite"));
    let decision = answered(&question_input(), content);
    assert_eq!(decision["answers"]["Which database?"], "sqlite");
    assert_eq!(decision["questions"][0]["header"], "Storage");
}

#[test]
fn test_list_answer_joins() {
    let mut content = BTreeMap::new();
    content.insert("Which database?".to_string(), json!(["sqlite", "postgres"]));
    let decision = answered(&question_input(), content);
    assert_eq!(decision["answers"]["Which database?"], "sqlite, postgres");
}

#[test]
fn test_form_built_from_questions() {
    let schema = question_form(&question_input()).expect("form builds");
    let required = schema.required.expect("required names");
    assert_eq!(required, vec!["Which database?".to_string()]);
    let field = &schema.properties["Which database?"];
    assert_eq!(field.title.as_deref(), Some("Storage"));
    assert_eq!(field.description.as_deref(), Some("Which database?"));
    let choices = field.one_of.as_ref().expect("choices");
    assert_eq!(choices[0].value, "sqlite");
    assert_eq!(choices[0].description.as_deref(), Some("a single file"));
}

#[test]
fn test_multi_select_shape() {
    let input = json!({
        "questions": [{
            "question": "Which engines?",
            "header": "Engines",
            "options": [
                {"label": "sqlite", "description": "a single file"},
                {"label": "postgres", "description": "a server"}
            ],
            "multiSelect": true
        }]
    });
    let schema = question_form(&input).expect("form builds");
    let field = &schema.properties["Which engines?"];
    assert_eq!(field.type_, "array");
    let items = field.items.as_ref().expect("multi-select items");
    assert_eq!(items.any_of.len(), 2);
    assert!(field.one_of.is_none());
}

#[test]
fn test_blank_header_omitted() {
    let input = json!({
        "questions": [{"question": "Pick one?", "header": ""}]
    });
    let schema = question_form(&input).expect("form builds");
    assert!(schema.properties["Pick one?"].title.is_none());
}

#[test]
fn test_empty_questions_refused() {
    assert!(question_form(&json!({"questions": []})).is_none());
    assert!(question_form(&json!({})).is_none());
    assert!(question_form(&json!({"questions": [{"header": "x"}]})).is_none());
}
