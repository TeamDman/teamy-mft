use crate::machine::MachineConfig;
use crate::machine::config::DEFAULT_SERVICE_NAME;
use crate::machine::config::machine_config_path;
use crate::machine::config::machine_root_dir;
use crate::machine::service::uninstall_windows_service;
use crate::windows_utils::elevation::ensure_elevated;
use arbitrary::Arbitrary;
use eyre::WrapErr;
use facet::Facet;
use figue::{self as args};
use std::io::Write;
use teamy_cancellation::CancellableWriter;
use teamy_cancellation::CancellationScope;

#[derive(Facet, Arbitrary, PartialEq, Debug, Default)]
pub struct ServiceUninstallArgs {
    /// Delete the machine cache directory after removing the service
    #[facet(args::named, default)]
    pub purge: bool,
}

impl ServiceUninstallArgs {
    /// # Errors
    ///
    /// Returns an error if elevation or service removal fails.
    pub fn invoke(
        self,
        console_pid: Option<u32>,
        cancellation_scope: &CancellationScope,
    ) -> eyre::Result<()> {
        cancellation_scope.bail_if_cancelled()?;
        ensure_elevated(console_pid)?;
        let config = MachineConfig::load_if_present()?;
        let service_name = config.as_ref().map_or_else(
            || String::from(DEFAULT_SERVICE_NAME),
            |config| config.service_name.clone(),
        );
        let sync_dir = config
            .as_ref()
            .map(|config| config.sync_dir.clone().into_inner());
        uninstall_windows_service(&service_name)?;

        let config_path = machine_config_path();
        if config_path.is_file() {
            std::fs::remove_file(&config_path)?;
        }
        let machine_root = machine_root_dir();
        if self.purge {
            if let Some(sync_dir) = sync_dir.as_deref()
                && sync_dir != machine_root
                && sync_dir.exists()
            {
                std::fs::remove_dir_all(sync_dir)?;
            }
            if machine_root.exists() {
                std::fs::remove_dir_all(&machine_root)?;
            }
        } else {
            match std::fs::remove_dir(&machine_root) {
                Ok(()) => {}
                Err(error)
                    if matches!(
                        error.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::DirectoryNotEmpty
                    ) => {}
                Err(error) => {
                    return Err(error).wrap_err_with(|| {
                        format!(
                            "Failed removing machine root directory {}",
                            machine_root.display()
                        )
                    });
                }
            }
        }

        let mut stdout = std::io::stdout().lock();
        let mut writer = CancellableWriter::new(&mut stdout, cancellation_scope);
        writeln!(writer, "Uninstalled {service_name}")?;
        writer.flush()?;
        Ok(())
    }
}
