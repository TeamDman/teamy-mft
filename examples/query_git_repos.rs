//! Find all git repositories visible in the MFT search index.
//!
//! Uses `<.git>` (exact terminal-segment match) so it returns exact `.git`
//! directories without matching `.gitignore`, `.github`, `project.git`, etc.
//!
//! # Usage
//!
//! ```bash
//! cargo run --example query_git_repos
//! ```
//!
//! Requires a synced MFT index. Run `teamy-mft sync` first if needed.

use std::io::Write;
use teamy_cancellation::CancellableWriter;
use teamy_mft::cancellation::install_ctrlc_handler;
use teamy_mft::cli::command::query::QueryArgs;
use teamy_mft::query::ControlFlow;
use teamy_mft::query::QueryNeedle;
use teamy_mft::query::QueryPlan;
use teamy_mft::query::QueryRule;

fn main() -> eyre::Result<()> {
    color_eyre::install()?;
    let cancel = install_ctrlc_handler()?;

    cancel.with_scope(|cancel| {
        let query = QueryArgs {
            plan: QueryPlan::single_rule(QueryRule::EqualsCaseInsensitive(QueryNeedle::new(
                ".git",
            ))),
            ..Default::default()
        };
        let mut stdout = std::io::stdout().lock();
        let mut writer = CancellableWriter::new(&mut stdout, &cancel);
        query.visit_rows(&cancel, |row| {
            // path is the .git dir; print its parent (the repo root)
            if let Some(repo_root) = row.parent() {
                writeln!(writer, "{}", repo_root.display())?;
            }
            Ok(ControlFlow::Continue(()))
        })?;
        writer.flush()?;

        Ok(())
    })
}
