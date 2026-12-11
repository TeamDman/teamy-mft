# Remove profiles and `.teamy_mft_rules` discovery; default query argv to AND

**Status:** Complete
**Primary root:** `TeamDman/teamy-mft` (branch `main`, baseline commit `a923c3e`)
**Last updated:** 2026-12-11

## Status markers

- `[ ]` Not started
- `[~]` In progress
- `[x]` Complete
- `[!]` Blocked (include exact blocker, last evidence, and unblock condition)

## Purpose and scope

### Observable outcome

1. `teamy-mft` removes named query profiles and automatic MFT discovery of `.teamy_mft_rules` files:
   - The `profile` (`profiles`) and `rules` (`rule`) CLI subcommands are removed.
   - `--profile`, the non-owner/non-admin default-profile guard, and automatic per-query index scans for `.teamy_mft_rules` are removed.
   - Normal queries no longer execute a hidden extra search-index query across drives before running the user's query.
2. Path-filtering rules (`DEFAULT RULE IS INCLUDE|EXCLUDE`, `INCLUDE`, `EXCLUDE`, `ORDER <n>`, literal subtree matching, `globset` globs, `{GIT_ROOT}` expansion, `--show-filtered`, `--only-filtered`) remain usable directly through `teamy-mft query` via opt-in `--rule` and `--rules-file` flags (including `-` for stdin), and programmatically through `QueryPlan`.
3. `teamy-mft query` positional `argv` defaults to `AND` rather than `OR`:
   - `teamy-mft query flower .jar>` matches `flower AND .jar>`, matching `teamy-mft query "flower .jar>"`.
   - `|` remains the `OR` separator with `AND` binding tighter than `OR` (DNF: OR of AND groups), working inside quoted arguments (`"flower .jar> | trees.zip"`) and as standalone tokens (`flower .jar> "|" trees.zip`) through both Figue CLI parsing and `QueryString::parse_inputs`.

### In scope

- Removing `src/cli/command/profile/`, `src/cli/command/rules/`, `.config/teamy-mft-rules-20260607-014026.teamy-mft.teamy_mft_rules`, `src/query/rule_file_profile_selection.rs`, `src/windows_utils/elevation/is_in_builtin_administrators.rs`, `MachineConfig.ignored_rules_path_patterns`, and the unused `ignore` dependency in `Cargo.toml`.
- Refactoring `QueryString` / `QueryGroup` parsing so positional arguments `AND` by default, `|` splits `OR` groups across CLI and library entry points, whitespace-only literal arguments stay supported, and blank segments around `|` stop producing phantom space rules.
- Separating `QueryArgs` (Figue CLI syntax) from `QueryPlan` (normalized domain request and Vox RPC payload), resolving `--rules-file` and relative `--rule` paths on the client boundary, and compiling explicit filter rules inside `QueryRowFilter` across `QuerySession`, `LiveDriveState`, and daemon published fallback.
- Bumping `DAEMON_RPC_COMPAT_VERSION` (`12 -> 13`), updating `tests/query_stream_published.rs`, validating `tests/cli_fuzzing.rs`, updating unit/integration tests, examples, and `README.md`.

### Out of scope

- Consolidating the broader query executor call graph described in `docs/notes/2026-06-16-query-madness.md` (removing duplicated rule discovery across `QuerySession`, `LiveDriveState`, and `daemon.rs` simplifies it incidentally, without redesigning `QueryExecutor`).
- Changing the `.mft_search_index` disk format (`SEARCH_INDEX_VERSION`) or individual `QueryRule` term syntax (`<prefix`, `suffix>`, `<exact>`, `<>`, contains).
- Updating external repositories or `teamy-docs`.
- Running or mutating the installed Windows daemon service or `C:\ProgramData\teamy_mft` during automated validation.

## Confirmed decisions and constraints

### User decisions

- **D1 (Remove profiles and `.teamy_mft_rules` discovery):** Remove both named profiles (`profile`/`profiles`, `--profile`, default-profile sandbox guard) and auto-discovered `.teamy_mft_rules` files (`rules`/`rule`, MFT scanning for `.teamy_mft_rules`, repo `.config/*.teamy_mft_rules`, `MachineConfig.ignored_rules_path_patterns`).
- **D2 (Keep filter rules accessible on `teamy-mft query`):** Retain the rule engine so callers who need complex include/exclude/ordered/glob filtering can still express it directly via `teamy-mft query` (and `QueryPlan`).
- **D3 (Default `argv` to `AND`):** Change the default query planner so multiple positional `argv` elements are `AND`ed instead of `OR`ed.
- **D4 (Keep `|` as `OR` separator everywhere):** Keep `|` as the `OR` separator inside quoted arguments (`"a b | c d"`) and as a standalone argument (`a b "|" c d`), with `AND` binding tighter than `OR`, and fix CLI parsing so `|` works identically through Figue.
- **D5 (Plan location and review gate):** Save this plan under `docs/notes/` for review before implementing.
- **D6 (Remove the profile/sandbox identity constraint):** Remove the default-profile caller identity constraint added in commit `94382c5` (`QueryPlan::ensure_selected_profile_allowed`, `ensure_selected_profile_allowed_for_identity`, its call in `QueryArgs::prepare_runtime`, its 5 unit tests in `src/query/query_plan.rs`, and the now-unused `src/windows_utils/elevation/is_in_builtin_administrators.rs` helper). Non-owner and sandboxed callers are governed solely by filesystem/pipe ACLs and are not blocked by a query-time profile or `BUILTIN\Administrators` token check.

### Architecture and safety constraints

- **Preserve the daemon privilege boundary:** The Windows service runs as `LocalSystem` with a different working directory than the caller. `QueryArgs::into_query_plan` must read `--rules-file` (and stdin `-`) and resolve relative patterns and `{GIT_ROOT}` on the client side before sending `QueryPlan` over Vox RPC. The daemon never opens arbitrary client-supplied file paths or resolves paths against `System32`.
- **Keep CLI syntax separate from domain/RPC types:** `QueryArgs` owns Figue CLI attributes (`query: Vec<String>`, `rule: Vec<String>`, `rules_file: Vec<String>`, output and transport switches). `QueryPlan` owns normalized domain intent (`query: QueryString`, `filter_rules: Vec<QueryFilterRuleLine>`, scope, drive pattern, limit, visibility flags) with no Figue attributes. This also resolves the Figue limitation where `#[facet(args::positional)] Vec<QueryGroup>` converted each argument independently and bypassed `|` splitting.
- **Preserve legacy `machine_config.json` loading:** Existing installations already have `"ignored_rules_path_patterns": [...]` on disk. Removing that field from `MachineConfig` must keep existing config files deserializing cleanly via `facet_json`, verified by a dedicated test.
- **Keep `globset`, remove unused `ignore`:** `globset = "0.4.15"` stays for `QueryFilterRules`; `ignore = "0.4.24"` has zero references in `src/` or `tests/` and should be removed.
- **Repository rules and lints:** Follow `AGENTS.md` (minimize indirection, avoid trivial single-use helper functions, preserve `{subcommand}_cli.rs` layout), `Cargo.toml` lints (`dead_code = "deny"`, `unfulfilled_lint_expectations = "deny"`, pedantic/restriction Clippy), and TeamyStyle (`teamy-docs/src/teamystyle.md`, `good-cli.md`, `cli-parsing.md`).

## Open questions (review before implementing)

Low-impact details below have reversible default assumptions recorded here; confirm or adjust before Phase 1 starts.

1. **CLI rule flag set (`--rule` + `--rules-file` only vs. adding `--include` / `--exclude` shorthand):**
   - *Assumed default:* Expose repeatable `--rule <DIRECTIVE>` and repeatable `--rules-file <PATH>` (`-` for stdin). Do not add separate `--include` / `--exclude` flags in the initial pass because Figue deserializes separate `Vec` fields without preserving their relative order (`--include A --exclude B --include C` would lose interleaving). Add shorthand flags only if you want a fixed, non-interleaved precedence or a single enum flag.
2. **Leading `**/` / `**\` patterns in explicit rules:**
   - *Assumed default:* Treat patterns starting with `**/` or `**\` (for example `--rule "EXCLUDE **\target\**"`) as cross-drive globs rather than prepending the base directory. Patterns without a leading `**` (such as `.`, `src\**`, or `.\**\target\**`) continue to resolve relative to the rules file's parent directory (or client CWD for inline `--rule` and stdin).
3. **Equal-`ORDER` tie-breaking and duplicate-order warnings:**
   - *Assumed default:* Sort compiled rules by ascending `order` (default `0`), breaking ties by explicit declaration order (`--rules-file` in argument/line order, then `--rule` in argument order) instead of alphabetical filename. Remove the `warn!` emitted when multiple rules share the same `ORDER`, because declaration order in explicit CLI flags or one rule file is intentional (for example `--rule "INCLUDE src\**" --rule "EXCLUDE src\generated\**"`).
4. **Explicit empty positional argument (`teamy-mft query ""` or `teamy-mft query foo ""`):**
   - *Assumed default:* Zero positional arguments (`teamy-mft query`) continues to default to `QueryRule::MatchAll` (`<>`). An explicit empty string argument (`""`) fails eagerly with a clear error rather than being silently dropped.

## References

- **Query parsing and planning:** `src/query/query_string.rs`, `src/query/query_group.rs`, `src/query/query_rule.rs`, `src/query/query_plan.rs`, `src/query/query_row_filter.rs`, `src/query/query_filter_rules.rs`, `src/query/rule_file_profile_selection.rs`, `src/query/mod.rs`
- **Query execution paths:** `src/query/query_session.rs`, `src/machine/live_drive_state.rs`, `src/machine/daemon.rs`, `src/query/query_runtime.rs`
- **CLI entry points:** `src/cli/mod.rs`, `src/cli/command/mod.rs`, `src/cli/command/command_cli.rs`, `src/cli/command/query/query_cli.rs`, `src/cli/command/profile/`, `src/cli/command/rules/`
- **Config, elevation, and RPC compatibility:** `src/machine/machine_config.rs`, `src/machine/config.rs`, `src/windows_utils/elevation/is_in_builtin_administrators.rs`, `src/lib.rs`, `tests/query_stream_published.rs`, `tests/cli_fuzzing.rs`
- **Tests, fixtures, examples, and docs:** `src/query/query_session/tests/rules.rs`, `src/query/query_session/tests/drive_selection.rs`, `src/machine/live_drive_state/tests/query.rs`, `src/sync/sync_path.rs`, `examples/query_git_repos.rs`, `examples/query_extension_counts.rs`, `.config/teamy-mft-rules-20260607-014026.teamy-mft.teamy_mft_rules`, `README.md`
- **Validation script:** `check-all.ps1`
- **Style references:** `AGENTS.md`, Teamy Docs `src/teamystyle.md`, `src/good-cli.md`, `src/cli-parsing.md`

## Phases and work items

### [x] 1.1 Switch `QueryString::parse_inputs` to AND-by-default argv with `|` OR groups

**Completion notes:**
- Updated `src/query/query_string.rs` so `QueryString::parse_inputs` appends positional arguments into the current `AND` group by default, splits `|` into `OR` groups both within and across arguments (`AND` binding tighter than `OR`), rejects explicit empty positional arguments, preserves standalone whitespace-only literal arguments, skips blank padding segments around `|`, removes unused OR-per-arg `to_inputs`/`From` impls, and implements `Display`.
- Updated `src/query/query_plan.rs` unit tests for AND-by-default multi-arg queries, inline/standalone `|` equivalence, `"alpha | beta" gamma` precedence, blank `|` padding against space-containing paths, and whitespace-only literals combined with adjacent terms.
- Verified with `cargo test --lib query::query_string` (1 passed) and `cargo test --lib query::query_plan` (35 passed).

**Work:**
- Update `QueryString::parse_inputs` in `src/query/query_string.rs` so positional inputs append into the current `AND` group by default and `|` starts a new `OR` group (both inside one argument and as a standalone `"|"` argument):
  - `["flower", ".jar>"]` and `["flower .jar>"]` both parse to `[[flower, .jar>]]`.
  - `["flower .jar> | trees.zip"]` and `["flower", ".jar>", "|", "trees.zip"]` both parse to `[[flower, .jar>], [trees.zip]]`.
  - `["a | b", "c"]` parses to `[[a], [b, c]]` (`AND` binds tighter than `OR`).
  - A standalone whitespace-only argument without `|` (such as `["   "]` or `["alpha", "   ", "beta"]`) still produces a literal contains rule inside the current `AND` group.
  - Reject explicit empty string arguments (`""`) or inputs that yield zero non-empty groups (such as `["|"]` or `[" | "]`).
- Fix the latent blank-segment bug around `|` in `QueryGroup::parse` / `QueryString::parse_inputs`: when an argument contains `|`, blank/whitespace-only segments around or between `|` (such as `" | flower .jar> |  | trees.zip | "`) must be skipped rather than compiled into a literal `" "` contains rule.
- Remove `#[facet(args::positional, ...)]` from `QueryString` once `QueryArgs` owns CLI argument parsing (or coordinate directly with item 3.2), implement `Display for QueryString` joining groups with `" | "`, and update or remove unused `QueryString::to_inputs` / `From<QueryString> for Vec<String>` so no API still emits old OR-per-arg vectors.
- Update doc comments on `QueryString` and `QueryGroup` to describe AND-by-default argv and `|` OR groups.

**Validation:**
```pwsh
cargo test --lib query::query_string
cargo test --lib query::query_plan
```

**Completion criteria:** Unit tests verify AND-by-default multi-arg parsing, `|` equivalence between single-arg and multi-arg forms, `"a | b" c` precedence, whitespace-only literal preservation, blank `|` padding NOT matching `"other bin.txt"`, and rejection of empty/pipe-only inputs.

### [x] 2.1 Split typed filter-rule specs and remove profile/discovery machinery

**Completion notes:**
- Added dedicated files `src/query/rule_directive.rs` (`RuleDirective`) and `src/query/query_filter_rule_line.rs` (`QueryFilterRuleLine`) deriving `Facet` for Vox RPC and programmatic use, with inline/file/reader parsing, relative-path and `{GIT_ROOT}` resolution, and cross-drive preservation for leading `**/` / `**\` globs.
- Deleted `src/query/rule_file_profile_selection.rs` and refactored `src/query/query_filter_rules.rs` to compile `&[QueryFilterRuleLine]` deterministically by `(order, declaration_index)` with adjacent deduplication, removing all MFT index discovery, `RulesPathIgnoreSet`, `DiscoveredRuleFile`, `DEFAULT_PROFILE_NAME`, `RULES_FILE_EXTENSION`, and profile helpers.
- Verified with `cargo test --lib query::query_filter_rules` (11 passed).

**Work:**
- Give the serializable filter-rule types dedicated discoverable files under `src/query/` (or keep them cleanly exported from `src/query/mod.rs`):
  - `src/query/rule_directive.rs`: `RuleDirective` (`DefaultInclude`, `DefaultExclude`, `Include(String)`, `Exclude(String)`) deriving `Debug, Clone, PartialEq, Eq, Facet` (`#[repr(u8)]`).
  - `src/query/query_filter_rule_line.rs`: `QueryFilterRuleLine` (`order: Option<i64>`, `directive: RuleDirective`) deriving `Debug, Clone, PartialEq, Eq, Facet` for transport in `QueryPlan` over Vox RPC and programmatic construction.
- Delete `src/query/rule_file_profile_selection.rs`.
- Refactor `src/query/query_filter_rules.rs` to remove:
  - `DEFAULT_PROFILE_NAME`, `RULES_FILE_EXTENSION`, `DiscoveredRuleFile`, `RulesPathIgnoreSet`.
  - `discover_rule_files_for_drive_letters`, `discover_rule_files`, `discover_rule_files_for_drive`, `discover_for_drive_letters`, `load_rule_file`, `load_rule_files_in_directory`, `from_discovered_files`, `files`, `profile_name`, `matching_files_for_path`, `discovered_profile_names`, `detect_profile_from_path`, `file_applies_to_profile`, `normalize_profile_name`, `profile_name_from_rules_path`.
- Implement explicit rule parsing, path resolution, and compilation on `QueryFilterRules` / `QueryFilterRuleLine`:
  - Parse inline rule strings (reusing existing `DEFAULT RULE IS INCLUDE|EXCLUDE`, `INCLUDE`, `EXCLUDE`, `ORDER <n>` syntax, rejecting empty or unsupported lines with clear context like `--rule #1`).
  - Load and parse explicit rule files from arbitrary paths (`--rules-file <path>`) and stdin (`--rules-file -`, rejecting duplicate `-`), skipping blank lines and `#` comments, reporting `<path>:<line>` or `<stdin>:<line>` on errors.
  - Resolve `INCLUDE`/`EXCLUDE` patterns at the caller boundary:
    - Expand `{GIT_ROOT}` from the file's parent directory (or CWD for inline `--rule` and stdin).
    - Keep absolute paths and cross-drive globs starting with `**/` or `**\` unprefixed.
    - Join other relative patterns (`.`, `src\**`, `.\**\target\**`) against the base directory.
  - Compile `&[QueryFilterRuleLine]` into `Option<QueryFilterRules>` (`Ok(None)` when empty):
    - Reject conflicting `DEFAULT RULE IS INCLUDE` vs `DEFAULT RULE IS EXCLUDE`.
    - Compile literal subtrees and case-insensitive `globset` globs (`backslash_escape(false)`).
    - Deduplicate identical `(order, include, semantic_key)` rules and sort by ascending `order` (default `0`) then declaration index so later rules override earlier rules at the same `order`.
- Update `src/query/mod.rs` exports accordingly.

**Validation:**
```pwsh
cargo test --lib query::query_filter_rules
```

**Completion criteria:** `QueryFilterRules` has zero index-discovery or profile code, compiles explicit inline and file/stdin rules with deterministic precedence, and passes focused unit tests for literal subtrees, cross-drive `**/` globs, relative globs, `{GIT_ROOT}`, `ORDER` and declaration-order precedence, deduplication, conflicting defaults, and invalid syntax/globs.

### [x] 3.1 Separate `QueryArgs` from `QueryPlan` and remove the default-profile guard

**Completion notes:**
- Derived native `Facet` on `QueryNeedle`, `QueryRule`, `QueryGroup`, and `QueryString` (removing Figue attributes and string proxy indirection from domain/RPC query types).
- Updated `QueryPlan` (`src/query/query_plan.rs`) to drop `profile`, `ensure_selected_profile_allowed`, `ensure_selected_profile_allowed_for_identity`, and their 5 unit tests, adding `filter_rules: Vec<QueryFilterRuleLine>`.
- Deleted `src/windows_utils/elevation/is_in_builtin_administrators.rs` and removed its re-export in `src/windows_utils/elevation/mod.rs`.
- Updated `QueryRowFilter::new(request: &QueryPlan)` to compile `request.filter_rules` directly.
- Updated `QueryArgs` (`src/cli/command/query/query_cli.rs`) to own CLI fields (`query`, `r#in`, `rule`, `rules_file`, `drive_letter_pattern`, `limit`, visibility flags, `density`, `no_daemon`, `daemon`) and resolve `--rules-file` (including `-` for stdin) and inline `--rule` directives on the client via `QueryArgs::to_query_plan()`.
- Verified with `cargo test --lib cli::command::query` and `cargo test --test cli_fuzzing` (2 passed).

**Work:**
- Update `QueryPlan` (`src/query/query_plan.rs`):
  - Remove `pub profile: Option<String>`, `ensure_selected_profile_allowed`, `ensure_selected_profile_allowed_for_identity`, and their profile-guard unit tests.
  - Remove `figue` CLI attributes from `QueryPlan` (keeping `Facet`, `PartialEq`, `Debug`, `Default`, `Clone`; remove `Arbitrary` if only CLI types need it, or retain if tests use it).
  - Add `pub filter_rules: Vec<QueryFilterRuleLine>` (default empty).
  - Update `QueryPlan::parse_inputs` and `QueryPlan::new` to use the AND-by-default `QueryString::parse_inputs`.
- Delete `src/windows_utils/elevation/is_in_builtin_administrators.rs` and remove its module/re-export in `src/windows_utils/elevation/mod.rs` (verify no other callers exist).
- Update `QueryRowFilter` (`src/query/query_row_filter.rs`):
  - Change `QueryRowFilter::new(request: &QueryPlan)` to compile `QueryFilterRules::compile(&request.filter_rules)?` internally so every execution path uses one implementation.
- Update `QueryArgs` (`src/cli/command/query/query_cli.rs`):
  - Define CLI fields directly on `QueryArgs` (instead of flattening `QueryPlan`):
    - `#[facet(args::positional, default)] pub query: Vec<String>` with help text documenting AND-by-default terms and `|` OR separation.
    - `#[facet(args::named, default)] pub r#in: Vec<String>`
    - `#[facet(args::named, default)] pub rule: Vec<String>` with help text documenting rule directives (`DEFAULT RULE IS INCLUDE|EXCLUDE`, `INCLUDE`, `EXCLUDE`, `ORDER <n>`).
    - `#[facet(args::named, default)] pub rules_file: Vec<String>` with help text documenting opt-in plain-text rule files and `-` for stdin.
    - `#[facet(args::named, args::alias = "drive", default)] pub drive_letter_pattern: DriveLetterPattern`
    - `#[facet(args::named, default)] pub limit: QueryLimit`
    - `#[facet(args::named, default)] pub include_deleted: bool`
    - `#[facet(args::named, default)] pub only_deleted: bool`
    - `#[facet(args::named, default)] pub show_filtered: bool`
    - `#[facet(args::named, default)] pub only_filtered: bool`
    - `#[facet(args::named, default)] pub density: QueryResultsOutputDensity`
    - `#[facet(args::named, default)] pub no_daemon: bool`
    - `#[facet(args::named, default)] pub daemon: bool`
  - Add `QueryArgs::into_query_plan(&self) -> eyre::Result<QueryPlan>` (or `build_plan(&self)`):
    - Reject `--daemon` + `--no-daemon`.
    - Parse `self.query` (`QueryString::default()` when empty; `QueryString::parse_inputs(&self.query)?` when non-empty) and emit the whitespace-only warning if any rule is empty/whitespace-only.
    - Load `self.rules_file` (handling `-` once) then parse `self.rule`, resolving relative paths and `{GIT_ROOT}` on the client side, and validate compilation eagerly before touching indexes or starting daemon RPC.
  - Update `QueryArgs::invoke_and_print`, `QueryArgs::visit_rows`, `QueryArgs::new`, and the `#[instrument]` fields (replacing `profile` with `rule_count` / `rules_file_count`).

**Validation:**
```pwsh
cargo test --lib cli::command::query
cargo test --test cli_fuzzing
```

**Completion criteria:** `QueryArgs` parses positional AND queries, `|` OR queries, `--rule`, and `--rules-file`; converts cleanly into a resolved `QueryPlan`; and passes Figue roundtrip and consistency fuzzing in `tests/cli_fuzzing.rs`.

### [x] 3.2 Remove rule auto-discovery from query execution paths and update daemon RPC

**Completion notes:**
- Removed `QueryFilterRules::discover_for_drive_letters` from `QuerySession::visit_selected_published_index_rows`, `LiveDriveState::query`, and `daemon::query_published_drive`; all three now call `QueryRowFilter::new(request)` directly (`LiveDriveState` maps invalid filter rules to `MachineError::request_invalid`).
- Bumped `DAEMON_RPC_COMPAT_VERSION` in `src/lib.rs` from `12` to `13`.
- Updated `tests/query_stream_published.rs` to validate `QueryFilterRuleLine::SHAPE` and `RuleDirective::SHAPE` and roundtrip populated `plan.filter_rules` over Vox RPC.
- Verified with `cargo test --test query_stream_published` (5 passed), `cargo test --lib query::query_session`, `cargo test --lib machine::live_drive_state::tests::query`, and `cargo test --lib machine::daemon`.

**Work:**
- Update `QuerySession::visit_selected_published_index_rows` (`src/query/query_session.rs`) to call `QueryRowFilter::new(query_plan)?` directly and remove `QueryFilterRules::discover_for_drive_letters`.
- Update `LiveDriveState::query` (`src/machine/live_drive_state.rs`) to call `QueryRowFilter::new(request)` directly, mapping invalid filter-rule errors to `MachineError::request_invalid`, and remove `QueryFilterRules::discover_for_drive_letters`.
- Update `query_published_drive` (`src/machine/daemon.rs`) to call `QueryRowFilter::new(request)?` directly and remove the `discover_for_drive_letters` + fallback-on-error block.
- Bump `DAEMON_RPC_COMPAT_VERSION` in `src/lib.rs` from `12` to `13`.
- Update `tests/query_stream_published.rs`:
  - Validate `QueryFilterRuleLine::SHAPE` and `RuleDirective::SHAPE` alongside `QueryPlan::SHAPE`.
  - Replace `plan.profile = Some("integration".into())` in `sample_plan()` with populated `plan.filter_rules` so explicit rules roundtrip over Vox RPC.
  - Update the pinned `MethodId` assertion if Vox includes field shapes in method ID calculation (verify exact ID from test run).

**Validation:**
```pwsh
cargo test --test query_stream_published
cargo test --lib query::query_session
cargo test --lib machine::live_drive_state::tests::query
cargo test --lib machine::daemon
```

**Completion criteria:** Local `QuerySession`, `LiveDriveState`, and daemon published fallback all filter solely from `QueryPlan.filter_rules` with zero MFT discovery scans; Vox RPC roundtrip tests pass with `DAEMON_RPC_COMPAT_VERSION = 13`.

### [x] 3.3 Remove `profile` and `rules` CLIs, config ignore patterns, repo rules file, and unused `ignore` crate

**Completion notes:**
- Deleted `src/cli/command/profile/`, `src/cli/command/rules/`, and `.config/teamy-mft-rules-20260607-014026.teamy-mft.teamy_mft_rules` (plus empty `.config/`), removing `Command::Profile` and `Command::Rule` from `src/cli/command/command_cli.rs` and `src/cli/command/mod.rs`.
- Removed `MachineConfig.ignored_rules_path_patterns`, `DEFAULT_IGNORED_RULES_PATH_PATTERNS`, and `default_ignored_rules_path_patterns`, adding a deserialization regression test in `src/machine/machine_config.rs` confirming legacy `machine_config.json` files containing `"ignored_rules_path_patterns"` still load cleanly and omit the field on re-serialization.
- Removed unused `ignore = "0.4.24"` from `Cargo.toml` (keeping `globset = "0.4.15"`).
- Verified with `cargo test --lib machine::machine_config`, `cargo test --lib cli::tests`, and `cargo test --test cli_fuzzing`.

**Work:**
- Delete `src/cli/command/profile/` and remove `pub mod profile;` from `src/cli/command/mod.rs` and `Command::Profile(ProfileArgs)` from `src/cli/command/command_cli.rs`.
- Delete `src/cli/command/rules/` and remove `pub mod rules;` from `src/cli/command/mod.rs` and `Command::Rule(RuleArgs)` from `src/cli/command/command_cli.rs`.
- Delete `.config/teamy-mft-rules-20260607-014026.teamy-mft.teamy_mft_rules` (and remove empty `.config/` directory).
- Remove `ignored_rules_path_patterns` from `MachineConfig` (`src/machine/machine_config.rs`) and `DEFAULT_IGNORED_RULES_PATH_PATTERNS` / `default_ignored_rules_path_patterns` from `src/machine/config.rs`.
  - Replace the unit tests in `src/machine/machine_config.rs` with a regression test verifying that a legacy `machine_config.json` containing `"ignored_rules_path_patterns": ["**/$RECYCLE.BIN/**"]` still deserializes cleanly and omits the removed field on re-serialization.
- Remove unused `ignore = "0.4.24"` from `Cargo.toml` (refresh `Cargo.lock` via Cargo build/test).

**Validation:**
```pwsh
cargo test --lib machine::machine_config
cargo test --lib cli::tests
cargo test --test cli_fuzzing
```

**Completion criteria:** `teamy-mft profile`, `teamy-mft profiles`, `teamy-mft rule`, `teamy-mft rules`, and `teamy-mft query --profile` no longer exist; legacy `machine_config.json` files still load cleanly; `Cargo.toml` has no unused `ignore` dependency.

### [x] 4.1 Update tests, examples, and documentation; run full repository checks

**Completion notes:**
- Updated `src/cli/mod.rs`, `src/query/query_session/tests/rules.rs`, `src/query/query_session/tests/drive_selection.rs`, `src/query/query_session/tests/overlays.rs`, `src/machine/live_drive_state/tests/query.rs`, and `src/sync/sync_path.rs` with AND-by-default CLI contract tests, `|` OR equivalence tests, explicit `--rule`/`--rules-file` tests, and negative tests ensuring removed `profile`/`rules`/`--profile` syntax fails and stray `*.teamy_mft_rules` files on disk have no effect.
- Updated `examples/query_git_repos.rs` and `examples/query_extension_counts.rs` to use `QueryRuntime::published_index_only()` with `QueryPlan` directly.
- Updated `README.md` with AND-by-default argv, `|` OR, `--rule`/`--rules-file`, and current `QueryPlan`/`QueryRuntime` library usage examples.
- Ran `rustup run nightly -- cargo fmt --all`, `./check-all.ps1` (exit 0: format check, clippy `--all-targets --all-features --no-deps -- -D warnings`, build `--all-features`, 385 lib tests + all integration tests + doctests), `cargo build --examples` (exit 0), inspected `target\debug\teamy-mft.exe --help` and `query --help`, and audited remaining references with `rg`.

**Work:**
- Update `src/cli/mod.rs` tests:
  - Remove `profile_accepts_profiles_alias`, `profile_tutorial_parses`, `rules_accepts_drive_long_alias`, `rules_add_accepts_rules_file_and_drive_alias`, and `rules_remove_parses_directive_based_shape`.
  - Use neutral filenames in `move` / `sync` CLI parse tests instead of `*.teamy_mft_rules`.
  - Add CLI contract tests verifying:
    - `query flower .jar>` produces one `AND` group (`[flower, .jar>]`).
    - `query "flower .jar>"` produces the same `AND` group.
    - `query "flower .jar> | trees.zip"` and `query flower .jar> "|" trees.zip` produce the same two `OR` groups.
    - `query --rule "EXCLUDE **\target\**" .rs>` and `query --rules-file <path> .rs>` parse and resolve into `QueryPlan.filter_rules`.
    - `profile list`, `rules list`, and `query --profile foo bar` are rejected by strict CLI parsing.
- Update `src/query/query_session/tests/rules.rs`, `src/query/query_session/tests/drive_selection.rs`, `src/machine/live_drive_state/tests/query.rs`, and `src/sync/sync_path.rs`:
  - Replace `.teamy_mft_rules` discovery tests with explicit `QueryPlan.filter_rules` tests proving `INCLUDE`/`EXCLUDE`/`ORDER`/`DEFAULT RULE IS EXCLUDE`, `--show-filtered`, `--only-filtered`, and invalid filter rule rejection work identically in `QuerySession` and `LiveDriveState`, and proving stray `*.teamy_mft_rules` files on disk have no effect on queries.
- Update `examples/query_git_repos.rs` and `examples/query_extension_counts.rs` to use `QueryRuntime::published_index_only().visit_rows(...)` with `QueryPlan` directly (matching `examples/query_software_counts.rs` and TeamyStyle's separation of CLI structs from library calls).
- Update `README.md`:
  - Replace old OR-by-default query example (`teamy-mft query ".mp4> album" ".opus> album" ".mp3> album"`) with AND-by-default and `|` OR examples (`teamy-mft query album .mp4>`, `teamy-mft query "album .mp4> | album .opus> | album .mp3>"`).
  - Replace `profile` and `rules` CLI examples with explicit `teamy-mft query --rule ...` / `--rules-file ...` examples.
  - Update the outdated `Library Usage` snippet (currently referencing removed `QueryExecutionOptions` / `QueryIgnoreBehavior`) to match the real `QueryPlan` / `QueryRuntime` / `QuerySession` API.
- Run a final audit search across `src/`, `tests/`, `examples/`, and `README.md` for leftover references to `teamy_mft_rules`, `DEFAULT_PROFILE_NAME`, `RuleFileProfileSelection`, `ensure_selected_profile_allowed`, `is_in_builtin_administrators`, and `ignored_rules_path_patterns`.

**Validation:**
```pwsh
./check-all.ps1
cargo test --test cli_fuzzing
cargo test --test query_stream_published
cargo build --examples
```

**Completion criteria:** `./check-all.ps1` (nightly `rustfmt --check`, `cargo clippy --all-targets --all-features --no-deps -- -D warnings`, `cargo build --all-features`, non-Tracy test suite) and example builds all pass with zero warnings; no stale profile or `.teamy_mft_rules` references remain in production code or docs.

## Overall completion criteria

- All work items `1.1` through `4.1` are marked `[x]` with concrete command outcomes recorded in completion notes.
- `./check-all.ps1` exits 0 on a clean, formatted worktree.
- CLI contract tests prove:
  - `teamy-mft query a b` is `a AND b`.
  - `teamy-mft query "a b | c d"` and `teamy-mft query a b "|" c d` both produce `(a AND b) OR (c AND d)`.
  - `teamy-mft query --rule ...` and `--rules-file ...` apply complex rules identically in local and daemon paths without automatic `.teamy_mft_rules` scanning.
  - `profile`, `rules`, and `--profile` are removed.
- `QueryPlan::ensure_selected_profile_allowed` / `is_in_builtin_administrators` are completely removed (no query-time owner-SID or `BUILTIN\Administrators` profile gate remains).
- Legacy `machine_config.json` deserialization and `DAEMON_RPC_COMPAT_VERSION` (`13`) compatibility tests pass.

## Key risks and mitigations

| Risk | Mitigation |
| --- | --- |
| Existing installed `machine_config.json` contains `"ignored_rules_path_patterns"` | Verify `MachineConfig` has no `deny_unknown_fields` and add a deserialization regression test in `src/machine/machine_config.rs`. |
| Running installed daemon rejects or misdecodes updated `QueryPlan` wire shape | Bump `DAEMON_RPC_COMPAT_VERSION` from `12` to `13` and validate schema + roundtrip in `tests/query_stream_published.rs`. |
| Figue roundtrip fuzzing fails on `QueryArgs` positional or named `Vec<String>` edge cases | Run `cargo test --test cli_fuzzing` immediately in item `3.1` and adjust `QueryArgs` / `Arbitrary` before proceeding. |
| Relative `--rule` or `--rules-file` paths behave differently under `--daemon` (running as `LocalSystem` in `System32`) | Load rule files and resolve relative paths / `{GIT_ROOT}` on the client inside `QueryArgs::into_query_plan()` before RPC transport. |
| Unquoted `|` is interpreted as a pipeline operator in PowerShell and bash | Document quoting (`"a b | c d"` and `a b "|" c d`) clearly in `QueryArgs` CLI help text and `README.md`. |
