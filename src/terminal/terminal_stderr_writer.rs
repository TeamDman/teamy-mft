use super::TerminalLogWriter;
use std::io;
use std::io::Write;

/// Active writer for one formatted tracing event targeting `stderr`.
#[derive(Debug)]
pub enum TerminalStderrWriter {
    Direct(io::Stderr),
    Buffered(TerminalLogWriter),
}

impl Write for TerminalStderrWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Direct(stderr) => stderr.write(buf),
            Self::Buffered(writer) => writer.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Direct(stderr) => stderr.flush(),
            Self::Buffered(writer) => writer.flush(),
        }
    }
}
