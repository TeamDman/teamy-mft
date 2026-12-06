use crate::machine::MachineConfig;
use crate::machine::config::installed_service_exe_path;
use crate::machine::config::machine_config_path;
use crate::machine::config::machine_root_dir;
use crate::machine::config::save_machine_config;
use crate::machine::config::service_bin_dir;
use crate::machine::security::allow_machine_config_reads;
use crate::machine::security::restrict_path_to_owner_with_service;
use crate::machine::security::restrict_service_binary_path;
use crate::machine::security::verify_no_reparse_point_in_path;
use crate::machine::security::verify_not_reparse_point;
use crate::machine::service::WindowsServiceState;
use crate::machine::service::query_service_state;
use crate::machine::service::reject_development_target_exe;
use crate::machine::service::stage_service_binary;
use crate::machine::service::start_service_if_needed;
use crate::machine::service::stop_service_if_running;
use crate::machine::service::update_windows_service;
use crate::windows_utils::elevation::ensure_elevated;
use arbitrary::Arbitrary;
use facet::Facet;
use std::io::Write;
use teamy_cancellation::CancellableWriter;
use teamy_cancellation::CancellationScope;

#[derive(Facet, Arbitrary, PartialEq, Debug, Default)]
pub struct ServiceUpgradeArgs;

impl ServiceUpgradeArgs {
    /// Replace the privileged daemon binary and update its SCM registration.
    ///
    /// # Errors
    ///
    /// Returns an error if elevation is unavailable, the service is not installed, staging or
    /// SCM reconfiguration fails, or the service cannot be restarted.
    pub fn invoke(
        self,
        console_pid: Option<u32>,
        cancellation_scope: &CancellationScope,
    ) -> eyre::Result<()> {
        cancellation_scope.bail_if_cancelled()?;
        tracing::info!("Updating the privileged daemon binary requires administrator elevation.");
        ensure_elevated(console_pid)?;

        let config = MachineConfig::load()?;
        let current_exe = std::env::current_exe()?;
        reject_development_target_exe(&current_exe)?;

        let machine_root = machine_root_dir();
        let service_bin_dir = service_bin_dir();
        verify_no_reparse_point_in_path(&machine_root)?;
        verify_no_reparse_point_in_path(&service_bin_dir)?;
        verify_no_reparse_point_in_path(&config.sync_dir)?;
        verify_not_reparse_point(&machine_root)?;
        verify_not_reparse_point(&service_bin_dir)?;
        verify_not_reparse_point(&config.sync_dir)?;

        let service_state = query_service_state(&config.service_name)?;
        eyre::ensure!(
            service_state != WindowsServiceState::Missing,
            "Service {} is not installed. Run `teamy-mft install --daemon` first.",
            config.service_name
        );
        let was_running = matches!(
            service_state,
            WindowsServiceState::Running | WindowsServiceState::StartPending
        );
        if was_running {
            stop_service_if_running(&config.service_name)?;
        }

        stage_service_binary(
            &current_exe,
            &service_bin_dir,
            &installed_service_exe_path(),
            restrict_service_binary_path,
        )?;
        update_windows_service(&config.service_name, &installed_service_exe_path(), &config)?;
        restrict_path_to_owner_with_service(
            &machine_root,
            &config.owner_sid,
            &config.service_name,
        )?;
        restrict_path_to_owner_with_service(
            &config.sync_dir,
            &config.owner_sid,
            &config.service_name,
        )?;
        restrict_path_to_owner_with_service(
            &service_bin_dir,
            &config.owner_sid,
            &config.service_name,
        )?;
        save_machine_config(&config)?;
        allow_machine_config_reads(&machine_root, &machine_config_path(), &config.owner_sid)?;

        if was_running {
            start_service_if_needed(&config.service_name)?;
        }

        let mut stdout = std::io::stdout().lock();
        let mut writer = CancellableWriter::new(&mut stdout, cancellation_scope);
        writeln!(
            writer,
            "Upgraded privileged daemon binary at {}",
            installed_service_exe_path().display()
        )?;
        writeln!(
            writer,
            "Updated Windows service {}{}",
            config.service_name,
            if was_running { " and restarted it" } else { "" }
        )?;
        writer.flush()?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::ServiceUpgradeArgs;
    use crate::cli::Cli;
    use crate::cli::command::Command;
    use crate::cli::command::service::ServiceArgs;
    use crate::cli::command::service::ServiceCommand;
    use figue::ToArgs;

    #[test]
    fn service_upgrade_roundtrips_through_the_cli_schema() -> eyre::Result<()> {
        let cli = Cli {
            command: Command::Service(ServiceArgs {
                command: ServiceCommand::Upgrade(ServiceUpgradeArgs),
            }),
            ..Cli::default()
        };
        let args = cli.to_args()?;
        let strings = args
            .iter()
            .map(|arg| arg.to_string_lossy())
            .collect::<Vec<_>>();
        let strings = strings.iter().map(AsRef::as_ref).collect::<Vec<&str>>();
        let parsed: Cli = figue::from_slice(&strings).unwrap();
        assert_eq!(parsed, cli);
        let aliased: Cli = figue::from_slice(&["daemon", "upgrade"]).unwrap();
        assert_eq!(aliased.command, cli.command);
        Ok(())
    }
}
