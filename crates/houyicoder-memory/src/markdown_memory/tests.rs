//! The markdown memory provider's suites, split by behavior: ranking and
//! writes, the delete paths, the scope dimension, memory lifecycle operations,
//! and the derived-index health checks.

mod archive;
mod delete;
mod index_health;
mod lifecycle;
mod ranking;
mod scope;
mod secret;
