use super::QueryBatchOutputFormat;
use crate::query::BatchLookupHit;
use crate::query::BatchLookupMode;
use crate::query::BatchLookupRequest;
use crate::query::QueryRuntime;
use crate::windows_utils::storage::DriveLetterPattern;
use arbitrary::Arbitrary;
use eyre::ensure;
use facet::Facet;
use figue::{self as args};
use std::io::BufRead;
use std::io::IsTerminal;
use std::io::Write;
use std::ops::ControlFlow;
use teamy_cancellation::CancellableWriter;
use teamy_cancellation::CancellationScope;

/// Resolve many identifiers or needles in one batched MFT lookup.
#[derive(Facet, PartialEq, Debug, Arbitrary, Default, Clone)]
#[facet(rename_all = "kebab-case")]
#[expect(
    clippy::struct_excessive_bools,
    reason = "CLI flags map directly to independent batch lookup toggles"
)]
pub struct QueryBatchArgs {
    /// Needles to resolve (can be combined with `--from-stdin`).
    #[facet(args::positional, default)]
    pub needles: Vec<String>,
    /// Read additional newline-delimited needles from stdin (empty lines are skipped).
    #[facet(args::named, default)]
    pub from_stdin: bool,
    /// Matching strategy: `bracketed-token` (default), `exact-segment`, or `substring`.
    #[facet(args::named, default)]
    pub mode: BatchLookupMode,
    /// Require exact case matching against original NTFS display names.
    #[facet(args::named, default)]
    pub case_sensitive: bool,
    /// Restrict hits to terminal file extensions (e.g. `--ext .mkv --ext .json`).
    #[facet(args::named, default)]
    pub ext: Vec<String>,
    /// Restrict results to these paths. Directories include descendants; files match exactly.
    #[facet(args::named, default)]
    pub r#in: Vec<String>,
    /// Drive letter pattern to match drives whose cached MFTs will be queried.
    #[facet(args::named, args::alias = "drive", default)]
    pub drive_letter_pattern: DriveLetterPattern,
    /// Include paths that contain one or more deleted MFT entries.
    #[facet(args::named, default)]
    pub include_deleted: bool,
    /// Show only paths that contain one or more deleted MFT entries.
    #[facet(args::named, default)]
    pub only_deleted: bool,
    /// Output format (`auto`, `ndjson`, or `text`).
    #[facet(args::named, default)]
    pub output_format: QueryBatchOutputFormat,
    /// Bypass the machine daemon and read published indexes directly.
    #[facet(args::named, default)]
    pub no_daemon: bool,
    /// Ask the machine daemon to run the batch lookup.
    #[facet(args::named, default)]
    pub daemon: bool,
}

impl QueryBatchArgs {
    /// Execute the batch lookup and write hits to stdout.
    ///
    /// # Errors
    ///
    /// Returns an error if flags conflict, reading stdin fails, the lookup fails, or output
    /// writing is cancelled.
    pub fn invoke(self, cancellation_scope: &CancellationScope) -> eyre::Result<()> {
        let (runtime, request) = self.prepare_execution_with_stdin(|| {
            let stdin = std::io::stdin();
            let mut lines = Vec::new();
            for line in stdin.lock().lines() {
                let line = line?;
                let trimmed = line.trim();
                if !trimmed.is_empty() {
                    lines.push(trimmed.to_owned());
                }
            }
            Ok(lines)
        })?;

        let stdout = std::io::stdout();
        let stdout_is_terminal = stdout.is_terminal();
        let mut stdout_lock = stdout.lock();
        let use_ndjson = match self.output_format {
            QueryBatchOutputFormat::Auto => !stdout_is_terminal,
            QueryBatchOutputFormat::Ndjson => true,
            QueryBatchOutputFormat::Text => false,
        };
        let mut writer = CancellableWriter::new(&mut stdout_lock, cancellation_scope);
        runtime.visit_batch_hits(request, cancellation_scope, |hit: BatchLookupHit| {
            cancellation_scope.bail_if_cancelled()?;
            if use_ndjson {
                let encoded = facet_json::to_string(&hit)?;
                writeln!(&mut writer, "{encoded}")?;
            } else {
                writeln!(&mut writer, "{}\t{}", hit.needle_index, hit.path)?;
            }
            Ok(ControlFlow::Continue(()))
        })?;
        writer.flush()?;
        Ok(())
    }

    fn prepare_execution_with_stdin(
        &self,
        read_stdin_lines: impl FnOnce() -> eyre::Result<Vec<String>>,
    ) -> eyre::Result<(QueryRuntime, BatchLookupRequest)> {
        ensure!(
            !(self.daemon && self.no_daemon),
            "`--daemon` and `--no-daemon` cannot be used together"
        );
        let mut needles = self.needles.clone();
        if self.from_stdin {
            needles.extend(read_stdin_lines()?);
        }
        let runtime = if self.daemon {
            QueryRuntime::daemon_rpc()
        } else {
            QueryRuntime::published_index_only()
        };
        let request = BatchLookupRequest {
            needles,
            mode: self.mode,
            case_sensitive: self.case_sensitive,
            extensions: self.ext.clone(),
            r#in: self.r#in.clone(),
            drive_letter_pattern: self.drive_letter_pattern.clone(),
            include_deleted: self.include_deleted,
            only_deleted: self.only_deleted,
        };
        Ok((runtime, request))
    }
}

#[cfg(test)]
mod tests {
    use super::QueryBatchArgs;
    use crate::query::BatchLookupMode;
    use crate::query::QueryRuntime;

    #[test]
    fn conflicting_daemon_flags_are_rejected() {
        let args = QueryBatchArgs {
            daemon: true,
            no_daemon: true,
            ..Default::default()
        };
        let error = args
            .prepare_execution_with_stdin(|| Ok(Vec::new()))
            .expect_err("conflicting daemon flags must fail");
        assert!(
            error
                .to_string()
                .contains("`--daemon` and `--no-daemon` cannot be used together")
        );
    }

    #[test]
    fn from_stdin_appends_needles_after_positional_arguments() -> eyre::Result<()> {
        let args = QueryBatchArgs {
            needles: vec![String::from("first_id")],
            from_stdin: true,
            case_sensitive: true,
            ..Default::default()
        };
        let (runtime, request) = args.prepare_execution_with_stdin(|| {
            Ok(vec![String::from("second_id"), String::from("third_id")])
        })?;
        assert_eq!(runtime, QueryRuntime::Local);
        assert_eq!(request.mode, BatchLookupMode::BracketedToken);
        assert!(request.case_sensitive);
        assert_eq!(
            request.needles,
            vec![
                String::from("first_id"),
                String::from("second_id"),
                String::from("third_id"),
            ]
        );
        Ok(())
    }
}
