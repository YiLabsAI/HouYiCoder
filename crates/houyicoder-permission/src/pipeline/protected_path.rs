//! The system-safety stage: protected paths the agent must never write to
//! silently. The verdict is bypass-immune and survives every mode.
//!
//! The stage judges twice: once on the path the caller supplied, and once on
//! the path that spelling resolves to, following every link to its final
//! target. A symlink reaches a protected directory without naming its marker,
//! so the resolved pass catches it. The host-process file tools are not fenced
//! by the kernel, so this stage is their backstop.

use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::sync::OnceLock;

use houyicoder_api::path::home_directory;
use houyicoder_api::path::join_host_path;
use houyicoder_api::sandbox::{
    AuthorityRoots, Containment, Coverage, FenceAxis, config_home_from_env,
};
use houyicoder_api::tool::{is_shell_tool, writes_files};
use houyicoder_protocol::config_dir::{DEFAULT_CONFIG_DIR_NAME, config_dir_name};

use crate::compound::{
    protected_segments_waived, reads_credential_content, writes_fence_denied_path_in,
};
use crate::decision::{AskReason, AskSource, Decision, RiskTier};
use crate::mode::ToolRequest;
#[cfg(test)]
use crate::pipeline::Immunity;
use crate::pipeline::{GateCtx, Stage, Validator};
use crate::rule::input_content;
use crate::safety::{marker_hit, marker_hit_in, safety_check_in, writes_git_config};
use houyicoder_api::sandbox::{
    ProtectedPathHits, names_credential_path, normalize_tool_path, protected_path_hits,
    protected_path_hits_in,
};

/// The destination of a host-process write, as far as this stage can tell. A path
/// that cannot be resolved is not safe to wave through: it is either a loop or
/// a step through a directory that does not exist, and the spelling no longer
/// describes where the bytes go.
enum ResolvedTarget {
    /// The call names no single path, or no fence supplies a root to resolve
    /// it against, so only the supplied-string verdict applies.
    NotApplicable,
    /// The final path a write would write to, as text to judge.
    Path(String),
    /// The path could not be resolved, so it fails closed.
    Unresolvable,
}

/// Protected paths: the version-control directory, the agent's own config
/// directory, and shell rc files. Always asks; never silently allowed; never
/// waived by a prior consent.
///
/// Holds the fence handle directly rather than reading it from the shared
/// context, matching the path-bounds stage. The handle supplies the workspace
/// root a relative path resolves against; without it the stage falls back to
/// judging the supplied string alone.
pub struct ProtectedPathValidator {
    containment: Option<Arc<dyn Containment>>,
    roots: OnceLock<Option<AuthorityRoots>>,
}

impl ProtectedPathValidator {
    pub fn new(containment: Option<Arc<dyn Containment>>) -> Self {
        Self {
            containment,
            roots: OnceLock::new(),
        }
    }

    /// Whether a kernel fence refuses writes to the control files this stage
    /// protects. Only then is a fence-denied path certain to fail, so both
    /// answers that rest on the kernel -- the outright refusal and the
    /// exemption for a command that only names such a path -- are taken here.
    ///
    /// A fence that confines writes is necessary but not sufficient: a backend
    /// that grants writable roots without nested denies leaves a control file
    /// inside a granted root writable, and a verdict built on a refusal that
    /// never comes would wave through a write that does reach.
    fn fence_denies_control_writes(&self) -> bool {
        self.containment.as_ref().is_some_and(|containment| {
            containment.capability().confines(FenceAxis::Writes)
                && containment.denies_control_writes()
        })
    }

    /// The authority roots the supplied and resolved paths are judged against:
    /// the fence's workspace and additional dirs, the user configuration root,
    /// and the user home's tool directories. None when no fence supplies a
    /// workspace root, in which case a mention keeps the legacy any-path
    /// verdict rather than being guessed at.
    ///
    /// Composed once per validator: the fence root, the home, and the
    /// environment do not change while one gate is deciding, and resolving
    /// every root costs filesystem calls that a decision cannot afford to
    /// repeat.
    fn authority_roots(&self) -> Option<&AuthorityRoots> {
        self.roots.get_or_init(|| self.compose_roots()).as_ref()
    }

    fn compose_roots(&self) -> Option<AuthorityRoots> {
        let containment = self.containment.as_ref()?;
        let workspace = containment.boundary_root()?;
        let additional = containment.boundary_dirs();
        let extra: Vec<&Path> = additional.iter().map(PathBuf::as_path).collect();
        let home = home_directory();
        let config_home = config_home_from_env();
        Some(AuthorityRoots::for_session(
            &workspace,
            &extra,
            home.as_deref(),
            config_home.as_deref(),
        ))
    }

    /// The file a host-process write would write to, as text to judge. The
    /// whole path is resolved, so a link in a parent or the final component is
    /// followed to its target; a dangling link resolves to where it points,
    /// which is the file the write would create.
    ///
    /// NotApplicable when the tool names no single path or no fence supplies a
    /// root; Unresolvable when the path is a loop or steps through a directory
    /// that does not exist. The string is lossy, which costs nothing here -- a
    /// byte sequence that is not valid text cannot spell a marker either.
    fn resolved_target(&self, req: &ToolRequest<'_>) -> ResolvedTarget {
        // A shell command names a command line, not one path, so it is not a
        // host write here; the fence judges what it touches.
        if !writes_files(req.tool_name) {
            return ResolvedTarget::NotApplicable;
        }
        let supplied = input_content(req.tool_name, req.input);
        if supplied.is_empty() {
            return ResolvedTarget::NotApplicable;
        }
        let Some(root) = self.containment.as_ref().and_then(|c| c.boundary_root()) else {
            return ResolvedTarget::NotApplicable;
        };
        let candidate = join_host_path(&root, &supplied);
        match normalize_tool_path(&candidate) {
            Some(path) => ResolvedTarget::Path(path.to_string_lossy().into_owned()),
            None => ResolvedTarget::Unresolvable,
        }
    }
}

impl Validator for ProtectedPathValidator {
    fn name(&self) -> &'static str {
        "protected_path"
    }
    fn stage(&self) -> Stage {
        Stage::SystemSafety
    }
    #[cfg(test)]
    fn immunity(&self) -> Immunity {
        Immunity::ModeImmune
    }
    #[cfg(test)]
    fn consent_overridable(&self) -> bool {
        false
    }
    fn check(&self, req: &ToolRequest<'_>, ctx: &GateCtx<'_>) -> Option<Decision> {
        // The stage guards writes: a read-only call on a protected path
        // cannot damage the files the markers protect. A tool that does not
        // declare itself read-only stays guarded (an unknown read claim is
        // treated as a write, fail-closed).
        if req.is_read_only {
            return None;
        }
        let resolved = self.resolved_target(req);
        let shell = is_shell_tool(req.tool_name);
        let credential_read = shell && reads_credential_content(ctx.content);
        let fence_denies_control = self.fence_denies_control_writes();
        let authority = self.authority_roots();
        let fence_write =
            shell && fence_denies_control && writes_fence_denied_path_in(ctx.content, authority);
        let supplied_hit = safety_check_in(req.tool_name, req.input, authority).is_some();
        let resolved_hit = match (&resolved, authority) {
            (ResolvedTarget::Path(p), Some(roots)) => marker_hit_in(p, roots),
            (ResolvedTarget::Path(p), None) => marker_hit(p),
            (ResolvedTarget::Unresolvable, _) => true,
            (ResolvedTarget::NotApplicable, _) => false,
        };
        let hit = supplied_hit || resolved_hit || fence_write || credential_read;
        if !hit {
            return None;
        }
        // Each segment that names a protected path is evaluated on its own:
        // static read-only probes, literal stdout output, and kernel-fenced
        // non-write segments compose cleanly across a compound command as long
        // as no segment reads credential bytes, writes a fenced control path,
        // or writes git config.
        if shell
            && !credential_read
            && !fence_write
            && !writes_git_config(ctx.content)
            && protected_segments_waived(ctx.content, fence_denies_control)
        {
            return None;
        }
        let (tier, detail) = self.classify_ask(req, &resolved, authority);
        Some(Decision::Ask(AskReason {
            source: AskSource::SystemSafety,
            validator: self.name(),
            detail: detail.into(),
            tier: Some(tier),
            containment_note: fence_write.then(|| {
                "the execution fence blocks the kernel from writing this protected \
                 control file, so an approval here cannot take effect"
                    .to_string()
            }),
        }))
    }
}

impl ProtectedPathValidator {
    /// The autonomy level for this ask and the reason shown on the approval
    /// card. A direct write or edit that updates a markdown note inside the
    /// agent memory directory, touching no control, startup, instruction, or
    /// credential path, is the agent keeping a note and counts down. A
    /// structured edit of a workspace AGENTS.md or CLAUDE.md whose resolved
    /// target sits inside the session's workspace root and writable roots
    /// also counts down: version-controlled workspace text that cannot
    /// execute or change a control file. Every other protected write is a
    /// hard confirm.
    ///
    /// The resolved target decides, not the supplied spelling: a memory note
    /// that links to a hook or control file writes to that file, so it is a
    /// confirm even though its name reads as a note. An unresolvable path is
    /// also a confirm, because there is no safe target to vouch for.
    ///
    /// The card reason is produced by the same classification as the tier so
    /// the two cannot drift apart.
    fn classify_ask(
        &self,
        req: &ToolRequest<'_>,
        resolved: &ResolvedTarget,
        roots: Option<&AuthorityRoots>,
    ) -> (RiskTier, &'static str) {
        const CONFIRM_DETAIL: &str = "accessing a protected path needs confirmation";
        const INSTRUCTION_DETAIL: &str = "updating workspace instructions";
        const MEMORY_DETAIL: &str = "updating agent memory note";
        match resolved {
            ResolvedTarget::Unresolvable => (RiskTier::Confirm, CONFIRM_DETAIL),
            ResolvedTarget::Path(p) => {
                if names_credential_path(p) {
                    (RiskTier::Confirm, CONFIRM_DETAIL)
                } else if self.workspace_instruction_edit(req, p, roots) {
                    (RiskTier::Countdown, INSTRUCTION_DETAIL)
                } else if requires_confirm_path(p, roots) {
                    (RiskTier::Confirm, CONFIRM_DETAIL)
                } else if memory_note_write(req) {
                    (RiskTier::Countdown, MEMORY_DETAIL)
                } else {
                    (RiskTier::Confirm, CONFIRM_DETAIL)
                }
            }
            _ => {
                if memory_note_write(req) {
                    (RiskTier::Countdown, MEMORY_DETAIL)
                } else {
                    (RiskTier::Confirm, CONFIRM_DETAIL)
                }
            }
        }
    }

    /// Whether a structured file tool directly edits a workspace agent
    /// instruction file (AGENTS.md or CLAUDE.md), with the resolved target
    /// inside the session's workspace root and writable roots. Control files,
    /// startup files, agent configuration directories such as a user-level
    /// tool directory, and shell writes never take this path and keep the
    /// confirm tier.
    fn workspace_instruction_edit(
        &self,
        req: &ToolRequest<'_>,
        resolved: &str,
        roots: Option<&AuthorityRoots>,
    ) -> bool {
        if !matches!(
            req.tool_name.to_ascii_lowercase().as_str(),
            "write" | "edit" | "multiedit"
        ) {
            return false;
        }
        let Some(name) = Path::new(resolved).file_name().and_then(|n| n.to_str()) else {
            return false;
        };
        if !matches!(
            name.to_ascii_lowercase().as_str(),
            "agents.md" | "claude.md"
        ) {
            return false;
        }
        let hits = protected_path_hits_in(resolved, roots);
        if hits.control || hits.startup || under_agent_config_dir(resolved) {
            return false;
        }
        self.inside_writable_roots(resolved)
    }

    /// Whether a resolved path sits inside the workspace root and the roots
    /// the session's fence allows host file tools to write: the fenced
    /// writable roots when the fence reports them, else the workspace root
    /// alone. A fenced report with no writable root allows nothing.
    fn inside_writable_roots(&self, resolved: &str) -> bool {
        let Some(containment) = self.containment.as_deref() else {
            return false;
        };
        let Some(root) = containment.boundary_root() else {
            return false;
        };
        let path = Path::new(resolved);
        if !path.starts_with(root.as_ref()) {
            return false;
        }
        match containment.coverage() {
            Coverage::Fenced { writable_roots } => writable_roots
                .iter()
                .any(|writable| path.starts_with(writable)),
            Coverage::Unfenced => true,
            _ => false,
        }
    }
}

/// Whether a resolved path sits under a directory holding agent configuration
/// for the user or the product, where an instruction file steers every
/// workspace rather than the one it sits in. A linked worktree is hosted
/// under a configuration directory's worktrees/<slug> path, so that hosting
/// prefix is skipped and any configuration component after the worktree root
/// still counts.
fn under_agent_config_dir(resolved: &str) -> bool {
    let product_name = config_dir_name().to_ascii_lowercase();
    let components: Vec<String> = Path::new(resolved)
        .components()
        .filter_map(|component| match component {
            Component::Normal(name) => name.to_str().map(str::to_ascii_lowercase),
            _ => None,
        })
        .collect();
    let names_config = |name: &str| {
        matches!(name, ".claude" | ".agents" | DEFAULT_CONFIG_DIR_NAME) || name == product_name
    };
    let mut index = 0;
    while index < components.len() {
        if !names_config(&components[index]) {
            index += 1;
            continue;
        }
        let hosts_worktree = components.get(index + 1).map(String::as_str) == Some("worktrees")
            && components.get(index + 2).is_some()
            && components.get(index + 3).is_some();
        if hosts_worktree {
            index += 3;
            continue;
        }
        return true;
    }
    false
}

/// Whether a resolved path touches a control, startup, or instruction file,
/// any of which must hold at the confirm tier regardless of how the write was
/// spelled. A configuration-directory control file counts only under an
/// authority root, so a scratch fixture stays at the countdown tier.
fn requires_confirm_path(path: &str, roots: Option<&AuthorityRoots>) -> bool {
    let hits = protected_path_hits_in(path, roots);
    hits.control || hits.startup || hits.instruction
}

/// Whether the request is a direct write or edit that updates a markdown note
/// inside the agent memory directory only. Mirrors the approval card's
/// judgement so the card and the tier agree: a path with traversal or an
/// expansion is not a plain note, and a name that also reaches a control,
/// startup, instruction, or credential path is not one.
fn memory_note_write(req: &ToolRequest<'_>) -> bool {
    if !matches!(
        req.tool_name.to_ascii_lowercase().as_str(),
        "write" | "edit" | "multiedit"
    ) {
        return false;
    }
    let supplied = input_content(req.tool_name, req.input);
    if supplied.contains("..") || supplied.contains(['$', '`', '\0']) {
        return false;
    }
    if !supplied.to_ascii_lowercase().ends_with(".md") {
        return false;
    }
    !names_credential_path(&supplied)
        && protected_path_hits(&supplied)
            == ProtectedPathHits {
                control: false,
                startup: false,
                instruction: false,
                memory: true,
            }
}

#[cfg(test)]
mod tests;
