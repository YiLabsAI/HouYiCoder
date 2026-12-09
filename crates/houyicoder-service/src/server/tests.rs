//! Tests for the server module.

mod ask_rule;
mod child_ask_replay;
mod close_policy;
mod connection_failure;
mod git_subcommands;
pub(super) mod notice_log;
mod notification_drain;
mod resumed_ask;

pub(super) use notice_log::NoticeLog;
