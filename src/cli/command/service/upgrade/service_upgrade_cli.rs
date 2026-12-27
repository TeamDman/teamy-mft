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
use crate::machine::update::phone_cosignature::p256_spki_sha256_hex;
use crate::machine::update::phone_cosignature::validate_p256_spki_b64;
use crate::machine::update::sha256::normalize_sha256_hex;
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

    /// Inline Base64-encoded Phase 4 ECDSA P-256 phone co-signature (only valid with `--signed`)
    #[facet(args::named, default)]
    pub phone_cosignature: Option<String>,

    /// Path to a text file containing the Base64-encoded Phase 4 ECDSA P-256 phone co-signature (only valid with `--signed`)
    #[facet(args::named, default)]
    pub phone_cosignature_file: Option<String>,

    /// Pin the authorized Tier 1 Authenticode signer certificate SHA-256 thumbprint (64 hex chars) in `machine_config.json` (elevated)
    #[facet(args::named, default)]
    pub pin_signer_sha256: Option<String>,

    /// Clear any pinned signed-update policy from `machine_config.json` (elevated)
    #[facet(args::named, default)]
    pub clear_pinned_signer: bool,

    /// Pin a Phase 4 hardware phone co-signer ECDSA P-256 public key (Base64 X.509 DER SPKI) in `machine_config.json` (elevated)
    #[facet(args::named, default)]
    pub pin_phone_cosigner_spki: Option<String>,

    /// Clear any pinned Phase 4 phone co-signer from `machine_config.json` while preserving the Tier 1 Authenticode pin (elevated break-glass recovery)
    #[facet(args::named, default)]
    pub clear_phone_cosigner: bool,
}

impl ServiceUpgradeArgs {
    /// Validate CLI flag combinations before triggering elevation or IPC.
    ///
    /// # Errors
    ///
    /// Returns an error if mutually exclusive flags are combined, `--signed` is missing
    /// `--manifest`, `--signed`-only flags are supplied without `--signed`, elevated policy
    /// flags are supplied with `--signed`, `--pin-signer-sha256` is not a valid 64-character
    /// hex SHA-256 thumbprint, or `--pin-phone-cosigner-spki` is not a valid CNG-importable
    /// ECDSA P-256 X.509 DER SPKI.
    pub fn validate(&self) -> eyre::Result<()> {
        eyre::ensure!(
            !(self.pin_signer_sha256.is_some() && self.clear_pinned_signer),
            "`--pin-signer-sha256` and `--clear-pinned-signer` cannot be used together"
        );
        eyre::ensure!(
            !(self.pin_phone_cosigner_spki.is_some() && self.clear_phone_cosigner),
            "`--pin-phone-cosigner-spki` and `--clear-phone-cosigner` cannot be used together"
        );
        eyre::ensure!(
            !(self.pin_phone_cosigner_spki.is_some() && self.clear_pinned_signer),
            "`--pin-phone-cosigner-spki` and `--clear-pinned-signer` cannot be used together"
        );
        eyre::ensure!(
            !(self.clear_phone_cosigner && self.clear_pinned_signer),
            "`--clear-phone-cosigner` and `--clear-pinned-signer` cannot be used together"
        );
        eyre::ensure!(
            !(self.phone_cosignature.is_some() && self.phone_cosignature_file.is_some()),
            "`--phone-cosignature` and `--phone-cosignature-file` cannot be used together"
        );
        if self.signed {
            eyre::ensure!(
                self.pin_signer_sha256.is_none()
                    && !self.clear_pinned_signer
                    && self.pin_phone_cosigner_spki.is_none()
                    && !self.clear_phone_cosigner,
                "`--pin-signer-sha256`, `--clear-pinned-signer`, `--pin-phone-cosigner-spki`, and `--clear-phone-cosigner` require elevated `teamy-mft service upgrade` without `--signed`"
            );
            eyre::ensure!(
                self.manifest
                    .as_deref()
                    .is_some_and(|path| !path.trim().is_empty()),
                "`--signed` requires `--manifest <PATH>`"
            );
            if let Some(inline_cosig) = &self.phone_cosignature {
                eyre::ensure!(
                    !inline_cosig.trim().is_empty(),
                    "`--phone-cosignature` must not be empty"
                );
            }
            if let Some(cosig_path) = &self.phone_cosignature_file {
                eyre::ensure!(
                    !cosig_path.trim().is_empty(),
                    "`--phone-cosignature-file` must not be empty"
                );
            }
            return Ok(());
        }
        eyre::ensure!(
            self.manifest.is_none() && self.candidate.is_none(),
            "`--manifest` and `--candidate` are only valid together with `--signed`"
        );
        eyre::ensure!(
            self.phone_cosignature.is_none() && self.phone_cosignature_file.is_none(),
            "`--phone-cosignature` and `--phone-cosignature-file` are only valid together with `--signed`"
        );
        if let Some(thumbprint) = &self.pin_signer_sha256 {
            let _ = normalize_sha256_hex(thumbprint)?;
        }
        if let Some(spki_b64) = &self.pin_phone_cosigner_spki {
            validate_p256_spki_b64(spki_b64)?;
        }
        Ok(())
    }

    /// Resolve the optional Phase 4 phone co-signature from `--phone-cosignature`
    /// or `--phone-cosignature-file` (trimmed and non-empty).
    ///
    /// # Errors
    ///
    /// Returns an error if both flags are set, the file cannot be read, or the co-signature
    /// value is empty after trimming.
    pub fn resolve_phone_cosignature(&self) -> eyre::Result<Option<String>> {
        eyre::ensure!(
            !(self.phone_cosignature.is_some() && self.phone_cosignature_file.is_some()),
            "`--phone-cosignature` and `--phone-cosignature-file` cannot be used together"
        );
        if let Some(inline) = &self.phone_cosignature {
            let trimmed = inline.trim();
            eyre::ensure!(
                !trimmed.is_empty(),
                "`--phone-cosignature` must not be empty"
            );
            return Ok(Some(trimmed.to_owned()));
        }
        if let Some(path) = &self.phone_cosignature_file {
            let path_trimmed = path.trim();
            eyre::ensure!(
                !path_trimmed.is_empty(),
                "`--phone-cosignature-file` must not be empty"
            );
            let content = std::fs::read_to_string(path_trimmed).wrap_err_with(|| {
                format!("Failed reading phone co-signature file {path_trimmed}")
            })?;
            let trimmed = content.trim_start_matches('\u{feff}').trim();
            eyre::ensure!(
                !trimmed.is_empty(),
                "Phone co-signature file {path_trimmed} is empty"
            );
            return Ok(Some(trimmed.to_owned()));
        }
        Ok(None)
    }

    /// Apply validated elevated signed-update policy mutations to an existing optional policy.
    ///
    /// # Errors
    ///
    /// Returns an error if CLI flags are invalid, or if `--pin-phone-cosigner-spki` is passed
    /// without `--pin-signer-sha256` when no Tier 1 Authenticode policy exists yet.
    pub fn apply_policy_update(
        &self,
        current: &mut Option<SignedUpdatePolicy>,
    ) -> eyre::Result<()> {
        self.validate()?;
        eyre::ensure!(
            !self.signed,
            "Cannot apply elevated policy updates in `--signed` mode"
        );
        if self.clear_pinned_signer {
            *current = None;
            return Ok(());
        }
        if let Some(signer_sha256) = &self.pin_signer_sha256 {
            let normalized = normalize_sha256_hex(signer_sha256)?;
            match current {
                Some(policy) => {
                    policy.pinned_signer_sha256 = normalized;
                }
                None => {
                    *current = Some(SignedUpdatePolicy::new(&normalized)?);
                }
            }
        }
        if let Some(spki_b64) = &self.pin_phone_cosigner_spki {
            validate_p256_spki_b64(spki_b64)?;
            let Some(policy) = current.as_mut() else {
                eyre::bail!(
                    "Cannot pin a phone co-signer without a Tier 1 Authenticode signer policy in {}. Pass `--pin-signer-sha256 <HEX>` together with `--pin-phone-cosigner-spki <BASE64_SPKI>`, or pin the Tier 1 signer first.",
                    machine_config_path().display()
                );
            };
            policy.phone_cosigner_p256_spki_b64 = Some(spki_b64.trim().to_owned());
        } else if self.clear_phone_cosigner
            && let Some(policy) = current.as_mut()
        {
            policy.phone_cosigner_p256_spki_b64 = None;
        }
        if let Some(policy) = current.as_ref() {
            policy.validate()?;
        }
        Ok(())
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
        self.validate()?;
        if self.signed {
            let manifest_path = self
                .manifest
                .as_deref()
                .ok_or_else(|| eyre::eyre!("`--signed` requires `--manifest <PATH>`"))?;
            let phone_cosignature_b64 = self.resolve_phone_cosignature()?;
            return invoke_signed_upgrade(
                manifest_path,
                self.candidate.as_deref(),
                phone_cosignature_b64,
                cancellation_scope,
            );
        }

        tracing::info!("Updating the privileged daemon binary requires administrator elevation.");
        ensure_elevated(console_pid)?;

        let mut config = MachineConfig::load()?;
        self.apply_policy_update(&mut config.signed_update_policy)?;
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

        save_machine_config(&config)?;
        allow_machine_config_reads(&machine_root, &machine_config_path(), &config.owner_sid)?;

        if was_running {
            start_service_if_needed(&config.service_name)?;
        }

        let mut stdout = std::io::stdout().lock();
        let mut writer = CancellableWriter::new(&mut stdout, cancellation_scope);
        self.write_elevated_upgrade_summary(&mut writer, &config, was_running)?;
        writer.flush()?;
        Ok(())
    }

    fn write_elevated_upgrade_summary(
        &self,
        writer: &mut impl Write,
        config: &MachineConfig,
        was_running: bool,
    ) -> eyre::Result<()> {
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
            if self.pin_phone_cosigner_spki.is_some()
                && let Some(spki_b64) = &policy.phone_cosigner_p256_spki_b64
            {
                let fingerprint = p256_spki_sha256_hex(spki_b64)?;
                writeln!(
                    writer,
                    "Pinned signed-update phone co-signer SHA-256: {fingerprint}"
                )?;
            }
            if self.clear_phone_cosigner {
                writeln!(
                    writer,
                    "Cleared pinned phone co-signer (Tier 1 signer SHA-256 remains pinned: {})",
                    policy.pinned_signer_sha256
                )?;
            }
        } else if self.clear_pinned_signer {
            writeln!(writer, "Cleared pinned signed-update policy")?;
        } else if self.clear_phone_cosigner {
            writeln!(
                writer,
                "Cleared pinned phone co-signer (no signed-update policy configured)"
            )?;
        }
        writeln!(
            writer,
            "Updated Windows service {}{}",
            config.service_name,
            if was_running { " and restarted it" } else { "" }
        )?;
        Ok(())
    }
}

fn invoke_signed_upgrade(
    manifest_path: &str,
    candidate_override: Option<&str>,
    phone_cosignature_b64: Option<String>,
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
    let Some(policy) = &config.signed_update_policy else {
        eyre::bail!(
            "Signed self-updates are not enabled in {}. Run elevated `teamy-mft service upgrade --pin-signer-sha256 <HEX>` first.",
            machine_config_path().display()
        );
    };
    if policy.phone_cosigner_p256_spki_b64.is_some() && phone_cosignature_b64.is_none() {
        eyre::bail!(
            "Signed update policy in {} requires a Phase 4 phone co-signature. Pass `--phone-cosignature <BASE64>` or `--phone-cosignature-file <PATH>` (or run `./install.ps1 -SignedUpgradeService -PhoneCosign`).",
            machine_config_path().display()
        );
    }

    start_service_if_needed(&config.service_name)?;

    let request = ApplySignedUpdateRequest {
        candidate_exe_path: candidate_path.display().to_string(),
        manifest: manifest.clone(),
        phone_cosignature_b64,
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
    use crate::machine::MachineConfig;
    use crate::machine::update::SignedUpdatePolicy;
    use crate::machine::update::phone_cosignature::p256_spki_sha256_hex;
    use crate::machine::update::phone_cosignature::tests::generate_p256_spki_and_der_signature;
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
        let (spki_b64, cosig_b64) = generate_p256_spki_and_der_signature(b"cli-test-payload")?;

        let signed: Cli = figue::from_slice(&[
            "service",
            "upgrade",
            "--signed",
            "--manifest",
            r"C:\Temp\update.manifest.json",
            "--candidate",
            r"C:\Temp\teamy-mft.exe",
            "--phone-cosignature",
            &cosig_b64,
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
        assert_eq!(
            signed_args.phone_cosignature.as_deref(),
            Some(cosig_b64.as_str())
        );
        signed_args.validate()?;
        assert_eq!(signed_args.resolve_phone_cosignature()?, Some(cosig_b64));

        let thumb = "0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF0123456789ABCDEF";
        let pinned: Cli = figue::from_slice(&[
            "service",
            "upgrade",
            "--pin-signer-sha256",
            thumb,
            "--pin-phone-cosigner-spki",
            &spki_b64,
        ])
        .unwrap();
        let Command::Service(ServiceArgs {
            command: ServiceCommand::Upgrade(pinned_args),
        }) = pinned.command
        else {
            panic!("expected service upgrade command");
        };
        pinned_args.validate()?;
        let mut policy = None;
        pinned_args.apply_policy_update(&mut policy)?;
        let policy = policy.expect("pinning flags should build a normalized policy");
        assert_eq!(policy.pinned_signer_sha256, thumb.to_ascii_lowercase());
        assert_eq!(
            policy.phone_cosigner_p256_spki_b64.as_deref(),
            Some(spki_b64.as_str())
        );

        let cleared_phone: Cli =
            figue::from_slice(&["service", "upgrade", "--clear-phone-cosigner"]).unwrap();
        let Command::Service(ServiceArgs {
            command: ServiceCommand::Upgrade(clear_phone_args),
        }) = cleared_phone.command
        else {
            panic!("expected service upgrade command");
        };
        assert!(clear_phone_args.clear_phone_cosigner);
        let mut policy = Some(policy);
        clear_phone_args.apply_policy_update(&mut policy)?;
        let policy = policy.expect("clearing phone co-signer must preserve Tier 1 signer pin");
        assert_eq!(policy.pinned_signer_sha256, thumb.to_ascii_lowercase());
        assert_eq!(policy.phone_cosigner_p256_spki_b64, None);

        Ok(())
    }

    #[test]
    fn service_upgrade_rejects_invalid_flag_combinations() -> eyre::Result<()> {
        let (_valid_spki, valid_cosig) = generate_p256_spki_and_der_signature(b"conflict-test")?;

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

        // Co-signature input boundary rules.
        let _ = ServiceUpgradeArgs {
            phone_cosignature: Some(valid_cosig.clone()),
            ..ServiceUpgradeArgs::default()
        }
        .validate()
        .expect_err("--phone-cosignature without --signed must fail");
        let _ = ServiceUpgradeArgs {
            phone_cosignature_file: Some(String::from("cosig.txt")),
            ..ServiceUpgradeArgs::default()
        }
        .validate()
        .expect_err("--phone-cosignature-file without --signed must fail");
        let _ = ServiceUpgradeArgs {
            signed: true,
            manifest: Some(String::from("manifest.json")),
            phone_cosignature: Some(valid_cosig),
            phone_cosignature_file: Some(String::from("cosig.txt")),
            ..ServiceUpgradeArgs::default()
        }
        .validate()
        .expect_err("--phone-cosignature and --phone-cosignature-file together must fail");
        let _ = ServiceUpgradeArgs {
            signed: true,
            manifest: Some(String::from("manifest.json")),
            phone_cosignature: Some(String::from("   ")),
            ..ServiceUpgradeArgs::default()
        }
        .validate()
        .expect_err("whitespace-only --phone-cosignature must fail");
        let _ = ServiceUpgradeArgs {
            signed: true,
            manifest: Some(String::from("manifest.json")),
            phone_cosignature_file: Some(String::from("   ")),
            ..ServiceUpgradeArgs::default()
        }
        .validate()
        .expect_err("whitespace-only --phone-cosignature-file must fail");

        Ok(())
    }

    #[test]
    fn service_upgrade_rejects_phone_cosigner_flag_conflicts_and_invalid_spki() -> eyre::Result<()>
    {
        let (valid_spki, _valid_cosig) = generate_p256_spki_and_der_signature(b"spki-conflict")?;

        let _ = ServiceUpgradeArgs {
            pin_phone_cosigner_spki: Some(String::from("not-a-valid-p256-spki")),
            ..ServiceUpgradeArgs::default()
        }
        .validate()
        .expect_err("malformed phone co-signer SPKI must fail eagerly before elevation");
        let _ = ServiceUpgradeArgs {
            pin_phone_cosigner_spki: Some(valid_spki.clone()),
            clear_phone_cosigner: true,
            ..ServiceUpgradeArgs::default()
        }
        .validate()
        .expect_err("--pin-phone-cosigner-spki and --clear-phone-cosigner together must fail");
        let _ = ServiceUpgradeArgs {
            pin_phone_cosigner_spki: Some(valid_spki.clone()),
            clear_pinned_signer: true,
            ..ServiceUpgradeArgs::default()
        }
        .validate()
        .expect_err("--pin-phone-cosigner-spki and --clear-pinned-signer together must fail");
        let _ = ServiceUpgradeArgs {
            signed: true,
            manifest: Some(String::from("manifest.json")),
            pin_phone_cosigner_spki: Some(valid_spki),
            ..ServiceUpgradeArgs::default()
        }
        .validate()
        .expect_err("--pin-phone-cosigner-spki with --signed must fail");
        let _ = ServiceUpgradeArgs {
            clear_phone_cosigner: true,
            clear_pinned_signer: true,
            ..ServiceUpgradeArgs::default()
        }
        .validate()
        .expect_err("--clear-phone-cosigner and --clear-pinned-signer together must fail");
        let _ = ServiceUpgradeArgs {
            signed: true,
            manifest: Some(String::from("manifest.json")),
            clear_phone_cosigner: true,
            ..ServiceUpgradeArgs::default()
        }
        .validate()
        .expect_err("--clear-phone-cosigner with --signed must fail");

        Ok(())
    }

    #[test]
    fn service_upgrade_summary_prints_phone_cosigner_fingerprint_and_clear_status()
    -> eyre::Result<()> {
        let (spki_b64, _sig) = generate_p256_spki_and_der_signature(b"summary-test")?;
        let expected_fingerprint = p256_spki_sha256_hex(&spki_b64)?;
        let tier1 = "d".repeat(64);
        let mut config = MachineConfig::new(String::from("S-1-5-21-1-2-3-1001"), None);

        let pin_args = ServiceUpgradeArgs {
            pin_signer_sha256: Some(tier1.clone()),
            pin_phone_cosigner_spki: Some(spki_b64),
            ..ServiceUpgradeArgs::default()
        };
        pin_args.apply_policy_update(&mut config.signed_update_policy)?;
        let mut pin_buf = Vec::new();
        pin_args.write_elevated_upgrade_summary(&mut pin_buf, &config, true)?;
        let pin_output = String::from_utf8(pin_buf)?;
        assert!(pin_output.contains(&format!("Pinned signed-update signer SHA-256: {tier1}")));
        assert!(pin_output.contains(&format!(
            "Pinned signed-update phone co-signer SHA-256: {expected_fingerprint}"
        )));

        let clear_args = ServiceUpgradeArgs {
            clear_phone_cosigner: true,
            ..ServiceUpgradeArgs::default()
        };
        clear_args.apply_policy_update(&mut config.signed_update_policy)?;
        let mut clear_buf = Vec::new();
        clear_args.write_elevated_upgrade_summary(&mut clear_buf, &config, false)?;
        let clear_output = String::from_utf8(clear_buf)?;
        assert!(clear_output.contains(&format!(
            "Cleared pinned phone co-signer (Tier 1 signer SHA-256 remains pinned: {tier1})"
        )));

        Ok(())
    }

    #[test]
    fn service_upgrade_policy_updates_require_tier1_and_preserve_existing_pins() -> eyre::Result<()>
    {
        let (spki_b64, _sig) = generate_p256_spki_and_der_signature(b"policy-update-test")?;
        let tier1_a = "a".repeat(64);
        let tier1_b = "b".repeat(64);

        // Pinning a phone co-signer without an existing Tier 1 policy or --pin-signer-sha256 must fail clearly.
        let mut none_policy = None;
        let error = ServiceUpgradeArgs {
            pin_phone_cosigner_spki: Some(spki_b64.clone()),
            ..ServiceUpgradeArgs::default()
        }
        .apply_policy_update(&mut none_policy)
        .expect_err("pinning phone co-signer with no Tier 1 policy must fail");
        assert!(error.to_string().contains("Tier 1 Authenticode signer"));
        assert_eq!(none_policy, None);

        // Pinning a phone co-signer onto an existing Tier 1 policy preserves Tier 1.
        let mut policy = Some(SignedUpdatePolicy::new(&tier1_a)?);
        ServiceUpgradeArgs {
            pin_phone_cosigner_spki: Some(format!("  {spki_b64}\n")),
            ..ServiceUpgradeArgs::default()
        }
        .apply_policy_update(&mut policy)?;
        let updated = policy.as_ref().expect("policy must remain present");
        assert_eq!(updated.pinned_signer_sha256, tier1_a);
        assert_eq!(
            updated.phone_cosigner_p256_spki_b64.as_deref(),
            Some(spki_b64.as_str())
        );

        // Rotating Tier 1 signer preserves the existing pinned phone co-signer.
        ServiceUpgradeArgs {
            pin_signer_sha256: Some(tier1_b.to_ascii_uppercase()),
            ..ServiceUpgradeArgs::default()
        }
        .apply_policy_update(&mut policy)?;
        let rotated = policy.as_ref().expect("policy must remain present");
        assert_eq!(rotated.pinned_signer_sha256, tier1_b);
        assert_eq!(
            rotated.phone_cosigner_p256_spki_b64.as_deref(),
            Some(spki_b64.as_str())
        );

        // Break-glass --clear-phone-cosigner clears only the phone co-signer.
        ServiceUpgradeArgs {
            clear_phone_cosigner: true,
            ..ServiceUpgradeArgs::default()
        }
        .apply_policy_update(&mut policy)?;
        let cleared = policy
            .as_ref()
            .expect("Tier 1 policy must remain after --clear-phone-cosigner");
        assert_eq!(cleared.pinned_signer_sha256, tier1_b);
        assert_eq!(cleared.phone_cosigner_p256_spki_b64, None);

        // --clear-pinned-signer clears the entire policy.
        ServiceUpgradeArgs {
            clear_pinned_signer: true,
            ..ServiceUpgradeArgs::default()
        }
        .apply_policy_update(&mut policy)?;
        assert_eq!(policy, None);

        Ok(())
    }

    #[test]
    fn service_upgrade_loads_and_trims_phone_cosignature_file() -> eyre::Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let cosig_path = temp_dir.path().join("cosig.txt");
        let (_spki, cosig_b64) = generate_p256_spki_and_der_signature(b"file-load-test")?;

        std::fs::write(&cosig_path, format!("\u{feff}  {cosig_b64} \r\n"))?;
        let args = ServiceUpgradeArgs {
            signed: true,
            manifest: Some(String::from("manifest.json")),
            phone_cosignature_file: Some(cosig_path.display().to_string()),
            ..ServiceUpgradeArgs::default()
        };
        args.validate()?;
        assert_eq!(args.resolve_phone_cosignature()?, Some(cosig_b64));

        // Empty or whitespace-only files must be rejected.
        let empty_path = temp_dir.path().join("empty.txt");
        std::fs::write(&empty_path, "\u{feff}  \r\n\t ")?;
        let empty_args = ServiceUpgradeArgs {
            signed: true,
            manifest: Some(String::from("manifest.json")),
            phone_cosignature_file: Some(empty_path.display().to_string()),
            ..ServiceUpgradeArgs::default()
        };
        let _ = empty_args
            .resolve_phone_cosignature()
            .expect_err("whitespace-only co-signature file must fail");

        // Missing file must report a clear read error.
        let missing_path = temp_dir.path().join("does-not-exist.txt");
        let missing_args = ServiceUpgradeArgs {
            signed: true,
            manifest: Some(String::from("manifest.json")),
            phone_cosignature_file: Some(missing_path.display().to_string()),
            ..ServiceUpgradeArgs::default()
        };
        let _ = missing_args
            .resolve_phone_cosignature()
            .expect_err("missing co-signature file must fail");

        Ok(())
    }
}
