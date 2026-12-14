//! Convert a session transcript into a session directory the engine can
//! resume.
//!
//! Reads a transcript (typed records chained by parentUuid) and writes a
//! session directory: log.jsonl with a fresh SHA-256 prev_hash chain that the
//! runtime can resume, plus a session.json descriptor carrying the model and
//! cwd. This lets the runtime resume sessions from existing transcripts — an
//! interop affordance (transcripts may not resume across version changes; the
//! readable transcript is taken forward here).
//!
//! The output lands at sessions-dir/sid/log.jsonl and session.json. The sid is
//! reused from the source record's sessionId (a UUID; accepted verbatim). The
//! hash chain is rebuilt fresh (the source's parentUuid linkage is not
//! preserved); the rebuilt durable chain is internally self-consistent.

use houyicoder_context::{
    NameSource, PrevHash, PromptCoverage, SessionDescriptor, SessionId, SessionLogEntry,
    SessionProvenance,
};
use sha2::{Digest, Sha256};
use std::env::current_dir;
use std::error::Error;
use std::fmt;
use std::fs::File;
use std::fs::create_dir_all;
use std::fs::write;
use std::io::BufRead;
use std::io::BufReader;
use std::io::BufWriter;
use std::io::Write;
use std::path::Path;
use std::str::from_utf8;

pub mod mapping;

/// The formats this importer understands. A caller rejects an unknown format
/// before calling the importer so the error message can list these.
pub const SUPPORTED_FORMATS: &[&str] = &["claude-code"];

/// What the importer produced: the session id it wrote under and how many
/// events landed in the durable log.
#[derive(Debug)]
pub struct ImportSummary {
    pub session_id: SessionId,
    pub events: usize,
}

/// What went wrong during an import. Each variant names a distinct failure so
/// the caller can report it without parsing a message.
#[derive(Debug)]
pub enum ImportError {
    /// The transcript file cannot be opened.
    TranscriptNotFound,
    /// No record in the transcript carried a session id.
    NoSessionId,
    /// A session id was present but is not a UUID.
    InvalidSessionId(String),
    /// A read from the transcript or the output directory failed.
    Read(String),
    /// A write to the session directory failed.
    Write(String),
    /// A record could not be parsed.
    Parse(String),
}

impl fmt::Display for ImportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ImportError::TranscriptNotFound => write!(f, "transcript file not found"),
            ImportError::NoSessionId => write!(f, "no record with a session id found"),
            ImportError::InvalidSessionId(id) => write!(f, "session id {id:?} is not a UUID"),
            ImportError::Read(reason) => write!(f, "read failed: {reason}"),
            ImportError::Write(reason) => write!(f, "write failed: {reason}"),
            ImportError::Parse(reason) => write!(f, "parse failed: {reason}"),
        }
    }
}

impl Error for ImportError {}

/// Import a transcript into a session directory the runtime can resume.
/// The transcript is read as a JSONL export; the output lands at
/// sessions-dir/sid/log.jsonl and session.json.
pub fn import_transcript(
    transcript_path: &Path,
    sessions_dir: &Path,
    source_format: &str,
) -> Result<ImportSummary, ImportError> {
    let session_id = find_session_id(transcript_path)?;
    let session_dir = sessions_dir.join(session_id.to_string());
    create_dir_all(&session_dir).map_err(|e| ImportError::Write(e.to_string()))?;
    let log_file = File::create(session_dir.join("log.jsonl"))
        .map_err(|e| ImportError::Write(e.to_string()))?;
    let mut writer = BufWriter::new(log_file);

    let mut model: Option<String> = None;
    let mut cwd: Option<String> = None;
    let mut created_at_ms: u64 = 0;
    let mut prev_hash: Option<PrevHash> = None;
    let mut events: usize = 0;

    let reader =
        BufReader::new(File::open(transcript_path).map_err(|e| ImportError::Read(e.to_string()))?);
    for line_res in reader.split(b'\n') {
        let bytes = line_res.map_err(|e| ImportError::Read(e.to_string()))?;
        let trimmed = from_utf8(&bytes).unwrap_or("").trim_end();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(v) = serde_json::from_str::<serde_json::Value>(trimmed) else {
            continue;
        };
        let ts_ms = v
            .get("timestamp")
            .and_then(|t| t.as_str())
            .map(mapping::parse_ts_ms)
            .unwrap_or(0);
        if created_at_ms == 0 {
            created_at_ms = ts_ms;
        }
        for ev in mapping::map_record(&v, session_id, ts_ms, &mut model, &mut cwd) {
            prev_hash = write_event(&mut writer, ev, prev_hash)?;
            events += 1;
        }
    }
    writer
        .flush()
        .map_err(|e| ImportError::Write(e.to_string()))?;

    write_descriptor(
        &session_dir,
        session_id,
        model,
        cwd,
        created_at_ms / 1000,
        source_format,
    )?;
    Ok(ImportSummary { session_id, events })
}

/// Find the sessionId on the first parseable record that carries one.
fn find_session_id(transcript_path: &Path) -> Result<SessionId, ImportError> {
    let file = File::open(transcript_path).map_err(|_| ImportError::TranscriptNotFound)?;
    let mut reader = BufReader::new(file);
    let mut buf = String::new();
    loop {
        buf.clear();
        let n = reader
            .read_line(&mut buf)
            .map_err(|e| ImportError::Read(e.to_string()))?;
        if n == 0 {
            return Err(ImportError::NoSessionId);
        }
        let trimmed = buf.trim_end();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(v) = serde_json::from_str::<serde_json::Value>(trimmed)
            && let Some(sid_str) = v.get("sessionId").and_then(|s| s.as_str())
        {
            if let Some(sid) = SessionId::from_display_string(sid_str) {
                return Ok(sid);
            }
            return Err(ImportError::InvalidSessionId(sid_str.to_string()));
        }
    }
}

/// Write one SessionLogEntry: set its prev_hash, serialize via serde_json, write
/// the line, then return the SHA-256 of the just-written bytes as the next
/// event's prev_hash.
fn write_event(
    writer: &mut BufWriter<File>,
    mut event: SessionLogEntry,
    prev_hash: Option<PrevHash>,
) -> Result<Option<PrevHash>, ImportError> {
    event.prev_hash = prev_hash;
    let bytes = serde_json::to_vec(&event).map_err(|e| ImportError::Parse(e.to_string()))?;
    writer
        .write_all(&bytes)
        .map_err(|e| ImportError::Write(e.to_string()))?;
    writer
        .write_all(b"\n")
        .map_err(|e| ImportError::Write(e.to_string()))?;
    let mut hasher = Sha256::new();
    hasher.update(&bytes);
    let h: [u8; 32] = hasher
        .finalize()
        .as_slice()
        .try_into()
        .expect("sha256 output is 32 bytes");
    Ok(Some(PrevHash(h)))
}

/// Write the session.json descriptor with the captured model and cwd so resume
/// restores them. The cwd falls back to the current dir when the source
/// carried none; the model falls back to a marker string.
fn write_descriptor(
    session_dir: &Path,
    sid: SessionId,
    model: Option<String>,
    cwd: Option<String>,
    created_at_secs: u64,
    source_format: &str,
) -> Result<(), ImportError> {
    let descriptor = SessionDescriptor {
        name: None,
        name_source: NameSource::Auto,
        cwd: cwd.filter(|c| !c.is_empty()).unwrap_or_else(|| {
            current_dir()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default()
        }),
        model: model
            .filter(|m| !m.is_empty())
            .unwrap_or_else(|| "imported".to_string()),
        provenance: SessionProvenance::Imported {
            source_format: source_format.to_string(),
            source_session_id: sid.to_string(),
        },
        version: env!("CARGO_PKG_VERSION").to_string(),
        created_at: created_at_secs,
        child_session_ids: Vec::new(),
        first_prompt: None,
        last_prompt: None,
        prompt_coverage: PromptCoverage::Unknown,
    };
    let json =
        serde_json::to_string_pretty(&descriptor).map_err(|e| ImportError::Parse(e.to_string()))?;
    write(session_dir.join("session.json"), json + "\n")
        .map_err(|e| ImportError::Write(e.to_string()))?;
    Ok(())
}

#[cfg(test)]
mod tests;
