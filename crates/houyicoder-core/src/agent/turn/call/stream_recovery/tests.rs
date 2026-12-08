//! Tests for the stall recovery decision. No visible body re-opens while
//! attempts remain, a visible body resumes as a length cut while length retries
//! remain, and either exhausts to fatal.

use super::{StreamRecovery, stall_recovery};

#[test]
fn test_stall_no_body() {
    assert_eq!(
        stall_recovery(false, 0, 3, 0, 3),
        StreamRecovery::Reopen,
        "no body and attempts left re-opens"
    );
    assert_eq!(
        stall_recovery(false, 2, 3, 0, 3),
        StreamRecovery::Fatal,
        "no body and the last attempt in hand is fatal"
    );
}

#[test]
fn test_stall_with_body() {
    assert_eq!(
        stall_recovery(true, 0, 3, 0, 3),
        StreamRecovery::ResumeLength,
        "a body present with length retries left resumes"
    );
    assert_eq!(
        stall_recovery(true, 0, 3, 3, 3),
        StreamRecovery::Fatal,
        "a body present with no length retries left is fatal"
    );
}
