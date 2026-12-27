use crate::machine::MachineConfig;
use crate::machine::config::installed_service_exe_path;
use crate::machine::config::machine_config_path;
use crate::machine::config::machine_root_dir;
use crate::machine::config::save_machine_config;
use crate::machine::config::service_bin_dir;
use crate::machine::daemon_log::DaemonLogWireEvent;
use crate::machine::daemon_log::spawn_stderr_log_drain;
use crate::machine::ipc;
use crate::machine::ipc::ApplySignedUpdateRequest;
use crate::machine::security::allow_machine_config_reads;
use crate::machine::security::restrict_path_to_owner_with_service;
use crate::machine::security::restrict_service_binary_path;
use crate::machine::security::verify_no_reparse_point_in_path;
use crate::machine::security::verify_not_reparse_point;
use crate::machine::service::WindowsServiceState;
use crate::machine::service::query_service_state;
use crate::machine::service::reject_development_target_exe;
use crate::machine::service::stage_service_binary;
use crate::machine::service::start_service_if_needed;
use crate::machine::service::stop_service_if_running;
use crate::machine::service::update_windows_service;
use crate::machine::service::wait_for_stopped;
use crate::machine::update::SignedUpdateManifest;
use crate::machine::update::SignedUpdatePolicy;
use crate::windows_utils::elevation::ensure_elevated;
use arbitrary::Arbitrary;
use eyre::WrapErr;
use facet::Facet;
use figue::{self as args};
use std::io::Write;
use std::path::PathBuf;
use std::time::Duration;
use teamy_cancellation::CancellableWriter;
use teamy_cancellation::CancellationScope;

#[derive(Facet, Arbitrary, PartialEq, Debug, Default)]
#[facet(rename_all = "kebab-case")]
pub struct ServiceUpgradeArgs {
    /// Request an unprivileged signed self-update through the running daemon instead of elevating
    #[facet(args::named, default)]
    pub signed: bool,

    /// Path to the JSON signed update manifest (required with `--signed`)
    #[facet(args::named, default)]
    pub manifest: Option<String>,

    /// Optional path to the signed candidate executable (defaults to the current executable with `--signed`)
    #[facet(args::named, default)]
    pub candidate: Option<String>,

    /// Pin the authorized Tier 1 Authenticode signer certificate SHA-256 thumbprint (64 hex chars) in `machine_config.json` (elevated)
    #[facet(args::named, default)]
    pub pin_signer_sha256: Option<String>,

    /// Clear any pinned signed-update policy from `machine_config.json` (elevated)
    #[facet(args::named, default)]
    pub clear_pinned_signer: bool,
}

impl ServiceUpgradeArgs {
    /// Validate CLI flag combinations before triggering elevation or IPC.
    ///
    /// # Errors
    ///
    /// Returns an error if mutually exclusive flags are combined, `--signed` is missing
    /// `--manifest`, `--manifest`/`--candidate` are supplied without `--signed`, or
    /// `--pin-signer-sha256` is not a valid 64-character hex SHA-256 thumbprint.
    pub fn validate(&self) -> eyre::Result<Option<SignedUpdatePolicy>> {
        eyre::ensure!(
            !(self.pin_signer_sha256.is_some() && self.clear_pinned_signer),
            "`--pin-signer-sha256` and `--clear-pinned-signer` cannot be used together"
        );
        if self.signed {
            eyre::ensure!(
                self.pin_signer_sha256.is_none() && !self.clear_pinned_signer,
                "`--pin-signer-sha256` and `--clear-pinned-signer` require elevated `teamy-mft service upgrade` without `--signed`"
            );
            eyre::ensure!(
                self.manifest
                    .as_deref()
                    .is_some_and(|path| !path.trim().is_empty()),
                "`--signed` requires `--manifest <PATH>`"
            );
            return Ok(None);
        }
        eyre::ensure!(
            self.manifest.is_none() && self.candidate.is_none(),
            "`--manifest` and `--candidate` are only valid together with `--signed`"
        );
        self.pin_signer_sha256
            .as_deref()
            .map(SignedUpdatePolicy::new)
            .transpose()
    }

    /// Replace the privileged daemon binary and update its SCM registration, or perform
    /// an unprivileged signed self-update when `--signed` is passed.
    ///
    /// # Errors
    ///
    /// Returns an error if arguments are invalid, elevation is unavailable (elevated mode),
    /// the service is not installed, verification/staging/SCM reconfiguration fails, or
    /// the service cannot be restarted cleanly.
    pub fn invoke(
        self,
        console_pid: Option<u32>,
        cancellation_scope: &CancellationScope,
    ) -> eyre::Result<()> {
        cancellation_scope.bail_if_cancelled()?;
        let new_policy = self.validate()?;
        if self.signed {
            let manifest_path = self
                .manifest
                .as_deref()
                .ok_or_else(|| eyre::eyre!("`--signed` requires `--manifest <PATH>`"))?;
            return invoke_signed_upgrade(
                manifest_path,
                self.candidate.as_deref(),
                cancellation_scope,
            );
        }

        tracing::info!("Updating the privileged daemon binary requires administrator elevation.");
        ensure_elevated(console_pid)?;

        let mut config = MachineConfig::load()?;
        let current_exe = std::env::current_exe()?;
        reject_development_target_exe(&current_exe)?;

        let machine_root = machine_root_dir();
        let service_bin_dir = service_bin_dir();
        verify_no_reparse_point_in_path(&machine_root)?;
        verify_no_reparse_point_in_path(&service_bin_dir)?;
        verify_no_reparse_point_in_path(&config.sync_dir)?;
        verify_not_reparse_point(&machine_root)?;
        verify_not_reparse_point(&service_bin_dir)?;
        verify_not_reparse_point(&config.sync_dir)?;

        let service_state = query_service_state(&config.service_name)?;
        eyre::ensure!(
            service_state != WindowsServiceState::Missing,
            "Service {} is not installed. Run `teamy-mft install --daemon` first.",
            config.service_name
        );
        let was_running = matches!(
            service_state,
            WindowsServiceState::Running | WindowsServiceState::StartPending
        );
        if was_running || service_state == WindowsServiceState::StopPending {
            stop_service_if_running(&config.service_name)?;
        }

        stage_service_binary(
            &current_exe,
            &service_bin_dir,
            &installed_service_exe_path(),
            restrict_service_binary_path,
        )?;
        update_windows_service(&config.service_name, &installed_service_exe_path(), &config)?;
        restrict_path_to_owner_with_service(
            &machine_root,
            &config.owner_sid,
            &config.service_name,
        )?;
        restrict_path_to_owner_with_service(
            &config.sync_dir,
            &config.owner_sid,
            &config.service_name,
        )?;
        restrict_path_to_owner_with_service(
            &service_bin_dir,
            &config.owner_sid,
            &config.service_name,
        )?;

        if let Some(policy) = new_policy {
            config.signed_update_policy = Some(policy);
        } else if self.clear_pinned_signer {
            config.signed_update_policy = None;
        }

        save_machine_config(&config)?;
        allow_machine_config_reads(&machine_root, &machine_config_path(), &config.owner_sid)?;

        if was_running {
            start_service_if_needed(&config.service_name)?;
        }

        let mut stdout = std::io::stdout().lock();
        let mut writer = CancellableWriter::new(&mut stdout, cancellation_scope);
        writeln!(
            writer,
            "Upgraded privileged daemon binary at {}",
            installed_service_exe_path().display()
        )?;
        if let Some(policy) = &config.signed_update_policy {
            if self.pin_signer_sha256.is_some() {
                writeln!(
                    writer,
                    "Pinned signed-update signer SHA-256: {}",
                    policy.pinned_signer_sha256
                )?;
            }
        } else if self.clear_pinned_signer {
            writeln!(writer, "Cleared pinned signed-update policy")?;
        }
        writeln!(
            writer,
            "Updated Windows service {}{}",
            config.service_name,
            if was_running { " and restarted it" } else { "" }
        )?;
        writer.flush()?;
        Ok(())
    }
}

fn invoke_signed_upgrade(
    manifest_path: &str,
    candidate_override: Option<&str>,
    cancellation_scope: &CancellationScope,
) -> eyre::Result<()> {
    cancellation_scope.bail_if_cancelled()?;
    let manifest_text = std::fs::read_to_string(manifest_path)
        .wrap_err_with(|| format!("Failed reading signed update manifest {manifest_path}"))?;
    let manifest =
        facet_json::from_str::<SignedUpdateManifest>(&manifest_text).map_err(|error| {
            eyre::eyre!("Failed parsing signed update manifest {manifest_path}: {error}")
        })?;
    manifest.validate()?;

    let candidate_path = match candidate_override {
        Some(path) => {
            let candidate = PathBuf::from(path);
            if candidate.is_absolute() {
                candidate
            } else {
                std::env::current_dir()?.join(candidate)
            }
        }
        None => std::env::current_exe()?,
    };

    let config = MachineConfig::load()?;
    eyre::ensure!(
        config.signed_update_policy.is_some(),
        "Signed self-updates are not enabled in {}. Run elevated `teamy-mft service upgrade --pin-signer-sha256 <HEX>` first.",
        machine_config_path().display()
    );

    start_service_if_needed(&config.service_name)?;

    let request = ApplySignedUpdateRequest {
        candidate_exe_path: candidate_path.display().to_string(),
        manifest: manifest.clone(),
        phone_cosignature_b64: None,
    };

    let (logs_tx, logs_rx) = vox::channel::<DaemonLogWireEvent>();
    let log_drain = spawn_stderr_log_drain(logs_rx);
    let update_result = ipc::apply_signed_update(&config, request, logs_tx);
    let _ = log_drain.join();
    let applied = update_result?;

    cancellation_scope.bail_if_cancelled()?;
    wait_for_stopped(&config.service_name, Duration::from_secs(15))?;
    start_service_if_needed(&config.service_name)?;

    let (ping_logs_tx, ping_logs_rx) = vox::channel::<DaemonLogWireEvent>();
    let ping_log_drain = spawn_stderr_log_drain(ping_logs_rx);
    let ping_result = ipc::ping(&config, ping_logs_tx);
    let _ = ping_log_drain.join();
    let ping = ping_result?;

    eyre::ensure!(
        ping.build.git_revision == manifest.git_revision
            && ping.build.build_unix_ms == manifest.build_unix_ms,
        "Restarted daemon build metadata did not match manifest: daemon=(git_revision={}, build_unix_ms={}) expected=(git_revision={}, build_unix_ms={})",
        ping.build.git_revision,
        ping.build.build_unix_ms,
        manifest.git_revision,
        manifest.build_unix_ms
    );

    let mut stdout = std::io::stdout().lock();
    let mut writer = CancellableWriter::new(&mut stdout, cancellation_scope);
    writeln!(
        writer,
        "Applied signed daemon update for service {}",
        config.service_name
    )?;
    writeln!(writer, "staged-sha256={}", applied.staged_sha256)?;
    writeln!(writer, "signer-sha256={}", applied.signer_sha256)?;
    writeln!(writer, "update-sequence={}", applied.update_sequence)?;
    writeln!(
        writer,
        "verified-daemon-git-revision={}",
        ping.build.git_revision
    )?;
    writeln!(
        writer,
        "verified-daemon-build-unix-ms={}",
        ping.build.build_unix_ms
    )?;
    writer.flush()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::ServiceUpgradeArgs;
    use crate::cli::Cli;
    use crate::cli::command::Command;
    use crate::cli::command::service::ServiceArgs;
    use crate::cli::command::service::ServiceCommand;
    use figue::ToArgs;

    #[test]
    fn service_upgrade_roundtrips_through_the_cli_schema() -> eyre::Result<()> {
        let cli = Cli {
            command: Command::Service(ServiceArgs {
                command: ServiceCommand::Upgrade(ServiceUpgradeArgs::default()),
            }),
            ..Cli::default()
        };
        let args = cli.to_args()?;
        let strings = args
            .iter()
            .map(|arg| arg.to_string_lossy())
            .collect::<Vec<_>>();
        let strings = strings.iter().map(AsRef::as_ref).collect::<Vec<&str>>();
        let parsed: Cli = figue::from_slice(&strings).unwrap();
        assert_eq!(parsed, cli);
        let aliased: Cli = figue::from_slice(&["daemon", "upgrade"]).unwrap();
        assert_eq!(aliased.command, cli.command);
        Ok(())
    }

    #[test]
    fn service_upgrade_parses_signed_and_policy_flags() -> eyre::Result<()> {
        let signed: Cli = figue::from_slice(&[
            "service",
            "upgrade",
            "--signed",
            "--manifest",
            r"C:\Temp\update.manifest.json",
            "--candidate",
            r"C:\Temp\teamy-mft.exe",
        ])
        .unwrap();
        let Command::Service(ServiceArgs {
            command: ServiceCommand::Upgrade(signed_args),
        }) = signed.command
        else {
            panic!("expected service upgrade command");
        };
        assert!(signed_args.signed);
        assert_eq!(
            signed_args.manifest.as_deref(),
            Some(r"C:\Temp\update.manifest.json")
        );
        assert_eq!(
            signed_args.candidate.as_deref(),
            Some(r"C:\Temp\teamy-mft.exe")
        );
        signed_args.validate()?;

        let thumb = "0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF";
        let pinned: Cli =
            figue::from_slice(&["service", "upgrade", "--pin-signer-sha256", thumb]).unwrap();
        let Command::Service(ServiceArgs {
            command: ServiceCommand::Upgrade(pinned_args),
        }) = pinned.command
        else {
            panic!("expected service upgrade command");
        };
        let policy = pinned_args
            .validate()?
            .expect("pin-signer-sha256 should build a normalized policy");
        assert_eq!(policy.pinned_signer_sha256, thumb.to_ascii_lowercase());

        Ok(())
    }

    #[test]
    fn service_upgrade_rejects_invalid_flag_combinations() {
        let _ = ServiceUpgradeArgs {
            signed: true,
            ..ServiceUpgradeArgs::default()
        }
        .validate()
        .expect_err("--signed without --manifest must fail");
        let _ = ServiceUpgradeArgs {
            manifest: Some(String::from("manifest.json")),
            ..ServiceUpgradeArgs::default()
        }
        .validate()
        .expect_err("--manifest without --signed must fail");
        let _ = ServiceUpgradeArgs {
            pin_signer_sha256: Some("a".repeat(64)),
            clear_pinned_signer: true,
            ..ServiceUpgradeArgs::default()
        }
        .validate()
        .expect_err("--pin-signer-sha256 and --clear-pinned-signer together must fail");
        let _ = ServiceUpgradeArgs {
            pin_signer_sha256: Some(String::from("not-valid-hex")),
            ..ServiceUpgradeArgs::default()
        }
        .validate()
        .expect_err("malformed SHA-256 thumbprint must fail before elevation");
    }
}
