use crate::machine::MachineConfig;
use crate::machine::config::DEFAULT_SERVICE_NAME;
use crate::machine::service::query_service_state;
use arbitrary::Arbitrary;
use facet::Facet;
use std::io::Write;
use teamy_cancellation::CancellableWriter;
use teamy_cancellation::CancellationScope;

#[derive(Facet, Arbitrary, PartialEq, Debug, Default)]
pub struct ServiceStatusArgs;

impl ServiceStatusArgs {
    /// # Errors
    ///
    /// Returns an error if the service state cannot be queried.
    pub fn invoke(self, cancellation_scope: &CancellationScope) -> eyre::Result<()> {
        cancellation_scope.bail_if_cancelled()?;
        let config = MachineConfig::load_if_present()?;
        let service_name = config.as_ref().map_or_else(
            || String::from(DEFAULT_SERVICE_NAME),
            |config| config.service_name.clone(),
        );
        let mut service_state = query_service_state(&service_name)?;
        let daemon_ready = MachineConfig::load_for_client()
            .and_then(|config| crate::machine::ipc::ensure_daemon_ready(&config))
            .ok();
        if daemon_ready.is_some() {
            service_state = crate::machine::service::WindowsServiceState::Running;
        }
        let mut stdout = std::io::stdout().lock();
        let mut writer = CancellableWriter::new(&mut stdout, cancellation_scope);
        writeln!(writer, "machine-service-name={service_name}")?;
        writeln!(
            writer,
            "machine-service-state={}",
            match service_state {
                crate::machine::service::WindowsServiceState::Missing => "missing",
                crate::machine::service::WindowsServiceState::Stopped => "stopped",
                crate::machine::service::WindowsServiceState::StartPending => "start-pending",
                crate::machine::service::WindowsServiceState::Running => "running",
                crate::machine::service::WindowsServiceState::Unknown(_) => "unknown",
            }
        )?;
        writeln!(
            writer,
            "machine-daemon-reachable={}",
            daemon_ready.is_some()
        )?;
        if let Some(config) = config {
            writeln!(writer, "machine-cache-root={}", config.sync_dir.display())?;
            writeln!(writer, "machine-pipe-name={}", config.pipe_name)?;
            if let Some(installed_service_exe_path) = &config.installed_service_exe_path {
                writeln!(
                    writer,
                    "machine-service-binary={}",
                    installed_service_exe_path.display()
                )?;
            }
            if let Some(policy) = &config.signed_update_policy {
                writeln!(
                    writer,
                    "machine-signed-update-pinned-signer={}",
                    policy.pinned_signer_sha256
                )?;
            }
        }
        if let Some(ready_daemon) = daemon_ready {
            writeln!(
                writer,
                "machine-daemon-app-version={}",
                ready_daemon.ping.build.app_version
            )?;
            writeln!(
                writer,
                "machine-daemon-git-revision={}",
                ready_daemon.ping.build.git_revision
            )?;
            writeln!(
                writer,
                "machine-daemon-build-unix-ms={}",
                ready_daemon.ping.build.build_unix_ms
            )?;
            writeln!(
                writer,
                "machine-daemon-rpc-compat-version={}",
                ready_daemon.ping.build.rpc_compat_version
            )?;
            writeln!(
                writer,
                "machine-daemon-cli-app-version={}",
                crate::APP_SEMVER
            )?;
            writeln!(
                writer,
                "machine-daemon-cli-git-revision={}",
                crate::APP_GIT_REVISION
            )?;
            writeln!(
                writer,
                "machine-daemon-cli-build-unix-ms={}",
                crate::APP_BUILD_UNIX_MS
            )?;
            writeln!(
                writer,
                "machine-daemon-cli-rpc-compat-version={}",
                crate::DAEMON_RPC_COMPAT_VERSION
            )?;
            writeln!(
                writer,
                "machine-daemon-build-fully-matching={}",
                ready_daemon.compatibility.is_fully_matching()
            )?;
        }
        writer.flush()?;
        Ok(())
    }
}
