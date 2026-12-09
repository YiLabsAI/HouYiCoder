//! Tests for the folded history and its assembly cache.

use super::*;

fn event(text: &str) -> SessionLogEntry {
    SessionLogEntry {
        id: EventId::new(),
        session: SessionId::new(),
        ts: 0,
        prev_hash: None,
        event: SessionEvent::UserInput {
            text: text.to_string(),
        },
    }
}

/// A clear starts a new epoch: the assembly it holds is empty, so the bytes
/// the old epoch charged must not carry over and trip the cache budget.
#[test]
fn test_restart_resets_assembly_bytes() {
    let mut history = RestoredHistory::new(usize::MAX, None);
    history.assembly_budget = 4_096;
    history.push(event(&"a".repeat(8_000)));
    assert!(
        !history.assembly_complete,
        "the first epoch exceeded its budget"
    );

    history.restart_epoch(0);
    assert_eq!(history.assembly_bytes, 0, "the new epoch starts empty");
    assert!(history.assembly_complete, "and its assembly is trusted");
    history.push(event(&"b".repeat(100)));
    assert!(
        history.assembly_complete,
        "a small new epoch fits the budget"
    );
    assert_eq!(history.assembly.len(), 1);
}
