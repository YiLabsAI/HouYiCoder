//! Frame-level byte staging for the terminal stream.
//!
//! Crossterm issues some mode changes with an immediate flush, such as the
//! screen clear during a shrink. A backend over the process stdout would send
//! that clear before the rest of the frame and split the synchronized bracket
//! across two writes. This buffer holds every byte a frame produces and
//! releases them together with one write and one flush to its inner writer.

use std::cell::RefCell;
use std::io::{self, Write};
use std::rc::Rc;

/// Bytes buffered for one frame before the write reaches the terminal.
pub(crate) const FRAME_BUFFER_BYTES: usize = 64 * 1024;

/// A completion hook for one frame writer. The default does nothing, for
/// backends whose flush already reaches the terminal. The shared frame buffer
/// stages extra frame bytes and commits the whole buffer at the frame end.
pub(crate) trait FrameCompletion {
    /// Append bytes that belong to the current frame after its draw and cursor
    /// moves, before the closing marker.
    fn stage_bytes(&mut self, _bytes: &[u8]) {}

    /// Release every byte staged for this frame to the terminal.
    fn commit_frame(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// A frame completion that releases nothing, used by writers whose backend
/// already flushes each call.
pub(crate) struct NoFrameCompletion;

impl FrameCompletion for NoFrameCompletion {}

struct FrameState<W: Write> {
    writer: W,
    pending: Vec<u8>,
}

/// A cloneable write endpoint whose bytes stay staged until a commit.
pub(crate) struct FrameBuffer<W: Write> {
    state: Rc<RefCell<FrameState<W>>>,
}

impl<W: Write> Clone for FrameBuffer<W> {
    fn clone(&self) -> Self {
        Self {
            state: Rc::clone(&self.state),
        }
    }
}

impl<W: Write> FrameBuffer<W> {
    /// Stage bytes for one frame over the given writer.
    pub(crate) fn new(writer: W) -> Self {
        Self {
            state: Rc::new(RefCell::new(FrameState {
                writer,
                pending: Vec::with_capacity(FRAME_BUFFER_BYTES),
            })),
        }
    }

    /// Append bytes to the staged frame.
    pub(crate) fn stage(&self, bytes: &[u8]) {
        self.state.borrow_mut().pending.extend_from_slice(bytes);
    }

    /// Send the staged frame with one write and one flush, then clear it while
    /// keeping its allocated capacity for the next frame.
    pub(crate) fn commit(&self) -> io::Result<()> {
        let mut state = self.state.borrow_mut();
        let FrameState { writer, pending } = &mut *state;
        if pending.is_empty() {
            return writer.flush();
        }
        writer.write_all(pending)?;
        writer.flush()?;
        pending.clear();
        Ok(())
    }
}

impl<W: Write> Write for FrameBuffer<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.stage(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl<W: Write> FrameCompletion for FrameBuffer<W> {
    fn stage_bytes(&mut self, bytes: &[u8]) {
        self.stage(bytes);
    }

    fn commit_frame(&mut self) -> io::Result<()> {
        self.commit()
    }
}

#[cfg(test)]
mod tests;
