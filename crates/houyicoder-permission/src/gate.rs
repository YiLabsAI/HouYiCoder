//! The mode gate: the single entry point for mode state and the permission
//! decision. The gate holds the current mode, the rule set, the switch
//! history, the consent store, and the validator registry. It snapshots that
//! state into a shared context once per decision and runs the registry
//! lock-free against the snapshot, then applies the post-ladder transform so
//! no early return inside the ladder can skip the headless fallback.
//!
//! The per-mode policies (Manual / Auto) live in mode_policy: they are the
//! mode-default verdict the registry's final validator delegates to when
//! nothing else decided. They are pure functions of the request and its
//! side-effect level, so the autonomous loop's relaxation of Exec and
//! Filesystem is isolated and testable apart from the gate's state.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use crate::compound::{normalize_shell_command, split_compound};
use crate::consent::ConsentStore;
use crate::decision::AskTier;
use crate::decision::Decision;
use crate::egress::trusted_egress_scopes;
use crate::git_safety::collect_git_ask_subcommands;
use crate::metrics::DecisionBucket;
use crate::metrics::DecisionCounter;
use crate::metrics::decision_labels;
use crate::metrics::outcome_label;
use crate::mode::{ModeChange, ModeError, PermissionMode, ToolRequest};
use crate::pipeline::post_transform::post_transform;
use crate::pipeline::{GateCtx, Pipeline};
use crate::rule::builtin_rule_id;
use crate::rule::builtin_rules;
use crate::rule::{
    Effect, Rule, evaluate, evaluate_ask_tier, input_content, root_relative_content, strictest,
};
use crate::store::RuleStore;
use crate::store::Scope;
use crate::store::StoreError;
use houyicoder_api::sandbox::SideEffect;
use houyicoder_api::sandbox::{Containment, FenceCapability};
use houyicoder_api::shell::Shell;
use houyicoder_api::tool::is_shell_tool;
use std::collections::HashSet;
use std::path::Path;
use tracing::field::Empty;

pub(crate) mod mode_policy;
mod store_failure;

pub use mode_policy::{AutoPolicy, DefaultPolicy, ModePolicy, mode_default};
use store_failure::StoreFailure;

/// The single entry point for mode state. Implementors hold the current mode,
/// the rule set, and the switch history. GuardedTool holds an Arc<dyn ModeGate>
/// and consults decide; the TUI holds the concrete gate to manage rules and
/// read history.
pub trait ModeGate: Send + Sync {
    fn decide(&self, req: &ToolRequest) -> Decision;
    fn current(&self) -> PermissionMode;
    fn set_mode(&self, new: PermissionMode, reason: &str);
    fn tab_cycle(&self) -> Result<PermissionMode, ModeError>;
    /// The durable rule set. Used by the wire server to project /rules.
    fn rules(&self) -> Vec<Rule>;
    /// Add a durable rule. A rule whose scope is writable is saved before it
    /// enters the live rule set, so a failed save leaves neither: reporting a
    /// rule the next start would not have is worse than reporting the failure.
    fn add_rule(&self, rule: Rule) -> Result<(), StoreError>;
    /// Remember one network destination for this session, as the scope string
    /// the egress derivation produces. A destination is not a command rule:
    /// the network check recognizes programs, not destinations, so it reads
    /// this list instead of the rule set. Default no-op for gates that do not
    /// keep one.
    fn add_egress_allow(&self, _destination: &str) {}
    /// Persist a directory authorization (a path-bounds approval the user
    /// remembered) to the durable store at the given scope, so the fence
    /// rehydrates it on restart. A gate that keeps no store answers Ok. The
    /// fence's additional_dirs is updated separately by the caller.
    fn add_directory(&self, dir: &Path, scope: Scope) -> Result<(), StoreError>;
    /// Persist a read-only directory authorization.
    fn add_read_directory(&self, dir: &Path, scope: Scope) -> Result<(), StoreError>;
    /// Drop a directory authorization from every writable scope, so a
    /// directory the user removed is not granted again on the next start.
    fn remove_directory(&self, dir: &Path) -> Result<(), StoreError>;
    /// Remove a rule by index. Returns true if the index was in range.
    fn remove_rule(&self, index: usize) -> bool;
    /// Enable or disable the git-checkpoint builtin rules (git commit / rebase
    /// / reset / tag ask). When disabled, the four builtin rules are dropped
    /// from the rule set so those subcommands fall through to the rest of the ladder
    /// (a plain git commit in Auto then Allows). The wire toggle maps here.
    fn set_git_checkpoint_enabled(&self, enabled: bool);
    /// Whether the git-checkpoint builtin rules are currently enabled.
    fn git_checkpoint_enabled(&self) -> bool;
    /// What the session's fence contains, axis by axis. A caller that is about
    /// to promise a reusable authorization reads this first: a grant the fence
    /// cannot honour would be a promise the gate breaks on the next call.
    /// Default contains nothing, for gates built without a fence.
    fn fence_capability(&self) -> FenceCapability {
        FenceCapability::NONE
    }
    /// Why the fence will refuse this side effect, when it will. The approval
    /// card uses it to withhold a remember option for a call the kernel is
    /// about to refuse anyway. Default none: no fence, nothing to refuse.
    fn fence_would_block(&self, _effect: SideEffect) -> Option<String> {
        None
    }
    /// A snapshot of the in-process decision counter, bucketed by (outcome,
    /// source, validator), for the inspect / status surface and the harvest
    /// sprint's prompt-rate baseline. The default returns empty for gates
    /// that do not count.
    fn decision_metrics(&self) -> Vec<DecisionBucket> {
        Vec::new()
    }
}

/// The default gate: a mode, a rule set, a switch history, and an optional
/// consent store. All mutable state behind a Mutex so Arc<dyn ModeGate> is Sync
/// and safe to share across the runner task and the TUI thread.
pub struct DefaultModeGate {
    mode: Mutex<PermissionMode>,
    /// The rule set behind an Arc: a decide call clones the handle under the
    /// lock and runs the pipeline on a snapshot without the lock held, so a
    /// validator panic cannot poison it, and a rule change rebuilds the Arc.
    rules: Mutex<Arc<[Rule]>>,
    history: Mutex<Vec<ModeChange>>,
    consent: Option<Arc<dyn ConsentStore>>,
    store: Option<Arc<dyn RuleStore>>,
    store_failure: StoreFailure,
    /// The ordered validator registry. Built once at construction and never
    /// mutated, so the gate can share it across decide calls without a lock.
    /// The validators are stateless: every per-call input they need is packed
    /// into the shared context at the top of each decision.
    pipeline: Pipeline,
    /// Whether the session is non-interactive (session-host / CI). When true,
    /// any Ask decision degrades to Deny with a reason + a log line — there is
    /// no human to answer the prompt.
    headless: AtomicBool,
    /// The fence query interface. When set + auto_allow_fenced_exec
    /// is true, a fenced exec command skips the Ask and produces
    /// Allow(Containment(FenceProof)) instead. The fence is the authority;
    /// the gate does not second-guess it.
    containment: Option<Arc<dyn Containment>>,
    /// When true (the default), a fenced exec command is auto-allowed: the
    /// fence blocks at execution time if the call is not permitted, so
    /// asking the user is noise. When false, the gate asks for every exec
    /// command even when fenced (the conservative baseline).
    auto_allow_fenced_exec: AtomicBool,
    /// The in-process decision counter, bucketed by (outcome, source,
    /// validator). Feeds the harvest sprint's prompt-rate baseline and the
    /// inspect / status surface; no external metrics backend.
    metrics: DecisionCounter,
    /// The ids of builtin rules the user disabled (e.g. via the /permission
    /// git toggle). A disabled builtin rule is not seeded into the rule set,
    /// so the call it gated falls through to the rest of the ladder.
    disabled_builtins: Mutex<HashSet<String>>,
    /// Network destinations the session remembered, keyed by the scope string
    /// the egress derivation produces. Session-scoped on purpose: a durable
    /// host allowlist is a larger decision than one approval, and nothing here
    /// survives a restart.
    egress_allow: Mutex<Vec<String>>,
    /// The dialect the session runs commands in. A PowerShell session routes
    /// its read-only proof through the PowerShell classifier rather than the
    /// POSIX compound split.
    shell: Mutex<Shell>,
}

impl DefaultModeGate {
    pub fn new() -> Self {
        Self {
            mode: Mutex::new(PermissionMode::Auto),
            rules: Mutex::new(builtin_rules().into()),
            history: Mutex::new(Vec::new()),
            consent: None,
            store: None,
            store_failure: StoreFailure::default(),
            pipeline: Pipeline::standard(),
            headless: AtomicBool::new(false),
            containment: None,
            auto_allow_fenced_exec: AtomicBool::new(false),
            metrics: DecisionCounter::new(),
            disabled_builtins: Mutex::new(HashSet::new()),
            egress_allow: Mutex::new(Vec::new()),
            shell: Mutex::new(Shell::Posix),
        }
    }

    pub fn with_mode(mode: PermissionMode) -> Self {
        Self {
            mode: Mutex::new(mode),
            rules: Mutex::new(builtin_rules().into()),
            history: Mutex::new(Vec::new()),
            consent: None,
            store: None,
            store_failure: StoreFailure::default(),
            pipeline: Pipeline::standard(),
            headless: AtomicBool::new(false),
            containment: None,
            auto_allow_fenced_exec: AtomicBool::new(false),
            metrics: DecisionCounter::new(),
            disabled_builtins: Mutex::new(HashSet::new()),
            egress_allow: Mutex::new(Vec::new()),
            shell: Mutex::new(Shell::Posix),
        }
    }

    /// Test fixture: a gate with no builtin rules seeded, so store / persistence
    /// tests that count rules and reason about indices see only the rules they
    /// add. Production code uses new / with_mode, which seed the builtin set.
    #[cfg(test)]
    pub(crate) fn new_without_builtins() -> Self {
        Self {
            mode: Mutex::new(PermissionMode::Auto),
            rules: Mutex::new(Vec::new().into()),
            history: Mutex::new(Vec::new()),
            consent: None,
            store: None,
            store_failure: StoreFailure::default(),
            pipeline: Pipeline::standard(),
            headless: AtomicBool::new(false),
            containment: None,
            auto_allow_fenced_exec: AtomicBool::new(false),
            metrics: DecisionCounter::new(),
            disabled_builtins: Mutex::new(HashSet::new()),
            egress_allow: Mutex::new(Vec::new()),
            shell: Mutex::new(Shell::Posix),
        }
    }

    /// Attach a consent store. When the gate would otherwise Ask (either by
    /// rule or by default), it first consults the store; a hit within TTL
    /// upgrades the decision to Allow. Bypass-immune safety asks are not
    /// overridable by consent.
    pub fn with_consent(mut self, store: Arc<dyn ConsentStore>) -> Self {
        self.consent = Some(store);
        self
    }

    /// Attach a rule store and hydrate from it. The persisted rules become
    /// the initial in-memory set, so a new process that never held them
    /// starts with the union of user, project, and local scope rules.
    /// Subsequent add_rule calls persist every effect (allow/deny/ask) to
    /// the rule's chosen scope; remove_rule deletes from that scope too, so
    /// a deleted rule does not re-hydrate on restart.
    ///
    /// A store that cannot be read leaves the rules already seeded here in
    /// place and records the failure. The gate then refuses to allow anything
    /// on a rule set it could not read: see store_failure.
    pub fn with_store(mut self, store: Arc<dyn RuleStore>) -> Self {
        match store.try_load() {
            Ok(persisted) => {
                if !persisted.is_empty() {
                    let mut rules = self.rules.lock().expect("mode gate mutex");
                    let mut merged: Vec<Rule> = rules.to_vec();
                    merged.extend(persisted);
                    *rules = merged.into();
                }
            }
            Err(error) => self.store_failure.record(&error),
        }
        self.store = Some(store);
        self
    }

    /// The reason the persisted rule set could not be read, for a startup
    /// notice that names the file to repair. None when the store was read or
    /// no store is attached.
    pub fn store_failure(&self) -> Option<String> {
        self.store_failure.reason()
    }

    /// Set whether the session is non-interactive (headless / CI). When true,
    /// any Ask decision degrades to Deny with a reason — there is no human to
    /// answer the prompt.
    pub fn with_headless(self, headless: bool) -> Self {
        self.headless.store(headless, Ordering::Relaxed);
        self
    }

    /// Attach the fence query interface. When set, the gate can build a
    /// FenceProof and auto-allow fenced exec commands (if
    /// auto_allow_fenced_exec is on).
    pub fn with_containment(mut self, c: Arc<dyn Containment>) -> Self {
        self.containment = Some(c.clone());
        // Rebuild the ladder so the path-bounds validator sees the fence. The
        // validator holds the handle directly (GateCtx stays fence-free by
        // design), so the pipeline must be rebuilt when containment attaches.
        self.pipeline = Pipeline::with_containment(c);
        self
    }

    /// Set whether fenced exec commands skip the Ask. Default off. Fence
    /// coverage only answers that the action stays in-bounds; it is not
    /// evidence the action is recoverable, so it cannot carry a silent
    /// auto-allow on its own. Coverage is also path-only on backends whose
    /// fence carries no network ruleset (the Linux path fence), so enabling
    /// this there would auto-allow execs whose egress is not contained. The
    /// relaxation stays off until a real recoverability proof (snapshot
    /// coverage of the call's targets) is available; tests that exercise the
    /// mechanism set it explicitly.
    pub fn with_auto_allow_fenced_exec(self, on: bool) -> Self {
        self.auto_allow_fenced_exec.store(on, Ordering::Relaxed);
        self
    }

    /// Seed the session's egress allowlist with the built-in read-only
    /// developer documentation and public repository hosts.
    pub fn with_trusted_hosts(self) -> Self {
        let mut list = self.egress_allow.lock().expect("mode gate mutex");
        for scope in trusted_egress_scopes() {
            if !list.contains(&scope) {
                list.push(scope);
            }
        }
        drop(list);
        self
    }

    /// Post-construction setter for headless — the session-host path calls
    /// this when it knows no interactive frontend will answer prompts.
    pub fn set_headless(&self, headless: bool) {
        self.headless.store(headless, Ordering::Relaxed);
    }

    /// Post-construction setter for the session shell dialect. The composition
    /// root calls this once it has chosen the shell the session runs commands
    /// in, so the mode-default stage routes a PowerShell session through the
    /// PowerShell read-only proof rather than the POSIX compound split.
    pub fn set_shell(&self, shell: Shell) {
        *self.shell.lock().expect("shell gate mutex") = shell;
    }

    /// The shell dialect the gate routes commands by.
    pub fn shell(&self) -> Shell {
        *self.shell.lock().expect("shell gate mutex")
    }

    pub fn consent(&self) -> Option<Arc<dyn ConsentStore>> {
        self.consent.clone()
    }

    pub fn history(&self) -> Vec<ModeChange> {
        self.history.lock().expect("mode gate mutex").clone()
    }

    /// The raw gate pipeline without headless post-processing. The trait
    /// decide() wraps this to convert Ask → Deny when headless. The gate
    /// snapshots its mutable state into the shared context once — the rule
    /// set, the session consent set, the mode, and the transitional toggles —
    /// then runs the validator registry lock-free against that snapshot.
    fn decide_inner(&self, req: &ToolRequest) -> (Decision, PermissionMode) {
        // Drop the guard before the pipeline runs so a panic cannot poison it.
        let rules = Arc::clone(&self.rules.lock().expect("mode gate mutex"));
        let raw_content = input_content(req.tool_name, req.input);
        // A shell command's environment prefix names no program, so the ladder
        // reasons about the command itself. Rules then describe the same text
        // whether or not the caller set a variable first.
        let content = if is_shell_tool(req.tool_name) {
            normalize_shell_command(&raw_content)
        } else {
            raw_content
        };
        let effect = rule_effect(&rules, req, &content, self.containment.as_deref());
        let rule_tier = rule_ask_tier(&rules, req, &content, self.containment.as_deref());
        let segments = split_compound(&content);
        let mode = *self.mode.lock().expect("mode gate mutex");
        let egress_allow = self.egress_allow.lock().expect("mode gate mutex").clone();
        let ctx = GateCtx {
            mode,
            content: &content,
            segments: &segments,
            shell: *self.shell.lock().expect("shell gate mutex"),
            rules: rules.as_ref(),
            consent: self.consent.as_deref(),
            effect,
            rule_tier,
            egress_allow: &egress_allow,
            git_checkpoint_enabled: self.git_checkpoint_enabled(),
        };
        let decided = self.pipeline.decide(req, &ctx);
        let decided = self.store_failure.escalate(decided);
        (decided, mode)
    }
}

/// The rule set's verdict for one request. A shell command that begins by
/// moving into the session root also acts on the files a rule recorded there
/// names, so the set is consulted a second time without that move and the
/// stricter of the two verdicts wins. Only a move into the session root is
/// removed; a move anywhere else stays in the text, because the rule that
/// should match it names a different directory.
fn rule_effect(
    rules: &[Rule],
    req: &ToolRequest<'_>,
    content: &str,
    containment: Option<&dyn Containment>,
) -> Option<Effect> {
    let effect = evaluate(rules, req.tool_name, content);
    if !is_shell_tool(req.tool_name) {
        return effect;
    }
    let relative = containment
        .and_then(|c| c.boundary_root())
        .and_then(|root| root_relative_content(content, &root));
    match relative {
        Some(text) => strictest(effect, evaluate(rules, req.tool_name, &text)),
        None => effect,
    }
}

/// The prompt level of the ask rule that decided the request, read from both
/// the command and the form with a leading workspace cd stripped, the two forms
/// rule_effect matches. A builtin rule keyed on the bare subcommand matches the
/// stripped form, so reading only the original misses it and falls back to a
/// hard confirm on every cd-then-commit. The stricter level wins, so a stripped
/// glance never softens an explicit confirm keyed on the full command.
fn rule_ask_tier(
    rules: &[Rule],
    req: &ToolRequest<'_>,
    content: &str,
    containment: Option<&dyn Containment>,
) -> Option<AskTier> {
    let tier = evaluate_ask_tier(rules, req.tool_name, content);
    if !is_shell_tool(req.tool_name) {
        return tier;
    }
    let relative = containment
        .and_then(|c| c.boundary_root())
        .and_then(|root| root_relative_content(content, &root));
    match relative {
        Some(text) => stricter_tier(tier, evaluate_ask_tier(rules, req.tool_name, &text)),
        None => tier,
    }
}

/// The stricter of two ask levels; confirm outranks glance, a missing level
/// defers to the other.
fn stricter_tier(a: Option<AskTier>, b: Option<AskTier>) -> Option<AskTier> {
    match (a, b) {
        (Some(AskTier::Confirm), _) | (_, Some(AskTier::Confirm)) => Some(AskTier::Confirm),
        (None, None) => None,
        _ => Some(AskTier::Countdown),
    }
}

impl Default for DefaultModeGate {
    fn default() -> Self {
        Self::new()
    }
}

impl ModeGate for DefaultModeGate {
    fn decide(&self, req: &ToolRequest) -> Decision {
        // A debug-level span: every tool decision passes through here, so an
        // info-level span would emit one line per call and drown the quieter
        // events a diagnostic session is looking for. debug lets it surface
        // only when the operator raises the level to debug or below.
        let span = tracing::debug_span!(
            "permission_decide",
            outcome = Empty,
            source = Empty,
            validator = Empty,
        );
        let _enter = span.enter();
        let (raw, mode) = self.decide_inner(req);
        let auto = self.auto_allow_fenced_exec.load(Ordering::Relaxed);
        let decision = post_transform(
            raw,
            mode,
            self.headless.load(Ordering::Relaxed),
            self.containment.as_deref(),
            auto,
            req,
        );
        span.record("outcome", outcome_label(&decision));
        let labels = decision_labels(&decision);
        span.record("source", labels.source);
        span.record("validator", labels.validator);
        self.metrics.inc(&decision);
        decision
    }

    fn current(&self) -> PermissionMode {
        *self.mode.lock().expect("mode gate mutex")
    }

    fn set_mode(&self, new: PermissionMode, reason: &str) {
        let mut mode = self.mode.lock().expect("mode gate mutex");
        let from = *mode;
        if from == new {
            return;
        }
        *mode = new;
        drop(mode);
        self.history
            .lock()
            .expect("mode gate mutex")
            .push(ModeChange {
                from,
                to: new,
                reason: reason.into(),
            });
    }

    fn tab_cycle(&self) -> Result<PermissionMode, ModeError> {
        let cur = self.current();
        match cur.tab_next() {
            Some(next) => {
                self.set_mode(next, "shift+tab cycle");
                Ok(next)
            }
            None => Err(ModeError(format!(
                "shift+tab does not cycle from {}",
                cur.label()
            ))),
        }
    }

    fn rules(&self) -> Vec<Rule> {
        self.rules.lock().expect("mode gate mutex").to_vec()
    }

    fn add_rule(&self, rule: Rule) -> Result<(), StoreError> {
        // Save every durable rule (allow/deny/ask) to its chosen scope before
        // it enters the live set: a rule is an always-X directive, not a
        // one-time verdict, so all effects survive restart, and the
        // destination the user picked is honored for every effect (no silent
        // session-only drop for deny/ask). A failed save returns here without
        // the push, so the caller reports the failure instead of a rule the
        // next start would not have. Builtin-scoped rules are seeded at
        // construction, not writable, so a caller adding one never saves it.
        if rule.scope.is_writable()
            && let Some(store) = &self.store
        {
            store.add(&rule)?;
        }
        // Dedup-push: the in-memory list is the single source of truth for
        // the live process (the UI reads it, remove_rule indexes into it,
        // Session scope lives only here). Duplicates here are visible (UI
        // shows copies) and break remove_rule semantics (delete one row ->
        // remove all matches on disk but leave the rest in memory).
        let mut rules = self.rules.lock().expect("mode gate mutex");
        if rules.iter().all(|r| !r.same_as(&rule)) {
            let mut grown: Vec<Rule> = rules.to_vec();
            grown.push(rule);
            *rules = grown.into();
        } else {
            tracing::debug!(
                action = %rule.action,
                scope = ?rule.scope,
                "[permission] add_rule: duplicate rule skipped in memory (no push)"
            );
        }
        Ok(())
    }

    fn add_directory(&self, dir: &Path, scope: Scope) -> Result<(), StoreError> {
        match &self.store {
            Some(store) if scope.is_writable() => store.add_directory(dir, scope),
            _ => Ok(()),
        }
    }

    fn add_read_directory(&self, dir: &Path, scope: Scope) -> Result<(), StoreError> {
        match &self.store {
            Some(store) if scope.is_writable() => store.add_read_directory(dir, scope),
            _ => Ok(()),
        }
    }

    fn remove_directory(&self, dir: &Path) -> Result<(), StoreError> {
        // Every writable scope is cleared because the pane shows one list and
        // does not know which scope granted the entry; leaving a copy behind
        // would grant the directory again on the next start. The first failed
        // write is returned after the remaining scopes are attempted, so one
        // unreadable scope does not leave another holding the entry.
        let Some(store) = &self.store else {
            return Ok(());
        };
        let mut failure = None;
        for scope in [Scope::Local, Scope::Project, Scope::User] {
            if let Err(error) = store.remove_directory(dir, scope) {
                tracing::warn!(
                    "[permission] remove_directory: persistence write failed for \
                     {scope:?}; the directory may be granted again on restart: {error}"
                );
                failure.get_or_insert(error);
            }
        }
        match failure {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    fn remove_rule(&self, index: usize) -> bool {
        // Drop the rule from memory under the lock, then persist the deletion
        // OUTSIDE the mutex. store.remove does a tmp+rename disk write; holding
        // the rules mutex across it would stall decide() calls from a
        // concurrent run (the UI deleting a rule while the agent's tool call
        // is being gated). The index is against the WRITABLE (durable) rules
        // only — builtin rules ship with the binary and are not user-removable
        // here, so the index the /permissions list shows (which filters
        // builtins out) matches the rule this removes.
        let removed = {
            let mut rules = self.rules.lock().expect("mode gate mutex");
            let durable_idx = rules
                .iter()
                .enumerate()
                .filter(|(_, r)| r.scope.is_writable())
                .nth(index)
                .map(|(i, _)| i);
            match durable_idx {
                Some(i) => {
                    let mut kept: Vec<Rule> = rules.to_vec();
                    let removed = kept.remove(i);
                    *rules = kept.into();
                    removed
                }
                None => return false,
            }
        };
        if let Some(store) = &self.store {
            // Full-identity delete (action + content + effect + scope) so a
            // same-action sibling (bash npm:* vs bash git:*) is not wiped.
            if let Err(e) = store.remove(&removed) {
                // Do NOT silently drop: the in-memory rule is gone but the
                // disk write failed, so the rule re-hydrates on restart. The
                // eprintln is a first-step signal (TODO route the failure
                // back through the server as a ResponsePayload::Error so the
                // TUI can surface it — eprintln is invisible under the TUI's
                // raw-mode alt screen, but it at least leaves a trace in the
                // launching shell).
                tracing::warn!(
                    "[permission] remove_rule: in-memory rule deleted but the \
                     persistence write failed; it will re-hydrate on restart: {e}"
                );
            }
        }
        true
    }

    fn add_egress_allow(&self, destination: &str) {
        if destination.is_empty() {
            return;
        }
        let mut allow = self.egress_allow.lock().expect("mode gate mutex");
        if !allow.iter().any(|existing| existing == destination) {
            allow.push(destination.to_string());
        }
    }

    fn set_git_checkpoint_enabled(&self, enabled: bool) {
        // Toggle the four git-checkpoint builtin rule ids in the disabled set,
        // then re-seed the rule set: drop the old builtins and prepend the
        // non-disabled ones so they stay ahead of persisted rules (last-match
        // wins, deny wins — a user allow rule still shadows the builtin ask).
        let ids: Vec<String> = builtin_rules().iter().filter_map(builtin_rule_id).collect();
        let mut disabled = self
            .disabled_builtins
            .lock()
            .expect("disabled_builtins mutex");
        if enabled {
            for id in &ids {
                disabled.remove(id);
            }
        } else {
            for id in &ids {
                disabled.insert(id.clone());
            }
        }
        let disabled_snapshot = disabled.clone();
        drop(disabled);
        let mut rules = self.rules.lock().expect("mode gate mutex");
        let kept: Vec<Rule> = rules
            .iter()
            .filter(|r| {
                builtin_rule_id(r)
                    .map(|id| !disabled_snapshot.contains(&id))
                    .unwrap_or(true)
            })
            .cloned()
            .collect();
        let mut seeded: Vec<Rule> = builtin_rules()
            .into_iter()
            .filter(|r| {
                builtin_rule_id(r)
                    .map(|id| !disabled_snapshot.contains(&id))
                    .unwrap_or(true)
            })
            .collect();
        seeded.extend(kept);
        *rules = seeded.into();
    }

    fn git_checkpoint_enabled(&self) -> bool {
        let disabled = self
            .disabled_builtins
            .lock()
            .expect("disabled_builtins mutex");
        let ids: Vec<String> = builtin_rules().iter().filter_map(builtin_rule_id).collect();
        // Enabled when none of the git-checkpoint ids are disabled.
        !ids.iter().any(|id| disabled.contains(id))
    }

    fn fence_capability(&self) -> FenceCapability {
        self.containment
            .as_ref()
            .map(|c| c.capability())
            .unwrap_or(FenceCapability::NONE)
    }

    fn fence_would_block(&self, effect: SideEffect) -> Option<String> {
        self.containment
            .as_ref()
            .and_then(|c| c.would_block(effect))
    }

    fn decision_metrics(&self) -> Vec<DecisionBucket> {
        self.metrics.snapshot()
    }
}

/// Public classifier for the git-confirm checkpoint: the git subcommand word
/// (commit/rebase/reset/tag) when the content is a checkpoint subcommand, else
/// None.
/// The service boundary uses this to route a session-scope approval to the
/// gate's session consent rather than a persistent allow rule.
pub fn classify_git_subcommand(tool_name: &str, content: &str) -> Option<&'static str> {
    let subcommands = collect_git_ask_subcommands(tool_name, content);
    let first = *subcommands.first()?;
    if subcommands.iter().all(|&word| word == first) {
        Some(first)
    } else {
        Some("mixed")
    }
}

#[cfg(test)]
mod tests;
