//! Durable permission rules. A rule pairs a tool name with an optional content
//! pattern and an effect (allow / deny / ask). Last-match-wins across the rule
//! set, but deny wins: any matching Deny blocks the call regardless of later
//! matches. A rule overrides the mode default policy.
//!
//! Content matching is three-tier: exact (Bash(npm install)), prefix
//! (Bash(npm:*)), and glob (Bash(git *)). A rule with no content matches the tool regardless of input;
//! a rule with content matches only when the tool's input string satisfies the
//! pattern. The input string is the primary field of the call: the command for
//! shell tools, the path for file tools, the url for fetch tools.

use glob::{MatchOptions, Pattern};
use houyicoder_api::tool::{is_shell_tool, writes_files};
use serde::{Deserialize, Serialize};
use serde_json::Map;
use serde_json::Value;

use crate::compound::is_attestable;
use crate::compound::normalize_shell_command;
use crate::compound::split_compound;
use crate::decision::AskTier;
use crate::mode::ModeError;
use crate::shell::{canonical_scan, program_name, stage_runs_interpreter_code};
use crate::store::Scope;
use std::collections::HashSet;

mod cwd;

pub(crate) use cwd::root_relative_content;

/// The effect a rule assigns to a matched tool action.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Effect {
    Allow,
    Deny,
    Ask,
}

impl Effect {
    pub fn parse(s: &str) -> Result<Self, ModeError> {
        match s.to_ascii_lowercase().as_str() {
            "allow" => Ok(Self::Allow),
            "deny" => Ok(Self::Deny),
            "ask" => Ok(Self::Ask),
            other => Err(ModeError(format!("unknown effect: {other}"))),
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Allow => "allow",
            Self::Deny => "deny",
            Self::Ask => "ask",
        }
    }
}

/// A case-insensitive glob pattern. Wraps glob::Pattern so an invalid pattern
/// is rejected at construction, not at every match.
#[derive(Debug, Clone)]
pub struct GlobPattern(Pattern);

impl GlobPattern {
    pub fn new(pat: &str) -> Result<Self, ModeError> {
        Pattern::new(pat)
            .map(Self)
            .map_err(|e| ModeError(format!("bad glob {pat:?}: {e}")))
    }

    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }

    pub fn matches(&self, name: &str) -> bool {
        self.0.matches_with(name, MATCH_OPTS)
    }
}

const MATCH_OPTS: MatchOptions = MatchOptions {
    case_sensitive: false,
    require_literal_separator: false,
    require_literal_leading_dot: false,
};

/// A content pattern matched against the tool's input string. The three
/// tiers: exact, prefix, and glob. Prefix is the form behind the colon-star
/// syntax (npm:* matches npm and the rest after the space); glob covers
/// free-form patterns (git *).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RuleContent {
    /// Literal full-string match: the input must equal this string exactly.
    Exact(String),
    /// Prefix match: the input must start with this string. Models the
    /// Tool(prefix:*) form, where the prefix is everything before the star.
    Prefix(String),
    /// Glob match: a glob pattern matched case-insensitively against the
    /// input. Stored as the source string and compiled on demand; an invalid
    /// pattern never matches (fail-closed).
    Glob(String),
}

impl RuleContent {
    /// Parse a content spec into a tier. A trailing colon-star (foo:*) is a
    /// prefix rule; a spec containing glob metacharacters is a glob rule;
    /// otherwise it is an exact match. This is the inverse of the
    /// Tool(content) shorthand read from settings.
    pub fn parse(spec: &str) -> Self {
        if let Some(prefix) = spec.strip_suffix(":*") {
            return Self::Prefix(prefix.to_string());
        }
        if spec.contains('*') || spec.contains('?') || spec.contains('[') {
            return Self::Glob(spec.to_string());
        }
        Self::Exact(spec.to_string())
    }

    /// Whether a stored prefix is a bare interpreter name written by an
    /// older build and would therefore allow any script it runs.
    pub(crate) fn is_legacy_interpreter_prefix(&self) -> bool {
        matches!(self, Self::Prefix(prefix) if legacy_interpreter_prefix(prefix))
    }

    /// Whether an input string satisfies this content pattern.
    pub fn matches(&self, input: &str) -> bool {
        match self {
            Self::Exact(s) => input == s,
            Self::Prefix(s) => input.starts_with(s),
            Self::Glob(s) => GlobPattern::new(s)
                .map(|g| g.matches(input))
                .unwrap_or(false),
        }
    }

    /// Whether the content pattern matches the request for a named tool and
    /// rule effect. A shell command prefix on an allow rule must end at a word
    /// boundary so one script path does not cover a sibling with the same
    /// start; deny and ask rules keep plain starts-with matching, and every
    /// other tool keeps it for paths and urls.
    pub(crate) fn matches_rule(&self, tool_name: &str, input: &str, effect: Effect) -> bool {
        match self {
            Self::Prefix(s) if effect == Effect::Allow && is_shell_tool(tool_name) => {
                prefix_matches(input, s)
            }
            other => other.matches(input),
        }
    }
}

/// A durable permission rule: a tool name (action) plus an optional content
/// pattern, an effect, and the persistence scope (destination) the rule lands
/// in. Last-match-wins; deny wins across the set. A rule with no content
/// matches the tool regardless of input; a rule with content matches only when
/// the input string satisfies the pattern. The scope is a persistence concern
/// only — the evaluator reads the union across scopes; it never inspects
/// scope at decision time.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Rule {
    pub action: String,
    pub content: Option<RuleContent>,
    pub effect: Effect,
    /// The prompt level an Ask rule requests. None means Confirm (the safe
    /// default), so a rule written before tiers existed keeps a hard ask.
    /// Only the two prompt levels are selectable here; a rule that wants
    /// silence sets Effect::Allow instead.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tier: Option<AskTier>,
    /// Where the rule persists. Defaults to project (repo-shared) so a rule
    /// constructed by name-only callers lands in the default write scope.
    #[serde(default)]
    pub scope: Scope,
    /// Members of a stored rule this build does not model. They ride along
    /// and are written back unchanged, so a file produced by another build
    /// keeps the data its writer put there.
    #[serde(flatten)]
    pub unknown_members: Map<String, Value>,
}

impl Rule {
    /// A tool-level rule (no content): matches the tool regardless of input.
    /// This is the backward-compatible constructor for callers that add rules
    /// by tool name only. Scope defaults to project.
    pub fn new(action: &str, effect: Effect) -> Result<Self, ModeError> {
        if action.trim().is_empty() {
            return Err(ModeError("empty tool name".into()));
        }
        Ok(Self {
            action: action.to_string(),
            content: None,
            effect,
            tier: None,
            scope: Scope::default(),
            unknown_members: Map::new(),
        })
    }

    /// A content-scoped rule: matches the tool only when the input string
    /// satisfies the content pattern. Scope defaults to project.
    pub fn with_content(
        action: &str,
        content: RuleContent,
        effect: Effect,
    ) -> Result<Self, ModeError> {
        if action.trim().is_empty() {
            return Err(ModeError("empty tool name".into()));
        }
        Ok(Self {
            action: action.to_string(),
            content: Some(content),
            effect,
            tier: None,
            scope: Scope::default(),
            unknown_members: Map::new(),
        })
    }

    /// Set the prompt level an Ask rule requests. Builder; returns the rule
    /// for chaining.
    pub fn with_tier(mut self, tier: AskTier) -> Self {
        self.tier = Some(tier);
        self
    }

    /// Set the persistence scope (destination) the rule lands in. Builder;
    /// returns the rule for chaining.
    pub fn with_scope(mut self, scope: Scope) -> Self {
        self.scope = scope;
        self
    }
}

/// Whether two rules are the same durable directive (dedup judgment
/// point). Action is compared case-insensitively (matching evaluate's
/// action comparison); content + effect + scope are compared
/// structurally. Centralizing the judgment on Rule means the store
/// (add/remove) and the gate's in-memory dedup all share one identity
/// point, and a future canonical normalization (e.g. Glob star to None
/// for tool-wide) changes one method, not scattered inline comparisons.
impl Rule {
    pub fn same_as(&self, other: &Rule) -> bool {
        self.action.eq_ignore_ascii_case(&other.action)
            && self.content == other.content
            && self.effect == other.effect
            && self.tier == other.tier
            && self.scope == other.scope
    }

    /// Whether this is an Allow rule whose stored prefix names only an
    /// interpreter. Such a rule was written by an older build and would allow
    /// every script the interpreter runs, so evaluation ignores it; a Deny or
    /// Ask rule keeps its full scope.
    pub(crate) fn is_legacy_allow_prefix(&self) -> bool {
        is_shell_tool(&self.action)
            && self.effect == Effect::Allow
            && self
                .content
                .as_ref()
                .is_some_and(RuleContent::is_legacy_interpreter_prefix)
    }
}

/// Derive the prefix to scope a bash always-allow rule to. A content-less
/// allow rule would match every future bash call, so the rule names the
/// program and, for a script interpreter or runner, the script or subcommand
/// it runs.
///
/// Returns None when a prefix cannot be derived:
/// - a compound command, where one prefix cannot scope every segment;
/// - a non-attestable segment (pipes, redirects) the gate cannot reason about;
/// - interpreter code that is opaque or inline, an inline or stdin form, an
///   option such as a module flag without a literal name, or a script operand
///   that is not a literal word.
///
/// Destructive first tokens (rm/sudo/...) ARE allowed to persist a prefix
/// rule — a user may always-allow rm in default mode (the rule writes
/// rm:*); the dangerous-rule stripper removes it in classifier mode.
/// Protected paths (.git, .claude) are still denied regardless of any rule
/// by the bypass-immune safety layer. The earlier "not eligible" refusal
/// refused to persist and confused users.
///
/// Returns Some("npm run") for "npm run build", Some("ls") for "ls -la",
/// Some("rm") for "rm -rf /tmp/build".
pub fn bash_always_allow_prefix(command: &str) -> Option<String> {
    // The prefix is matched against the same text the ladder sees, so the
    // environment prefix a call carries is dropped here too. Without this the
    // rule would name the assignment, which no other call shares.
    let normalized = normalize_shell_command(command);
    let segs = split_compound(&normalized);
    if segs.len() != 1 {
        return None;
    }
    let cmd = segs[0].trim();
    if !is_attestable(cmd) {
        return None;
    }
    // Code handed to an interpreter is not read by the prefix rule, so a
    // persisted prefix cannot later stand in for checking that code.
    if canonical_scan(&normalized).opaque_code() || stage_runs_interpreter_code(cmd) {
        return None;
    }
    let tokens: Vec<&str> = cmd.split_whitespace().collect();
    let first_token = tokens.first().copied()?;
    let first = program_name(first_token).to_ascii_lowercase();
    if is_script_interpreter(&first) {
        return interpreter_scope(first_token, &first, tokens.get(1..).unwrap_or_default());
    }
    if RUNNERS.contains(&first.as_str()) && tokens.len() >= 2 {
        // Scope to runner+subcommand (e.g. "npm run") — tighter than the
        // runner name alone.
        return Some(format!("{first_token} {}", tokens[1]));
    }
    Some(first_token.to_string())
}

/// The git history-checkpoint subcommands that ship as builtin ask rules:
/// each is recoverable via reflog (not destructive) and local (not egress),
/// so they would silently Allow in Auto without a rule. A human checkpoint
/// before commit / rebase / tag is the intent — the user sees the subcommand
/// history moves. These are seeded as glance asks, not hard confirms, so the
/// countdown resolves them: a reflog-recoverable history edit is a look, not
/// a block. git reset is NOT here: the path-unstage form deletes nothing and
/// a pointer-moving reset is already held by the detection checkpoint, so a
/// seeded rule would only turn a L0 unstage into a hard ask. git push is NOT
/// here either: a plain push is not a checkpoint (the force-push discard form
/// stays a detection validator, not a rule, because it needs argument
/// semantics a glob cannot express).
pub(crate) const BUILTIN_GIT_CHECKPOINTS: &[&str] = &["commit", "rebase", "tag"];

/// The builtin seed rules: one glance ask rule per git history-checkpoint
/// subcommand, scoped so the prefix matches that subcommand only. Seeded
/// into the rule set at construction and never written to disk; the user
/// shadows one by adding a rule of their own in any writable scope. The
/// ids are stable so a disabled-builtin config list can target them by id
/// across releases even when the rule wording evolves.
pub fn builtin_rules() -> Vec<Rule> {
    BUILTIN_GIT_CHECKPOINTS
        .iter()
        .map(|sub| {
            // The content is the "git <sub>" prefix: matches any bash call
            // whose command starts with "git <sub>".
            let content = RuleContent::Prefix(format!("git {sub}"));
            Rule {
                action: "bash".to_string(),
                content: Some(content),
                effect: Effect::Ask,
                // A reflog-recoverable history edit is a glance: a countdown
                // that lands on yes-once costs the user nothing they cannot
                // undo, and a hard confirm on every commit is the regression
                // this avoids.
                tier: Some(AskTier::Countdown),
                scope: Scope::Builtin,
                unknown_members: Map::new(),
            }
        })
        .collect()
}

/// The stable id of a builtin rule, for the disabled-builtin config list.
/// Tracks the rule's content prefix so the id is human-readable in the
/// config file (bash(git commit:*) etc.). A builtin rule whose id is in the
/// disabled list is not seeded.
pub fn builtin_rule_id(rule: &Rule) -> Option<String> {
    if rule.scope != Scope::Builtin {
        return None;
    }
    let content = rule.content.as_ref()?;
    Some(format!("{}({})", rule.action, content_id(content)))
}

fn content_id(content: &RuleContent) -> String {
    match content {
        RuleContent::Exact(s) => s.clone(),
        RuleContent::Prefix(s) => format!("{s}:*"),
        RuleContent::Glob(s) => s.clone(),
    }
}

/// Runners whose first subcommand is the meaningful scope unit (npm run,
/// cargo build) — a compound prefix is tighter than just the runner name.
const RUNNERS: &[&str] = &[
    "npm", "pnpm", "yarn", "npx", "cargo", "go", "pip", "pip3", "make", "docker", "kubectl", "gh",
    "brew", "git", "rustup", "uv", "poetry",
];

/// Interpreters whose first operand is a script file. A persisted prefix
/// names the script as well as the interpreter, because the interpreter alone
/// would allow every script in the workspace.
fn is_script_interpreter(program: &str) -> bool {
    let name = program.to_ascii_lowercase();
    matches!(
        name.as_str(),
        "node"
            | "deno"
            | "bun"
            | "ruby"
            | "perl"
            | "php"
            | "bash"
            | "sh"
            | "zsh"
            | "dash"
            | "ash"
            | "ksh"
            | "mksh"
            | "fish"
            | "csh"
            | "tcsh"
            | "pwsh"
            | "powershell"
            | "lua"
            | "luajit"
            | "rscript"
            | "ts-node"
            | "tsx"
    ) || name.starts_with("python")
}

/// Whether a stored prefix is a bare interpreter name written by an older
/// build. Such a rule would allow every script in the workspace, so it is
/// ignored instead of matching.
fn legacy_interpreter_prefix(prefix: &str) -> bool {
    let mut words = prefix.split_whitespace();
    let Some(first) = words.next() else {
        return false;
    };
    let bare = program_name(first);
    let program = bare
        .strip_suffix(".exe")
        .unwrap_or(bare)
        .to_ascii_lowercase();
    let rest: Vec<&str> = words.collect();
    if rest.is_empty() {
        return is_script_interpreter(&program);
    }
    // An older build saved a runner subcommand for these interpreters, which
    // covers any script the subcommand runs. Only the three-word run form
    // with a literal script is a scope this build writes.
    if matches!(program.as_str(), "deno" | "bun") {
        return match rest.as_slice() {
            [subcommand, script, ..] => {
                *subcommand != "run" || !is_literal_operand(script) || script.starts_with('-')
            }
            _ => true,
        };
    }
    false
}

/// A stored prefix covers the same command with more arguments, requiring a
/// word boundary after the prefix so a sibling script name does not match.
fn prefix_matches(input: &str, prefix: &str) -> bool {
    match input.strip_prefix(prefix) {
        Some(rest) => {
            rest.is_empty()
                || prefix.ends_with(char::is_whitespace)
                || rest.starts_with(char::is_whitespace)
        }
        None => false,
    }
}

/// Whether an interpreter operand is a literal path or module name. A
/// variable, substitution, or glob can name a different script on the next
/// call, so it cannot be bound into a remembered prefix.
fn is_literal_operand(arg: &str) -> bool {
    !arg.is_empty()
        && !arg
            .chars()
            .any(|c| matches!(c, '$' | '`' | '*' | '?' | '[' | ']' | '"' | '\''))
}

/// The script scope a command names, or None when the interpreter's code or
/// input cannot be bound to one script. Python's module flag scopes to the
/// module; any other inline code, stdin marker, or option keeps the grant
/// single-use.
fn interpreter_scope(raw_program: &str, program: &str, args: &[&str]) -> Option<String> {
    if matches!(program, "deno" | "bun") {
        // Both take a subcommand before a script path; eval forms and other
        // subcommands carry code or inputs a script scope cannot bind.
        let subcommand = *args.first()?;
        if subcommand != "run" {
            return None;
        }
        let script = *args.get(1)?;
        if script.starts_with('-') || !is_literal_operand(script) {
            return None;
        }
        return Some(format!("{raw_program} run {script}"));
    }
    let arg = *args.first()?;
    if program.starts_with("python") && arg == "-m" {
        let module = args.get(1)?;
        return is_literal_operand(module).then(|| format!("{raw_program} -m {module}"));
    }
    if program.starts_with("python")
        && let Some(module) = arg.strip_prefix("-m")
    {
        return (is_literal_operand(module) && !module.is_empty())
            .then(|| format!("{raw_program} -m{module}"));
    }
    if arg == "-" || arg.starts_with('-') || !is_literal_operand(arg) {
        return None;
    }
    Some(format!("{raw_program} {arg}"))
}

/// Extract the primary content string from a tool call's JSON input. For shell
/// tools this is the command; for file tools the path; for fetch tools the
/// url. Unknown tools fall back to the serialized JSON. None input yields the
/// empty string, so a content-scoped rule never matches a call with no input
/// (tool-name-only rules still apply).
pub fn input_content(tool_name: &str, input: Option<&serde_json::Value>) -> String {
    let Some(v) = input else {
        return String::new();
    };
    let key = if is_shell_tool(tool_name) {
        "command"
    } else if writes_files(tool_name) {
        "path"
    } else {
        match tool_name.to_ascii_lowercase().as_str() {
            "webfetch" | "netfetch" | "fetch" | "curl" | "wget" => "url",
            // The skill tool's identity is the skill name; rules + consent
            // match per-skill, so the content string is the name, not the
            // full input.
            "skill" => "skill",
            _ => return v.to_string(),
        }
    };
    v.get(key)
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string()
}

/// The stricter of two verdicts for one action. A shell command is matched
/// once as typed and once as its root-relative spelling; a rule that matches
/// either spelling keeps its effect, so deny outranks ask and ask outranks
/// allow.
pub(crate) fn strictest(a: Option<Effect>, b: Option<Effect>) -> Option<Effect> {
    match (a, b) {
        (Some(Effect::Deny), _) | (_, Some(Effect::Deny)) => Some(Effect::Deny),
        (Some(Effect::Ask), _) | (_, Some(Effect::Ask)) => Some(Effect::Ask),
        (Some(Effect::Allow), _) | (_, Some(Effect::Allow)) => Some(Effect::Allow),
        _ => None,
    }
}

/// The prompt level of the ask rule that decided the request, for the ask
/// validator to carry. Mirrors evaluate's last-match-wins over Ask rules: a
/// later Ask rule shadows an earlier one, and a matching rule with no tier
/// means Confirm (the safe default). Returns None when no Ask rule matched.
pub fn evaluate_ask_tier(rules: &[Rule], tool_name: &str, input: &str) -> Option<AskTier> {
    let mut last: Option<Option<AskTier>> = None;
    for r in rules {
        if r.action.eq_ignore_ascii_case(tool_name) && r.effect == Effect::Ask {
            let matched = r
                .content
                .as_ref()
                .is_none_or(|c| c.matches_rule(tool_name, input, Effect::Ask));
            if matched {
                last = Some(r.tier);
            }
        }
    }
    last.map(|tier| tier.unwrap_or(AskTier::Confirm))
}

/// Evaluate the rule set against a tool name and its input string. Returns the
/// effect of the last matching rule, unless any matching rule denies (deny
/// wins). A rule matches when its action equals the request tool
/// (case-insensitive) and, if it has content, the content pattern matches the
/// input string. None when no rule matches (the caller falls back to the mode
/// default policy).
pub fn evaluate(rules: &[Rule], tool_name: &str, input: &str) -> Option<Effect> {
    let mut last: Option<Effect> = None;
    let mut any_deny = false;
    for r in rules {
        if r.action.eq_ignore_ascii_case(tool_name) && !r.is_legacy_allow_prefix() {
            let matched = r
                .content
                .as_ref()
                .is_none_or(|c| c.matches_rule(tool_name, input, r.effect));
            if matched {
                if r.effect == Effect::Deny {
                    any_deny = true;
                }
                last = Some(r.effect);
            }
        }
    }
    if any_deny {
        return Some(Effect::Deny);
    }
    last
}

/// Denied agent type names from Agent(Type) deny rules, so the agent tool
/// can tell a denial from an unknown type. Only exact type names; prefix
/// and glob agent denies are not type-specific.
pub fn denied_agent_types(rules: &[Rule]) -> HashSet<String> {
    rules
        .iter()
        .filter(|r| r.action.eq_ignore_ascii_case("agent") && r.effect == Effect::Deny)
        .filter_map(|r| match r.content.as_ref()? {
            RuleContent::Exact(t) => Some(t.clone()),
            _ => None,
        })
        .collect()
}

#[cfg(test)]
mod tests;
