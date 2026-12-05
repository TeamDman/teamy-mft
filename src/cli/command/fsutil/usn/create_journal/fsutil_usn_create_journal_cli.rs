use crate::cli::RecoveryCommand;
use crate::windows_utils::elevation::ensure_elevated;
use crate::windows_utils::storage::DriveLetterPattern;
use arbitrary::Arbitrary;
use facet::Facet;
use figue::{self as args};
use std::borrow::Cow;
use std::io::Write;
use teamy_cancellation::CancellableWriter;
use teamy_cancellation::CancellationScope;

const DEFAULT_MAXIMUM_SIZE: u64 = 0x0800_0000;
const DEFAULT_ALLOCATION_DELTA: u64 = 0x0100_0000;

#[derive(Facet, Arbitrary, PartialEq, Debug)]
pub struct FsutilUsnCreateJournalArgs {
    /// Drive letter to enable
    #[facet(args::positional)]
    pub drive_letter_pattern: DriveLetterPattern,

    /// Maximum journal size in bytes
    #[facet(args::named, default)]
    pub maximum_size: Option<u64>,

    /// Journal allocation delta in bytes
    #[facet(args::named, default)]
    pub allocation_delta: Option<u64>,
}

impl FsutilUsnCreateJournalArgs {
    /// # Errors
    ///
    /// Returns an error if the journal cannot be created or queried afterward.
    pub fn invoke(
        self,
        console_pid: Option<u32>,
        cancellation_scope: &CancellationScope,
    ) -> eyre::Result<()> {
        cancellation_scope.bail_if_cancelled()?;
        ensure_elevated(console_pid)?;
        let drive_letters = self.drive_letter_pattern.into_drive_letters()?;
        let maximum_size = self.maximum_size.unwrap_or(DEFAULT_MAXIMUM_SIZE);
        let allocation_delta = self.allocation_delta.unwrap_or(DEFAULT_ALLOCATION_DELTA);
        let mut stdout = std::io::stdout().lock();
        let mut writer = CancellableWriter::new(&mut stdout, cancellation_scope);
        for drive_letter in drive_letters {
            cancellation_scope.bail_if_cancelled()?;
            let status =
                crate::machine::usn::create_journal(drive_letter, maximum_size, allocation_delta)?;
            write_usn_journal_status(&mut writer, &status)?;
        }
        writer.flush()?;
        Ok(())
    }
}

fn write_usn_journal_status<W: Write + ?Sized>(
    writer: &mut W,
    status: &crate::machine::ipc::UsnJournalStatus,
) -> eyre::Result<()> {
    writeln!(writer, "usn-drive-letter={}", status.drive_letter)?;
    writeln!(writer, "usn-journal-active={}", status.active)?;
    writeln!(
        writer,
        "usn-journal-id={}",
        status
            .journal_id
            .map_or_else(|| Cow::from("none"), |id| Cow::from(id.to_string()))
    )?;
    writeln!(
        writer,
        "usn-first-usn={}",
        status
            .first_usn
            .map_or_else(|| Cow::from("none"), |id| Cow::from(id.to_string()))
    )?;
    writeln!(
        writer,
        "usn-next-usn={}",
        status
            .next_usn
            .map_or_else(|| Cow::from("none"), |id| Cow::from(id.to_string()))
    )?;
    writeln!(
        writer,
        "usn-lowest-valid-usn={}",
        status
            .lowest_valid_usn
            .map_or_else(|| Cow::from("none"), |id| Cow::from(id.to_string()))
    )?;
    writeln!(
        writer,
        "usn-max-usn={}",
        status
            .max_usn
            .map_or_else(|| Cow::from("none"), |id| Cow::from(id.to_string()))
    )?;
    if let Some(reason) = &status.inactive_reason {
        writeln!(writer, "usn-inactive-reason={reason}")?;
        writeln!(
            writer,
            "usn-enable-command={}",
            RecoveryCommand::CreateUsnJournal(status.drive_letter).render()?
        )?;
    }
    Ok(())
}
