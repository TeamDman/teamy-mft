use crate::machine::MachineConfig;
use arbitrary::Arbitrary;
use facet::Facet;
use std::io::Write;
use teamy_cancellation::CancellableWriter;
use teamy_cancellation::CancellationScope;

#[derive(Facet, Arbitrary, PartialEq, Debug, Default)]
pub struct ProtectionStatusArgs;

impl ProtectionStatusArgs {
    /// # Errors
    ///
    /// Returns an error if the machine config or cache ACL cannot be read.
    pub fn invoke(self, cancellation_scope: &CancellationScope) -> eyre::Result<()> {
        cancellation_scope.bail_if_cancelled()?;
        let config = MachineConfig::load()?;
        let status = crate::machine::security::query_path_protection_status(
            &config.sync_dir,
            &config.owner_sid,
        )?;

        crate::machine::security::warn_if_path_protection_disabled(&config.sync_dir, &status);

        let mut stdout = std::io::stdout().lock();
        let mut writer = CancellableWriter::new(&mut stdout, cancellation_scope);
        writeln!(writer, "machine-cache-root={}", config.sync_dir.display())?;
        crate::machine::security::write_path_protection_status(&mut writer, &status)?;
        writer.flush()?;
        Ok(())
    }
}
