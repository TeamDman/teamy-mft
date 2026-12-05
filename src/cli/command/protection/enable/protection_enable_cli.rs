use crate::cli::command::protection::ProtectionTarget;
use crate::machine::MachineConfig;
use crate::windows_utils::elevation::ensure_elevated;
use arbitrary::Arbitrary;
use facet::Facet;
use figue::{self as args};
use std::io::Write;
use teamy_cancellation::CancellableWriter;
use teamy_cancellation::CancellationScope;

#[derive(Facet, Arbitrary, PartialEq, Debug, Default)]
pub struct ProtectionEnableArgs {
    /// Cache artifact set to protect
    #[facet(args::positional, default)]
    pub target: Option<ProtectionTarget>,
}

impl ProtectionEnableArgs {
    /// # Errors
    ///
    /// Returns an error if elevation is unavailable or cache ACL repair fails.
    pub fn invoke(
        self,
        console_pid: Option<u32>,
        cancellation_scope: &CancellationScope,
    ) -> eyre::Result<()> {
        cancellation_scope.bail_if_cancelled()?;
        ensure_elevated(console_pid)?;
        let config = MachineConfig::load()?;
        let target = self.target.unwrap_or(ProtectionTarget::All);
        let mut stdout = std::io::stdout().lock();
        let mut writer = CancellableWriter::new(&mut stdout, cancellation_scope);
        match target {
            ProtectionTarget::All => {
                crate::machine::security::restrict_path_to_owner(
                    &config.sync_dir,
                    &config.owner_sid,
                )?;
            }
            ProtectionTarget::Mft | ProtectionTarget::Index => {
                for path in target.existing_paths(&config.sync_dir)? {
                    cancellation_scope.bail_if_cancelled()?;
                    crate::machine::security::restrict_path_to_owner(&path, &config.owner_sid)?;
                    writeln!(writer, "machine-protection-path={}", path.display())?;
                }
            }
        }
        writeln!(writer, "machine-protection-enabled=true")?;
        writeln!(writer, "machine-protection-target={target}")?;
        writeln!(writer, "machine-cache-root={}", config.sync_dir.display())?;
        writer.flush()?;
        Ok(())
    }
}
