use crate::machine::MachineConfig;
use crate::query::DEFAULT_PROFILE_NAME;
use crate::query::QueryFilterRules;
use crate::windows_utils::storage::DriveLetterPattern;
use arbitrary::Arbitrary;
use facet::Facet;
use figue::{self as args};
use std::collections::BTreeMap;
use std::io::Write;
use teamy_cancellation::CancellableWriter;
use teamy_cancellation::CancellationScope;

#[derive(Facet, Arbitrary, PartialEq, Debug, Default)]
pub struct ProfileListArgs {
    /// Restrict rule discovery to drives matching this pattern
    #[facet(args::named, args::alias = "drive", default)]
    pub drive_letter_pattern: DriveLetterPattern,
}

impl ProfileListArgs {
    /// # Errors
    ///
    /// Returns an error if the machine cache is unavailable, drive letters cannot be resolved,
    /// or discovered rule files cannot be parsed.
    pub fn invoke(self, cancellation_scope: &CancellationScope) -> eyre::Result<()> {
        cancellation_scope.bail_if_cancelled()?;
        let sync_dir = MachineConfig::load()?.sync_dir;
        let drive_letters = self.drive_letter_pattern.into_drive_letters()?;
        let files =
            QueryFilterRules::discover_rule_files_for_drive_letters(&drive_letters, &sync_dir)?;

        let mut paths_by_profile = BTreeMap::<String, Vec<std::path::PathBuf>>::new();
        paths_by_profile
            .entry(DEFAULT_PROFILE_NAME.to_owned())
            .or_default();
        for file in files {
            paths_by_profile
                .entry(
                    file.profile
                        .unwrap_or_else(|| DEFAULT_PROFILE_NAME.to_owned()),
                )
                .or_default()
                .push(file.path);
        }

        let mut stdout = std::io::stdout().lock();
        let mut writer = CancellableWriter::new(&mut stdout, cancellation_scope);
        for (profile, paths) in paths_by_profile {
            writeln!(writer, "profile={profile}")?;
            for path in paths {
                writeln!(writer, "path={}", path.display())?;
            }
        }
        writer.flush()?;

        Ok(())
    }
}
