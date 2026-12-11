# Teamy MFT

[![crates.io](https://img.shields.io/crates/v/teamy-mft.svg)](https://crates.io/crates/teamy-mft)

Command-line toolkit for interacting with the NTFS Master File Table on Windows.

## Installation

```bash
cargo install --path .
```

## Demo

[YouTube demo](https://youtu.be/bCeMz1AZw-E)

```
# Sync the MFT for all drives (auto-elevates via UAC if needed)
teamy-mft sync

# Inspect cache freshness for the indexed query files on each drive
teamy-mft status

# Query indexed paths (positional arguments are ANDed; quote `|` for OR groups)
teamy-mft query album .mp4>
teamy-mft query "album .mp4> | album .opus> | album .mp3>"
teamy-mft query album .mp4> "|" album .opus>

# Apply explicit filter rules directly on a query
teamy-mft query .rs> --rule "EXCLUDE **\\target\\**"

# Combine allowlist rules with explicit ordering (or load them from a file / stdin via --rules-file)
teamy-mft query .java> --rule "DEFAULT RULE IS EXCLUDE" --rule "ORDER 100 INCLUDE C:\\Repos\\Minecraft\\**\\*.java"
teamy-mft query .rs> --rules-file .\filters.rules
```

## Library Usage

```rust
use std::ops::ControlFlow;
use teamy_mft::cancellation::install_ctrlc_handler;
use teamy_mft::query::QueryFilterRuleLine;
use teamy_mft::query::QueryNeedle;
use teamy_mft::query::QueryPlan;
use teamy_mft::query::QueryRule;
use teamy_mft::query::QueryRuntime;

fn main() -> eyre::Result<()> {
    let cancel = install_ctrlc_handler()?;
    cancel.with_scope(|cancel| {
        let mut plan = QueryPlan::single_rule(QueryRule::EqualsCaseInsensitive(
            QueryNeedle::new(".git"),
        ));
        plan.filter_rules
            .push(QueryFilterRuleLine::parse(r"EXCLUDE **\target\**")?);

        QueryRuntime::published_index_only().visit_rows(plan, &cancel, |row| {
            if let Some(repo_root) = row.parent() {
                println!("{} ({})", repo_root.display(), row.path);
            }
            Ok(ControlFlow::Continue(()))
        })
    })
}
```

See [`examples/query_git_repos.rs`](examples/query_git_repos.rs) for a runnable version.

## CLI

```
❯ teamy-mft --help     
teamy-mft.exe 0.7.0 (rev <git>, built <local datetime>)

Teamy MFT command-line interface.
Environment variables:
- `TEAMY_MFT_SYNC_DIR`: override the persisted sync directory for commands that read cached data.

USAGE:
    teamy-mft.exe [OPTIONS] <COMMAND>

OPTIONS:
        --debug
            Enable debug logging
        --log-filter <STRING>
        --log-file <STRING>
        --json <STRING>
            Emit structured JSON logs alongside stderr output.
        --console-pid <U32>
            Console PID for console reuse (hidden)
    -h, --help
            Show help message and exit.
    -V, --version
            Show version and exit.
        --completions <bash,zsh,fish>
            Generate shell completions.

COMMANDS:
    sync
            Write .mft and .mft_search_index files (will auto-elevate via UAC if not already running as administrator)
    status
        Show per-drive cache freshness for `.mft` and `.mft_search_index` files
    list-paths
            Produce newline-delimited list of file paths for matching drives from cached .mft files
    get-sync-dir
            Get the currently configured sync directory
    set-sync-dir
            Set the sync directory (defaults to current directory if omitted)
    query
            Query indexed file paths (substring match) across cached `.mft_search_index` files


Implementation:
    src\cli\mod.rs
    https://github.com/TeamDman/teamy-mft/blob/12b4a4f/src/cli/mod.rs
```

