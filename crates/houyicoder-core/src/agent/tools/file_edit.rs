//! Shared file-mutation primitives for WriteTool, EditTool and MultiEditTool:
//! the pure replacement core, the read-and-validate step, the composed edit
//! flow, and the recorded write. Named file_edit (not edit_util) to avoid a
//! flat-prefix collision with edit.rs; every file tool imports from here so
//! one truncation guard, one match policy and one write step cannot drift
//! between them.

use std::sync::Arc;

use houyicoder_api::sandbox::SandboxSession;
use houyicoder_context::SessionId;
use houyicoder_protocol::extension::ToolError;

use crate::agent::diff::unified_diff;
use crate::snapshot::file_transaction::FileTransaction;

/// Max bytes Edit will read into memory. Files larger than this are refused.
/// Set to 64 MiB so the long-form review docs the model edits in place clear
/// the guard; the snapshot backup ceiling above it still bounds memory use.
pub const EDIT_MAX_BYTES: usize = 64 * 1024 * 1024;

/// Apply one old to new replacement to content, fail-closed. Returns the
/// new content or an error message. Pure (no I/O) so MultiEdit can apply a
/// batch in memory and abort cleanly on the first failure.
pub fn apply_one(content: &str, old: &str, new: &str, replace_all: bool) -> Result<String, String> {
    if old.is_empty() {
        return Err("old_string must be non-empty".into());
    }
    if old == new {
        return Err("old_string == new_string (no-op edit refused)".into());
    }
    let n = content.matches(old).count();
    if n == 0 {
        return Err(not_found_message(content, old));
    }
    if n > 1 && !replace_all {
        let mut line_numbers: Vec<usize> = Vec::new();
        let mut current_line = 1usize;
        let mut last_offset = 0usize;
        for (offset, _) in content.match_indices(old) {
            current_line += content[last_offset..offset]
                .bytes()
                .filter(|&b| b == b'\n')
                .count();
            last_offset = offset;
            line_numbers.push(current_line);
        }
        line_numbers.dedup();
        let loc = if line_numbers.len() == 1 {
            format!("at line {}", line_numbers[0])
        } else {
            let listed = line_numbers
                .iter()
                .take(5)
                .map(|l| l.to_string())
                .collect::<Vec<_>>()
                .join(", ");
            let more = if line_numbers.len() > 5 {
                format!(", and {} more", line_numbers.len() - 5)
            } else {
                String::new()
            };
            format!("at lines {listed}{more}")
        };
        // The multi-match error: state the count, give the line numbers where
        // they occur, give the recovery paths, and echo the offending old_string.
        return Err(format!(
            "Found {n} matches of the string to replace ({loc}), but replace_all is false. \
             To replace all occurrences, set replace_all to true. To replace only one \
             occurrence, please provide more context to uniquely identify the instance.\n\
             String: {old}"
        ));
    }
    Ok(if replace_all {
        content.replace(old, new)
    } else {
        content.replacen(old, new, 1)
    })
}

/// The error for an old string the file does not contain, with the file text
/// around the closest line. A model rewriting its own stale copy of a region
/// needs to see what the file holds now, not only that the match failed; a
/// bare not-found sends it back to read the whole file. When its first line
/// appears more than once the message lists those line numbers instead of a
/// window, because the retry has to add context rather than re-read.
fn not_found_message(content: &str, old: &str) -> String {
    if content.len() > MAX_MISS_FILE_BYTES {
        return "old_string not found".into();
    }
    let Some(first_line) = old.lines().map(str::trim).find(|l| !l.is_empty()) else {
        return "old_string not found".into();
    };
    let lines: Vec<&str> = content.lines().collect();
    let mut hits: Vec<usize> = lines
        .iter()
        .enumerate()
        .filter(|(_, line)| line.trim() == first_line)
        .map(|(index, _)| index)
        .collect();
    let mut exact = true;
    if hits.is_empty() {
        exact = false;
        hits = lines
            .iter()
            .enumerate()
            .filter(|(_, line)| line.trim().contains(first_line))
            .map(|(index, _)| index)
            .collect();
    }
    if hits.is_empty() {
        return "old_string not found: no line of the file matches its first line. \
                Re-read the file and send the exact text."
            .into();
    }
    if hits.len() > 1 {
        let listed = hits
            .iter()
            .take(5)
            .map(|index| (index + 1).to_string())
            .collect::<Vec<_>>()
            .join(", ");
        let more = if hits.len() > 5 {
            format!(", and {} more", hits.len() - 5)
        } else {
            String::new()
        };
        let verb = if exact { "occurs" } else { "appears inside" };
        return format!(
            "old_string not found: its first line {verb} {} lines ({listed}{more}). \
             Include more surrounding lines so the match is unique.",
            hits.len()
        );
    }
    let hit = hits[0];
    let start = hit.saturating_sub(5);
    let end = (hit + 7).min(lines.len());
    let mut window = String::new();
    for (offset, line) in lines[start..end].iter().enumerate() {
        let numbered = format!("{:>5}| {line}\n", start + offset + 1);
        if window.len() + numbered.len() > MAX_MISS_WINDOW_BYTES {
            break;
        }
        window.push_str(&numbered);
    }
    if window.is_empty() {
        let cut: String = lines[hit].chars().take(200).collect();
        window = format!("{:>5}| {cut}\n", hit + 1);
    }
    let where_line = if exact {
        format!("The closest line is at line {}", hit + 1)
    } else {
        format!("The first line of old_string sits inside line {}", hit + 1)
    };
    format!(
        "old_string not found. {where_line} of the file:\n{window}\
         Re-read the file and send the exact text, including indentation."
    )
}

/// The largest file whose miss message carries a context window; a larger
/// file answers with the bare not-found, so one failed edit never pastes a
/// megabyte of source back to the model.
const MAX_MISS_FILE_BYTES: usize = 2 * 1024 * 1024;

/// The most source bytes a miss message carries in its context window.
const MAX_MISS_WINDOW_BYTES: usize = 1_200;

/// Read a file's full utf-8 text for editing. Reads one byte past the cap
/// so a file exactly at the cap is NOT falsely refused (only files
/// exceeding it are). Refuses files larger than EDIT_MAX_BYTES and
/// non-utf-8 (binary) content. Shared by EditTool and MultiEditTool so the
/// truncation guard can't drift between them (a prior MultiEdit bug
/// silently wrote truncated content).
pub async fn read_editable_text(
    session: &Arc<dyn SandboxSession>,
    path: &str,
) -> Result<String, ToolError> {
    let bytes = session
        .read_file(path, EDIT_MAX_BYTES + 1)
        .await
        .map_err(|e| ToolError::Failed(format!("edit: {e}")))?;
    if bytes.len() > EDIT_MAX_BYTES {
        return Err(ToolError::Failed(format!(
            "edit: {path} too large (>={EDIT_MAX_BYTES} bytes)"
        )));
    }
    String::from_utf8(bytes)
        .map_err(|_| ToolError::Decode("edit: file is not valid utf-8 (binary?)".into()))
}

/// Write bytes to a workspace path, recording both sides first when a write
/// journal is wired. Without one this is the plain sandbox write. A failure
/// says why in a form the caller prefixes with its own tool name, and means
/// the target was not touched.
pub(crate) async fn write_recorded(
    transaction: Option<&FileTransaction>,
    session_id: Option<SessionId>,
    session: &Arc<dyn SandboxSession>,
    path: &str,
    bytes: Vec<u8>,
) -> Result<(), String> {
    match transaction {
        Some(transaction) => transaction
            .write(session_id, session.as_ref(), path, bytes)
            .await
            .map_err(|refusal| refusal.to_string()),
        None => session
            .write_file(path, bytes)
            .await
            .map_err(|error| error.to_string()),
    }
}

/// Read + validate + replace + diff + write for EditTool. Shared as a free
/// fn so the logic is unit-testable without a sandbox (apply_one covers the
/// pure half; this covers the I/O half).
pub async fn apply_edit(
    transaction: Option<&FileTransaction>,
    session_id: Option<SessionId>,
    session: &Arc<dyn SandboxSession>,
    path: &str,
    old: &str,
    new: &str,
    replace_all: bool,
) -> Result<(String, u32, usize, String, String), ToolError> {
    let original = read_editable_text(session, path).await?;
    let n = original.matches(old).count() as u32;
    let modified = apply_one(&original, old, new, replace_all)
        .map_err(|m| ToolError::Failed(format!("edit: {m}")))?;
    let diff = unified_diff(&original, &modified, 3);
    write_recorded(
        transaction,
        session_id,
        session,
        path,
        modified.clone().into_bytes(),
    )
    .await
    .map_err(|reason| ToolError::Failed(format!("edit: {reason}")))?;
    Ok((diff, n, original.len(), original, modified))
}

#[cfg(test)]
mod tests;
