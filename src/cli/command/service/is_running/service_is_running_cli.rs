use crate::machine::MachineConfig;
use arbitrary::Arbitrary;
use facet::Facet;
use std::io::Write;
use teamy_cancellation::CancellableWriter;
use teamy_cancellation::CancellationScope;
use tracing::debug;
use tracing::info;
use tracing::warn;

#[derive(Facet, Arbitrary, PartialEq, Debug, Default)]
pub struct ServiceIsRunningArgs;

impl ServiceIsRunningArgs {
    /// # Errors
    ///
    /// This command exits with status 1 when the daemon is not running or cannot be queried.
    pub fn invoke(self, cancellation_scope: &CancellationScope) -> eyre::Result<()> {
        cancellation_scope.bail_if_cancelled()?;
        let is_running = MachineConfig::load_if_present()
            .ok()
            .flatten()
            .is_some_and(|config| {
                let (logs_tx, logs_rx) =
                    vox::channel::<crate::machine::daemon_log::DaemonLogWireEvent>();
                let log_drain = crate::machine::daemon_log::spawn_stderr_log_drain(logs_rx);
                let result = crate::machine::ipc::ping(&config, logs_tx);
                drop(log_drain);
                if let Err(error) = &result {
                    debug!(error = %error, "daemon ping failed while checking running state");
                }
                result.is_ok()
            });
        if is_running {
            info!(is_running, "daemon status");
        } else {
            warn!(is_running, "daemon status");
        }
        if is_running {
            let mut stdout = std::io::stdout().lock();
            let mut writer = CancellableWriter::new(&mut stdout, cancellation_scope);
            writeln!(writer, "Daemon is running.")?;
            writer.flush()?;
        } else {
            std::process::exit(1);
        }
        Ok(())
    }
}
