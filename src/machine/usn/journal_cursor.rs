use crate::cli::RecoveryCommand;
use crate::domain::DriveLetter;
use crate::windows_utils::storage::DriveLetterPattern;

/// The retained range and identity of a live NTFS change journal.
/// USNs are byte positions in that journal, not counts of filesystem events.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JournalCursor {
    /// Identity of this journal instance; recreating the journal invalidates old positions.
    pub journal_id: u64,
    /// Oldest retained position that Windows can currently read.
    pub first_usn: u64,
    /// Position at which the next journal record will be appended.
    pub next_usn: u64,
    /// Additional validity boundary reported by NTFS for this journal instance.
    pub lowest_valid_usn: u64,
    /// Maximum position supported by this journal.
    pub max_usn: u64,
}

impl JournalCursor {
    /// Check that an applied position can still be resumed in this journal instance.
    ///
    /// # Errors
    ///
    /// Rejects a reset journal, expired history, or a position beyond its current tail.
    pub fn validate_applied(
        self,
        drive_letter: DriveLetter,
        journal_id: u64,
        current_usn: u64,
    ) -> eyre::Result<()> {
        eyre::ensure!(
            self.journal_id == journal_id,
            "USN journal for drive {drive_letter} was reset (expected id {journal_id}, found {})",
            self.journal_id
        );
        let first_readable = self.first_usn.max(self.lowest_valid_usn);
        eyre::ensure!(
            current_usn >= first_readable,
            "USN replay gap for drive {drive_letter}: applied_usn={current_usn} fell below first readable USN={first_readable}. Run `{}` to rebuild the snapshot.",
            RecoveryCommand::RebuildSearchIndex(DriveLetterPattern(drive_letter.to_string()))
                .render()?
        );
        eyre::ensure!(
            current_usn <= self.next_usn,
            "Indexed cursor for drive {drive_letter} is ahead of the journal ({} > {})",
            current_usn,
            self.next_usn
        );
        Ok(())
    }
}
