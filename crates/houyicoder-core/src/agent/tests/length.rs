//! Length-truncation recovery tests. The drive loop's finish_reason
//! "length" path: resume-direct recovery (bounded), exhaustion marker,
//! and the no-answer (reasoning-only) note.

use super::runner_with;
use super::*;
use futures::stream::iter;
use futures::stream::pending;
use houyicoder_context::SessionEvent;
use houyicoder_context::TruncationSignal;
use houyicoder_protocol::llm::CompletionRequest;
use houyicoder_protocol::llm::LlmEvent;
use houyicoder_protocol::llm::ModelCapabilities;
use houyicoder_protocol::llm::ProviderError;
use std::sync::Mutex;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;
use std::time::Duration;
use tokio::sync::Notify;
use tokio::time::timeout;

/// A provider whose stream emits the given LlmEvents then ends, so a run can
/// complete against a raw event sequence. Used to inject a finish_reason the
/// canned stream path always emits as stop (e.g. length truncation).
struct RawProvider {
    events: Vec<LlmEvent>,
}

impl RawProvider {
    fn new(events: Vec<LlmEvent>) -> Self {
        Self { events }
    }
}

impl ModelProvider for RawProvider {
    fn complete(
        &self,
        _req: CompletionRequest,
    ) -> houyicoder_async::PFut<'_, Result<CompletionResponse, ProviderError>> {
        Box::pin(async {
            Ok(CompletionResponse {
                output: vec![],
                usage: Usage::default(),
                model: "test".into(),
                finish_reason: None,
            })
        })
    }
    fn capabilities(&self) -> ModelCapabilities {
        ModelCapabilities::default()
    }
    fn stream(
        &self,
        _req: CompletionRequest,
    ) -> houyicoder_async::PStream<'_, Result<LlmEvent, ProviderError>> {
        Box::pin(iter(self.events.clone().into_iter().map(Ok)))
    }
}

/// A provider that pops a different raw event sequence per stream call (last
/// script repeats). Lets a test script a length-cut on call 1 then a natural
/// stop on call 2 to exercise the resume-direct recovery loop end-to-end.
pub(crate) struct ScriptRawProvider {
    scripts: Mutex<Vec<Vec<LlmEvent>>>,
    next: AtomicUsize,
}

impl ScriptRawProvider {
    pub(crate) fn new(scripts: Vec<Vec<LlmEvent>>) -> Self {
        Self {
            scripts: Mutex::new(scripts),
            next: AtomicUsize::new(0),
        }
    }
}

impl ModelProvider for ScriptRawProvider {
    fn complete(
        &self,
        _req: CompletionRequest,
    ) -> houyicoder_async::PFut<'_, Result<CompletionResponse, ProviderError>> {
        Box::pin(async {
            Ok(CompletionResponse {
                output: vec![],
                usage: Usage::default(),
                model: "test".into(),
                finish_reason: None,
            })
        })
    }
    fn capabilities(&self) -> ModelCapabilities {
        ModelCapabilities::default()
    }
    fn stream(
        &self,
        _req: CompletionRequest,
    ) -> houyicoder_async::PStream<'_, Result<LlmEvent, ProviderError>> {
        let idx = self.next.fetch_add(1, Ordering::Relaxed);
        let events = {
            let guard = self.scripts.lock().expect("script mutex");
            // Last script repeats so an under-scripted test fails bounded,
            // not with an empty stream.
            guard[idx.min(guard.len() - 1)].clone()
        };
        Box::pin(iter(events.into_iter().map(Ok)))
    }
}

#[tokio::test]
async fn test_max_tokens_alias_recovers() {
    // A provider that spells the cap-cut finish reason max_tokens (the
    // Anthropic dialect) instead of length must trigger the same recovery:
    // partial + nudge + continuation, no truncation marker (bug-log #29 —
    // the unnormalized alias silently disabled recovery and the reply
    // rendered cut mid-sentence).
    let p = Arc::new(ScriptRawProvider::new(vec![
        vec![
            LlmEvent::StepStart { index: 0 },
            LlmEvent::TextStart { id: "t1".into() },
            LlmEvent::TextDelta {
                id: "t1".into(),
                text: "partial".into(),
            },
            LlmEvent::TextEnd { id: "t1".into() },
            LlmEvent::Finish {
                reason: "max_tokens".into(),
                usage: None,
            },
        ],
        vec![
            LlmEvent::StepStart { index: 0 },
            LlmEvent::TextStart { id: "t2".into() },
            LlmEvent::TextDelta {
                id: "t2".into(),
                text: " continued".into(),
            },
            LlmEvent::TextEnd { id: "t2".into() },
            LlmEvent::Finish {
                reason: "end_turn".into(),
                usage: None,
            },
        ],
    ]));
    let runner = runner_with(p, ToolRegistry::new());
    let session = SessionId::new();
    let result = runner.run(session, "hi".into()).await.expect("run");
    let text = match result.outcome {
        RunOutcome::FinalOutput(t) => t,
        _ => panic!("expected final output, got {:?}", result.outcome),
    };
    assert_eq!(text, " continued", "recovery must fire on max_tokens");
    assert!(
        !text.contains("truncated at the token cap"),
        "no marker when recovery succeeded, got: {text}"
    );
}

#[tokio::test]
async fn test_length_recovery_resumes_completes() {
    // Call 1: the model streams a partial reply then hits the token cap
    // (finish_reason length). The drive loop must append the partial + a
    // resume-direct nudge, then re-call. Call 2: the model continues with a
    // natural stop. The session must hold partial + nudge + continuation,
    // the nudge must NOT surface as a readable transcript line, and the final
    // output must be the continuation with NO truncation marker (recovery
    // succeeded, so the notice is withheld).
    let p = Arc::new(ScriptRawProvider::new(vec![
        vec![
            LlmEvent::StepStart { index: 0 },
            LlmEvent::TextStart { id: "t1".into() },
            LlmEvent::TextDelta {
                id: "t1".into(),
                text: "partial".into(),
            },
            LlmEvent::TextEnd { id: "t1".into() },
            LlmEvent::Finish {
                reason: "length".into(),
                usage: None,
            },
        ],
        vec![
            LlmEvent::StepStart { index: 0 },
            LlmEvent::TextStart { id: "t2".into() },
            LlmEvent::TextDelta {
                id: "t2".into(),
                text: " continued".into(),
            },
            LlmEvent::TextEnd { id: "t2".into() },
            LlmEvent::Finish {
                reason: "stop".into(),
                usage: None,
            },
        ],
    ]));
    let runner = runner_with(p, ToolRegistry::new());
    let session = SessionId::new();
    let result = runner.run(session, "hi".into()).await.expect("run");
    // Recovery succeeded: the final output is the continuation, with no
    // truncation marker (the notice is withheld while recovery can succeed).
    let text = match result.outcome {
        RunOutcome::FinalOutput(t) => t,
        _ => panic!("expected final output, got {:?}", result.outcome),
    };
    assert_eq!(text, " continued");
    assert!(
        !text.contains("truncated at the token cap"),
        "no marker when recovery succeeded, got: {text}"
    );
    // The session holds the partial, a resume nudge (MetaUser, not UserInput),
    // and the continuation. The nudge must be MetaUser so it never surfaces as
    // a readable transcript line.
    let replay = runner.store().replay(session).await.expect("replay");
    let mut kinds = replay.iter().map(|e| &e.event);
    let has_partial = kinds
        .by_ref()
        .any(|k| matches!(k, SessionEvent::AssistantMessage { text, .. } if text == "partial"));
    let has_nudge = kinds.by_ref().any(|k| {
        matches!(
            k,
            SessionEvent::MetaUser { text } if text.contains("Resume directly")
        )
    });
    let has_continuation = kinds.any(|k| {
        matches!(
            k,
            SessionEvent::AssistantMessage { text, .. } if text == " continued"
        )
    });
    assert!(has_partial, "partial assistant message must persist");
    assert!(has_nudge, "resume nudge (MetaUser) must be in the log");
    assert!(has_continuation, "continuation must persist");
    // The nudge is MetaUser, never UserInput — so the host skips it in the
    // readable transcript.
    let leak = replay.iter().any(|e| {
        matches!(&e.event, SessionEvent::UserInput { text } if text.contains("Resume directly"))
    });
    assert!(!leak, "nudge must be MetaUser, not a readable UserInput");
    // Bounded: exactly 2 provider calls (1 partial + 1 continuation).
    assert_eq!(
        result.turns, 1,
        "recovery happens within one turn, not extra turns"
    );
}

#[tokio::test]
async fn test_reasoning_cut_asks_answer() {
    // A cut that spent its whole budget on reasoning with no visible body is
    // not a mid-thought cut, because the model cannot see its own reasoning
    // next time, so a resume-mid-thought nudge sends it to re-derive from
    // scratch. The drive loop must detect the reasoning-only cut and append
    // the converge nudge instead. The continuation then answers, so the turn
    // completes.
    let p = Arc::new(ScriptRawProvider::new(vec![
        vec![
            LlmEvent::StepStart { index: 0 },
            LlmEvent::ReasoningStart { id: "r1".into() },
            LlmEvent::ReasoningDelta {
                id: "r1".into(),
                text: "thinking hard about the answer".into(),
            },
            LlmEvent::ReasoningEnd { id: "r1".into() },
            LlmEvent::Finish {
                reason: "length".into(),
                usage: None,
            },
        ],
        vec![
            LlmEvent::StepStart { index: 0 },
            LlmEvent::TextStart { id: "t2".into() },
            LlmEvent::TextDelta {
                id: "t2".into(),
                text: "the answer".into(),
            },
            LlmEvent::TextEnd { id: "t2".into() },
            LlmEvent::Finish {
                reason: "stop".into(),
                usage: None,
            },
        ],
    ]));
    let runner = runner_with(p, ToolRegistry::new());
    let session = SessionId::new();
    runner.run(session, "hi".into()).await.expect("run");
    let replay = runner.store().replay(session).await.expect("replay");
    let nudge = replay
        .iter()
        .find_map(|e| match &e.event {
            SessionEvent::MetaUser { text } if text.contains("internal reasoning") => {
                Some(text.clone())
            }
            _ => None,
        })
        .expect("a reasoning-only cut must append a converge nudge");
    assert!(
        nudge.contains("conclusion"),
        "the reasoning-only nudge asks the model to converge: {nudge}"
    );
    assert!(
        !nudge.contains("Pick up mid-thought"),
        "a thought the model cannot see must not be resumed mid-thought: {nudge}"
    );
}

#[tokio::test]
async fn test_recovery_counts_both_calls() {
    // A recovery run charges the endpoint for the cut call and the re-call. The
    // session tally must cover both, the same set the per-model rows and the
    // durable records a reopened session is seeded from already carry. A tally
    // over the terminal call alone would hide retry waste in the session that
    // spent it, and a session reopened from that log would report more than the
    // run that wrote it.
    let p = Arc::new(ScriptRawProvider::new(vec![
        vec![
            LlmEvent::StepStart { index: 0 },
            LlmEvent::TextStart { id: "t1".into() },
            LlmEvent::TextDelta {
                id: "t1".into(),
                text: "partial".into(),
            },
            LlmEvent::TextEnd { id: "t1".into() },
            LlmEvent::Finish {
                reason: "length".into(),
                usage: Some(Usage {
                    input_tokens: 1_000,
                    output_tokens: 500,
                    cache_read_input_tokens: 800,
                    ..Default::default()
                }),
            },
        ],
        vec![
            LlmEvent::StepStart { index: 0 },
            LlmEvent::TextStart { id: "t2".into() },
            LlmEvent::TextDelta {
                id: "t2".into(),
                text: " continued".into(),
            },
            LlmEvent::TextEnd { id: "t2".into() },
            LlmEvent::Finish {
                reason: "stop".into(),
                usage: Some(Usage {
                    input_tokens: 4_000,
                    output_tokens: 600,
                    cache_read_input_tokens: 3_500,
                    ..Default::default()
                }),
            },
        ],
    ]));
    let runner = runner_with(p, ToolRegistry::new());
    let session = SessionId::new();
    let result = runner.run(session, "hi".into()).await.expect("run");
    let tally = runner.status_snapshot().cumulative_usage;
    let expected = (5_000, 1_100, 4_300);
    assert_eq!(
        (
            tally.input_tokens,
            tally.output_tokens,
            tally.cache_read_input_tokens
        ),
        expected,
        "the tally covers the cut call and the re-call"
    );
    assert_eq!(
        (
            result.usage.input_tokens,
            result.usage.output_tokens,
            result.usage.cache_read_input_tokens
        ),
        expected,
        "the run reports the same calls the tally does, retry included"
    );
}

/// A provider whose first call ends at the output cap and whose re-call never
/// yields again, signalling once that re-call is live so a test can cancel the
/// turn while it is still in flight.
struct CutThenHangingProvider {
    cut: Vec<LlmEvent>,
    calls: AtomicUsize,
    /// Fires when the re-call's stream has started.
    entered: Notify,
}

impl CutThenHangingProvider {
    fn new(cut: Vec<LlmEvent>) -> Self {
        Self {
            cut,
            calls: AtomicUsize::new(0),
            entered: Notify::new(),
        }
    }
}

impl ModelProvider for CutThenHangingProvider {
    fn complete(
        &self,
        _req: CompletionRequest,
    ) -> houyicoder_async::PFut<'_, Result<CompletionResponse, ProviderError>> {
        Box::pin(async {
            Ok(CompletionResponse {
                output: vec![],
                usage: Usage::default(),
                model: "test".into(),
                finish_reason: None,
            })
        })
    }
    fn capabilities(&self) -> ModelCapabilities {
        ModelCapabilities::default()
    }
    fn stream(
        &self,
        _req: CompletionRequest,
    ) -> houyicoder_async::PStream<'_, Result<LlmEvent, ProviderError>> {
        match self.calls.fetch_add(1, Ordering::SeqCst) {
            0 => Box::pin(iter(self.cut.clone().into_iter().map(Ok))),
            1 => {
                self.entered.notify_one();
                Box::pin(pending())
            }
            // The turn after the aborted one answers so the run can finish.
            _ => {
                let events = vec![
                    LlmEvent::StepStart { index: 0 },
                    LlmEvent::TextStart { id: "t9".into() },
                    LlmEvent::TextDelta {
                        id: "t9".into(),
                        text: "done".into(),
                    },
                    LlmEvent::TextEnd { id: "t9".into() },
                    LlmEvent::Finish {
                        reason: "stop".into(),
                        usage: Some(Usage {
                            input_tokens: 200,
                            output_tokens: 20,
                            ..Default::default()
                        }),
                    },
                ];
                Box::pin(iter(events.into_iter().map(Ok)))
            }
        }
    }
}

#[tokio::test]
async fn test_abort_keeps_recovery_usage() {
    // The endpoint bills the cut call before the re-call is aborted, so that
    // cost must reach both totals even though the aborted turn ends with no
    // response. A turn that folded nothing when it recorded nothing would drop
    // a charge the endpoint made.
    let cut = vec![
        LlmEvent::StepStart { index: 0 },
        LlmEvent::TextStart { id: "t1".into() },
        LlmEvent::TextDelta {
            id: "t1".into(),
            text: "partial".into(),
        },
        LlmEvent::TextEnd { id: "t1".into() },
        LlmEvent::Finish {
            reason: "length".into(),
            usage: Some(Usage {
                input_tokens: 1_000,
                output_tokens: 500,
                cache_read_input_tokens: 800,
                ..Default::default()
            }),
        },
    ];
    let p = Arc::new(CutThenHangingProvider::new(cut));
    let runner = Arc::new(runner_with(p.clone(), ToolRegistry::new()));
    let session = SessionId::new();
    let r = runner.clone();
    let task = tokio::spawn(async move { r.run(session, "hi".into()).await });
    // The re-call is live and hanging: abort the turn, not the run.
    p.entered.notified().await;
    runner.cancel_turn();
    let result = timeout(Duration::from_secs(3), task)
        .await
        .expect("run resolved within 3s after the per-turn abort")
        .expect("run task")
        .expect("run ok");
    let tally = runner.status_snapshot().cumulative_usage;
    let expected = (1_200, 520, 800);
    assert_eq!(
        (
            tally.input_tokens,
            tally.output_tokens,
            tally.cache_read_input_tokens
        ),
        expected,
        "the aborted turn keeps the cut call it was billed for"
    );
    assert_eq!(
        (
            result.usage.input_tokens,
            result.usage.output_tokens,
            result.usage.cache_read_input_tokens
        ),
        expected,
        "the run reports the same calls the tally does"
    );
    let events = runner.store().replay(session).await.expect("replay");
    let aborted = events
        .iter()
        .filter(|e| matches!(e.event, SessionEvent::TurnAborted { .. }))
        .count();
    assert_eq!(aborted, 1, "the aborted turn left its marker");
}

#[tokio::test]
async fn test_stop_finish_no_recovery() {
    // A natural stop finish must NOT trigger recovery: no nudge appended, the
    // reply returns directly. Guards against the recovery loop firing on
    // every turn.
    let p = Arc::new(RawProvider::new(vec![
        LlmEvent::StepStart { index: 0 },
        LlmEvent::TextStart { id: "t1".into() },
        LlmEvent::TextDelta {
            id: "t1".into(),
            text: "a complete reply".into(),
        },
        LlmEvent::TextEnd { id: "t1".into() },
        LlmEvent::Finish {
            reason: "stop".into(),
            usage: None,
        },
    ]));
    let runner = runner_with(p, ToolRegistry::new());
    let session = SessionId::new();
    let result = runner.run(session, "hi".into()).await.expect("run");
    let text = match result.outcome {
        RunOutcome::FinalOutput(t) => t,
        _ => panic!("expected final output, got {:?}", result.outcome),
    };
    assert_eq!(text, "a complete reply");
    assert!(
        !text.contains("truncated"),
        "stop finish must not surface a truncation marker: {text}"
    );
    let replay = runner.store().replay(session).await.expect("replay");
    let has_nudge = replay.iter().any(
        |e| matches!(&e.event, SessionEvent::MetaUser { text } if text.contains("Resume directly")),
    );
    assert!(!has_nudge, "stop finish must not append a resume nudge");
}

#[tokio::test]
async fn test_silent_trunc_recovers() {
    // A proxy cuts the stream at the token cap but signals "stop" instead of
    // "length". The silent-truncation heuristic must catch this via two
    // signals: output_tokens at the cap (token-cap proximity) and an odd
    // triple-backtick count (open code fence). Either suffices; both fire
    // here. The heuristic synthesizes "length" so the existing resume loop
    // appends the partial + nudge and re-calls. Call 2 is a clean stop with
    // low tokens and an even fence count — no synthesis, natural end.
    let p = Arc::new(ScriptRawProvider::new(vec![
        vec![
            LlmEvent::StepStart { index: 0 },
            LlmEvent::TextStart { id: "t1".into() },
            LlmEvent::TextDelta {
                id: "t1".into(),
                text: "```rust\nfn main() {".into(),
            },
            LlmEvent::TextEnd { id: "t1".into() },
            LlmEvent::Finish {
                reason: "stop".into(),
                usage: Some(Usage {
                    output_tokens: 8_000,
                    ..Default::default()
                }),
            },
        ],
        vec![
            LlmEvent::StepStart { index: 0 },
            LlmEvent::TextStart { id: "t2".into() },
            LlmEvent::TextDelta {
                id: "t2".into(),
                text: " continued".into(),
            },
            LlmEvent::TextEnd { id: "t2".into() },
            LlmEvent::Finish {
                reason: "stop".into(),
                usage: Some(Usage {
                    output_tokens: 10,
                    ..Default::default()
                }),
            },
        ],
    ]));
    let runner = runner_with(p, ToolRegistry::new());
    let session = SessionId::new();
    let result = runner.run(session, "hi".into()).await.expect("run");
    let text = match result.outcome {
        RunOutcome::FinalOutput(t) => t,
        _ => panic!("expected final output, got {:?}", result.outcome),
    };
    assert_eq!(text, " continued");
    assert!(
        !text.contains("truncated at the token cap"),
        "recovery succeeded, no marker expected, got: {text}"
    );
    let replay = runner.store().replay(session).await.expect("replay");
    let has_partial = replay.iter().any(|e| {
        matches!(
            &e.event,
            SessionEvent::AssistantMessage { text, .. } if text.contains("fn main")
        )
    });
    let has_nudge = replay.iter().any(|e| {
        matches!(
            &e.event,
            SessionEvent::MetaUser { text } if text.contains("Resume directly")
        )
    });
    let has_continuation = replay.iter().any(|e| {
        matches!(
            &e.event,
            SessionEvent::AssistantMessage { text, .. } if text == " continued"
        )
    });
    assert!(has_partial, "partial assistant message must persist");
    assert!(has_nudge, "resume nudge must be in the log");
    assert!(has_continuation, "continuation must persist");
}

#[tokio::test]
async fn test_stop_clean_skips_recovery() {
    // A clean stop with low output tokens and an even fence count must NOT
    // trigger the silent-truncation heuristic. No nudge appended, the reply
    // returns directly. Guards against false-positive recovery on every
    // normal turn.
    let p = Arc::new(RawProvider::new(vec![
        LlmEvent::StepStart { index: 0 },
        LlmEvent::TextStart { id: "t1".into() },
        LlmEvent::TextDelta {
            id: "t1".into(),
            text: "a complete reply".into(),
        },
        LlmEvent::TextEnd { id: "t1".into() },
        LlmEvent::Finish {
            reason: "stop".into(),
            usage: Some(Usage {
                output_tokens: 10,
                ..Default::default()
            }),
        },
    ]));
    let runner = runner_with(p, ToolRegistry::new());
    let session = SessionId::new();
    let result = runner.run(session, "hi".into()).await.expect("run");
    let text = match result.outcome {
        RunOutcome::FinalOutput(t) => t,
        _ => panic!("expected final output, got {:?}", result.outcome),
    };
    assert_eq!(text, "a complete reply");
    assert!(
        !text.contains("truncated"),
        "clean stop must not surface a marker: {text}"
    );
    let replay = runner.store().replay(session).await.expect("replay");
    let has_nudge = replay.iter().any(
        |e| matches!(&e.event, SessionEvent::MetaUser { text } if text.contains("Resume directly")),
    );
    assert!(!has_nudge, "clean stop must not append a resume nudge");
}

#[tokio::test]
async fn test_length_finish_truncation_marker() {
    // A length finish_reason means the provider cut the reply at the token
    // cap mid-sentence. The fold must append a visible marker so the cut is
    // not silent -- the caller cannot otherwise tell length from stop, so a
    // truncated reply would read as a complete one.
    let p = Arc::new(RawProvider::new(vec![
        LlmEvent::StepStart { index: 0 },
        LlmEvent::TextStart { id: "t1".into() },
        LlmEvent::TextDelta {
            id: "t1".into(),
            text: "partial reply cut short".into(),
        },
        LlmEvent::TextEnd { id: "t1".into() },
        LlmEvent::Finish {
            reason: "length".into(),
            usage: None,
        },
    ]));
    let runner = runner_with(p, ToolRegistry::new());
    let session = SessionId::new();
    let result = runner.run(session, "hi".into()).await.expect("run");
    let text = match result.outcome {
        RunOutcome::FinalOutput(t) => t,
        _ => panic!("expected final output, got {:?}", result.outcome),
    };
    assert!(
        text.contains("truncated at the token cap"),
        "length finish must surface a truncation marker, got: {text}"
    );
    assert!(
        text.contains("partial reply cut short"),
        "the streamed text must precede the marker, got: {text}"
    );
}

#[tokio::test]
async fn test_length_finish_surfaces_note() {
    // finish_reason length with NO visible answer: reasoning (or the model
    // itself) consumed the budget before any content landed. The fold must
    // surface a note rather than return an empty FinalOutput that reads as a
    // complete (if terse) reply.
    let p = Arc::new(RawProvider::new(vec![
        LlmEvent::StepStart { index: 0 },
        LlmEvent::ReasoningStart { id: "r1".into() },
        LlmEvent::ReasoningDelta {
            id: "r1".into(),
            text: "thinking hard about the answer".into(),
        },
        LlmEvent::ReasoningEnd { id: "r1".into() },
        LlmEvent::Finish {
            reason: "length".into(),
            usage: None,
        },
    ]));
    let runner = runner_with(p, ToolRegistry::new());
    let session = SessionId::new();
    let result = runner.run(session, "hi".into()).await.expect("run");
    let text = match result.outcome {
        RunOutcome::FinalOutput(t) => t,
        _ => panic!("expected final output, got {:?}", result.outcome),
    };
    assert!(
        !text.is_empty(),
        "length finish with no answer must surface a note, not an empty reply"
    );
    assert!(
        text.contains("token cap"),
        "the no-answer note must mention the token cap, got: {text}"
    );
}

#[tokio::test]
async fn test_stop_reply_skips_recovery() {
    // A short reply that finishes "stop" with no server-reported usage must
    // NOT synthesize a length cut: the shared Tokenizer fallback counts the
    // short text, finds it well under the cap, and the run completes normally.
    // Guards against a regression that false-fires recovery on every short
    // reply when the proxy omits usage (the path the silent-truncation
    // heuristic's else branch covers).
    let p = Arc::new(ScriptRawProvider::new(vec![vec![
        LlmEvent::StepStart { index: 0 },
        LlmEvent::TextStart { id: "t1".into() },
        LlmEvent::TextDelta {
            id: "t1".into(),
            text: "a short reply".into(),
        },
        LlmEvent::TextEnd { id: "t1".into() },
        LlmEvent::Finish {
            reason: "stop".into(),
            usage: None,
        },
    ]]));
    let runner = runner_with(p, ToolRegistry::new());
    let session = SessionId::new();
    let result = runner.run(session, "hi".into()).await.expect("run");
    let text = match result.outcome {
        RunOutcome::FinalOutput(t) => t,
        _ => panic!("expected final output, got {:?}", result.outcome),
    };
    assert_eq!(text, "a short reply");
    assert!(
        !text.contains("truncated"),
        "no truncation marker on a short stop reply: {text}"
    );
}

#[tokio::test]
async fn test_recovery_verdict_preserves_dialect() {
    // The verdict's raw_finish_reason must carry the provider's original
    // dialect (max_tokens) before normalization, while normalized_reason
    // carries the flattened form (length) the loop keys on. Recovery fires
    // on call 1 (recovery_fired true, recovery_attempts 1); call 2 is a clean
    // stop (recovery_fired false). Two verdicts in the replay.
    let p = Arc::new(ScriptRawProvider::new(vec![
        vec![
            LlmEvent::StepStart { index: 0 },
            LlmEvent::TextStart { id: "t1".into() },
            LlmEvent::TextDelta {
                id: "t1".into(),
                text: "partial".into(),
            },
            LlmEvent::TextEnd { id: "t1".into() },
            LlmEvent::Finish {
                reason: "max_tokens".into(),
                usage: None,
            },
        ],
        vec![
            LlmEvent::StepStart { index: 0 },
            LlmEvent::TextStart { id: "t2".into() },
            LlmEvent::TextDelta {
                id: "t2".into(),
                text: " continued".into(),
            },
            LlmEvent::TextEnd { id: "t2".into() },
            LlmEvent::Finish {
                reason: "end_turn".into(),
                usage: None,
            },
        ],
    ]));
    let runner = runner_with(p, ToolRegistry::new());
    let session = SessionId::new();
    runner.run(session, "hi".into()).await.expect("run");
    let replay = runner.store().replay(session).await.expect("replay");
    let verdicts: Vec<&SessionEvent> = replay
        .iter()
        .map(|e| &e.event)
        .filter(|k| matches!(k, SessionEvent::TruncationVerdict { .. }))
        .collect();
    assert_eq!(verdicts.len(), 2, "one verdict per recovery + final turn");
    // First verdict: recovery fired, raw dialect preserved.
    let first = verdicts[0];
    let (raw, norm, fired, attempts) = match first {
        SessionEvent::TruncationVerdict {
            raw_finish_reason,
            normalized_reason,
            recovery_fired,
            recovery_attempts,
            ..
        } => (
            raw_finish_reason.as_deref(),
            normalized_reason.as_deref(),
            *recovery_fired,
            *recovery_attempts,
        ),
        _ => unreachable!(),
    };
    assert_eq!(
        raw,
        Some("max_tokens"),
        "raw dialect must survive normalize"
    );
    assert_eq!(norm, Some("length"), "normalized is the flattened form");
    assert!(fired, "first verdict records a recovery that fired");
    assert_eq!(attempts, 1, "first recovery attempt is 1");
    // Second verdict: clean success, no recovery, raw stop preserved.
    let second = verdicts[1];
    let (raw, norm, fired, signal) = match second {
        SessionEvent::TruncationVerdict {
            raw_finish_reason,
            normalized_reason,
            recovery_fired,
            signal,
            ..
        } => (
            raw_finish_reason.as_deref(),
            normalized_reason.as_deref(),
            *recovery_fired,
            *signal,
        ),
        _ => unreachable!(),
    };
    assert_eq!(
        raw,
        Some("end_turn"),
        "final verdict raw is the stop dialect"
    );
    assert_eq!(norm, Some("end_turn"), "no normalization on a stop reason");
    assert!(!fired, "final verdict is terminal, not a recovery");
    assert_eq!(signal, TruncationSignal::None, "no signal on a clean stop");
}

#[tokio::test]
async fn test_stop_verdict_signals_none() {
    // A clean stop with low tokens must emit exactly one verdict with no
    // signal and recovery_fired false. Guards against false-positive signal
    // classification on every normal turn.
    let p = Arc::new(RawProvider::new(vec![
        LlmEvent::StepStart { index: 0 },
        LlmEvent::TextStart { id: "t1".into() },
        LlmEvent::TextDelta {
            id: "t1".into(),
            text: "a complete reply".into(),
        },
        LlmEvent::TextEnd { id: "t1".into() },
        LlmEvent::Finish {
            reason: "stop".into(),
            usage: Some(Usage {
                output_tokens: 10,
                ..Default::default()
            }),
        },
    ]));
    let runner = runner_with(p, ToolRegistry::new());
    let session = SessionId::new();
    runner.run(session, "hi".into()).await.expect("run");
    let replay = runner.store().replay(session).await.expect("replay");
    let verdicts: Vec<&SessionEvent> = replay
        .iter()
        .map(|e| &e.event)
        .filter(|k| matches!(k, SessionEvent::TruncationVerdict { .. }))
        .collect();
    assert_eq!(verdicts.len(), 1, "exactly one verdict on a clean turn");
    let (signal, fired) = match verdicts[0] {
        SessionEvent::TruncationVerdict {
            signal,
            recovery_fired,
            ..
        } => (*signal, *recovery_fired),
        _ => unreachable!(),
    };
    assert_eq!(signal, TruncationSignal::None, "no signal on clean stop");
    assert!(!fired, "clean stop is terminal, not a recovery");
}

#[tokio::test]
async fn test_verdict_records_truncation_signal() {
    // A proxy that cuts at the cap but signals stop must emit a verdict
    // whose signal is ServerUsageNearCap (the server-reported count reached
    // the cap). The raw finish_reason stays stop (the proxy's dialect),
    // the normalized becomes length (synthesized), and recovery fires.
    let p = Arc::new(ScriptRawProvider::new(vec![
        vec![
            LlmEvent::StepStart { index: 0 },
            LlmEvent::TextStart { id: "t1".into() },
            LlmEvent::TextDelta {
                id: "t1".into(),
                text: "```rust\nfn main() {".into(),
            },
            LlmEvent::TextEnd { id: "t1".into() },
            LlmEvent::Finish {
                reason: "stop".into(),
                usage: Some(Usage {
                    output_tokens: 8_000,
                    ..Default::default()
                }),
            },
        ],
        vec![
            LlmEvent::StepStart { index: 0 },
            LlmEvent::TextStart { id: "t2".into() },
            LlmEvent::TextDelta {
                id: "t2".into(),
                text: " continued".into(),
            },
            LlmEvent::TextEnd { id: "t2".into() },
            LlmEvent::Finish {
                reason: "stop".into(),
                usage: Some(Usage {
                    output_tokens: 10,
                    ..Default::default()
                }),
            },
        ],
    ]));
    let runner = runner_with(p, ToolRegistry::new());
    let session = SessionId::new();
    runner.run(session, "hi".into()).await.expect("run");
    let replay = runner.store().replay(session).await.expect("replay");
    let verdicts: Vec<&SessionEvent> = replay
        .iter()
        .map(|e| &e.event)
        .filter(|k| matches!(k, SessionEvent::TruncationVerdict { .. }))
        .collect();
    assert_eq!(verdicts.len(), 2, "recovery verdict + final verdict");
    let first = verdicts[0];
    let (raw, norm, signal, server_tokens, fired) = match first {
        SessionEvent::TruncationVerdict {
            raw_finish_reason,
            normalized_reason,
            signal,
            server_output_tokens,
            recovery_fired,
            ..
        } => (
            raw_finish_reason.as_deref(),
            normalized_reason.as_deref(),
            *signal,
            *server_output_tokens,
            *recovery_fired,
        ),
        _ => unreachable!(),
    };
    assert_eq!(raw, Some("stop"), "raw is the proxy dialect");
    assert_eq!(norm, Some("length"), "normalized is the synthesized length");
    assert_eq!(
        signal,
        TruncationSignal::ServerUsageNearCap,
        "server usage near cap detected"
    );
    assert_eq!(server_tokens, 8_000, "server-reported count preserved");
    assert!(fired, "recovery fired on the silent truncation");
}
