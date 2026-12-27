use crate::machine::MachineConfig;
use crate::machine::config::DEFAULT_SERVICE_NAME;
use crate::machine::ipc::shutdown as shutdown_daemon;
use crate::machine::service::WindowsServiceState;
use crate::machine::service::query_service_state;
use crate::machine::service::stop_service_if_running;
use crate::machine::service::wait_for_stopped;
use arbitrary::Arbitrary;
use eyre::WrapErr;
use facet::Facet;
use figue::{self as args};
use std::io::Write;
use teamy_cancellation::CancellableWriter;
use teamy_cancellation::CancellationScope;
use tracing::info;
use tracing::warn;

#[derive(Facet, Arbitrary, PartialEq, Debug, Default)]
pub struct ServiceStopArgs {
    /// Skip daemon RPC shutdown and directly stop the Windows service, elevating if needed.
    #[facet(args::named, default)]
    pub force: bool,
}

impl ServiceStopArgs {
    /// # Errors
    ///
    /// Returns an error if the service cannot be stopped.
    pub fn invoke(
        self,
        console_pid: Option<u32>,
        cancellation_scope: &CancellationScope,
    ) -> eyre::Result<()> {
        cancellation_scope.bail_if_cancelled()?;
        let config = MachineConfig::load_for_client()?;
        let service_name = if config.service_name.is_empty() {
            DEFAULT_SERVICE_NAME
        } else {
            &config.service_name
        };
        let was_running = if self.force {
            crate::windows_utils::elevation::ensure_elevated(console_pid)?;
            stop_service_if_running(service_name)?
        } else {
            match query_service_state(service_name)? {
                WindowsServiceState::Running | WindowsServiceState::StartPending => {
                    let (logs_tx, logs_rx) =
                        vox::channel::<crate::machine::daemon_log::DaemonLogWireEvent>();
                    let log_drain = crate::machine::daemon_log::spawn_stderr_log_drain(logs_rx);
                    match shutdown_daemon(&config, logs_tx) {
                        Ok(()) => {
                            drop(log_drain);
                            wait_for_stopped(service_name, std::time::Duration::from_secs(10))
                            .wrap_err_with(|| {
                                format!(
                                    "Timed out waiting for {service_name} to stop after daemon shutdown request"
                                )
                            })?;
                            true
                        }
                        Err(error) => {
                            drop(log_drain);
                            warn!(
                                service_name,
                                error = %error,
                                "Daemon shutdown failed; falling back to service stop"
                            );
                            stop_service_if_running(service_name)?
                        }
                    }
                }
                WindowsServiceState::StopPending => {
                    wait_for_stopped(service_name, std::time::Duration::from_secs(10))
                        .wrap_err_with(|| {
                            format!("Timed out waiting for {service_name} to finish stopping")
                        })?;
                    true
                }
                WindowsServiceState::Stopped
                | WindowsServiceState::Missing
                | WindowsServiceState::Unknown(_) => false,
            }
        };
        info!(
            service_name,
            was_running, "Machine daemon is now no longer running"
        );
        let mut stdout = std::io::stdout().lock();
        let mut writer = CancellableWriter::new(&mut stdout, cancellation_scope);
        writeln!(writer, "Stopped {service_name}")?;
        writer.flush()?;
        Ok(())
    }
}
