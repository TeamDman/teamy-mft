use crate::presentation::ResultListPresentation;
use crate::query::QueryPlan;
use crate::query::QueryResultRow;
use crate::query::QueryRuntime;
use arbitrary::Arbitrary;
use eyre::ensure;
use facet::Facet;
use figue::{self as args};
use std::io::IsTerminal;
use std::io::Write;
use std::ops::ControlFlow;
use teamy_cancellation::CancellableWriter;
use teamy_cancellation::CancellationScope;
use tracing::debug;
use tracing::instrument;

#[derive(Facet, PartialEq, Debug, Arbitrary, Default, Clone)]
#[facet(rename_all = "kebab-case")]
pub struct QueryArgs {
    #[facet(flatten)]
    pub plan: QueryPlan,
    /// Output density mode
    #[facet(args::named, default)]
    pub density: QueryResultsOutputDensity,
    /// Bypass the machine daemon and read published indexes directly
    #[facet(args::named, default)]
    pub no_daemon: bool,
    /// Ask the machine daemon to run the query
    #[facet(args::named, default)]
    pub daemon: bool,
}

#[derive(Default, Facet, Arbitrary, Clone, Copy, Debug, Eq, PartialEq, strum::Display)]
#[repr(u8)]
#[strum(serialize_all = "kebab-case")]
#[facet(rename_all = "kebab-case")]
pub enum QueryResultsOutputDensity {
    #[default]
    Auto,
    Lines,
    Columns,
}

impl QueryArgs {
    /// Create a new `QueryArgs` with the given query pattern and all other options at their defaults.
    pub fn new(pattern: impl Into<String>) -> Self {
        Self {
            plan: QueryPlan::new(pattern),
            ..Default::default()
        }
    }

    /// Run the query and print results to stdout.
    ///
    /// # Errors
    ///
    /// Returns an error if the query is empty, machine cache cannot be retrieved,
    /// drive letters cannot be resolved, the query scope cannot be canonicalized,
    /// reading/parsing index files fails, writing output fails, or execution is cancelled.
    #[instrument(level = "info", skip_all, fields(query = ?self.plan.query, query_scope = ?self.plan.r#in, profile = ?self.plan.profile, limit = ?self.plan.limit, include_deleted = self.plan.include_deleted, only_deleted = self.plan.only_deleted, show_filtered = self.plan.show_filtered, only_filtered = self.plan.only_filtered, density = ?self.density))]
    pub fn invoke_and_print(self, cancellation_scope: &CancellationScope) -> eyre::Result<()> {
        let stdout = std::io::stdout();
        let stdout_is_terminal = stdout.is_terminal();
        let mut stdout_lock = stdout.lock();
        let presentation = ResultListPresentation::for_terminal();
        self.write_rows_with_visitor(
            &mut stdout_lock,
            stdout_is_terminal,
            presentation,
            cancellation_scope,
            |args, cancel, visit| args.visit_rows(cancel, visit),
        )
    }

    pub(crate) fn write_rows_with_visitor<W, VisitRows>(
        &self,
        writer: &mut W,
        stdout_is_terminal: bool,
        presentation: ResultListPresentation,
        cancellation_scope: &CancellationScope,
        visit_rows: VisitRows,
    ) -> eyre::Result<()>
    where
        W: Write + ?Sized,
        VisitRows: FnOnce(
            &Self,
            &CancellationScope,
            &mut dyn FnMut(QueryResultRow) -> eyre::Result<ControlFlow<(), ()>>,
        ) -> eyre::Result<()>,
    {
        cancellation_scope.bail_if_cancelled()?;
        let colorize = stdout_is_terminal
            && (self.plan.include_deleted
                || self.plan.only_deleted
                || self.plan.show_filtered
                || self.plan.only_filtered);
        let use_columns = match self.density {
            QueryResultsOutputDensity::Auto => stdout_is_terminal,
            QueryResultsOutputDensity::Lines => false,
            QueryResultsOutputDensity::Columns => true,
        };

        if !use_columns {
            let mut cancellable = CancellableWriter::new(writer, cancellation_scope);
            let mut write_row = |row: QueryResultRow| {
                cancellation_scope.bail_if_cancelled()?;
                row.render_path(&mut cancellable, colorize)?;
                writeln!(&mut cancellable)?;
                Ok(ControlFlow::Continue(()))
            };
            visit_rows(self, cancellation_scope, &mut write_row)?;
            cancellable.flush()?;
            cancellation_scope.bail_if_cancelled()?;
            return Ok(());
        }

        let limit = self.plan.limit.get();
        let mut results = Vec::new();
        let mut collect_row = |row: QueryResultRow| {
            cancellation_scope.bail_if_cancelled()?;
            results.push(row);
            if let Some(limit) = limit
                && results.len() >= limit
            {
                return Ok(ControlFlow::Break(()));
            }
            Ok(ControlFlow::Continue(()))
        };
        visit_rows(self, cancellation_scope, &mut collect_row)?;
        cancellation_scope.bail_if_cancelled()?;
        let result_limit = limit.unwrap_or(results.len()).min(results.len());
        let display_results = &results[..result_limit];
        let mut cancellable = CancellableWriter::new(writer, cancellation_scope);
        presentation.write_result_list(
            display_results,
            &mut cancellable,
            use_columns,
            |row| row.path.as_str().chars().count(),
            |row, writer| row.render_path(writer, colorize),
        )?;
        cancellable.flush()?;

        Ok(())
    }

    /// Emit warnings for any potentially unintentional query patterns and return an error if the query is empty.
    ///
    /// # Errors
    ///
    /// Returns an error if the query is empty
    pub fn check_query(&self) -> eyre::Result<()> {
        if self.plan.query.is_empty() {
            eyre::bail!("query must not be empty");
        }
        for (index, group) in self.plan.query.groups().iter().enumerate() {
            if group.is_empty() {
                eyre::bail!("query argument {index} is empty; pass a non-empty query string");
            }
            for (rule_index, rule) in group.rules.iter().enumerate() {
                if rule.is_empty() {
                    // Preserve whitespace-only queries because whitespace can be an
                    // intentional path-name search. Warn because it is commonly accidental.
                    tracing::warn!(
                        query_index = index,
                        rule_index = rule_index,
                        query = ?group,
                        "Query rule contains only whitespace"
                    );
                }
            }
        }
        Ok(())
    }

    /// # Errors
    ///
    /// Returns an error if the query is empty or invalid, drive letters cannot be resolved,
    /// the daemon transport fails, the machine cache is unavailable, the query scope cannot
    /// be canonicalized, or if daemon/disk-backed index reads fail.
    pub fn visit_rows(
        &self,
        cancellation_scope: &CancellationScope,
        visit: impl FnMut(QueryResultRow) -> eyre::Result<ControlFlow<(), ()>>,
    ) -> eyre::Result<()> {
        self.prepare_runtime()?
            .visit_rows(self.plan.clone(), cancellation_scope, visit)
    }

    fn runtime(&self) -> QueryRuntime {
        if self.daemon {
            QueryRuntime::daemon_rpc()
        } else {
            QueryRuntime::published_index_only()
        }
    }

    /// # Errors
    ///
    /// Returns an error if the query is empty, daemon flags conflict, or the
    /// selected profile is not allowed for the current query.
    pub fn prepare_runtime(&self) -> eyre::Result<QueryRuntime> {
        debug!("Running query with args: {:?}", self);
        self.check_query()?;
        ensure!(
            !(self.daemon && self.no_daemon),
            "`--daemon` and `--no-daemon` cannot be used together"
        );
        self.plan.ensure_selected_profile_allowed()?;
        Ok(self.runtime())
    }
}

#[cfg(test)]
mod tests {
    use super::QueryArgs;
    use super::QueryResultsOutputDensity;
    use crate::cancellation::CancellationToken;
    use crate::domain::DriveLetter;
    use crate::presentation::ResultListPresentation;
    use crate::query::QueryPlan;
    use crate::query::QueryResultRow;
    use crate::query::QueryRuntime;
    use crate::query::QuerySession;
    use crate::search_index::SearchIndexHeader;
    use crate::search_index::SearchIndexPathRow;
    use crate::search_index::search_index_bytes::SearchIndexBytesMut;
    use crate::windows_utils::storage::DriveLetterPattern;
    use std::io;
    use std::io::Write;
    use std::ops::ControlFlow;
    use teamy_cancellation::CancellationErrorExt;
    use uom::si::information::byte;
    use uom::si::usize::Information;

    struct CancelAfterFirstNewlineWriter {
        bytes: Vec<u8>,
        token: CancellationToken,
        cancelled: bool,
    }

    impl CancelAfterFirstNewlineWriter {
        fn new(token: CancellationToken) -> Self {
            Self {
                bytes: Vec::new(),
                token,
                cancelled: false,
            }
        }
    }

    impl Write for CancelAfterFirstNewlineWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.bytes.extend_from_slice(buf);
            if !self.cancelled && buf.contains(&b'\n') {
                self.cancelled = true;
                self.token.request_cancel("ctrl+c during query output");
            }
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn sample_row(path: &str) -> QueryResultRow {
        QueryResultRow {
            path: path.to_owned().into(),
            has_deleted_entries: false,
            is_filtered: false,
        }
    }

    #[test]
    fn default_and_no_daemon_query_args_use_published_index_runtime() {
        let default_args = QueryArgs::new("Cargo.toml");
        let no_daemon_args = QueryArgs {
            no_daemon: true,
            ..QueryArgs::new("Cargo.toml")
        };

        assert_eq!(default_args.runtime(), QueryRuntime::Local);
        assert_eq!(no_daemon_args.runtime(), QueryRuntime::Local);
    }

    #[test]
    fn daemon_query_args_use_daemon_runtime() {
        let args = QueryArgs {
            daemon: true,
            ..QueryArgs::new("Cargo.toml")
        };

        assert_eq!(args.runtime(), QueryRuntime::DaemonRpc);
    }

    #[test]
    fn conflicting_daemon_flags_fail_before_runtime_access() {
        let args = QueryArgs {
            daemon: true,
            no_daemon: true,
            ..QueryArgs::new("Cargo.toml")
        };

        let error = args
            .prepare_runtime()
            .expect_err("conflicting daemon flags should fail early");

        assert!(
            error
                .to_string()
                .contains("`--daemon` and `--no-daemon` cannot be used together")
        );
    }

    #[test]
    fn conflicting_daemon_flags_fail_before_visit_runtime_access() {
        CancellationToken::new()
            .with_scope(|scope| {
                let args = QueryArgs {
                    daemon: true,
                    no_daemon: true,
                    ..QueryArgs::new("Cargo.toml")
                };

                let error = args
                    .visit_rows(&scope, |_| Ok(ControlFlow::Continue(())))
                    .expect_err("conflicting daemon flags should fail early");

                assert!(
                    error
                        .to_string()
                        .contains("`--daemon` and `--no-daemon` cannot be used together")
                );
                eyre::Ok(())
            })
            .unwrap();
    }

    #[test]
    fn conflicting_daemon_flags_fail_before_invoke_runtime_access() {
        let args = QueryArgs {
            daemon: true,
            no_daemon: true,
            ..QueryArgs::new("Cargo.toml")
        };

        let error = args
            .prepare_runtime()
            .expect_err("conflicting daemon flags should fail early");

        assert!(
            error
                .to_string()
                .contains("`--daemon` and `--no-daemon` cannot be used together")
        );
    }

    #[test]
    fn streaming_lines_output_stops_immediately_on_mid_write_cancellation() {
        let token = CancellationToken::new();
        let mut writer = CancelAfterFirstNewlineWriter::new(token.clone());
        let mut delivered = 0_usize;
        let args = QueryArgs {
            density: QueryResultsOutputDensity::Lines,
            ..QueryArgs::new("row")
        };

        let error = token
            .with_scope(|scope| {
                args.write_rows_with_visitor(
                    &mut writer,
                    false,
                    ResultListPresentation {
                        available_width: 80,
                        column_gap: 2,
                    },
                    &scope,
                    |_args, _cancel, visit| {
                        for path in [
                            r"C:\row-1.txt",
                            r"C:\row-2.txt",
                            r"C:\row-3.txt",
                            r"C:\row-4.txt",
                        ] {
                            delivered += 1;
                            if visit(sample_row(path))? == ControlFlow::Break(()) {
                                break;
                            }
                        }
                        Ok(())
                    },
                )
            })
            .expect_err("mid-write cancellation must stop streaming query output");

        assert_eq!(
            error
                .as_cancellation()
                .expect("streaming lines cancellation must remain typed")
                .reason,
            "ctrl+c during query output"
        );
        assert_eq!(String::from_utf8(writer.bytes).unwrap(), "C:\\row-1.txt\n");
        assert_eq!(delivered, 1);
    }

    #[test]
    fn columns_output_stops_immediately_on_mid_write_cancellation() {
        let token = CancellationToken::new();
        let mut writer = CancelAfterFirstNewlineWriter::new(token.clone());
        let args = QueryArgs {
            density: QueryResultsOutputDensity::Columns,
            ..QueryArgs::new("row")
        };

        let error = token
            .with_scope(|scope| {
                args.write_rows_with_visitor(
                    &mut writer,
                    true,
                    ResultListPresentation {
                        available_width: 16,
                        column_gap: 2,
                    },
                    &scope,
                    |_args, _cancel, visit| {
                        for path in [
                            r"C:\a.txt",
                            r"C:\b.txt",
                            r"C:\c.txt",
                            r"C:\d.txt",
                            r"C:\e.txt",
                            r"C:\f.txt",
                        ] {
                            if visit(sample_row(path))? == ControlFlow::Break(()) {
                                break;
                            }
                        }
                        Ok(())
                    },
                )
            })
            .expect_err("mid-write cancellation must stop column query output");

        assert_eq!(
            error
                .as_cancellation()
                .expect("columns cancellation must remain typed")
                .reason,
            "ctrl+c during query output"
        );
        let rendered = String::from_utf8(writer.bytes).unwrap();
        assert_eq!(rendered.lines().count(), 1);
        assert!(rendered.contains(r"C:\a.txt"));
        assert!(!rendered.contains(r"C:\b.txt"));
        assert!(!rendered.contains(r"C:\c.txt"));
    }

    #[test]
    fn columns_output_stops_collecting_during_visit_rows_when_cancelled() {
        let token = CancellationToken::new();
        let mut output = Vec::new();
        let mut delivered = 0_usize;
        let args = QueryArgs {
            density: QueryResultsOutputDensity::Columns,
            ..QueryArgs::new("row")
        };

        let error = token
            .with_scope(|scope| {
                args.write_rows_with_visitor(
                    &mut output,
                    true,
                    ResultListPresentation {
                        available_width: 80,
                        column_gap: 2,
                    },
                    &scope,
                    |_args, cancel, visit| {
                        for path in [
                            r"C:\row-1.txt",
                            r"C:\row-2.txt",
                            r"C:\row-3.txt",
                            r"C:\row-4.txt",
                        ] {
                            delivered += 1;
                            if delivered == 2 {
                                cancel.request_cancel("ctrl+c during collection");
                            }
                            if visit(sample_row(path))? == ControlFlow::Break(()) {
                                break;
                            }
                        }
                        Ok(())
                    },
                )
            })
            .expect_err("cancellation while collecting column results must abort immediately");

        assert_eq!(
            error
                .as_cancellation()
                .expect("collection cancellation must remain typed")
                .reason,
            "ctrl+c during collection"
        );
        assert_eq!(delivered, 2);
        assert_eq!(output, Vec::new());
    }

    #[test]
    fn published_session_streaming_lines_propagates_mid_write_cancellation() -> eyre::Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let rows = [
            SearchIndexPathRow {
                path: String::from(r"C:\Repos\one.rs").into(),
                has_deleted_entries: false,
            },
            SearchIndexPathRow {
                path: String::from(r"C:\Repos\two.rs").into(),
                has_deleted_entries: false,
            },
            SearchIndexPathRow {
                path: String::from(r"C:\Repos\three.rs").into(),
                has_deleted_entries: false,
            },
        ];
        SearchIndexBytesMut::from_rows(
            SearchIndexHeader::new(
                DriveLetter::C,
                Information::new::<byte>(1024),
                u64::try_from(rows.len())?,
            ),
            &rows,
        )?
        .write_to_path(temp_dir.path().join("C.mft_search_index"))?;

        let mut session = QuerySession::local_in_sync_dir(temp_dir.path().to_path_buf());
        let plan = QueryPlan {
            drive_letter_pattern: DriveLetterPattern(String::from("C")),
            ..QueryPlan::new(".rs")
        };
        let args = QueryArgs {
            plan: plan.clone(),
            density: QueryResultsOutputDensity::Lines,
            ..Default::default()
        };
        let token = CancellationToken::new();
        let mut writer = CancelAfterFirstNewlineWriter::new(token.clone());

        let error = token
            .with_scope(|scope| {
                args.write_rows_with_visitor(
                    &mut writer,
                    false,
                    ResultListPresentation {
                        available_width: 80,
                        column_gap: 2,
                    },
                    &scope,
                    |_args, cancel, visit| session.visit_rows(plan.clone(), cancel, visit),
                )
            })
            .expect_err("mid-write cancellation must propagate out of QuerySession::visit_rows");

        assert_eq!(
            error
                .as_cancellation()
                .expect("published session cancellation must remain typed")
                .reason,
            "ctrl+c during query output"
        );
        let rendered = String::from_utf8(writer.bytes)?;
        assert_eq!(rendered.lines().count(), 1);
        assert!(rendered.ends_with('\n'));
        Ok(())
    }
}
