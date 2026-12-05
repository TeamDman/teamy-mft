use crate::machine::MachineConfig;
use arbitrary::Arbitrary;
use facet::Facet;
use figue::{self as args};
use std::io::Write;
use teamy_cancellation::CancellableWriter;
use teamy_cancellation::CancellationScope;

#[derive(Facet, Arbitrary, PartialEq, Debug, Default)]
pub struct UninstallArgs {
    /// Delete the machine cache directory after removing the service
    #[facet(args::named, default)]
    pub purge: bool,
}

impl UninstallArgs {
    /// # Errors
    ///
    /// Returns an error if service removal fails.
    pub fn invoke(
        self,
        console_pid: Option<u32>,
        cancellation_scope: &CancellationScope,
    ) -> eyre::Result<()> {
        cancellation_scope.bail_if_cancelled()?;
        let sync_dir = MachineConfig::load_if_present()?.map(|config| config.sync_dir.into_inner());
        crate::cli::command::service::ServiceUninstallArgs { purge: self.purge }
            .invoke(console_pid, cancellation_scope)?;
        if !self.purge
            && let Some(sync_dir) = sync_dir
        {
            let mut stdout = std::io::stdout().lock();
            let mut writer = CancellableWriter::new(&mut stdout, cancellation_scope);
            writeln!(
                writer,
                "Cache contents were preserved. Delete them manually if desired: {}",
                sync_dir.display()
            )?;
            writer.flush()?;
        }
        Ok(())
    }
}
