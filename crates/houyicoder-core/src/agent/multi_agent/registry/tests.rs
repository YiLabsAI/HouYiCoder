//! Tests for this module.

use std::collections::HashSet;

use super::{
    AgentBackend, AgentError, AgentRegistry, BuiltInRegistry, MemoryScope, ResolveCtx,
    built_in_all, built_in_general_purpose,
};

/// A registered built-in must resolve to its definition, unchanged.
#[test]
fn test_registry_resolves_builtin() {
    let reg = BuiltInRegistry::from_agents(vec![built_in_general_purpose()]);
    let def = reg
        .resolve("general-purpose", &ResolveCtx::default())
        .expect("registered type must resolve");
    assert_eq!(def.subagent_type, "general-purpose");
    assert!(!def.when_to_use.is_empty());
}

/// An unregistered type must surface the available set so the caller can
/// report it, rather than panicking or returning a bare not-found.
#[test]
fn test_unregistered_lists_available() {
    let reg = BuiltInRegistry::from_agents(vec![built_in_general_purpose()]);
    let err = reg
        .resolve("nonexistent", &ResolveCtx::default())
        .expect_err("unregistered type must error");
    match err {
        AgentError::NotFound { available, .. } => {
            assert!(available.contains(&"general-purpose".to_string()));
        }
        other => panic!("expected NotFound, got {other:?}"),
    }
}

/// A deny hit must return a distinct error from not-registered. The two
/// causes drive different caller behavior: an absent type is a usage
/// mistake; a denied type is a policy decision that may need escalation.
#[test]
fn test_denied_returns_permission_denied() {
    let reg = BuiltInRegistry::from_agents(vec![built_in_general_purpose()]);
    let ctx = ResolveCtx::default().with_denied(["general-purpose".to_string()]);
    let err = reg
        .resolve("general-purpose", &ctx)
        .expect_err("denied type must error");
    assert!(matches!(err, AgentError::PermissionDenied { .. }));
}

/// A type that is denied but not registered must be NotFound, not
/// PermissionDenied. Denying a non-existent name would leak that the
/// name is on the deny list and report a policy decision for a type the
/// caller cannot use anyway.
#[test]
fn test_deny_skips_unregistered() {
    let reg = BuiltInRegistry::from_agents(vec![built_in_general_purpose()]);
    let ctx = ResolveCtx::default().with_denied(["ghost".to_string()]);
    let err = reg
        .resolve("ghost", &ctx)
        .expect_err("unregistered type must error");
    assert!(matches!(err, AgentError::NotFound { .. }));
}

/// list returns every registered definition so the caller can build the
/// catalog injection or a list shown to the user.
#[test]
fn test_list_returns_all_registered() {
    let reg = BuiltInRegistry::from_agents(vec![built_in_general_purpose()]);
    let all = reg.list();
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].subagent_type, "general-purpose");
}

/// explore is read-only: the file-mutating tools and the sub-agent tool
/// are denied, and it runs on the fast model tier (search is throughput,
/// not deep reasoning).
#[test]
fn test_explore_disallows_write() {
    let def = super::built_in_explore();
    assert!(def.disallowed_tools.contains(&"write".to_string()));
    assert!(def.disallowed_tools.contains(&"edit".to_string()));
    assert!(def.disallowed_tools.contains(&"agent".to_string()));
    assert_eq!(def.model.as_deref(), Some("Flash"));
}

#[test]
fn test_plan_model_is_max() {
    assert_eq!(super::built_in_plan().model.as_deref(), Some("Max"));
}

#[test]
fn test_verify_model_is_max() {
    assert_eq!(super::built_in_verify().model.as_deref(), Some("Max"));
}

#[test]
fn test_guide_uses_flash() {
    assert_eq!(super::built_in_code_guide().model.as_deref(), Some("Flash"));
}

/// built_in_all returns the five built-ins in a stable order so catalog
/// injection is byte-stable across sessions.
#[test]
fn test_builtin_count_five() {
    let all = built_in_all();
    assert_eq!(all.len(), 5);
    let types: Vec<&str> = all.iter().map(|d| d.subagent_type.as_str()).collect();
    assert_eq!(
        types,
        ["general-purpose", "explore", "plan", "verify", "code-guide"]
    );
}

/// Read-only search agents fan out frequently and never act on project
/// rules, so their user context drops the project memory; write-bearing
/// agents keep it.
#[test]
fn test_explore_plan_omit_memory() {
    assert!(super::built_in_explore().omit_project_context);
    assert!(super::built_in_plan().omit_project_context);
    assert!(!super::built_in_general_purpose().omit_project_context);
    assert!(!super::built_in_verify().omit_project_context);
    assert_eq!(
        super::built_in_general_purpose().memory,
        MemoryScope::Project
    );
    assert_eq!(super::built_in_explore().memory, MemoryScope::Disabled);
    assert_eq!(super::built_in_plan().memory, MemoryScope::Disabled);
}

fn built_in() -> BuiltInRegistry {
    BuiltInRegistry::from_agents(super::built_in_all())
}

#[test]
fn test_agent_directory_lists_sorted() {
    let reg = built_in();
    let defs = super::delegatable_agents(&reg, &HashSet::new());
    let dir = super::agent_directory_section(&defs).expect("non-empty");
    // Deterministic alphabetical order by type.
    let code_pos = dir.find("- code-guide:").unwrap();
    let explore_pos = dir.find("- explore:").unwrap();
    let general_pos = dir.find("- general-purpose:").unwrap();
    let plan_pos = dir.find("- plan:").unwrap();
    assert!(code_pos < explore_pos);
    assert!(explore_pos < general_pos);
    assert!(general_pos < plan_pos);
}

#[test]
fn test_agent_directory_filters_denied() {
    let reg = built_in();
    let mut denied = HashSet::new();
    denied.insert("explore".to_string());
    let defs = super::delegatable_agents(&reg, &denied);
    assert!(
        !defs.iter().any(|d| d.subagent_type == "explore"),
        "denied type must not appear"
    );
    assert!(
        defs.iter().any(|d| d.subagent_type == "plan"),
        "non-denied type stays"
    );
    let dir = super::agent_directory_section(&defs).expect("non-empty");
    assert!(!dir.contains("- explore:"), "denied type must not appear");
    assert!(dir.contains("- plan:"), "non-denied type stays");
}

#[test]
fn test_agent_directory_stable_bytes() {
    let reg = built_in();
    let a = super::agent_directory_section(&super::delegatable_agents(&reg, &HashSet::new()));
    let b = super::agent_directory_section(&super::delegatable_agents(&reg, &HashSet::new()));
    assert_eq!(a, b, "one registry must derive the same bytes twice");
}

#[test]
fn test_agent_directory_all_denied() {
    let reg = built_in();
    let all: HashSet<String> = super::built_in_all()
        .into_iter()
        .map(|d| d.subagent_type)
        .collect();
    let defs = super::delegatable_agents(&reg, &all);
    assert!(defs.is_empty());
    assert!(super::agent_directory_section(&defs).is_none());
}

/// The paragraph the model reads is a cached prefix, so its characters are a
/// contract: the definitions a caller holds render to exactly this text, in
/// the order it holds them, with the tools suffix only when the definition
/// declares one.
#[test]
fn test_section_keeps_bytes() {
    let mut explore = super::built_in_explore();
    explore.when_to_use = "fast search".to_string();
    explore.tools = Some(vec!["read".into(), "grep".into()]);
    let mut planner = built_in_general_purpose();
    planner.subagent_type = "planner".to_string();
    planner.when_to_use = "slow and careful".to_string();
    planner.tools = None;
    let expected = "## Available agents\n\n\
                    - explore: fast search (Tools: read, grep)\n\
                    - planner: slow and careful";
    assert_eq!(
        super::agent_directory_section(&[explore, planner]).expect("non-empty"),
        expected
    );
}

#[test]
fn test_format_agent_line() {
    let mut def = super::built_in_explore();
    def.tools = Some(vec!["read".into(), "grep".into()]);
    let line = super::format_agent_line(&def);
    assert!(line.starts_with("- explore:"));
    assert!(line.contains("(Tools: read, grep)"));
}

/// Every built-in child names its own turn budget. A definition that named
/// none would inherit the parent's, so a read-only child answering one
/// question could spend a whole long session's budget on it.
#[test]
fn test_builtins_budgeted() {
    for def in built_in_all() {
        assert!(
            def.max_turns.is_some(),
            "{} names a turn budget",
            def.subagent_type
        );
    }
}

/// A read-only child gets a tighter budget than the general-purpose one. The
/// budget exists to stop a search that keeps finding new leads, and a
/// read-only agent cannot act on what it finds, so it has less reason to keep
/// going.
#[test]
fn test_readonly_tighter() {
    let all = built_in_all();
    let find = |name: &str| {
        all.iter()
            .find(|d| d.subagent_type == name)
            .unwrap_or_else(|| panic!("{name} is registered"))
            .max_turns
            .expect("a budget")
    };
    let general = find("general-purpose");
    for read_only in ["explore", "plan", "verify"] {
        let budget = find(read_only);
        assert!(
            budget < general,
            "{read_only} ({budget}) must stay under general-purpose ({general})"
        );
    }
}

/// All built-in agents default to the in-process backend, so adding the
/// backend field does not change any existing definition.
#[test]
fn test_builtins_default_in_process() {
    for def in built_in_all() {
        assert!(
            matches!(def.backend, AgentBackend::InProcess),
            "{} should default to in-process",
            def.subagent_type
        );
    }
}

/// The environment filter passes only base runtime variables and the ones
/// the spec names, and drops empty values, so a host secret never reaches
/// the child.
#[test]
fn test_child_env_filters_strictly() {
    let spec = super::ExternalAcpSpec {
        program: "review".into(),
        args: Vec::new(),
        passthrough_env: vec!["REVIEW_TOKEN".into()],
        env: vec![
            ("MODE".to_string(), "review".to_string()),
            ("REVIEW_TOKEN".to_string(), "from-spec".to_string()),
        ],
        handshake_timeout_ms: 5000,
    };
    let host = vec![
        ("PATH".into(), "/usr/bin".into()),
        ("HOME".into(), "/home/user".into()),
        ("SECRET_KEY".into(), "leak-me".into()),
        ("REVIEW_TOKEN".into(), "abc".into()),
        ("EMPTY_VAR".into(), String::new()),
        ("USER".into(), "test".into()),
    ];
    let env = super::child_environment(&spec, &host);
    let keys: Vec<&str> = env.iter().map(|(k, _)| k.as_str()).collect();
    assert!(keys.contains(&"PATH"), "base PATH passes");
    assert!(keys.contains(&"HOME"), "base HOME passes");
    assert!(keys.contains(&"USER"), "base USER passes");
    assert!(
        keys.contains(&"REVIEW_TOKEN"),
        "passthrough_env name passes"
    );
    assert!(!keys.contains(&"SECRET_KEY"), "host secret is blocked");
    assert!(!keys.contains(&"EMPTY_VAR"), "empty value is dropped");
    assert_eq!(
        env.iter()
            .find(|(k, _)| k == "MODE")
            .map(|(_, v)| v.as_str()),
        Some("review"),
        "a variable the definition sets reaches the child"
    );
    assert_eq!(
        env.iter()
            .filter(|(k, _)| k == "REVIEW_TOKEN")
            .map(|(_, v)| v.as_str())
            .collect::<Vec<_>>(),
        vec!["from-spec"],
        "the definition wins over the host value, and appears once"
    );
}
