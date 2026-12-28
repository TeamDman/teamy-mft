use super::TerminalLogBuffer;
use super::TerminalLogSnapshot;
use std::io;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

/// Shared handle connecting the stderr tracing writer to an active inline Ratatui viewport.
#[derive(Clone, Debug, Default)]
pub struct TerminalLoggingHandle {
    buffer: TerminalLogBuffer,
    active: Arc<AtomicBool>,
}

impl TerminalLoggingHandle {
    #[must_use]
    pub fn inactive() -> Self {
        Self::default()
    }

    pub fn set_active(&self, active: bool) {
        self.active.store(active, Ordering::Release);
    }

    #[must_use]
    pub fn is_active(&self) -> bool {
        self.active.load(Ordering::Acquire)
    }

    #[must_use]
    pub(crate) fn buffer(&self) -> &TerminalLogBuffer {
        &self.buffer
    }

    /// Snapshot pending buffered records without acknowledging them yet.
    ///
    /// # Errors
    ///
    /// Returns an error if the buffer lock is poisoned.
    pub fn snapshot(&self, limit: usize) -> io::Result<TerminalLogSnapshot> {
        self.buffer.snapshot(limit)
    }

    /// Acknowledge buffered records through `sequence` after printing them above the viewport.
    ///
    /// # Errors
    ///
    /// Returns an error if the buffer lock is poisoned.
    pub fn acknowledge(&self, sequence: u64) -> io::Result<()> {
        self.buffer.acknowledge(sequence)
    }

    /// Flush any remaining buffered records directly to `stderr` after the inline viewport closes.
    ///
    /// # Errors
    ///
    /// Returns an error if writing or flushing `stderr` fails.
    pub fn flush_remaining_to_stderr(&self) -> io::Result<()> {
        let stderr = io::stderr().lock();
        self.buffer.replay(stderr)
    }
}
