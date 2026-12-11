pub mod command;
pub mod global_args;
mod recovery_command;
use crate::cli::command::Command;
use crate::cli::global_args::GlobalArgs;
use arbitrary::Arbitrary;
use facet::Facet;
use figue::FigueBuiltins;
use figue::{self as args};
pub use recovery_command::RecoveryCommand;
use teamy_cancellation::CancellationScope;

/// Teamy MFT command-line interface.
#[derive(Facet, Arbitrary, Debug, Default)]
pub struct Cli {
    #[facet(flatten)]
    pub global_args: GlobalArgs,

    #[facet(flatten)]
    #[arbitrary(default)]
    pub builtins: FigueBuiltins,

    #[facet(args::subcommand)]
    pub command: Command,
}

impl PartialEq for Cli {
    fn eq(&self, other: &Self) -> bool {
        self.global_args == other.global_args && self.command == other.command
    }
}

impl Cli {
    /// Invoke the CLI with the parsed arguments.
    ///
    /// # Errors
    ///
    /// Returns an error if the command execution fails.
    pub fn invoke(self, cancellation_scope: CancellationScope) -> eyre::Result<()> {
        self.command
            .invoke(self.global_args.console_pid, cancellation_scope)
    }
}

#[cfg(test)]
mod tests {
    use super::Cli;
    use crate::cli::command::Command;

    #[test]
    fn status_accepts_drive_long_alias() {
        let cli: Cli = figue::from_slice(&["status", "--drive", "CD"]).unwrap();

        let Command::Status(args) = cli.command else {
            panic!("expected status command");
        };
        assert_eq!(args.drive_letter_pattern.as_ref(), "CD");
    }

    #[test]
    fn move_accepts_source_and_directory_target() {
        let cli: Cli = figue::from_slice(&["move", r".\a.txt", ".\\archive\\"]).unwrap();

        let Command::Move(args) = cli.command else {
            panic!("expected move command");
        };
        assert_eq!(args.source, r".\a.txt");
        assert_eq!(args.destination, ".\\archive\\");
    }

    #[test]
    fn mv_alias_matches_move() {
        let canonical: Cli = figue::from_slice(&["move", r".\a.txt", ".\\archive\\"]).unwrap();
        let alias: Cli = figue::from_slice(&["mv", r".\a.txt", ".\\archive\\"]).unwrap();

        assert_eq!(alias, canonical);
    }

    #[test]
    fn sync_accepts_drive_long_alias() {
        let cli: Cli = figue::from_slice(&["sync", "--drive", "CD"]).unwrap();

        let Command::Sync(args) = cli.command else {
            panic!("expected sync command");
        };
        assert_eq!(args.plan.drive_letter_pattern.as_ref(), "CD");
    }

    #[test]
    fn sync_accepts_target_path() {
        let cli: Cli = figue::from_slice(&["sync", r".\filters.txt"]).unwrap();

        let Command::Sync(args) = cli.command else {
            panic!("expected sync command");
        };
        assert_eq!(args.plan.path.as_deref(), Some(r".\filters.txt"));
    }

    #[test]
    fn sync_accepts_recursive_target_path() {
        let cli: Cli = figue::from_slice(&["sync", "--recursive", r".\filters.txt"]).unwrap();

        let Command::Sync(args) = cli.command else {
            panic!("expected sync command");
        };
        assert!(args.plan.recursive);
        assert_eq!(args.plan.path.as_deref(), Some(r".\filters.txt"));
    }

    #[test]
    fn query_accepts_drive_long_alias() {
        let cli: Cli = figue::from_slice(&["query", "flowers", "--drive", "CD"]).unwrap();

        let Command::Query(args) = cli.command else {
            panic!("expected query command");
        };
        assert_eq!(args.drive_letter_pattern.as_ref(), "CD");
    }

    #[test]
    fn query_accepts_repeated_in_scopes() {
        let cli: Cli =
            figue::from_slice(&["query", "flowers", "--in", r".\src", "--in", r".\tests"]).unwrap();

        let Command::Query(args) = cli.command else {
            panic!("expected query command");
        };
        assert_eq!(
            args.r#in,
            vec![String::from(r".\src"), String::from(r".\tests")]
        );
    }

    #[test]
    fn query_cli_ands_positional_args_and_splits_pipe_or_groups() -> eyre::Result<()> {
        let multi_arg: Cli = figue::from_slice(&["query", "flower", ".jar>"]).unwrap();
        let single_arg: Cli = figue::from_slice(&["query", "flower .jar>"]).unwrap();
        let (Command::Query(multi_arg), Command::Query(single_arg)) =
            (multi_arg.command, single_arg.command)
        else {
            panic!("expected query commands");
        };
        let multi_plan = multi_arg.to_query_plan()?;
        let single_plan = single_arg.to_query_plan()?;
        assert_eq!(multi_plan, single_plan);
        assert_eq!(multi_plan.query.groups.len(), 1);
        assert_eq!(multi_plan.query.groups[0].rules.len(), 2);

        let inline_or: Cli = figue::from_slice(&["query", "flower .jar> | trees.zip"]).unwrap();
        let token_or: Cli =
            figue::from_slice(&["query", "flower", ".jar>", "|", "trees.zip"]).unwrap();
        let (Command::Query(inline_or), Command::Query(token_or)) =
            (inline_or.command, token_or.command)
        else {
            panic!("expected query commands");
        };
        let inline_or_plan = inline_or.to_query_plan()?;
        let token_or_plan = token_or.to_query_plan()?;
        assert_eq!(inline_or_plan, token_or_plan);
        assert_eq!(inline_or_plan.query.groups.len(), 2);
        assert!(inline_or_plan.query.matches("flower.jar"));
        assert!(inline_or_plan.query.matches("trees.zip"));
        assert!(!inline_or_plan.query.matches("flower.zip"));
        Ok(())
    }

    #[test]
    fn query_cli_accepts_explicit_rules_and_rules_files() -> eyre::Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let rules_path = temp_dir.path().join("filters.rules");
        std::fs::write(&rules_path, "DEFAULT RULE IS EXCLUDE\nINCLUDE .\n")?;
        let rules_path_str = rules_path.display().to_string();

        let cli: Cli = figue::from_slice(&[
            "query",
            ".rs>",
            "--rules-file",
            &rules_path_str,
            "--rule",
            r"EXCLUDE **\target\**",
        ])
        .unwrap();

        let Command::Query(args) = cli.command else {
            panic!("expected query command");
        };
        let plan = args.to_query_plan()?;
        assert_eq!(plan.filter_rules.len(), 3);
        Ok(())
    }

    #[test]
    fn removed_profile_and_rules_commands_and_flags_are_rejected() {
        for argv in [
            vec!["profile", "list"],
            vec!["profiles", "list"],
            vec!["rule", "list"],
            vec!["rules", "list"],
            vec!["query", "--profile", "default", "Cargo.toml"],
        ] {
            let outcome = figue::from_slice::<Cli>(&argv);
            assert!(
                outcome.into_result().is_err(),
                "expected removed CLI syntax to be rejected: {argv:?}"
            );
        }
    }

    #[test]
    fn protection_enable_target_defaults_to_all_at_invoke_boundary() {
        let cli: Cli = figue::from_slice(&["protection", "enable"]).unwrap();

        let Command::Protection(args) = cli.command else {
            panic!("expected protection command");
        };
        let crate::cli::command::protection::ProtectionCommand::Enable(args) = args.command else {
            panic!("expected protection enable command");
        };
        assert_eq!(args.target, None);
    }

    #[test]
    fn protection_disable_target_defaults_to_index_at_invoke_boundary() {
        let cli: Cli = figue::from_slice(&["protection", "disable"]).unwrap();

        let Command::Protection(args) = cli.command else {
            panic!("expected protection command");
        };
        let crate::cli::command::protection::ProtectionCommand::Disable(args) = args.command else {
            panic!("expected protection disable command");
        };
        assert_eq!(args.target, None);
    }

    #[test]
    fn protection_accepts_explicit_targets() {
        let enable: Cli = figue::from_slice(&["protection", "enable", "mft"]).unwrap();
        let disable: Cli = figue::from_slice(&["protection", "disable", "all"]).unwrap();

        let Command::Protection(enable_args) = enable.command else {
            panic!("expected protection command");
        };
        let crate::cli::command::protection::ProtectionCommand::Enable(enable_args) =
            enable_args.command
        else {
            panic!("expected protection enable command");
        };
        assert_eq!(
            enable_args.target,
            Some(crate::cli::command::protection::ProtectionTarget::Mft)
        );

        let Command::Protection(disable_args) = disable.command else {
            panic!("expected protection command");
        };
        let crate::cli::command::protection::ProtectionCommand::Disable(disable_args) =
            disable_args.command
        else {
            panic!("expected protection disable command");
        };
        assert_eq!(
            disable_args.target,
            Some(crate::cli::command::protection::ProtectionTarget::All)
        );
    }

    #[test]
    fn service_watch_usn_accepts_drive_scopes_and_poll_interval() {
        for command in ["service", "daemon"] {
            let cli: Cli = figue::from_slice(&[
                command,
                "watch-usn",
                "--drive",
                "C",
                "--in",
                r"C:\a\b",
                "--in",
                r"C:\a\c",
                "--poll-ms",
                "250",
            ])
            .unwrap();

            let Command::Service(args) = cli.command else {
                panic!("expected service command");
            };
            let crate::cli::command::service::ServiceCommand::WatchUsn(args) = args.command else {
                panic!("expected service watch-usn command");
            };
            assert_eq!(args.drive_letter_pattern.as_ref(), "C");
            assert_eq!(
                args.r#in,
                vec![String::from(r"C:\a\b"), String::from(r"C:\a\c")]
            );
            assert_eq!(args.poll_ms, Some(250));
        }
    }

    #[test]
    fn global_args_parse_stop_after_span_and_duration() {
        let cli: Cli = figue::from_slice(&[
            "--stop-after",
            "visit_rows",
            "--stop-after-duration",
            "2s",
            "status",
        ])
        .unwrap();

        assert_eq!(
            cli.global_args.stop_after.stop_after_span.as_deref(),
            Some("visit_rows")
        );
        assert_eq!(
            cli.global_args.stop_after.stop_after_duration.as_deref(),
            Some("2s")
        );
    }
}
