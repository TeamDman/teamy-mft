#![warn(clippy::absolute_paths, unused_qualifications)]

use crate::logging_init::terminal_logging_handle;
use crate::machine::MachineConfig;
use crate::machine::daemon_log::DaemonLogWireEvent;
use crate::machine::daemon_log::spawn_stderr_log_drain;
use crate::machine::ipc;
use crate::sync::SyncPlan;
use crate::sync::SyncProgressEvent;
use crate::sync::SyncRequest;
use crate::sync::sync_path_into_published_overlay;
use crate::sync::sync_path_recursively_into_published_overlay;
use crate::terminal::TerminalLoggingHandle;
use crate::ui::run_sync_with_inline_ui;
use crate::windows_utils::elevation::ensure_elevated;
use arbitrary::Arbitrary;
use facet::Facet;
use figue::{self as args};
use std::io;
use std::io::Write;
use std::time::Duration;
use teamy_cancellation::CancellableWriter;
use teamy_cancellation::CancellationScope;
use tokio::runtime::Builder;

#[derive(Facet, PartialEq, Debug, Arbitrary, Default)]
pub struct SyncArgs {
    #[facet(flatten)]
    pub plan: SyncPlan,

    /// Bypass the machine daemon and run sync work directly in this process
    #[facet(args::named, default)]
    pub no_daemon: bool,

    /// Ask the machine daemon to run sync work
    #[facet(args::named, default)]
    pub daemon: bool,

    /// Disable the inline Ratatui progress UI on stderr and use plain tracing output
    #[facet(args::named, default)]
    pub no_ui: bool,
}

impl SyncArgs {
    /// Sync MFT data from drives.
    ///
    /// # Errors
    ///
    /// Returns an error if the machine daemon is not installed, cannot be started,
    /// or rejects the sync request.
    pub fn invoke(
        self,
        console_pid: Option<u32>,
        cancellation_scope: &CancellationScope,
    ) -> eyre::Result<()> {
        let plan = self.plan;
        eyre::ensure!(
            !(self.daemon && self.no_daemon),
            "`--daemon` and `--no-daemon` cannot be used together"
        );
        eyre::ensure!(
            !plan.recursive || plan.path.is_some(),
            "`--recursive` requires a target path"
        );

        let terminal_logging = terminal_logging_handle();
        if self.daemon {
            Self::invoke_daemon(plan, self.no_ui, &terminal_logging, cancellation_scope)
        } else {
            Self::invoke_local(
                &plan,
                self.no_ui,
                console_pid,
                &terminal_logging,
                cancellation_scope,
            )
        }
    }

    fn invoke_daemon(
        plan: SyncPlan,
        no_ui: bool,
        terminal_logging: &TerminalLoggingHandle,
        cancellation_scope: &CancellationScope,
    ) -> eyre::Result<()> {
        cancellation_scope.bail_if_cancelled()?;
        let config = MachineConfig::load_for_client()?;
        ipc::ensure_daemon_ready(&config)?;
        if plan.path.is_some() {
            let (progress_tx, _progress_rx) = vox::channel::<SyncProgressEvent>();
            let (logs_tx, logs_rx) = vox::channel::<DaemonLogWireEvent>();
            let log_drain = spawn_stderr_log_drain(logs_rx);
            let result = ipc::sync(&config, plan, progress_tx, logs_tx, cancellation_scope);
            let _ = log_drain.join();
            return result;
        }
        let expected_drive_count = plan
            .drive_letter_pattern
            .clone()
            .into_drive_letters()
            .map_or(1, |drives| drives.len());
        let runtime = Builder::new_current_thread().enable_all().build()?;
        runtime.block_on(run_sync_with_inline_ui(
            no_ui,
            true,
            expected_drive_count,
            terminal_logging,
            cancellation_scope,
            move |progress_reporter, cancel| async move {
                let (logs_tx, logs_rx) = vox::channel::<DaemonLogWireEvent>();
                let log_drain = spawn_stderr_log_drain(logs_rx);
                let (progress_tx, mut progress_rx) = vox::channel::<SyncProgressEvent>();
                let progress_drain = tokio::spawn(async move {
                    while let Ok(Some(event)) = progress_rx.recv().await {
                        progress_reporter.emit(event.get().clone());
                    }
                });
                let result = ipc::sync_async(&config, plan, progress_tx, logs_tx, &cancel).await;
                let _ = tokio::time::timeout(Duration::from_secs(1), progress_drain).await;
                let _ = log_drain.join();
                result
            },
        ))
    }

    fn invoke_local(
        plan: &SyncPlan,
        no_ui: bool,
        console_pid: Option<u32>,
        terminal_logging: &TerminalLoggingHandle,
        cancellation_scope: &CancellationScope,
    ) -> eyre::Result<()> {
        let sync_dir = MachineConfig::load()?.sync_dir;
        if let Some(path) = plan.path.as_deref() {
            ensure_elevated(console_pid)?;
            let drive_letter = if plan.recursive {
                sync_path_recursively_into_published_overlay(&sync_dir, path)?
            } else {
                sync_path_into_published_overlay(&sync_dir, path)?
            };
            let mut stdout = io::stdout().lock();
            let mut writer = CancellableWriter::new(&mut stdout, cancellation_scope);
            if plan.recursive {
                writeln!(
                    writer,
                    "Updated published overlay for drive {drive_letter} with subtree {path}"
                )?;
            } else {
                writeln!(
                    writer,
                    "Updated published overlay for drive {drive_letter} with path {path}"
                )?;
            }
            writer.flush()?;
            return Ok(());
        }
        // Elevate BEFORE opening the inline terminal so an unelevated parent never enables
        // raw mode while waiting on the elevated child process.
        ensure_elevated(console_pid)?;
        let drive_letters = plan.drive_letter_pattern.clone().into_drive_letters()?;
        let expected_drive_count = drive_letters.len();
        let request = SyncRequest {
            sync_dir: sync_dir.into_inner(),
            drive_letters,
            if_exists: plan.if_exists,
            parallel: plan.parallel,
            console_pid,
        };
        let runtime = Builder::new_current_thread().enable_all().build()?;
        runtime.block_on(run_sync_with_inline_ui(
            no_ui,
            false,
            expected_drive_count,
            terminal_logging,
            cancellation_scope,
            move |progress, cancel| async move {
                request
                    .execute_with_progress(&progress, false, &cancel)
                    .await
                    .map(|_| ())
            },
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::SyncArgs;
    use crate::cancellation::CancellationToken;
    use crate::cli::Cli;
    use crate::cli::command::Command;
    use crate::domain::ParallelismLimit;
    use crate::sync::SyncPlan;

    #[test]
    fn recursive_sync_requires_target_path() {
        CancellationToken::new()
            .with_scope(|scope| {
                let error = SyncArgs {
                    plan: SyncPlan {
                        recursive: true,
                        ..SyncPlan::default()
                    },
                    ..SyncArgs::default()
                }
                .invoke(None, &scope)
                .expect_err("recursive sync without a path should fail before execution");

                assert!(
                    error
                        .to_string()
                        .contains("`--recursive` requires a target path")
                );
                eyre::Ok(())
            })
            .unwrap();
    }

    #[test]
    fn sync_cli_defaults_to_automatic_parallelism_and_accepts_no_ui_and_fixed_override() {
        let default_cli: Cli = figue::from_slice(&["sync", "--drive", "C"]).unwrap();
        let Command::Sync(default_args) = default_cli.command else {
            panic!("expected sync command");
        };
        assert_eq!(default_args.plan.parallel, ParallelismLimit::Automatic);
        assert!(!default_args.no_ui);

        let override_cli: Cli =
            figue::from_slice(&["sync", "--daemon", "--no-ui", "--parallel", "2"]).unwrap();
        let Command::Sync(override_args) = override_cli.command else {
            panic!("expected sync command");
        };
        assert!(override_args.daemon);
        assert!(override_args.no_ui);
        assert_eq!(override_args.plan.parallel, 2usize.into());
    }
}
