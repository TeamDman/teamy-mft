use crate::machine::MachineConfig;
use crate::query::DEFAULT_PROFILE_NAME;
use crate::query::QueryFilterRules;
use crate::query::normalize_profile_name;
use crate::windows_utils::storage::DriveLetterPattern;
use arbitrary::Arbitrary;
use facet::Facet;
use figue::{self as args};
use std::io::Write;
use teamy_cancellation::CancellableWriter;
use teamy_cancellation::CancellationScope;

#[derive(Facet, Arbitrary, PartialEq, Debug, Default)]
pub struct RulesListArgs {
    /// Show effective files for this profile; omit for the logical default profile
    #[facet(args::named, default)]
    pub profile: Option<String>,
    /// Restrict rule discovery to drives matching this pattern. Compatibility alias: `--drive`.
    #[facet(args::named, args::alias = "drive", default)]
    pub drive_letter_pattern: DriveLetterPattern,
}

impl RulesListArgs {
    /// # Errors
    ///
    /// Returns an error if the machine cache is unavailable, drive letters cannot be resolved,
    /// or discovered rules files cannot be parsed.
    pub fn invoke(self, cancellation_scope: &CancellationScope) -> eyre::Result<()> {
        cancellation_scope.bail_if_cancelled()?;
        let profile = normalize_profile_name(self.profile.as_deref())?;
        let sync_dir = MachineConfig::load()?.sync_dir;
        let drive_letters = self.drive_letter_pattern.into_drive_letters()?;

        let rules = QueryFilterRules::discover_for_drive_letters(
            &drive_letters,
            &sync_dir,
            profile.as_deref(),
        )?;
        let mut stdout = std::io::stdout().lock();
        let mut writer = CancellableWriter::new(&mut stdout, cancellation_scope);
        for file in rules.files() {
            writeln!(writer, "file={}", file.path.display())?;
            if let Some(profile_name) = &file.profile {
                writeln!(writer, "profile={profile_name}")?;
            } else {
                writeln!(writer, "profile={DEFAULT_PROFILE_NAME}")?;
            }
            for rule in &file.rules {
                writeln!(writer, "  line={}: {}", rule.line_number, rule.render())?;
            }
        }
        if rules.files().is_empty() {
            writeln!(
                writer,
                "No {} files discovered for profile {}.",
                crate::query::RULES_FILE_EXTENSION,
                profile.as_deref().unwrap_or(DEFAULT_PROFILE_NAME)
            )?;
        }
        writer.flush()?;

        Ok(())
    }
}
