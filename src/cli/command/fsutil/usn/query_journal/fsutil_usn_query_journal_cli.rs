use crate::cli::RecoveryCommand;
use crate::machine::MachineConfig;
use crate::windows_utils::elevation::ensure_elevated;
use crate::windows_utils::storage::DriveLetterPattern;
use arbitrary::Arbitrary;
use facet::Facet;
use figue::{self as args};
use std::borrow::Cow;
use std::io::Write;
use teamy_cancellation::CancellableWriter;
use teamy_cancellation::CancellationScope;

#[derive(Facet, Arbitrary, PartialEq, Debug)]
pub struct FsutilUsnQueryJournalArgs {
    /// Drive letter to inspect
    #[facet(args::positional, default)]
    pub drive_letter_pattern: DriveLetterPattern,

    /// Bypass the machine daemon and query the volume from this process
    #[facet(args::named, default)]
    pub no_daemon: bool,

    /// Ask the machine daemon to query the volume
    #[facet(args::named, default)]
    pub daemon: bool,

    /// Filter drives by USN journal active state
    #[facet(args::named, default)]
    pub filter: FsutilUsnQueryJournalFilter,
}

#[derive(Default, Facet, Arbitrary, Clone, Copy, PartialEq, Eq, Debug, strum::Display)]
#[repr(u8)]
#[strum(serialize_all = "kebab-case")]
#[facet(rename_all = "kebab-case")]
pub enum FsutilUsnQueryJournalFilter {
    #[default]
    None,
    Active,
    Inactive,
}

impl FsutilUsnQueryJournalFilter {
    fn matches(self, status: &crate::machine::ipc::UsnJournalStatus) -> bool {
        match self {
            Self::None => true,
            Self::Active => status.active,
            Self::Inactive => !status.active,
        }
    }
}

impl FsutilUsnQueryJournalArgs {
    /// # Errors
    ///
    /// Returns an error if the journal query fails.
    pub fn invoke(
        self,
        console_pid: Option<u32>,
        cancellation_scope: &CancellationScope,
    ) -> eyre::Result<()> {
        cancellation_scope.bail_if_cancelled()?;
        eyre::ensure!(
            !(self.daemon && self.no_daemon),
            "`--daemon` and `--no-daemon` cannot be used together"
        );

        let filter = self.filter;
        let drive_letters = self.drive_letter_pattern.into_drive_letters()?;
        let mut stdout = std::io::stdout().lock();
        let mut writer = CancellableWriter::new(&mut stdout, cancellation_scope);
        if self.daemon {
            let config = MachineConfig::load_for_client()?;
            crate::machine::ipc::ensure_daemon_ready(&config)?;
            for drive_letter in drive_letters {
                cancellation_scope.bail_if_cancelled()?;
                let (logs_tx, logs_rx) =
                    vox::channel::<crate::machine::daemon_log::DaemonLogWireEvent>();
                let log_drain = crate::machine::daemon_log::spawn_stderr_log_drain(logs_rx);
                let status = crate::machine::ipc::query_usn_journal(
                    &config,
                    crate::machine::ipc::UsnJournalRequest { drive_letter },
                    logs_tx,
                );
                let _ = log_drain.join();
                let status = status?;
                if !filter.matches(&status) {
                    continue;
                }
                write_usn_journal_status(&mut writer, &status)?;
            }
        } else {
            ensure_elevated(console_pid)?;
            for drive_letter in drive_letters {
                cancellation_scope.bail_if_cancelled()?;
                let status = crate::machine::usn::query_journal_status(drive_letter)?;
                if !filter.matches(&status) {
                    continue;
                }
                write_usn_journal_status(&mut writer, &status)?;
            }
        }
        writer.flush()?;
        Ok(())
    }
}

fn write_usn_journal_status<W: Write + ?Sized>(
    writer: &mut W,
    status: &crate::machine::ipc::UsnJournalStatus,
) -> eyre::Result<()> {
    writeln!(writer, "==============================")?;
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
