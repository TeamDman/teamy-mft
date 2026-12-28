use super::TerminalLogWriter;
use super::TerminalLoggingHandle;
use super::TerminalStderrWriter;
use std::io;
use tracing_subscriber::fmt::MakeWriter;

/// Routes formatted tracing records directly to `stderr` normally, or into [`TerminalLogBuffer`]
/// while an inline Ratatui viewport owns `stderr`.
#[derive(Clone, Debug)]
pub struct TerminalStderrMakeWriter {
    handle: TerminalLoggingHandle,
}

impl TerminalStderrMakeWriter {
    #[must_use]
    pub fn new(handle: TerminalLoggingHandle) -> Self {
        Self { handle }
    }
}

impl<'a> MakeWriter<'a> for TerminalStderrMakeWriter {
    type Writer = TerminalStderrWriter;

    fn make_writer(&'a self) -> Self::Writer {
        if self.handle.is_active() {
            TerminalStderrWriter::Buffered(TerminalLogWriter::new(self.handle.buffer().clone()))
        } else {
            TerminalStderrWriter::Direct(io::stderr())
        }
    }
}
