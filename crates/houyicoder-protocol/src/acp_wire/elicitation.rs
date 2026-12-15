//! The elicitation reverse request: the agent asks the client to render a
//! form and returns the user's structured answer. The shapes mirror the
//! stable spelling of the form mode: a session-scoped request carrying a
//! JSON schema of primitive fields, answered with accept, decline, or
//! cancel. Only form is emitted; the url mode is not used by this adapter.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::Meta;

/// The method name of the reverse request.
pub const ELICITATION_CREATE: &str = "elicitation/create";

/// A form the agent asks the client to render. The scope is the session id;
/// the schema names one field per question.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateElicitationRequest {
    /// The only mode this adapter asks for.
    #[serde(default = "form_mode")]
    pub mode: String,
    /// The session the question belongs to.
    pub session_id: String,
    /// A human-readable message describing what input is needed.
    pub message: String,
    /// The fields to render.
    pub requested_schema: ElicitationSchema,
    /// Reserved extension map.
    #[serde(default, skip_serializing_if = "Option::is_none", rename = "_meta")]
    pub meta: Option<Meta>,
}

impl CreateElicitationRequest {
    /// Build a session-scoped form request.
    pub fn new(session_id: String, message: String, requested_schema: ElicitationSchema) -> Self {
        Self {
            mode: form_mode(),
            session_id,
            message,
            requested_schema,
            meta: None,
        }
    }
}

fn form_mode() -> String {
    "form".to_string()
}

/// An object schema describing the form fields. The field order is the
/// question order, so a client that renders in map order shows the
/// questions as the model asked them.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ElicitationSchema {
    /// Always object.
    #[serde(rename = "type", default = "object_type")]
    pub type_: String,
    /// One field per question, keyed by the question text so the answer
    /// maps straight back onto the ask.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub properties: BTreeMap<String, ElicitationField>,
    /// The fields the user must fill.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub required: Option<Vec<String>>,
}

impl Default for ElicitationSchema {
    fn default() -> Self {
        Self {
            type_: object_type(),
            properties: BTreeMap::new(),
            required: None,
        }
    }
}

impl ElicitationSchema {
    /// An empty object schema.
    pub fn new() -> Self {
        Self::default()
    }

    /// Add one field and require it.
    pub fn field(mut self, name: String, field: ElicitationField) -> Self {
        self.required
            .get_or_insert_with(Vec::new)
            .push(name.clone());
        self.properties.insert(name, field);
        self
    }
}

fn object_type() -> String {
    "object".to_string()
}

/// One form field: a string, optionally restricted to titled choices, or an
/// array of choices for a multi-select question.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ElicitationField {
    /// The field type: string, or array for a multi-select question.
    #[serde(rename = "type")]
    pub type_: String,
    /// Short label above the input.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Longer explanation under the input.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// The choices a single-select field offers.
    #[serde(default, skip_serializing_if = "Option::is_none", rename = "oneOf")]
    pub one_of: Option<Vec<ElicitationChoice>>,
    /// The allowed items of a multi-select field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub items: Option<ElicitationMultiSelectItems>,
}

/// The item definition of a multi-select field.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ElicitationMultiSelectItems {
    /// The choices the array may hold.
    #[serde(rename = "anyOf")]
    pub any_of: Vec<ElicitationChoice>,
}

impl ElicitationField {
    /// A free-text field.
    pub fn text(title: String, description: String) -> Self {
        Self {
            type_: "string".to_string(),
            title: (!title.is_empty()).then_some(title),
            description: Some(description),
            one_of: None,
            items: None,
        }
    }

    /// A single-select field over the given choices.
    pub fn choice(title: String, description: String, choices: Vec<ElicitationChoice>) -> Self {
        Self {
            one_of: Some(choices),
            ..Self::text(title, description)
        }
    }

    /// A multi-select field over the given choices.
    pub fn multi(title: String, description: String, choices: Vec<ElicitationChoice>) -> Self {
        Self {
            type_: "array".to_string(),
            items: Some(ElicitationMultiSelectItems { any_of: choices }),
            ..Self::text(title, description)
        }
    }
}

/// One titled choice of a single-select field.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ElicitationChoice {
    /// The value the client returns for this choice.
    #[serde(rename = "const")]
    pub value: String,
    /// The label the user sees.
    pub title: String,
    /// The explanation under the label.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// The client's answer to a form request. An unknown action decodes as
/// Unknown so a peer extension never fails the turn.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum ElicitationAction {
    /// The user submitted values, keyed by field name.
    Accept {
        #[serde(default)]
        content: Option<BTreeMap<String, Value>>,
    },
    /// The user declined to answer.
    Decline,
    /// The user dismissed the form.
    Cancel,
    /// A future or extension action.
    #[serde(other)]
    Unknown,
}
