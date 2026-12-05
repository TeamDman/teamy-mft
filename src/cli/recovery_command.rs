use crate::cli::Cli;
use crate::cli::command::Command;
use crate::cli::command::fsutil::FsutilArgs;
use crate::cli::command::fsutil::FsutilCommand;
use crate::cli::command::fsutil::usn::FsutilUsnArgs;
use crate::cli::command::fsutil::usn::FsutilUsnCommand;
use crate::cli::command::fsutil::usn::create_journal::FsutilUsnCreateJournalArgs;
use crate::cli::command::install::InstallArgs;
use crate::cli::command::protection::ProtectionArgs;
use crate::cli::command::protection::ProtectionCommand;
use crate::cli::command::protection::enable::ProtectionEnableArgs;
use crate::cli::command::sync::SyncArgs;
use crate::cli::command::uninstall::UninstallArgs;
use crate::domain::DriveLetter;
use crate::sync::IfExistsOutputBehaviour;
use crate::sync::SyncPlan;
use crate::windows_utils::storage::DriveLetterPattern;
use figue::FigueBuiltins;
use figue::ToArgs;

/// An actionable recovery suggestion expressed through the same typed CLI as execution.
///
/// Rendering uses Figue's argument schema and the current executable path, so renamed
/// options and changed command shapes cannot silently leave stale command strings.
#[derive(Debug, Clone)]
pub enum RecoveryCommand {
    /// Reacquire snapshots and replace indexes for these drives.
    RebuildSearchIndex(DriveLetterPattern),
    /// Configure the machine cache without requesting a daemon installation.
    Install,
    /// Show the installation command's help without changing machine state.
    InstallHelp,
    /// Configure the machine cache and install its daemon service.
    InstallDaemon,
    /// Remove the daemon registration while preserving cached files.
    Uninstall,
    /// Restore the default cache access-control policy.
    EnableCacheProtection,
    /// Enable the NTFS journal on one volume using the CLI's default sizes.
    CreateUsnJournal(DriveLetter),
}

impl RecoveryCommand {
    /// Build arguments without invoking them or inspecting the selected drives.
    #[must_use]
    pub fn into_cli(self) -> Cli {
        let mut builtins = FigueBuiltins::default();
        let command = match self {
            Self::RebuildSearchIndex(drive_letter_pattern) => Command::Sync(SyncArgs {
                plan: SyncPlan {
                    drive_letter_pattern,
                    if_exists: IfExistsOutputBehaviour::Overwrite,
                    ..SyncPlan::default()
                },
                ..SyncArgs::default()
            }),
            Self::Install => Command::Install(InstallArgs::default()),
            Self::InstallHelp => {
                builtins.help = true;
                Command::Install(InstallArgs::default())
            }
            Self::InstallDaemon => Command::Install(InstallArgs {
                daemon: true,
                ..InstallArgs::default()
            }),
            Self::Uninstall => Command::Uninstall(UninstallArgs::default()),
            Self::EnableCacheProtection => Command::Protection(ProtectionArgs {
                command: ProtectionCommand::Enable(ProtectionEnableArgs::default()),
            }),
            Self::CreateUsnJournal(drive) => Command::Fsutil(FsutilArgs {
                command: FsutilCommand::Usn(FsutilUsnArgs {
                    command: FsutilUsnCommand::CreateJournal(FsutilUsnCreateJournalArgs {
                        drive_letter_pattern: DriveLetterPattern(drive.to_string()),
                        maximum_size: None,
                        allocation_delta: None,
                    }),
                }),
            }),
        };
        Cli {
            builtins,
            command,
            ..Cli::default()
        }
    }

    /// Render a display command, including the current executable path.
    ///
    /// # Errors
    ///
    /// Returns an error if Figue cannot serialize the arguments or the executable
    /// path cannot be determined. This does not execute the command.
    pub fn render(self) -> eyre::Result<String> {
        Ok(self
            .into_cli()
            .to_args_string_with_current_exe()?
            .to_string_lossy()
            .into_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::RecoveryCommand;
    use crate::cli::Cli;
    use crate::cli::command::Command;
    use crate::domain::DriveLetter;
    use crate::sync::IfExistsOutputBehaviour;
    use crate::windows_utils::storage::DriveLetterPattern;
    use figue::ToArgs;

    #[test]
    fn recovery_commands_roundtrip_through_the_cli_schema() -> eyre::Result<()> {
        for command in [
            RecoveryCommand::RebuildSearchIndex(DriveLetterPattern("C".into())),
            RecoveryCommand::RebuildSearchIndex(DriveLetterPattern::default()),
            RecoveryCommand::Install,
            RecoveryCommand::InstallDaemon,
            RecoveryCommand::Uninstall,
            RecoveryCommand::EnableCacheProtection,
            RecoveryCommand::CreateUsnJournal(DriveLetter::C),
        ] {
            let cli = command.into_cli();
            let args = cli.to_args()?;
            let strings = args
                .iter()
                .map(|arg| arg.to_string_lossy())
                .collect::<Vec<_>>();
            let strings = strings.iter().map(AsRef::as_ref).collect::<Vec<&str>>();
            let parsed: Cli = figue::from_slice(&strings).unwrap();
            assert_eq!(parsed, cli);
            if let Command::Sync(args) = parsed.command {
                assert_eq!(args.plan.if_exists, IfExistsOutputBehaviour::Overwrite);
            }
        }
        Ok(())
    }

    #[test]
    fn install_help_preserves_help_and_render_uses_current_executable() -> eyre::Result<()> {
        let cli = RecoveryCommand::InstallHelp.into_cli();
        assert!(cli.builtins.help);
        assert!(matches!(cli.command, Command::Install(_)));
        let command = RecoveryCommand::InstallHelp.render()?;
        assert!(command.contains(std::env::current_exe()?.to_string_lossy().as_ref()));
        assert!(command.contains("--help"));
        Ok(())
    }
}
