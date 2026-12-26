use super::QueryOutputFormat;
use crate::presentation::ResultListPresentation;
use crate::query::QueryFilterRuleLine;
use crate::query::QueryFilterRules;
use crate::query::QueryLimit;
use crate::query::QueryPlan;
use crate::query::QueryResultRow;
use crate::query::QueryRuntime;
use crate::query::QueryString;
use crate::windows_utils::storage::DriveLetterPattern;
use arbitrary::Arbitrary;
use eyre::ensure;
use facet::Facet;
use figue::{self as args};
use std::borrow::Cow;
use std::io::IsTerminal;
use std::io::Read;
use std::io::Write;
use std::ops::ControlFlow;
use std::path::Path;
use teamy_cancellation::CancellableWriter;
use teamy_cancellation::CancellationScope;
use tracing::debug;
use tracing::instrument;

#[derive(Facet, PartialEq, Debug, Arbitrary, Default, Clone)]
#[facet(rename_all = "kebab-case")]
#[expect(
    clippy::struct_excessive_bools,
    reason = "CLI flags map directly to independent query toggles"
)]
pub struct QueryArgs {
    /// Fast query terms. Positional arguments and whitespace-separated terms are `AND`ed; use `|` (quoted in shells, e.g. `"a b | c"` or `a b "|" c`) for `OR` groups. Omit to match all paths.
    #[facet(args::positional, default)]
    pub query: Vec<String>,
    /// Restrict results to these paths. Directories include descendants; files match exactly. Repeat `--in` to OR scopes.
    #[facet(args::named, default)]
    pub r#in: Vec<String>,
    /// Apply explicit filter rule directives (`DEFAULT RULE IS INCLUDE|EXCLUDE`, `INCLUDE <pattern>`, `EXCLUDE <pattern>`, `ORDER <n> INCLUDE|EXCLUDE <pattern>`). Repeat `--rule` in evaluation order.
    #[facet(args::named, default)]
    pub rule: Vec<String>,
    /// Load explicit filter rule directives from one or more plain-text files (use `-` to read UTF-8 rules from stdin).
    #[facet(args::named, default)]
    pub rules_file: Vec<String>,
    /// Drive letter pattern to match drives whose cached MFTs will be queried (e.g., "*", "C", "CD", "C,D"). Compatibility alias: `--drive`.
    /// Unscoped wildcard queries warn and skip drives without an index; explicit drive letters require indexes.
    #[facet(args::named, args::alias = "drive", default)]
    pub drive_letter_pattern: DriveLetterPattern,
    /// Maximum number of results to show
    #[facet(args::named, default)]
    pub limit: QueryLimit,
    /// Include paths that contain one or more deleted MFT entries
    #[facet(args::named, default)]
    pub include_deleted: bool,
    /// Show only paths that contain one or more deleted MFT entries
    #[facet(args::named, default)]
    pub only_deleted: bool,
    /// Include paths filtered out by explicit `--rule` or `--rules-file` filter rules
    #[facet(args::named, default)]
    pub show_filtered: bool,
    /// Show only paths filtered out by explicit `--rule` or `--rules-file` filter rules
    #[facet(args::named, default)]
    pub only_filtered: bool,
    /// Output density mode
    #[facet(args::named, default)]
    pub density: QueryResultsOutputDensity,
    /// Output format (`text`, `json`, `ndjson`, or `csv`). Defaults to `text` to preserve path-per-line output.
    #[facet(args::named, default)]
    pub output_format: QueryOutputFormat,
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
            query: vec![pattern.into()],
            ..Default::default()
        }
    }

    /// Run the query and print results to stdout.
    ///
    /// # Errors
    ///
    /// Returns an error if the query or explicit filter rules are invalid,
    /// machine cache cannot be retrieved, drive letters cannot be resolved,
    /// the query scope cannot be canonicalized, reading/parsing index files
    /// fails, writing output fails, or execution is cancelled.
    #[instrument(level = "info", skip_all, fields(query = ?self.query, query_scope = ?self.r#in, rule_count = self.rule.len(), rules_file_count = self.rules_file.len(), limit = ?self.limit, include_deleted = self.include_deleted, only_deleted = self.only_deleted, show_filtered = self.show_filtered, only_filtered = self.only_filtered, density = ?self.density))]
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

    #[expect(
        clippy::too_many_lines,
        reason = "query output framing handles text, json, ndjson, and csv on one checked writer"
    )]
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
        let limit = self.limit.get();
        match self.output_format {
            QueryOutputFormat::Json => {
                let mut cancellable = CancellableWriter::new(writer, cancellation_scope);
                write!(&mut cancellable, "[")?;
                let mut written = 0_usize;
                let mut write_row = |row: QueryResultRow| {
                    cancellation_scope.bail_if_cancelled()?;
                    if written > 0 {
                        write!(&mut cancellable, ",")?;
                    }
                    let encoded = facet_json::to_string(&row)?;
                    write!(&mut cancellable, "{encoded}")?;
                    written += 1;
                    if limit.is_some_and(|limit| written >= limit) {
                        return Ok(ControlFlow::Break(()));
                    }
                    Ok(ControlFlow::Continue(()))
                };
                visit_rows(self, cancellation_scope, &mut write_row)?;
                writeln!(&mut cancellable, "]")?;
                cancellable.flush()?;
                cancellation_scope.bail_if_cancelled()?;
                return Ok(());
            }
            QueryOutputFormat::Ndjson => {
                let mut cancellable = CancellableWriter::new(writer, cancellation_scope);
                let mut written = 0_usize;
                let mut write_row = |row: QueryResultRow| {
                    cancellation_scope.bail_if_cancelled()?;
                    let encoded = facet_json::to_string(&row)?;
                    writeln!(&mut cancellable, "{encoded}")?;
                    written += 1;
                    if limit.is_some_and(|limit| written >= limit) {
                        return Ok(ControlFlow::Break(()));
                    }
                    Ok(ControlFlow::Continue(()))
                };
                visit_rows(self, cancellation_scope, &mut write_row)?;
                cancellable.flush()?;
                cancellation_scope.bail_if_cancelled()?;
                return Ok(());
            }
            QueryOutputFormat::Csv => {
                let mut cancellable = CancellableWriter::new(writer, cancellation_scope);
                writeln!(
                    &mut cancellable,
                    "path,has_deleted_entries,is_filtered,frn,size_bytes,modified_unix_ms"
                )?;
                let mut written = 0_usize;
                let mut write_row = |row: QueryResultRow| {
                    cancellation_scope.bail_if_cancelled()?;
                    let raw_path = row.path.as_str();
                    let csv_path: Cow<'_, str> = if raw_path.contains([',', '"', '\n', '\r']) {
                        Cow::Owned(format!("\"{}\"", raw_path.replace('"', "\"\"")))
                    } else {
                        Cow::Borrowed(raw_path)
                    };
                    let frn: Cow<'_, str> = row
                        .frn
                        .map_or(Cow::Borrowed(""), |value| Cow::Owned(value.to_string()));
                    let size_bytes: Cow<'_, str> = row
                        .size_bytes
                        .map_or(Cow::Borrowed(""), |value| Cow::Owned(value.to_string()));
                    let modified_unix_ms: Cow<'_, str> = row
                        .modified_unix_ms
                        .map_or(Cow::Borrowed(""), |value| Cow::Owned(value.to_string()));
                    writeln!(
                        &mut cancellable,
                        "{csv_path},{},{},{frn},{size_bytes},{modified_unix_ms}",
                        row.has_deleted_entries, row.is_filtered
                    )?;
                    written += 1;
                    if limit.is_some_and(|limit| written >= limit) {
                        return Ok(ControlFlow::Break(()));
                    }
                    Ok(ControlFlow::Continue(()))
                };
                visit_rows(self, cancellation_scope, &mut write_row)?;
                cancellable.flush()?;
                cancellation_scope.bail_if_cancelled()?;
                return Ok(());
            }
            QueryOutputFormat::Text => {}
        }

        let colorize = stdout_is_terminal
            && (self.include_deleted
                || self.only_deleted
                || self.show_filtered
                || self.only_filtered);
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

    /// Build a resolved, transport-ready [`QueryPlan`] from these CLI arguments.
    ///
    /// Rule files (`--rules-file`, including `-` for stdin) and relative patterns
    /// (`--rule`) are loaded and resolved on the client side before execution so
    /// local and daemon queries share identical semantics and the daemon never
    /// opens client-supplied files.
    ///
    /// # Errors
    ///
    /// Returns an error if query syntax is invalid, any `--rules-file` cannot be
    /// read, `-` is passed more than once, or any filter rule is invalid or
    /// contradictory.
    pub fn to_query_plan(&self) -> eyre::Result<QueryPlan> {
        let current_dir = if self.rules_file.is_empty() && self.rule.is_empty() {
            None
        } else {
            Some(std::env::current_dir()?)
        };
        self.build_query_plan(current_dir.as_deref(), || {
            let mut contents = String::new();
            std::io::stdin().read_to_string(&mut contents)?;
            Ok(contents)
        })
    }

    fn build_query_plan(
        &self,
        current_dir: Option<&Path>,
        mut read_stdin: impl FnMut() -> eyre::Result<String>,
    ) -> eyre::Result<QueryPlan> {
        let query = if self.query.is_empty() {
            QueryString::default()
        } else {
            QueryString::parse_inputs(&self.query)?
        };
        for (index, group) in query.groups().iter().enumerate() {
            for (rule_index, rule) in group.rules.iter().enumerate() {
                if rule.is_whitespace_only() {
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

        let mut filter_rules = Vec::new();
        if !self.rules_file.is_empty() || !self.rule.is_empty() {
            let base_dir = current_dir.ok_or_else(|| {
                eyre::eyre!("current directory is required to resolve filter rules")
            })?;
            let mut saw_stdin = false;
            for rules_file in &self.rules_file {
                let trimmed = rules_file.trim();
                ensure!(!trimmed.is_empty(), "--rules-file must not be empty");
                if trimmed == "-" {
                    ensure!(
                        !saw_stdin,
                        "`--rules-file -` cannot be specified more than once"
                    );
                    saw_stdin = true;
                    let contents = read_stdin()?;
                    filter_rules.extend(QueryFilterRuleLine::parse_lines_resolved(
                        &contents, base_dir, "<stdin>",
                    )?);
                } else {
                    filter_rules.extend(QueryFilterRuleLine::load_file_resolved(
                        Path::new(trimmed),
                        base_dir,
                    )?);
                }
            }
            for (index, raw_rule) in self.rule.iter().enumerate() {
                let source_label = format!("--rule #{}", index + 1);
                filter_rules.push(QueryFilterRuleLine::parse_resolved(
                    raw_rule,
                    base_dir,
                    &source_label,
                )?);
            }
            // Validate conflicting defaults and glob syntax eagerly before
            // touching drive indexes or starting daemon RPC.
            let _ = QueryFilterRules::compile(&filter_rules)?;
        }

        Ok(QueryPlan {
            query,
            r#in: self.r#in.clone(),
            filter_rules,
            drive_letter_pattern: self.drive_letter_pattern.clone(),
            limit: self.limit,
            include_deleted: self.include_deleted,
            only_deleted: self.only_deleted,
            show_filtered: self.show_filtered,
            only_filtered: self.only_filtered,
        })
    }

    /// # Errors
    ///
    /// Returns an error if the query or explicit filter rules are invalid, drive
    /// letters cannot be resolved, the daemon transport fails, the machine cache
    /// is unavailable, the query scope cannot be canonicalized, or if
    /// daemon/disk-backed index reads fail.
    pub fn visit_rows(
        &self,
        cancellation_scope: &CancellationScope,
        visit: impl FnMut(QueryResultRow) -> eyre::Result<ControlFlow<(), ()>>,
    ) -> eyre::Result<()> {
        let (runtime, plan) = self.prepare_execution()?;
        runtime.visit_rows(plan, cancellation_scope, visit)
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
    /// Returns an error if daemon flags conflict, query inputs are invalid, or
    /// explicit filter rules fail to load or compile.
    pub fn prepare_execution(&self) -> eyre::Result<(QueryRuntime, QueryPlan)> {
        debug!("Running query with args: {:?}", self);
        ensure!(
            !(self.daemon && self.no_daemon),
            "`--daemon` and `--no-daemon` cannot be used together"
        );
        let plan = self.to_query_plan()?;
        Ok((self.runtime(), plan))
    }
}

#[cfg(test)]
mod tests {
    use super::QueryArgs;
    use super::QueryResultsOutputDensity;
    use crate::cancellation::CancellationToken;
    use crate::domain::DriveLetter;
    use crate::presentation::ResultListPresentation;
    use crate::query::QueryFilterRules;
    use crate::query::QueryPlan;
    use crate::query::QueryResultRow;
    use crate::query::QueryRule;
    use crate::query::QueryRuntime;
    use crate::query::QuerySession;
    use crate::search_index::SearchIndexHeader;
    use crate::search_index::SearchIndexPathRow;
    use crate::search_index::search_index_bytes::SearchIndexBytesMut;
    use crate::windows_utils::storage::DriveLetterPattern;
    use std::io;
    use std::io::Write;
    use std::ops::ControlFlow;
    use std::path::Path;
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
            frn: None,
            size_bytes: None,
            modified_unix_ms: None,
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
    fn empty_positional_query_defaults_to_match_all() -> eyre::Result<()> {
        let plan = QueryArgs::default().to_query_plan()?;
        assert_eq!(plan.query.groups.len(), 1);
        assert_eq!(plan.query.groups[0].rules, vec![QueryRule::MatchAll]);
        Ok(())
    }

    #[test]
    fn query_args_resolves_rules_file_stdin_and_inline_rules_in_order() -> eyre::Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let rules_dir = temp_dir.path().join("project");
        std::fs::create_dir_all(&rules_dir)?;
        let rules_file = rules_dir.join("base.rules");
        std::fs::write(&rules_file, "DEFAULT RULE IS EXCLUDE\nINCLUDE .\n")?;

        let args = QueryArgs {
            query: vec![String::from("src"), String::from(".rs>")],
            rules_file: vec![rules_file.display().to_string(), String::from("-")],
            rule: vec![String::from(r"EXCLUDE **\target\**")],
            ..Default::default()
        };
        let plan = args.build_query_plan(Some(temp_dir.path()), || {
            Ok(String::from("# from stdin\nEXCLUDE secret\n"))
        })?;
        let compiled = QueryFilterRules::compile(&plan.filter_rules)?
            .expect("explicit filter rules should compile");

        assert!(plan.query.matches(r"src\main.rs"));
        assert!(!plan.query.matches(r"src\main.txt"));
        assert!(!compiled.is_filtered_path(&rules_dir.join("src").join("lib.rs")));
        assert!(compiled.is_filtered_path(&temp_dir.path().join("outside.rs")));
        assert!(compiled.is_filtered_path(&temp_dir.path().join("secret").join("key.rs")));
        assert!(compiled.is_filtered_path(Path::new(r"G:\other\target\debug\lib.rs")));
        Ok(())
    }

    #[test]
    fn duplicate_stdin_rules_file_is_rejected() -> eyre::Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let args = QueryArgs {
            rules_file: vec![String::from("-"), String::from("-")],
            ..QueryArgs::new("Cargo.toml")
        };
        let error = args
            .build_query_plan(Some(temp_dir.path()), || Ok(String::new()))
            .expect_err("duplicate stdin rules file should be rejected");
        assert!(
            error
                .to_string()
                .contains("`--rules-file -` cannot be specified more than once")
        );
        Ok(())
    }

    #[test]
    fn conflicting_daemon_flags_fail_before_runtime_access() {
        let args = QueryArgs {
            daemon: true,
            no_daemon: true,
            ..QueryArgs::new("Cargo.toml")
        };

        let error = args
            .prepare_execution()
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
            .prepare_execution()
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
                frn: None,
                modified_unix_ms: None,
                size_bytes: None,
            },
            SearchIndexPathRow {
                path: String::from(r"C:\Repos\two.rs").into(),
                has_deleted_entries: false,
                frn: None,
                modified_unix_ms: None,
                size_bytes: None,
            },
            SearchIndexPathRow {
                path: String::from(r"C:\Repos\three.rs").into(),
                has_deleted_entries: false,
                frn: None,
                modified_unix_ms: None,
                size_bytes: None,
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
            drive_letter_pattern: DriveLetterPattern(String::from("C")),
            density: QueryResultsOutputDensity::Lines,
            ..QueryArgs::new(".rs")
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

    #[test]
    #[expect(
        clippy::too_many_lines,
        reason = "end-to-end CLI output format verification covers text, JSON, NDJSON, and CSV with shared fixtures"
    )]
    fn query_output_formats_expose_metadata_in_json_ndjson_csv_and_preserve_text()
    -> eyre::Result<()> {
        use super::QueryOutputFormat;

        let rows = vec![
            QueryResultRow {
                path: String::from(r#"C:\dir\a, "quoted".txt"#).into(),
                has_deleted_entries: false,
                is_filtered: false,
                frn: Some(42),
                size_bytes: Some(1024),
                modified_unix_ms: Some(1_735_000_000_000),
            },
            QueryResultRow {
                path: String::from(r"C:\dir\folder").into(),
                has_deleted_entries: false,
                is_filtered: false,
                frn: Some(43),
                size_bytes: None,
                modified_unix_ms: None,
            },
        ];
        let presentation = ResultListPresentation {
            available_width: 80,
            column_gap: 2,
        };
        let token = CancellationToken::new();

        token.with_scope(|scope| {
            // Default text output emits plain paths only.
            let mut text_out = Vec::new();
            QueryArgs::default().write_rows_with_visitor(
                &mut text_out,
                false,
                presentation,
                &scope,
                |_args, _cancel, visit| {
                    for row in &rows {
                        let _ = visit(row.clone())?;
                    }
                    Ok(())
                },
            )?;
            assert_eq!(
                String::from_utf8(text_out)?,
                "C:\\dir\\a, \"quoted\".txt\nC:\\dir\\folder\n"
            );

            // JSON array round-trips full QueryResultRow metadata.
            let mut json_out = Vec::new();
            QueryArgs {
                output_format: QueryOutputFormat::Json,
                ..Default::default()
            }
            .write_rows_with_visitor(
                &mut json_out,
                false,
                presentation,
                &scope,
                |_args, _cancel, visit| {
                    for row in &rows {
                        let _ = visit(row.clone())?;
                    }
                    Ok(())
                },
            )?;
            let parsed_json: Vec<QueryResultRow> = facet_json::from_slice(&json_out)?;
            assert_eq!(parsed_json, rows);

            // NDJSON emits one JSON object per line.
            let mut ndjson_out = Vec::new();
            QueryArgs {
                output_format: QueryOutputFormat::Ndjson,
                ..Default::default()
            }
            .write_rows_with_visitor(
                &mut ndjson_out,
                false,
                presentation,
                &scope,
                |_args, _cancel, visit| {
                    for row in &rows {
                        let _ = visit(row.clone())?;
                    }
                    Ok(())
                },
            )?;
            let parsed_ndjson = String::from_utf8(ndjson_out)?
                .lines()
                .map(facet_json::from_str::<QueryResultRow>)
                .collect::<Result<Vec<_>, _>>()?;
            assert_eq!(parsed_ndjson, rows);

            // CSV escapes paths and leaves absent metadata cells empty.
            let mut csv_out = Vec::new();
            QueryArgs {
                output_format: QueryOutputFormat::Csv,
                ..Default::default()
            }
            .write_rows_with_visitor(
                &mut csv_out,
                false,
                presentation,
                &scope,
                |_args, _cancel, visit| {
                    for row in &rows {
                        let _ = visit(row.clone())?;
                    }
                    Ok(())
                },
            )?;
            assert_eq!(
                String::from_utf8(csv_out)?,
                concat!(
                    "path,has_deleted_entries,is_filtered,frn,size_bytes,modified_unix_ms\n",
                    "\"C:\\dir\\a, \"\"quoted\"\".txt\",false,false,42,1024,1735000000000\n",
                    "C:\\dir\\folder,false,false,43,,\n",
                )
            );
            Ok(())
        })
    }
}
