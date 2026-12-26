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
use std::borrow::Cow;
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
    /// Matching strategy: `bracketed-token` (default), `exact-segment`, `substring`, or `frn`.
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
    /// Output format (`auto`, `ndjson`, `json`, `csv`, or `text`).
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
        self.write_hits_with_visitor(
            &mut stdout_lock,
            stdout_is_terminal,
            cancellation_scope,
            |cancel, visit| runtime.visit_batch_hits(request, cancel, visit),
        )
    }

    pub(crate) fn write_hits_with_visitor<W>(
        &self,
        writer: &mut W,
        stdout_is_terminal: bool,
        cancellation_scope: &CancellationScope,
        visit_hits: impl FnOnce(
            &CancellationScope,
            &mut dyn FnMut(BatchLookupHit) -> eyre::Result<ControlFlow<(), ()>>,
        ) -> eyre::Result<()>,
    ) -> eyre::Result<()>
    where
        W: Write + ?Sized,
    {
        let format = match self.output_format {
            QueryBatchOutputFormat::Auto => {
                if stdout_is_terminal {
                    QueryBatchOutputFormat::Text
                } else {
                    QueryBatchOutputFormat::Ndjson
                }
            }
            explicit => explicit,
        };
        let mut writer = CancellableWriter::new(writer, cancellation_scope);
        match format {
            QueryBatchOutputFormat::Auto => unreachable!("Auto resolved above"),
            QueryBatchOutputFormat::Ndjson => {
                let mut emit = |hit: BatchLookupHit| {
                    cancellation_scope.bail_if_cancelled()?;
                    let encoded = facet_json::to_string(&hit)?;
                    writeln!(&mut writer, "{encoded}")?;
                    Ok(ControlFlow::Continue(()))
                };
                visit_hits(cancellation_scope, &mut emit)?;
            }
            QueryBatchOutputFormat::Json => {
                write!(&mut writer, "[")?;
                let mut written = 0_usize;
                let mut emit = |hit: BatchLookupHit| {
                    cancellation_scope.bail_if_cancelled()?;
                    if written > 0 {
                        write!(&mut writer, ",")?;
                    }
                    let encoded = facet_json::to_string(&hit)?;
                    write!(&mut writer, "{encoded}")?;
                    written += 1;
                    Ok(ControlFlow::Continue(()))
                };
                visit_hits(cancellation_scope, &mut emit)?;
                writeln!(&mut writer, "]")?;
            }
            QueryBatchOutputFormat::Csv => {
                writeln!(
                    &mut writer,
                    "needle_index,path,has_deleted_entries,frn,size_bytes,modified_unix_ms"
                )?;
                let mut emit = |hit: BatchLookupHit| {
                    cancellation_scope.bail_if_cancelled()?;
                    let raw_path = hit.path.as_str();
                    let csv_path: Cow<'_, str> = if raw_path.contains([',', '"', '\n', '\r']) {
                        Cow::Owned(format!("\"{}\"", raw_path.replace('"', "\"\"")))
                    } else {
                        Cow::Borrowed(raw_path)
                    };
                    let frn: Cow<'_, str> = hit
                        .frn
                        .map_or(Cow::Borrowed(""), |value| Cow::Owned(value.to_string()));
                    let size_bytes: Cow<'_, str> = hit
                        .size_bytes
                        .map_or(Cow::Borrowed(""), |value| Cow::Owned(value.to_string()));
                    let modified_unix_ms: Cow<'_, str> = hit
                        .modified_unix_ms
                        .map_or(Cow::Borrowed(""), |value| Cow::Owned(value.to_string()));
                    writeln!(
                        &mut writer,
                        "{},{csv_path},{},{frn},{size_bytes},{modified_unix_ms}",
                        hit.needle_index, hit.has_deleted_entries
                    )?;
                    Ok(ControlFlow::Continue(()))
                };
                visit_hits(cancellation_scope, &mut emit)?;
            }
            QueryBatchOutputFormat::Text => {
                let mut emit = |hit: BatchLookupHit| {
                    cancellation_scope.bail_if_cancelled()?;
                    writeln!(&mut writer, "{}\t{}", hit.needle_index, hit.path)?;
                    Ok(ControlFlow::Continue(()))
                };
                visit_hits(cancellation_scope, &mut emit)?;
            }
        }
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

    #[test]
    fn query_batch_output_formats_expose_metadata_and_preserve_text() -> eyre::Result<()> {
        use super::QueryBatchOutputFormat;
        use crate::cancellation::CancellationToken;
        use crate::query::BatchLookupHit;

        let hits = vec![
            BatchLookupHit {
                needle_index: 0,
                path: String::from(r"C:\media\clip,1.mp4").into(),
                has_deleted_entries: false,
                frn: Some(77),
                size_bytes: Some(2048),
                modified_unix_ms: Some(1_735_000_000_500),
            },
            BatchLookupHit {
                needle_index: 1,
                path: String::from(r"C:\media\dir").into(),
                has_deleted_entries: true,
                frn: None,
                size_bytes: None,
                modified_unix_ms: None,
            },
        ];

        CancellationToken::new().with_scope(|scope| {
            let mut text_out = Vec::new();
            QueryBatchArgs {
                output_format: QueryBatchOutputFormat::Text,
                ..Default::default()
            }
            .write_hits_with_visitor(
                &mut text_out,
                true,
                &scope,
                |_cancel, visit| {
                    for hit in &hits {
                        let _ = visit(hit.clone())?;
                    }
                    Ok(())
                },
            )?;
            assert_eq!(
                String::from_utf8(text_out)?,
                "0\tC:\\media\\clip,1.mp4\n1\tC:\\media\\dir\n"
            );

            let mut json_out = Vec::new();
            QueryBatchArgs {
                output_format: QueryBatchOutputFormat::Json,
                ..Default::default()
            }
            .write_hits_with_visitor(
                &mut json_out,
                false,
                &scope,
                |_cancel, visit| {
                    for hit in &hits {
                        let _ = visit(hit.clone())?;
                    }
                    Ok(())
                },
            )?;
            let decoded: Vec<BatchLookupHit> = facet_json::from_slice(&json_out)?;
            assert_eq!(decoded, hits);

            let mut csv_out = Vec::new();
            QueryBatchArgs {
                output_format: QueryBatchOutputFormat::Csv,
                ..Default::default()
            }
            .write_hits_with_visitor(
                &mut csv_out,
                false,
                &scope,
                |_cancel, visit| {
                    for hit in &hits {
                        let _ = visit(hit.clone())?;
                    }
                    Ok(())
                },
            )?;
            assert_eq!(
                String::from_utf8(csv_out)?,
                concat!(
                    "needle_index,path,has_deleted_entries,frn,size_bytes,modified_unix_ms\n",
                    "0,\"C:\\media\\clip,1.mp4\",false,77,2048,1735000000500\n",
                    "1,C:\\media\\dir,true,,,\n",
                )
            );
            Ok(())
        })
    }
}
