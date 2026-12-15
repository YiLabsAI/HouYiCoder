//! Turning the content blocks a prompt carries into the text the engine runs
//! on the envelope transport. Only text blocks reach the engine there; any
//! other block is answered with an error naming it, so a client that sent
//! content never gets a silently shortened turn.

use houyicoder_protocol::error::{ErrorCategory, ProtocolError};
use houyicoder_protocol::frontend::run::ContentBlock;

/// Join the text blocks of a prompt, refusing any block this transport cannot
/// carry. The refusal names the block so the client learns which one to drop.
pub(super) fn join_text(content: Vec<ContentBlock>) -> Result<String, ProtocolError> {
    let mut text = String::new();
    for block in content {
        let refused = match block {
            ContentBlock::Text { text: t } => {
                text.push_str(&t);
                continue;
            }
            ContentBlock::Image { .. } => "image",
            ContentBlock::ResourceLink { .. } => "resource_link",
            ContentBlock::Resource { .. } => "resource",
            _ => "unknown",
        };
        return Err(ProtocolError::new(
            ErrorCategory::InvalidRequest,
            format!("unsupported content block: {refused}"),
            false,
        ));
    }
    Ok(text)
}

#[cfg(test)]
mod tests;
