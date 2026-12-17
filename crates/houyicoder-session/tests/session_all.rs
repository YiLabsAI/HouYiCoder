//! Consolidated session-store integration tests. Each module is the original
//! test file included verbatim through a path attribute; aggregating into one
//! binary cuts the number of test binaries nextest has to launch without
//! dropping a test.

#[path = "cas_summary.rs"]
mod cas_summary;
#[path = "read_child_result.rs"]
mod read_child_result;
#[path = "sidechain_isolation.rs"]
mod sidechain_isolation;
#[path = "verify_disk.rs"]
mod verify_disk;
