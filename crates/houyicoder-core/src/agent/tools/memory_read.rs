//! The structured memory-read tool an agent calls to read one stored memory
//! body in full. The tool routes a key through the provider's read methods,
//! which own the read path, so there is no path-escape surface for the agent
//! to probe and the result is the parsed entry rather than raw file text. A
//! key stored in more than one scope is an error naming the scopes, never a
//! silent newest. A requested scope that does not hold the key resolves to
//! the one scope that does, and the result reports the scope it came from.
//!
//! Read-only by construction, so the approval gate stays off.

use std::sync::Arc;

use houyicoder_api::memory::MemoryProvider;
use houyicoder_async::PFut;
use houyicoder_context::{MemoryEntry, MemoryScope};
use serde_json::{Value, json};

use super::{Tool, ToolCtx, ToolError};

/// Structured memory-read tool.
pub struct MemoryReadTool {
    provider: Arc<dyn MemoryProvider>,
}

impl MemoryReadTool {
    /// Construct with a shared provider handle.
    pub fn new(provider: Arc<dyn MemoryProvider>) -> Self {
        Self { provider }
    }
}

impl Tool for MemoryReadTool {
    fn name(&self) -> &str {
        "memory_read"
    }
    fn description(&self) -> &str {
        "Read the full body of one stored memory by its key. Returns the key, \
         description, type, scope when known, mtime, and content. Use it when \
         a memory listing shows a candidate you need to inspect in full \
         before acting on it. Pass scope when the same key is stored in more \
         than one scope; a scope that lacks the key resolves to the unique \
         scope that holds it."
    }
    fn input_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "key": {
                    "type": "string",
                    "description": "The kebab-case key (file stem) of the memory to read."
                },
                "scope": {
                    "type": "string",
                    "enum": ["user", "project", "auto"],
                    "description": "The scope to read from, when the same key is \
                                    stored in more than one."
                }
            },
            "required": ["key"],
            "additionalProperties": false
        })
    }
    fn execute(&self, _ctx: ToolCtx, input: Value) -> PFut<'_, Result<Value, ToolError>> {
        let provider = Arc::clone(&self.provider);
        Box::pin(async move {
            let key = input
                .get("key")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|k| !k.is_empty())
                .ok_or_else(|| {
                    ToolError::InvalidInput(
                        "memory_read: 'key' must be a non-empty string".to_string(),
                    )
                })?;
            let scope = match input.get("scope") {
                Some(v) => Some(parse_scope(v)?),
                None => None,
            };
            let entry = read_body(&*provider, key, scope)?;
            let scope_label = entry.scope.or(scope).map(MemoryScope::as_label);
            let mut result = json!({
                "key": entry.key,
                "description": entry.description,
                "type": entry.memory_type.as_label(),
                "mtime": entry.mtime_secs,
                "content": entry.content,
            });
            if let Some(label) = scope_label {
                result["scope"] = json!(label);
            }
            Ok(result)
        })
    }
    fn is_read_only(&self) -> bool {
        true
    }
    fn is_destructive(&self) -> bool {
        false
    }
    /// Auto-approve: the tool is read-only, so there is no hard-to-reverse
    /// outward effect to gate. The forked consolidation agent runs
    /// autonomously; a per-call gate would queue approvals no one answers.
    fn requires_approval(&self) -> bool {
        false
    }
}

/// Parse the optional scope argument. An unrecognized label is a caller error
/// rather than a silent default, so a typo cannot read from a scope the caller
/// did not choose.
fn parse_scope(value: &Value) -> Result<MemoryScope, ToolError> {
    let label = value.as_str().ok_or_else(|| {
        ToolError::InvalidInput("memory_read: 'scope' must be a string".to_string())
    })?;
    MemoryScope::from_label(label).ok_or_else(|| {
        ToolError::InvalidInput(format!(
            "memory_read: unknown scope '{label}'; use user, project, or auto"
        ))
    })
}

fn read_body(
    provider: &dyn MemoryProvider,
    key: &str,
    scope: Option<MemoryScope>,
) -> Result<MemoryEntry, ToolError> {
    if let Some(scope) = scope {
        if let Some(entry) = provider.show_memory_in_scope(key, scope) {
            return Ok(attach_scope(entry, scope));
        }
        let scopes = provider.scopes_for_key(key);
        return match scopes.as_slice() {
            [] => Err(ToolError::Failed(format!(
                "memory_read: no memory with key '{key}' in scope '{}'",
                scope.as_label()
            ))),
            [actual] => provider
                .show_memory_in_scope(key, *actual)
                .map(|entry| attach_scope(entry, *actual))
                .ok_or_else(|| {
                    ToolError::Failed(format!(
                        "memory_read: no memory with key '{key}' in scope '{}' or '{}'",
                        scope.as_label(),
                        actual.as_label()
                    ))
                }),
            _ => {
                let names: Vec<&str> = scopes.iter().map(|s| s.as_label()).collect();
                Err(ToolError::InvalidInput(format!(
                    "memory_read: '{key}' is not in scope '{}' but is stored in {} scopes ({}); pass scope to choose one",
                    scope.as_label(),
                    scopes.len(),
                    names.join(", ")
                )))
            }
        };
    }
    let scopes = provider.scopes_for_key(key);
    if scopes.len() > 1 {
        let names: Vec<&str> = scopes.iter().map(|s| s.as_label()).collect();
        return Err(ToolError::InvalidInput(format!(
            "memory_read: '{key}' is stored in {} scopes ({}); pass scope to choose one",
            scopes.len(),
            names.join(", ")
        )));
    }
    let entry = provider
        .show_memory(key)
        .ok_or_else(|| ToolError::Failed(format!("memory_read: no memory with key '{key}'")))?;
    Ok(match (entry.scope, scopes.first()) {
        (None, Some(actual)) => attach_scope(entry, *actual),
        _ => entry,
    })
}

/// Record the scope a read resolved to when the provider did not already
/// stamp the entry, so the result names the copy it returned.
fn attach_scope(entry: MemoryEntry, scope: MemoryScope) -> MemoryEntry {
    if entry.scope.is_some() {
        entry
    } else {
        entry.with_scope(scope)
    }
}

#[cfg(test)]
mod tests;
