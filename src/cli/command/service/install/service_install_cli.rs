use crate::cli::RecoveryCommand;
use crate::machine::MachineConfig;
use crate::machine::config::DEFAULT_SERVICE_NAME;
use crate::machine::config::machine_config_path;
use crate::machine::config::machine_root_dir;
use crate::machine::config::save_machine_config;
use crate::machine::security::allow_machine_config_reads;
use crate::machine::security::current_user_sid_string;
use crate::machine::security::restrict_path_to_owner;
use crate::machine::service::WindowsServiceState;
use crate::machine::service::install_windows_service;
use crate::machine::service::query_service_state;
use crate::machine::service::uninstall_windows_service;
use crate::windows_utils::elevation::ensure_elevated;
use crate::windows_utils::storage::DriveLetterPattern;
use arbitrary::Arbitrary;
use facet::Facet;
use figue::{self as args};
use std::io::Write;
use teamy_cancellation::CancellableWriter;
use teamy_cancellation::CancellationScope;
use tracing::info;

#[derive(Facet, Arbitrary, PartialEq, Debug, Default)]
pub struct ServiceInstallArgs {
    /// Machine-wide cache directory (defaults to `ProgramData`)
    #[facet(args::named)]
    pub sync_dir: Option<String>,

    /// Reinstall by removing any existing service registration first
    #[facet(args::named, default)]
    pub force: bool,
}

impl ServiceInstallArgs {
    /// # Errors
    ///
    /// Returns an error if elevation, service registration, or machine config setup fails.
    pub fn invoke(
        self,
        console_pid: Option<u32>,
        cancellation_scope: &CancellationScope,
    ) -> eyre::Result<()> {
        cancellation_scope.bail_if_cancelled()?;
        let config = install_machine_config(self.sync_dir, console_pid)?;
        install_machine_daemon_service(&config, self.force, console_pid, cancellation_scope)
    }
}

/// # Errors
///
/// Returns an error if elevation, directory creation, ACL changes, or machine config setup fails.
pub fn install_machine_config(
    sync_dir: Option<String>,
    console_pid: Option<u32>,
) -> eyre::Result<MachineConfig> {
    ensure_elevated(console_pid)?;
    let owner_sid = current_user_sid_string()?;
    let sync_dir = sync_dir.map(resolve_sync_dir).transpose()?;
    let config = MachineConfig::new(owner_sid.clone(), sync_dir);
    let machine_root = machine_root_dir();
    std::fs::create_dir_all(&machine_root)?;
    std::fs::create_dir_all(&config.sync_dir)?;
    restrict_path_to_owner(&machine_root, &owner_sid)?;
    restrict_path_to_owner(&config.sync_dir, &owner_sid)?;
    save_machine_config(&config)?;
    allow_machine_config_reads(&machine_root, &machine_config_path())?;
    Ok(config)
}

/// # Errors
///
/// Returns an error if elevation, service registration, or development-target validation fails.
pub fn install_machine_daemon_service(
    config: &MachineConfig,
    force: bool,
    console_pid: Option<u32>,
    cancellation_scope: &CancellationScope,
) -> eyre::Result<()> {
    cancellation_scope.bail_if_cancelled()?;
    match query_service_state(DEFAULT_SERVICE_NAME)? {
        WindowsServiceState::Missing => {}
        _ if force => {
            ensure_elevated(console_pid)?;
            let current_exe = std::env::current_exe()?;
            reject_development_target_exe(&current_exe)?;
            uninstall_windows_service(&config.service_name)?;
        }
        _ => {
            eyre::bail!(
                "Service {} is already installed. Re-run with --force or run `{}` first.",
                DEFAULT_SERVICE_NAME,
                RecoveryCommand::Uninstall.render()?
            );
        }
    }

    let current_exe = std::env::current_exe()?;
    reject_development_target_exe(&current_exe)?;
    install_windows_service(&current_exe, config)?;
    info!("Installed machine daemon at {}", config.sync_dir.display());
    let mut stdout = std::io::stdout().lock();
    let mut writer = CancellableWriter::new(&mut stdout, cancellation_scope);
    writeln!(
        writer,
        "Installed machine daemon cache at {}",
        config.sync_dir.display()
    )?;
    writeln!(
        writer,
        "Run `{}` to publish initial machine-managed snapshots.",
        RecoveryCommand::RebuildSearchIndex(DriveLetterPattern::default()).render()?
    )?;
    writer.flush()?;
    Ok(())
}

fn resolve_sync_dir(path: String) -> eyre::Result<std::path::PathBuf> {
    let path = std::path::PathBuf::from(path);
    if path.is_absolute() {
        return Ok(path);
    }
    Ok(std::env::current_dir()?.join(path))
}

fn reject_development_target_exe(path: &std::path::Path) -> eyre::Result<()> {
    if crate::machine::service::is_development_target_exe(path) {
        eyre::bail!(
            "Refusing to install the machine service from a Cargo build output path: {}. \
Build and invoke the real binary instead, for example via the repo's install.ps1 workflow.",
            path.display()
        );
    }
    Ok(())
}
