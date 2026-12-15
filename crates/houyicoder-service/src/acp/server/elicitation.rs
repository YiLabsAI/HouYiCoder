//! The elicitation form bridge: a question tool asks the client to render a
//! form when the client declared that capability, and the submitted values
//! ride back as the answer input that resumes the turn. A client without the
//! capability keeps the permission card, which already carries the questions.

use super::AcpServer;
use crate::acp::transport::SessionTransport;
use houyicoder_context::SessionId;
use houyicoder_core::agent::ApprovalRequest;
use houyicoder_protocol::acp_wire::{
    AcpRequest, AcpResponse, CreateElicitationRequest, ELICITATION_CREATE, ElicitationAction,
    ElicitationChoice, ElicitationField, ElicitationSchema,
};
use houyicoder_protocol::error::ErrorCategory;
use houyicoder_protocol::error::ProtocolError;
use houyicoder_protocol::framing::encode;
use serde_json::{Map, Value};
use std::collections::BTreeMap;

/// The tool whose questions the form carries.
const QUESTION_TOOL: &str = "AskUserQuestion";

/// What the bridge did with one question.
pub(super) enum ElicitationOutcome {
    /// The user answered; the turn resumes with this answer input.
    Answered(Value),
    /// The user dismissed the question, so the call is rejected.
    Declined,
    /// The client cancelled the turn while the form was up.
    Cancelled,
    /// The approval is not a form question, so the permission card handles it.
    Unsupported,
    /// The form went out and the client rejected it, so the permission card
    /// handles the ask. The question is already on the trail.
    Failed,
}

impl AcpServer {
    /// Ask one question through an elicitation form. The approval input names
    /// the questions; the client's content is keyed by question text so the
    /// answer map lands exactly where the tool's formatter reads it. The
    /// envelope names the asking session, which is the child's id for a
    /// routed child ask.
    pub(super) async fn ask_elicitation(
        &mut self,
        io: &mut SessionTransport,
        approval: &ApprovalRequest,
        envelope: Option<SessionId>,
    ) -> Result<ElicitationOutcome, ProtocolError> {
        if approval.tool_name != QUESTION_TOOL {
            return Ok(ElicitationOutcome::Unsupported);
        }
        let Some(schema) = question_form(&approval.input) else {
            return Ok(ElicitationOutcome::Unsupported);
        };
        let ask_id = self.next_request_id();
        let request = CreateElicitationRequest::new(
            envelope.unwrap_or(self.session).to_string(),
            "Answer the agent's questions.".to_string(),
            schema,
        );
        let params = serde_json::to_value(&request)
            .map_err(|e| ProtocolError::new(ErrorCategory::InvalidFrame, e.to_string(), false))?;
        let ask = AcpRequest::new(ask_id, ELICITATION_CREATE, params);
        // Register the waiter before the form goes out so an answer that
        // arrives before this task polls again is held, not dropped.
        let response = io.send_expect(encode(&ask)?, ask_id).await?;
        // The question is on the durable trail from the moment the client
        // received it, the same as a permission card, so an abandoned ask
        // still records what was asked.
        self.consent().record_card(approval).await;
        let Some(resp) = self.wait_for_reverse_response(io, ask_id, response).await? else {
            return Ok(ElicitationOutcome::Cancelled);
        };
        let value = match resp {
            AcpResponse::Result { result, .. } => result,
            AcpResponse::Error { error, .. } => {
                // A client that declared the capability but cannot answer
                // this request falls back to the card rather than failing the
                // turn.
                tracing::warn!(
                    ?error,
                    "elicitation request failed; using the permission card"
                );
                return Ok(ElicitationOutcome::Failed);
            }
        };
        match serde_json::from_value::<ElicitationAction>(value) {
            Ok(ElicitationAction::Accept { content }) => Ok(ElicitationOutcome::Answered(
                answered(&approval.input, content.unwrap_or_default()),
            )),
            Ok(ElicitationAction::Decline) => Ok(ElicitationOutcome::Declined),
            Ok(ElicitationAction::Cancel) => Ok(ElicitationOutcome::Cancelled),
            Ok(ElicitationAction::Unknown) => {
                tracing::warn!("unknown elicitation action; treating the question as declined");
                Ok(ElicitationOutcome::Declined)
            }
            Err(e) => Err(ProtocolError::new(
                ErrorCategory::InvalidFrame,
                e.to_string(),
                false,
            )),
        }
    }
}

/// Build the form schema from the question input. None when the input is not
/// a non-empty question list, which leaves the call on the permission card.
fn question_form(input: &Value) -> Option<ElicitationSchema> {
    let questions = input.get("questions")?.as_array()?;
    if questions.is_empty() {
        return None;
    }
    let mut schema = ElicitationSchema::new();
    for question in questions {
        let text = question.get("question")?.as_str()?.to_string();
        let title = question
            .get("header")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        let multi = question
            .get("multiSelect")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let field = match question.get("options").and_then(Value::as_array) {
            Some(options) if !options.is_empty() && multi => {
                ElicitationField::multi(title, text.clone(), choices(options))
            }
            Some(options) if !options.is_empty() => {
                ElicitationField::choice(title, text.clone(), choices(options))
            }
            _ => ElicitationField::text(title, text.clone()),
        };
        schema = schema.field(text, field);
    }
    Some(schema)
}

/// Turn the option list into titled choices, skipping any entry without a
/// label since a choice the user cannot read is not a choice.
fn choices(options: &[Value]) -> Vec<ElicitationChoice> {
    options
        .iter()
        .filter_map(|option| {
            let label = option.get("label")?.as_str()?.to_string();
            let description = option
                .get("description")
                .and_then(Value::as_str)
                .map(str::to_string);
            Some(ElicitationChoice {
                title: label.clone(),
                value: label,
                description,
            })
        })
        .collect()
}

/// Wrap the submitted content as the answer input. A multi-select answer
/// arrives as an array; the tool formatter reads strings, so an array is
/// joined with the same comma the frontends use for multiple labels.
fn answered(input: &Value, content: BTreeMap<String, Value>) -> Value {
    let mut answered = input.clone();
    let answers: Map<String, Value> = content
        .into_iter()
        .map(|(question, value)| (question, flat(value)))
        .collect();
    if let Some(object) = answered.as_object_mut() {
        object.insert("answers".to_string(), Value::Object(answers));
    }
    answered
}

fn flat(value: Value) -> Value {
    match value {
        Value::Array(items) => Value::String(
            items
                .iter()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(", "),
        ),
        other => other,
    }
}

#[cfg(test)]
mod tests;
