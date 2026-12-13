//! Skill definition: the parsed SKILL.md frontmatter + body path.
//! This is the prompt command definition type — skills are one view of
//! it, custom slash commands will be another. loaded_from distinguishes
//! the source.

use std::fs::read_to_string;
use std::path::PathBuf;

/// The directory or transport family that supplied a skill.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SkillFamily {
    /// The native skill family.
    Houyi,
    /// A compatible ecosystem directory family.
    ClaudeEco,
    /// The interoperable agents directory family.
    Agents,
    /// A remote prompt family.
    Mcp,
}

/// The authority boundary where a skill was discovered.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum SkillProvenance {
    /// Host-managed installation.
    Managed,
    /// Compiled into the binary, not read from disk.
    Bundled,
    /// Installation below the user's home directory.
    UserHome,
    /// Installation associated with a canonical project root.
    Project {
        /// Canonical root that scopes project authority.
        root: PathBuf,
    },
    /// Installation supplied by a remote server identity.
    Remote {
        /// Stable identity assigned by the host connection.
        server: String,
    },
}

/// A skill's orthogonal family and authority provenance.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct SkillSource {
    /// Directory or transport compatibility family.
    pub family: SkillFamily,
    /// Host-derived authority boundary.
    pub provenance: SkillProvenance,
}

impl SkillSource {
    /// Construct a typed source from its independent dimensions.
    pub fn new(family: SkillFamily, provenance: SkillProvenance) -> Self {
        Self { family, provenance }
    }
}

/// Where a skill's raw markdown body lives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SkillBodySource {
    /// On-disk SKILL.md path read on demand at invocation time.
    File(PathBuf),
    /// Built-in static markdown compiled into the binary.
    Bundled(&'static str),
}

/// Execution context for a skill invocation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SkillContext {
    /// Body injected into the current agent message stream.
    Inline,
    /// Skill runs in a spawned child agent. The agent type is resolved
    /// at invocation; if not found the call is rejected (no random
    /// fallback — deny-by-default).
    Fork(String),
    /// Skill name preloaded into a child agent listing at spawn time
    /// (allowlist semantics: the child only sees these skills).
    Preload,
}

/// A parsed SKILL.md skill. The identity is the directory name; the
/// frontmatter name field is a display-name override (warned on
/// mismatch, not rejected). Fields with v0-ignored semantics are
/// parsed and stored but have no runtime behavior yet.
#[derive(Debug, Clone)]
pub struct SkillDefinition {
    /// Directory name = identity (spec: must match ^[a-z0-9-]+$).
    pub name: String,
    /// Frontmatter name override (display only).
    pub display_name: Option<String>,
    /// Required; missing skips the file (except skills/bundled sources
    /// which derive from the first markdown line).
    pub description: String,
    pub when_to_use: Option<String>,
    /// Additive grant: adds always-allow rules for the skill duration.
    /// Session-scoped, not persistent (inline has no end event).
    pub allowed_tools: Vec<String>,
    /// macOS XPC service names the skill needs the sandbox to allow.
    /// Emitted as extra allow mach-lookup lines in the seatbelt profile.
    pub allowed_mach_services: Vec<String>,
    /// Whether the skill needs to launch apps via open -a. Grants the
    /// LaunchServices entitlement in the seatbelt profile.
    pub allow_app_launch: bool,
    pub argument_hint: Option<String>,
    pub version: Option<String>,
    pub model: Option<String>,
    pub effort: Option<String>,
    /// If true, the skill is excluded from the model-visible listing.
    pub disable_model_invocation: bool,
    /// If false (default true), the skill cannot be invoked via slash.
    pub user_invocable: bool,
    /// Execution context hint from frontmatter context: fork.
    pub context: SkillContext,
    /// Conditional activation: gitignore-style path patterns. The skill
    /// activates for the session when a touched file matches.
    pub paths: Vec<String>,
    pub source: SkillSource,
    /// Where the SKILL.md markdown body is loaded from on invocation.
    pub body_source: SkillBodySource,
    /// Absolute path to the skill directory (for base-dir header +
    /// variable substitution + resource access).
    pub skill_dir: PathBuf,
    /// Raw YAML value of the hooks frontmatter field. Stored but not
    /// deep-parsed — 0% of community skills use hooks in frontmatter;
    /// deep parsing is deferred until a real skill needs it.
    pub hooks_raw: Option<serde_yaml::Value>,
    /// AgentSkill spec fields (license, compatibility, metadata).
    /// Passed through, not consumed in v0.
    pub spec_fields: SpecFields,
    /// Other unknown frontmatter fields, stored as-is for forward
    /// compatibility (pass-through, not rejected).
    pub unknown_fields: serde_yaml::Mapping,
}

/// The six AgentSkill spec fields. Parsed and stored; v0 surfaces
/// license in /skills but does not act on compatibility/metadata.
#[derive(Debug, Clone, Default)]
pub struct SpecFields {
    pub license: Option<String>,
    pub compatibility: Option<String>,
    pub metadata: serde_yaml::Mapping,
}

impl SkillDefinition {
    /// Estimated body token count for listing display. Lets the model
    /// make informed invocation decisions (cost-visible). Reads the body
    /// file; the registry caches the result at construction so listing +
    /// find do not re-read per call. Rough estimate (bytes / 4); a real
    /// tokenizer would replace the divisor without changing the contract.
    pub fn body_token_estimate(&self) -> u32 {
        match &self.body_source {
            SkillBodySource::File(path) => match read_to_string(path) {
                Ok(content) => (content.len() / 4) as u32,
                Err(_) => 0,
            },
            SkillBodySource::Bundled(raw) => (raw.len() / 4) as u32,
        }
    }
}
