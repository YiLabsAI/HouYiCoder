//! Tool runtime ownership: the registry that dispatches tools, the capture and
//! index of stored results, the truncation marker shared with context
//! assembly, the turn listing row index, and the spawn result envelope. These
//! pieces are runtime infrastructure that concrete tools and the agent loop
//! both consume, so they live below the tool implementations instead of
//! inside them.

pub(crate) mod registry;
pub(crate) mod result_capture;
pub(crate) mod results;
pub(crate) mod spawn_result;
pub(crate) mod truncation;
pub(crate) mod turn_index;
