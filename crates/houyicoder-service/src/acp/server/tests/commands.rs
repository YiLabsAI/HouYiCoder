//! The command palette a client reads: the native compaction command plus the
//! user-invocable skills, and the bare /compact prompt that runs compaction
//! instead of a model turn.

use super::super::commands::skill_commands;
use super::*;
use houyicoder_api::skill::{SkillDescriptor, SkillError, SkillRegistry, SkillSnapshot};

/// A registry exposing a fixed snapshot list and nothing else. The three
/// required methods answer empty so the command test exercises only the
/// user-invocable filter and the argument-hint mapping.
struct StubRegistry(Vec<SkillSnapshot>);

impl SkillRegistry for StubRegistry {
    fn list_model_invocable(&self) -> Vec<SkillDescriptor> {
        Vec::new()
    }
    fn find(&self, _name: &str) -> Option<SkillDescriptor> {
        None
    }
    fn prepare_body(
        &self,
        _name: &str,
        _args: Option<&str>,
        _session_id: Option<&str>,
    ) -> Result<String, SkillError> {
        Err(SkillError::NotFound("stub".into()))
    }
    fn list_with_origin(&self) -> Vec<SkillSnapshot> {
        self.0.clone()
    }
}

fn snapshot(name: &str, user_invocable: bool, hint: Option<&str>) -> SkillSnapshot {
    SkillSnapshot {
        descriptor: SkillDescriptor {
            name: name.into(),
            description: format!("run {name}"),
            when_to_use: None,
            argument_hint: hint.map(Into::into),
            disable_model_invocation: false,
            user_invocable,
            body_token_estimate: 10,
            allowed_tools: Vec::new(),
            allowed_mach_services: Vec::new(),
            allow_app_launch: false,
        },
        origin: "user".into(),
        usage: Default::default(),
    }
}

#[test]
fn test_skill_commands_filter() {
    let registry = StubRegistry(vec![
        snapshot("review", true, Some("<path>")),
        snapshot("internal", false, None),
    ]);
    let commands = skill_commands(&registry);
    assert_eq!(
        commands.len(),
        1,
        "only the user-invocable skill is offered"
    );
    assert_eq!(commands[0].name, "review");
    assert_eq!(commands[0].input.as_ref().unwrap().hint, "<path>");
}

#[tokio::test]
async fn test_new_session_advertises_compact() {
    let session = SessionId::new();
    let (handle, tx, mut rx) = spawn_server(
        runner_with(FakeProvider::text("ok"), ToolRegistry::new()),
        session,
    );
    let req = AcpRequest::new(1, "session/new", json!({ "cwd": "/ws", "mcpServers": [] }));
    send(&tx, &req).await;
    // The session/new response, then the available-commands notification.
    let _resp = recv(&mut rx).await;
    let commands = recv(&mut rx).await;
    assert!(
        commands.contains(r#""sessionUpdate":"available_commands_update""#),
        "{commands}"
    );
    assert!(commands.contains(r#""name":"compact""#), "{commands}");
    drop(tx);
    handle.await.expect("join").expect("clean close");
}

#[tokio::test]
async fn test_bare_compact_ends_turn() {
    let session = SessionId::new();
    let (handle, tx, mut rx) = spawn_server(
        runner_with(FakeProvider::text("model ran"), ToolRegistry::new()),
        session,
    );
    send(
        &tx,
        &AcpRequest::new(1, "session/prompt", prompt_params(session, "/compact")),
    )
    .await;
    // The echoed user message and the durable records compaction appends come
    // first; the prompt result with EndTurn is the last frame. A model run would
    // stream its reply as an agent_message_chunk, so its absence is what proves
    // the host command did not turn into a model turn.
    let mut saw_model_text = false;
    let mut reply = recv(&mut rx).await;
    while !reply.contains(r#""stopReason""#) {
        if reply.contains("agent_message_chunk") {
            saw_model_text = true;
        }
        reply = recv(&mut rx).await;
    }
    assert!(!saw_model_text, "compaction must not call the model");
    assert!(reply.contains(r#""stopReason":"end_turn""#), "{reply}");
    drop(tx);
    handle.await.expect("join").expect("clean close");
}

/// A reasoning level the active model's ladder does not carry is refused
/// while the client can still see it, rather than clamped silently, and a
/// level it does carry binds.
#[tokio::test]
async fn test_effort_not_offered_rejected() {
    let session = SessionId::new();
    let runner = Arc::new(Runner::new(
        Arc::new(SessionStore::new(Box::new(InMemoryBackend::new()))),
        Arc::new(FakeProvider::text("ok")),
        ToolRegistry::new(),
        RunnerConfig {
            model: "deepseek-v4".into(),
            instructions: "test".into(),
            max_turns: 5,
            ..RunnerConfig::default()
        },
    ));
    let adapter = Arc::new(AcpAdapter::new(
        AcpxCapabilities::default(),
        1,
        SessionLeaseStore::new(),
    ));
    let server = AcpServer::new(adapter, runner, Arc::new(DefaultModeGate::new()), session);
    let (tx, server_rx) = mpsc::channel::<String>(64);
    let (server_tx, mut rx) = mpsc::channel::<String>(64);
    let mut io = from_line_channels(server_rx, server_tx);
    let handle = tokio::spawn(async move { server.serve(&mut io).await });

    let medium = json!({
        "sessionId": session.to_string(),
        "configId": "thought_level",
        "value": "medium",
    });
    send(
        &tx,
        &AcpRequest::new(1, "session/set_config_option", medium),
    )
    .await;
    let mut reply = recv(&mut rx).await;
    while !reply.contains(r#""code":-32602"#) {
        reply = recv(&mut rx).await;
    }
    assert!(reply.contains("not offered by deepseek-v4"), "{reply}");

    let max = json!({
        "sessionId": session.to_string(),
        "configId": "thought_level",
        "value": "max",
    });
    send(&tx, &AcpRequest::new(2, "session/set_config_option", max)).await;
    let mut ok = recv(&mut rx).await;
    while !ok.contains(r#""configOptions""#) {
        ok = recv(&mut rx).await;
    }
    assert!(ok.contains(r#""currentValue":"max""#), "{ok}");
    drop(tx);
    handle.await.expect("join").expect("clean close");
}

/// The config pane advertises an active pick outside the model's ladder as the
/// current value, so selecting that same value must be accepted rather than
/// rejected as unoffered.
#[tokio::test]
async fn test_active_effort_accepted() {
    let session = SessionId::new();
    let runner = Arc::new(Runner::new(
        Arc::new(SessionStore::new(Box::new(InMemoryBackend::new()))),
        Arc::new(FakeProvider::text("ok")),
        ToolRegistry::new(),
        RunnerConfig {
            model: "deepseek-v4".into(),
            instructions: "test".into(),
            max_turns: 5,
            ..RunnerConfig::default()
        },
    ));
    runner.set_effort(Some(EffortLevel::Medium));
    let adapter = Arc::new(AcpAdapter::new(
        AcpxCapabilities::default(),
        1,
        SessionLeaseStore::new(),
    ));
    let server = AcpServer::new(adapter, runner, Arc::new(DefaultModeGate::new()), session);
    let (tx, server_rx) = mpsc::channel::<String>(64);
    let (server_tx, mut rx) = mpsc::channel::<String>(64);
    let mut io = from_line_channels(server_rx, server_tx);
    let handle = tokio::spawn(async move { server.serve(&mut io).await });

    let medium = json!({
        "sessionId": session.to_string(),
        "configId": "thought_level",
        "value": "medium",
    });
    send(
        &tx,
        &AcpRequest::new(1, "session/set_config_option", medium),
    )
    .await;
    let mut reply = recv(&mut rx).await;
    while !reply.contains(r#""configOptions""#) {
        assert!(
            !reply.contains(r#""code":-32602"#),
            "the active pick must not be refused: {reply}"
        );
        reply = recv(&mut rx).await;
    }
    assert!(reply.contains(r#""currentValue":"medium""#), "{reply}");
    drop(tx);
    handle.await.expect("join").expect("clean close");
}
