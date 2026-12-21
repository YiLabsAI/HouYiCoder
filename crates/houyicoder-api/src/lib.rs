//! Engine-facing port traits: the contracts the harness declares for what
//! the outside world must provide. Ports holds traits plus the default
//! launcher implementation; the composition root constructs concrete
//! implementations and injects them as trait objects.
//!
//! Allowed dependencies are the foundation crates plus tokio (the default
//! launcher spawns via tokio Command). Port signatures reference foundation
//! types; any signature needing an implementation type forces that type down
//! to the foundation first, or the trait does not enter ports.

pub mod agent_event;
pub mod background;
pub mod cache_policy;
pub mod capture;
pub mod cost_model;
pub mod hook_fire;
pub mod launcher;
pub mod memory;
pub mod path;
pub mod provider;
pub mod result_catalog;
pub mod sandbox;
pub mod session;
pub mod shell;
pub mod skill;
pub mod spawn;
pub mod tool;
pub mod trust;
pub mod undo;
