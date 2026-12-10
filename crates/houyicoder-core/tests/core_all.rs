//! Consolidated contract and end-to-end suites for this crate. Each module is
//! the original test file included verbatim through a path attribute;
//! aggregating into one binary cuts the number of test binaries nextest has to
//! launch without dropping a test. The reward baseline and the recall
//! benchmark keep their own targets so the verify filter can exclude them by
//! name and a benchmark run can select either alone.
//! An included module is private to this binary, so an unused item inside one
//! warns where the same item at a test-file root did not.

#[path = "assembly_baseline.rs"]
mod assembly_baseline;
#[path = "budget_pressure_gate.rs"]
mod budget_pressure_gate;
#[path = "cache_prefix_reuse.rs"]
mod cache_prefix_reuse;
#[path = "cas_records.rs"]
mod cas_records;
#[path = "compaction_pipeline.rs"]
mod compaction_pipeline;
#[path = "concurrent_snapshots.rs"]
mod concurrent_snapshots;
#[path = "context_scaling.rs"]
mod context_scaling;
#[cfg(unix)]
#[path = "grep_subprocess.rs"]
mod grep_subprocess;
#[path = "loop_with_sandbox.rs"]
mod loop_with_sandbox;
#[path = "memory_loop.rs"]
mod memory_loop;
#[path = "model_call_timing.rs"]
mod model_call_timing;
#[path = "observability_loop.rs"]
mod observability_loop;
#[path = "recall_quality.rs"]
mod recall_quality;
#[path = "result_recall.rs"]
mod result_recall;
#[path = "resume_parked_session.rs"]
mod resume_parked_session;
#[path = "runner_assembly.rs"]
mod runner_assembly;
#[path = "tools_with_sandbox.rs"]
mod tools_with_sandbox;
