use super::*;
use std::slice::from_ref;

#[test]
fn test_eval_last_match_wins() {
    let rules = vec![
        Rule::new("bash", Effect::Ask).unwrap(),
        Rule::new("bash", Effect::Allow).unwrap(),
    ];
    assert_eq!(evaluate(&rules, "bash", "ls"), Some(Effect::Allow));
}

#[test]
fn test_eval_deny_wins_over() {
    let rules = vec![
        Rule::new("bash", Effect::Deny).unwrap(),
        Rule::new("bash", Effect::Allow).unwrap(),
    ];
    assert_eq!(evaluate(&rules, "bash", "ls"), Some(Effect::Deny));
}

#[test]
fn test_eval_no_match_returns() {
    let rules = vec![Rule::new("bash", Effect::Allow).unwrap()];
    assert_eq!(evaluate(&rules, "edit", "/tmp/a"), None);
}

#[test]
fn test_eval_case_insensitive_tool() {
    let r = Rule::new("Bash", Effect::Allow).unwrap();
    assert_eq!(evaluate(from_ref(&r), "BASH", "ls"), Some(Effect::Allow));
}

#[test]
fn test_rule_rejects_empty_tool() {
    assert!(Rule::new("  ", Effect::Allow).is_err());
}

#[test]
fn test_content_exact_matches() {
    let r = Rule::with_content(
        "bash",
        RuleContent::Exact("npm install".into()),
        Effect::Allow,
    )
    .unwrap();
    assert_eq!(
        evaluate(from_ref(&r), "bash", "npm install"),
        Some(Effect::Allow)
    );
    // A different command does not match the exact content rule.
    assert_eq!(evaluate(from_ref(&r), "bash", "npm uninstall"), None);
}

#[test]
fn test_denied_agents_exact_deny() {
    let rules = vec![
        Rule::with_content("agent", RuleContent::Exact("explore".into()), Effect::Deny).unwrap(),
        Rule::with_content("agent", RuleContent::Exact("plan".into()), Effect::Deny).unwrap(),
        // An allow on a type does not deny it.
        Rule::with_content("agent", RuleContent::Exact("verify".into()), Effect::Allow).unwrap(),
        // A non-agent deny is irrelevant.
        Rule::new("bash", Effect::Deny).unwrap(),
        // A prefix agent deny is ignored — a type deny is always exact.
        Rule::with_content("agent", RuleContent::Prefix("ex".into()), Effect::Deny).unwrap(),
    ];
    let set = denied_agent_types(&rules);
    assert!(set.contains("explore"));
    assert!(set.contains("plan"));
    assert!(!set.contains("verify"));
    assert_eq!(set.len(), 2);
}

#[test]
fn test_content_prefix_matches() {
    let r = Rule::with_content("bash", RuleContent::Prefix("npm".into()), Effect::Allow).unwrap();
    assert_eq!(
        evaluate(from_ref(&r), "bash", "npm install"),
        Some(Effect::Allow)
    );
    assert_eq!(
        evaluate(from_ref(&r), "bash", "npm run build"),
        Some(Effect::Allow)
    );
    assert_eq!(evaluate(from_ref(&r), "bash", "cargo build"), None);
}

#[test]
fn test_content_glob_matches() {
    let r = Rule::with_content("bash", RuleContent::Glob("git *".into()), Effect::Allow).unwrap();
    assert_eq!(
        evaluate(from_ref(&r), "bash", "git commit -m x"),
        Some(Effect::Allow)
    );
    assert_eq!(
        evaluate(from_ref(&r), "bash", "git status"),
        Some(Effect::Allow)
    );
    assert_eq!(evaluate(from_ref(&r), "bash", "cargo build"), None);
}

#[test]
fn test_content_parse_colon_star() {
    match RuleContent::parse("npm:*") {
        RuleContent::Prefix(s) => assert_eq!(s, "npm"),
        other => panic!("expected prefix, got {other:?}"),
    }
}

#[test]
fn test_content_parse_detects_glob() {
    assert!(matches!(RuleContent::parse("git *"), RuleContent::Glob(_)));
    assert!(matches!(RuleContent::parse("ls?"), RuleContent::Glob(_)));
}

#[test]
fn test_plain_content_parses_exact() {
    assert!(matches!(
        RuleContent::parse("npm install"),
        RuleContent::Exact(_)
    ));
}

#[test]
fn test_content_glob_invalid_never() {
    // An unbalanced bracket is an invalid glob; fail-closed (no match).
    let r =
        Rule::with_content("bash", RuleContent::Glob("[invalid".into()), Effect::Allow).unwrap();
    assert_eq!(evaluate(from_ref(&r), "bash", "[invalid"), None);
}

#[test]
fn test_content_scoped_skips_empty() {
    // input None yields empty string, so a content-scoped rule never
    // matches a call with no input (tool-name-only rules still would).
    let r = Rule::with_content("bash", RuleContent::Prefix("npm".into()), Effect::Allow).unwrap();
    assert_eq!(evaluate(from_ref(&r), "bash", ""), None);
}

#[test]
fn test_tool_only_matches_any() {
    let r = Rule::new("bash", Effect::Allow).unwrap();
    assert_eq!(evaluate(from_ref(&r), "bash", ""), Some(Effect::Allow));
    assert_eq!(
        evaluate(from_ref(&r), "bash", "rm -rf /"),
        Some(Effect::Allow)
    );
}

#[test]
fn test_input_content_extracts_command() {
    let v = serde_json::json!({"command": "ls -la"});
    assert_eq!(input_content("bash", Some(&v)), "ls -la");
}

#[test]
fn test_input_content_extracts_path() {
    let v = serde_json::json!({"path": "/tmp/a.txt"});
    assert_eq!(input_content("edit", Some(&v)), "/tmp/a.txt");
}

#[test]
fn test_input_content_extracts_url() {
    let v = serde_json::json!({"url": "https://example.com"});
    assert_eq!(input_content("webfetch", Some(&v)), "https://example.com");
}

#[test]
fn test_input_content_extracts_skill() {
    let v = serde_json::json!({"skill": "deploy"});
    assert_eq!(input_content("skill", Some(&v)), "deploy");
    // A missing skill key yields empty, so a content rule never matches.
    let v2 = serde_json::json!({"args": "x"});
    assert_eq!(input_content("skill", Some(&v2)), "");
}

#[test]
fn test_input_content_none_empty() {
    assert_eq!(input_content("bash", None), "");
}

#[test]
fn test_effect_parse_roundtrip() {
    for e in [Effect::Allow, Effect::Deny, Effect::Ask] {
        assert_eq!(Effect::parse(e.label()).unwrap(), e);
    }
    assert!(Effect::parse("bogus").is_err());
}

#[test]
fn test_bash_prefix_single_command() {
    // A single command scopes to its first token.
    assert_eq!(bash_always_allow_prefix("ls -la /tmp"), Some("ls".into()));
}

#[test]
fn test_bash_prefix_runner_compound() {
    // Runners scope to runner+subcommand (tighter than runner alone).
    assert_eq!(
        bash_always_allow_prefix("npm run build"),
        Some("npm run".into())
    );
    assert_eq!(
        bash_always_allow_prefix("cargo test --lib"),
        Some("cargo test".into())
    );
}

#[test]
fn test_bash_prefix_destructive_allowed() {
    // Default-mode always-allow is the user's choice: rm/sudo/dd persist
    // a prefix rule (rm:*); the dangerous-rule stripper removes it in
    // classifier mode, and protected paths are guarded by the safety
    // layer regardless. The earlier "not eligible" refusal is dropped.
    assert_eq!(
        bash_always_allow_prefix("rm -rf /tmp/build"),
        Some("rm".into())
    );
    assert_eq!(
        bash_always_allow_prefix("sudo apt install foo"),
        Some("sudo".into())
    );
    assert_eq!(
        bash_always_allow_prefix("dd if=/dev/zero of=/dev/sda"),
        Some("dd".into())
    );
}

#[test]
fn test_bash_prefix_compound_refused() {
    // A compound (A && B) cannot be scoped by one prefix rule.
    assert_eq!(bash_always_allow_prefix("ls && rm -rf /tmp"), None);
    assert_eq!(bash_always_allow_prefix("echo hi || echo bye"), None);
}

#[test]
fn test_bash_prefix_inline_refused() {
    // Inline code and a heredoc body carry the code the rule did not read, so
    // no prefix rule is saved for them.
    for command in [
        "python3 -c 'print(1)'",
        "python3 -uc 'print(1)'",
        "python3 -",
        "bash -c 'echo hi'",
        "sh -s",
        "node -e 'console.log(1)'",
        "python3 - <<'EOF'\nprint(1)\nEOF",
    ] {
        assert_eq!(
            bash_always_allow_prefix(command),
            None,
            "inline or stdin code has no prefix rule: {command}"
        );
    }
}

#[test]
fn test_bash_prefix_module_three() {
    assert_eq!(
        bash_always_allow_prefix("python3 -m json.tool x.json"),
        Some("python3 -m json.tool".into())
    );
    assert_eq!(
        bash_always_allow_prefix("python3 -mjson.tool x.json"),
        Some("python3 -mjson.tool".into())
    );
    assert_eq!(
        bash_always_allow_prefix("python3 script.py -m os"),
        Some("python3 script.py".into())
    );
    assert_eq!(bash_always_allow_prefix("python3 -u script.py"), None);
    assert_eq!(bash_always_allow_prefix("python3 -m"), None);
}

/// A script interpreter's prefix names the script as well as the program, and
/// path or version spellings resolve through the program name so no spelling
/// falls back to a bare interpreter grant.
#[test]
fn test_script_prefix_path() {
    assert_eq!(
        bash_always_allow_prefix("python3 scripts/check.py --fast"),
        Some("python3 scripts/check.py".into())
    );
    assert_eq!(
        bash_always_allow_prefix("/usr/bin/python3.12 scripts/check.py"),
        Some("/usr/bin/python3.12 scripts/check.py".into())
    );
    assert_eq!(
        bash_always_allow_prefix("node build.js"),
        Some("node build.js".into())
    );
    assert_eq!(
        bash_always_allow_prefix("bash scripts/x.sh"),
        Some("bash scripts/x.sh".into())
    );
    assert_eq!(bash_always_allow_prefix("python3"), None);
    assert_eq!(bash_always_allow_prefix("python3 -"), None);
    assert_eq!(bash_always_allow_prefix("node --inspect build.js"), None);
    for command in [
        "python3 $SCRIPT",
        "python3 \"${SCRIPT}\"",
        "python3 *.py",
        "python3 -m $MOD",
    ] {
        assert_eq!(bash_always_allow_prefix(command), None, "{command}");
    }
}

/// A stored shell prefix needs a word boundary after it; a prefix for any
/// other tool keeps plain starts-with matching.
#[test]
fn test_prefix_word_boundary() {
    let prefix = RuleContent::Prefix("python3 scripts/a.py".into());
    assert!(prefix.matches("python3 scripts/a.py"));
    assert!(prefix.matches("python3 scripts/a.py --fast"));
    assert!(prefix.matches("python3 scripts/a.py.bak"));
    assert!(!prefix.matches_rule("bash", "python3 scripts/a.py.bak", Effect::Allow));
    let allow = Rule::with_content("bash", prefix, Effect::Allow).unwrap();
    assert_eq!(evaluate(&[allow], "bash", "python3 scripts/a.py.bak"), None);
    let deny = Rule::with_content(
        "read_file",
        RuleContent::Prefix("/etc".into()),
        Effect::Deny,
    )
    .unwrap();
    assert_eq!(
        evaluate(&[deny], "read_file", "/etc/passwd"),
        Some(Effect::Deny)
    );
}

/// A bare interpreter prefix from an older build is ignored for allow rules
/// only, and path-qualified, subcommand, and obscure interpreter spellings
/// are recognized as legacy.
#[test]
fn test_legacy_prefix() {
    for prefix in [
        "python3",
        "/usr/bin/python3",
        "node.exe",
        "deno eval",
        "deno run",
        "deno task",
        "deno test",
        "bun test",
        "lua",
    ] {
        let content = RuleContent::Prefix(prefix.into());
        assert!(content.is_legacy_interpreter_prefix(), "{prefix}");
    }
    let legacy = RuleContent::Prefix("python3".into());
    let allow = Rule::with_content("bash", legacy.clone(), Effect::Allow).unwrap();
    assert!(allow.is_legacy_allow_prefix());
    assert_eq!(evaluate(&[allow], "bash", "python3 scripts/a.py"), None);
    let deny = Rule::with_content("bash", legacy, Effect::Deny).unwrap();
    assert!(!deny.is_legacy_allow_prefix());
    assert_eq!(
        evaluate(&[deny], "bash", "python3 scripts/a.py"),
        Some(Effect::Deny)
    );
    let deny = Rule::with_content(
        "bash",
        RuleContent::Prefix("rm -rf /tmp".into()),
        Effect::Deny,
    )
    .unwrap();
    assert_eq!(
        evaluate(&[deny], "bash", "rm -rf /tmp/evil"),
        Some(Effect::Deny)
    );
    let saved = bash_always_allow_prefix("/usr/bin/python3 script.py").expect("prefix");
    assert!(RuleContent::Prefix(saved).matches_rule(
        "bash",
        "/usr/bin/python3 script.py",
        Effect::Allow
    ));
    let non_shell = Rule::with_content(
        "read_file",
        RuleContent::Prefix("node".into()),
        Effect::Allow,
    )
    .unwrap();
    assert!(!non_shell.is_legacy_allow_prefix());
    assert_eq!(
        evaluate(&[non_shell], "read_file", "node"),
        Some(Effect::Allow)
    );
}

/// A persisted prefix keeps the program spelling the command used, so a
/// path-qualified or mixed-case command matches its own grant.
#[test]
fn test_prefix_spelling() {
    for command in [
        "./scripts/run.sh --fast",
        "/usr/bin/mycmd arg",
        "MyTool x",
        "npm run build",
    ] {
        let prefix = bash_always_allow_prefix(command).expect("prefix");
        assert!(
            RuleContent::Prefix(prefix.clone()).matches(command),
            "{command} saved {prefix}"
        );
    }
    assert_eq!(
        bash_always_allow_prefix("./scripts/run.sh --fast"),
        Some("./scripts/run.sh".into())
    );
    assert_eq!(bash_always_allow_prefix("MyTool x"), Some("MyTool".into()));
}

/// deno and bun take a subcommand before a script path; an inline eval form or
/// any other subcommand stays a single-use grant.
#[test]
fn test_script_prefix_subcommand() {
    assert_eq!(
        bash_always_allow_prefix("deno run scripts/a.ts --allow-read"),
        Some("deno run scripts/a.ts".into())
    );
    assert_eq!(
        bash_always_allow_prefix("bun run scripts/a.ts"),
        Some("bun run scripts/a.ts".into())
    );
    for command in [
        ("lua scripts/build.lua", "lua scripts/build.lua"),
        ("luajit scripts/build.lua", "luajit scripts/build.lua"),
        ("fish scripts/run.fish", "fish scripts/run.fish"),
        ("Rscript scripts/plot.R", "Rscript scripts/plot.R"),
        ("ts-node scripts/run.ts", "ts-node scripts/run.ts"),
        ("tsx scripts/run.tsx", "tsx scripts/run.tsx"),
        ("pwsh scripts/run.ps1", "pwsh scripts/run.ps1"),
        ("powershell scripts/run.ps1", "powershell scripts/run.ps1"),
        ("ksh scripts/run.ksh", "ksh scripts/run.ksh"),
        ("mksh scripts/run.ksh", "mksh scripts/run.ksh"),
        ("csh scripts/run.csh", "csh scripts/run.csh"),
        ("tcsh scripts/run.csh", "tcsh scripts/run.csh"),
    ] {
        assert_eq!(bash_always_allow_prefix(command.0), Some(command.1.into()));
    }
    for command in [
        "deno eval 'print(1)'",
        "deno run",
        "deno run -A scripts/a.ts",
        "bun -e 'console.log(1)'",
    ] {
        assert_eq!(bash_always_allow_prefix(command), None, "{command}");
    }
}

#[test]
fn test_bash_prefix_runner_subcommand() {
    // A subcommand named like a destructive standalone command (cargo rm,
    // git rm) is the runner's version-controlled operation, not the standalone
    // destructive command — scope to runner+subcommand, do not refuse.
    assert_eq!(
        bash_always_allow_prefix("cargo rm unused"),
        Some("cargo rm".into())
    );
    assert_eq!(
        bash_always_allow_prefix("git rm -f file"),
        Some("git rm".into())
    );
}
