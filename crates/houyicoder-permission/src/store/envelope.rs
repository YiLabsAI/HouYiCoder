//! The versioned on-disk envelope a permissions scope file holds, and the
//! decoder that reads every version this build accepts, including the bare
//! rule array written before the envelope existed.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Map;
use serde_json::Value;

use super::{Scope, StoreError};
use crate::rule::Rule;

/// The envelope version this build writes. Readers accept every version from
/// the first envelope shape up to this one; a newer number may carry members
/// this build would drop on rewrite, so it is refused and left as written.
pub(super) const CURRENT_VERSION: u32 = 2;

/// The oldest envelope version that carried the same member names read here.
const FIRST_VERSION: u32 = 1;

/// Versioned permissions envelope with rules and separate read-only and
/// read-write directory grants. Members this build does not model ride along
/// in unknown_members and are written back unchanged, so a file produced by
/// another build keeps its data.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct PermissionsFile {
    pub version: u32,
    pub rules: Vec<Rule>,
    pub directories: Vec<PathBuf>,
    #[serde(default)]
    pub read_directories: Vec<PathBuf>,
    #[serde(flatten)]
    pub unknown_members: Map<String, Value>,
}

impl PermissionsFile {
    pub(super) fn empty() -> Self {
        Self {
            version: CURRENT_VERSION,
            rules: Vec::new(),
            directories: Vec::new(),
            read_directories: Vec::new(),
            unknown_members: Map::new(),
        }
    }
}

/// Name the scope file that could not be read, so the message a user sees
/// points at the file to repair.
pub(super) fn unreadable_error(scope: Scope, path: &Path, reason: String) -> StoreError {
    StoreError::Unreadable {
        scope,
        path: path.to_path_buf(),
        reason,
    }
}

/// Decode a scope file's envelope, setting each rule's scope from the FILE it
/// was read from (the single source of truth for scope) — not the serialized
/// field. A file written before the envelope existed is a bare JSON array of
/// rules; it is read as an envelope with no directories so it still loads.
/// Anything else is bad data and is reported with the path: a decode failure
/// must never become the empty rule set, because the empty set would be
/// written back over the original bytes.
pub(super) fn decode_envelope(
    bytes: &[u8],
    scope: Scope,
    path: &Path,
) -> Result<PermissionsFile, StoreError> {
    let mut envelope = match serde_json::from_slice::<PermissionsFile>(bytes) {
        Ok(envelope) => envelope,
        Err(object_error) => {
            return match legacy_rules(bytes, scope) {
                Some(rules) => Ok(PermissionsFile {
                    version: CURRENT_VERSION,
                    rules,
                    directories: Vec::new(),
                    read_directories: Vec::new(),
                    unknown_members: Map::new(),
                }),
                None => Err(unreadable_error(
                    scope,
                    path,
                    format!("not a permissions file: {object_error}"),
                )),
            };
        }
    };
    if !(FIRST_VERSION..=CURRENT_VERSION).contains(&envelope.version) {
        return Err(unreadable_error(
            scope,
            path,
            format!(
                "envelope version {} is outside the versions this build reads, {FIRST_VERSION} through {CURRENT_VERSION}",
                envelope.version
            ),
        ));
    }
    for rule in &mut envelope.rules {
        rule.scope = scope;
    }
    // Entries an older writer persisted may carry the Windows verbatim
    // prefix; reduce them to the plain drive-letter form so removal matches
    // them and a fence comparison holds. A no-op elsewhere.
    for dir in envelope
        .directories
        .iter_mut()
        .chain(envelope.read_directories.iter_mut())
    {
        *dir = dunce::simplified(dir).to_path_buf();
    }
    Ok(envelope)
}

/// The bare-array shape an envelope-less file used, if the bytes carry it.
fn legacy_rules(bytes: &[u8], scope: Scope) -> Option<Vec<Rule>> {
    let rules = serde_json::from_slice::<Vec<Rule>>(bytes).ok()?;
    Some(
        rules
            .into_iter()
            .map(|mut rule| {
                rule.scope = scope;
                rule
            })
            .collect(),
    )
}
