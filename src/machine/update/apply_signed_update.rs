use crate::daemon::ApplySignedUpdateRequest;
use crate::daemon::ApplySignedUpdateResponse;
use crate::machine::MachineConfig;
use crate::machine::config::current_unix_ms;
use crate::machine::config::installed_service_exe_path;
use crate::machine::config::service_bin_dir;
use crate::machine::security::create_private_snapshot_with_affix;
use crate::machine::security::restrict_service_binary_path;
use crate::machine::security::verify_no_reparse_point_in_path;
use crate::machine::security::verify_not_reparse_point;
use crate::machine::service::reject_development_target_exe;
use crate::machine::update::AuthenticodeVerifier;
use crate::machine::update::SignedUpdatePolicy;
use crate::machine::update::UpdateStateStore;
use crate::machine::update::VerifiedSignatureInfo;
use crate::machine::update::phone_cosignature::verify_phone_cosignature;
use crate::machine::update::sha256::constant_time_eq_hex;
use crate::machine::update::sha256::normalize_sha256_hex;
use crate::machine::update::sha256::sha256_file;
use crate::machine::update::update_state_store::default_update_state_path;
use crate::windows_utils::string::EasyPCWSTR;
use eyre::WrapErr;
use std::fs::File;
use std::fs::OpenOptions;
use std::os::windows::fs::MetadataExt;
use std::os::windows::fs::OpenOptionsExt;
use std::path::Path;
use std::path::PathBuf;
use windows::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
use windows::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
use windows::Win32::Storage::FileSystem::FILE_SHARE_READ;
use windows::Win32::Storage::FileSystem::MOVE_FILE_FLAGS;
use windows::Win32::Storage::FileSystem::MOVEFILE_REPLACE_EXISTING;
use windows::Win32::Storage::FileSystem::MOVEFILE_WRITE_THROUGH;
use windows::Win32::Storage::FileSystem::MoveFileExW;

/// Compute the sibling rollback path (`teamy-mft.exe.prev`) for `installed_exe`.
#[must_use]
pub fn previous_service_exe_path(installed_exe: &Path) -> PathBuf {
    let mut path = installed_exe.as_os_str().to_os_string();
    path.push(".prev");
    PathBuf::from(path)
}

/// Best-effort cleanup of a stale `teamy-mft.exe.prev` image after healthy daemon startup.
pub fn cleanup_previous_service_binary(installed_exe: &Path) {
    let Some(parent) = installed_exe.parent() else {
        return;
    };
    if let Err(error) = verify_no_reparse_point_in_path(parent) {
        tracing::warn!(
            path = %parent.display(),
            %error,
            "Skipping previous service binary cleanup because service bin directory failed reparse check"
        );
        return;
    }
    let prev_exe = previous_service_exe_path(installed_exe);
    match std::fs::remove_file(&prev_exe) {
        Ok(()) => {
            tracing::info!(
                path = %prev_exe.display(),
                "Removed previous service binary after healthy startup"
            );
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            tracing::warn!(
                path = %prev_exe.display(),
                %error,
                "Failed removing previous service binary after startup"
            );
        }
    }
}

/// Perform the same-directory two-step `MoveFileExW` swap for a running Windows executable:
/// 1. Remove any stale `prev_exe` (ignoring `NotFound`).
/// 2. Move currently running `installed_exe` -> `prev_exe` (`MOVEFILE_REPLACE_EXISTING`).
/// 3. Move verified `staged_exe` -> `installed_exe` (`MOVEFILE_WRITE_THROUGH`), rolling back
///    `prev_exe` -> `installed_exe` if step 3 fails.
///
/// # Errors
///
/// Returns an error if the paths do not share the same directory, stale `prev_exe` cannot
/// be removed, or either `MoveFileExW` step fails.
pub fn replace_running_binary(
    staged_exe: &Path,
    installed_exe: &Path,
    prev_exe: &Path,
) -> eyre::Result<()> {
    let Some(staged_parent) = staged_exe.parent() else {
        eyre::bail!(
            "Staged binary {} has no parent directory",
            staged_exe.display()
        );
    };
    eyre::ensure!(
        installed_exe.parent() == Some(staged_parent) && prev_exe.parent() == Some(staged_parent),
        "Refusing cross-directory binary swap: staged={}, installed={}, prev={}",
        staged_exe.display(),
        installed_exe.display(),
        prev_exe.display()
    );
    verify_not_reparse_point(staged_exe)?;
    verify_not_reparse_point(installed_exe)?;
    verify_not_reparse_point(prev_exe)?;

    match std::fs::remove_file(prev_exe) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => {
            return Err(error).wrap_err_with(|| {
                format!(
                    "Failed removing stale rollback binary {} before swap",
                    prev_exe.display()
                )
            });
        }
    }

    move_file_ex(installed_exe, prev_exe, MOVEFILE_REPLACE_EXISTING).wrap_err_with(|| {
        format!(
            "Failed moving running service binary {} to {}",
            installed_exe.display(),
            prev_exe.display()
        )
    })?;

    if let Err(error) = move_file_ex(staged_exe, installed_exe, MOVEFILE_WRITE_THROUGH) {
        let rollback_result = move_file_ex(prev_exe, installed_exe, MOVE_FILE_FLAGS(0));
        if let Err(rollback_error) = rollback_result {
            tracing::error!(
                installed = %installed_exe.display(),
                prev = %prev_exe.display(),
                %rollback_error,
                "Rollback after failed staged binary rename also failed"
            );
        }
        return Err(error).wrap_err_with(|| {
            format!(
                "Failed promoting verified staged binary {} to {}",
                staged_exe.display(),
                installed_exe.display()
            )
        });
    }

    Ok(())
}

/// Production entrypoint used by the `LocalSystem` daemon's `apply_signed_update` RPC.
///
/// # Errors
///
/// Returns an error if policy is absent, verification fails, or swapping/persisting state fails.
pub fn apply_signed_update(
    config: &MachineConfig,
    request: &ApplySignedUpdateRequest,
) -> eyre::Result<ApplySignedUpdateResponse> {
    let running_build_unix_ms = crate::APP_BUILD_UNIX_MS.parse::<u64>().unwrap_or(0);
    apply_signed_update_with_hooks(
        config,
        request,
        &service_bin_dir(),
        &installed_service_exe_path(),
        &default_update_state_path(),
        running_build_unix_ms,
        true,
        AuthenticodeVerifier::verify_file,
        restrict_service_binary_path,
        restrict_service_binary_path,
    )
}

/// Testable core for TOCTOU-safe private staging, verification, binary swap, and monotonic
/// state recording.
///
/// # Errors
///
/// Returns an error if policy is absent, path/reparse/dev-target checks fail, staging fails,
/// SHA-256 / Authenticode / optional co-signature / anti-rollback checks fail, ACL hardening
/// fails, the two-step `MoveFileExW` swap fails, or state persistence fails.
#[expect(
    clippy::too_many_arguments,
    reason = "Explicit paths and test hooks avoid a convenience parameter bag while keeping the update flow testable offline"
)]
pub fn apply_signed_update_with_hooks(
    config: &MachineConfig,
    request: &ApplySignedUpdateRequest,
    bin_dir: &Path,
    installed_exe: &Path,
    state_path: &Path,
    running_build_unix_ms: u64,
    reject_dev_target: bool,
    verify_signature: impl FnOnce(&Path, &SignedUpdatePolicy) -> eyre::Result<VerifiedSignatureInfo>,
    protect_binary: impl FnOnce(&Path) -> eyre::Result<()>,
    protect_state: impl FnOnce(&Path) -> eyre::Result<()>,
) -> eyre::Result<ApplySignedUpdateResponse> {
    let policy = config.signed_update_policy.as_ref().ok_or_else(|| {
        eyre::eyre!(
            "Signed self-updates are disabled: no signed_update_policy is configured in machine_config.json"
        )
    })?;
    let policy = policy.normalized()?;
    request.manifest.validate()?;
    eyre::ensure!(
        request.manifest.target_service == config.service_name,
        "Signed update manifest target_service `{}` does not match configured service `{}`",
        request.manifest.target_service,
        config.service_name
    );

    let candidate_path = Path::new(&request.candidate_exe_path);
    eyre::ensure!(
        !request.candidate_exe_path.trim().is_empty() && candidate_path.is_absolute(),
        "Signed update candidate_exe_path must be an absolute path"
    );
    if reject_dev_target {
        reject_development_target_exe(candidate_path)?;
    }

    verify_no_reparse_point_in_path(bin_dir)?;
    verify_not_reparse_point(bin_dir)?;
    verify_not_reparse_point(installed_exe)?;
    eyre::ensure!(
        installed_exe.parent() == Some(bin_dir),
        "Installed service binary {} must live directly inside {}",
        installed_exe.display(),
        bin_dir.display()
    );

    let state_store = UpdateStateStore::new(state_path.to_path_buf());
    state_store.verify_monotonic(&request.manifest, running_build_unix_ms)?;

    let mut candidate_file = open_regular_file_no_reparse(candidate_path)?;

    // Copy candidate bytes FIRST into a private SY/BA-protected temp file inside `bin_dir`
    // (same NTFS volume as `installed_exe`, unwritable by unprivileged callers).
    let mut staged = create_private_snapshot_with_affix(bin_dir, ".teamy-mft-update-", ".exe")
        .wrap_err_with(|| {
            format!(
                "Failed creating private update staging file in {}",
                bin_dir.display()
            )
        })?;
    std::io::copy(&mut candidate_file, staged.as_file_mut())
        .wrap_err("Failed copying candidate executable into private staging file")?;
    staged
        .as_file()
        .sync_all()
        .wrap_err("Failed flushing private staged executable")?;
    drop(candidate_file);

    // Close the staging write handle while keeping RAII TempPath deletion on any error path.
    let staged_path = staged.into_temp_path();

    // Perform ALL cryptographic and policy checks strictly on the locked private copy.
    let staged_sha256 = sha256_file(&staged_path)?;
    let expected_sha256 = normalize_sha256_hex(&request.manifest.exe_sha256)?;
    eyre::ensure!(
        constant_time_eq_hex(&staged_sha256, &expected_sha256),
        "Candidate executable SHA-256 mismatch on private staging copy: got {staged_sha256}, manifest expected {expected_sha256}"
    );

    let verified_sig = verify_signature(&staged_path, &policy)?;

    if let Some(cosigner_spki_b64) = &policy.phone_cosigner_p256_spki_b64 {
        let cosignature_b64 = request.phone_cosignature_b64.as_deref().ok_or_else(|| {
            eyre::eyre!(
                "Signed update policy requires a Phase 4 phone co-signature, but none was provided"
            )
        })?;
        let canonical_payload = request.manifest.canonical_signing_payload()?;
        verify_phone_cosignature(cosigner_spki_b64, &canonical_payload, cosignature_b64)?;
    }

    state_store.verify_monotonic(&request.manifest, running_build_unix_ms)?;
    protect_binary(&staged_path)?;

    let prev_exe = previous_service_exe_path(installed_exe);
    replace_running_binary(&staged_path, installed_exe, &prev_exe)?;
    // File has moved to `installed_exe`; disarm TempPath cleanup so Drop does not log or touch it.
    let _ = staged_path.keep();

    if let Err(error) = state_store.record_applied_with_acl(
        &request.manifest,
        &staged_sha256,
        current_unix_ms(),
        protect_state,
    ) {
        let _ = move_file_ex(&prev_exe, installed_exe, MOVEFILE_REPLACE_EXISTING);
        return Err(error).wrap_err("Failed persisting monotonic update state after binary swap");
    }

    Ok(ApplySignedUpdateResponse {
        staged_sha256,
        signer_sha256: verified_sig.signer_sha256,
        update_sequence: request.manifest.update_sequence,
        restarting: true,
    })
}

fn open_regular_file_no_reparse(path: &Path) -> eyre::Result<File> {
    verify_no_reparse_point_in_path(path)?;
    verify_not_reparse_point(path)?;
    let file = OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ.0)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
        .open(path)
        .wrap_err_with(|| format!("Failed opening candidate executable {}", path.display()))?;
    let metadata = file.metadata().wrap_err_with(|| {
        format!(
            "Failed reading open-handle metadata for candidate executable {}",
            path.display()
        )
    })?;
    eyre::ensure!(
        metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 == 0,
        "Refusing to use {} because the opened handle resolved to a reparse point",
        path.display()
    );
    eyre::ensure!(
        metadata.is_file(),
        "Candidate executable {} is not a regular file",
        path.display()
    );
    Ok(file)
}

fn move_file_ex(source: &Path, destination: &Path, flags: MOVE_FILE_FLAGS) -> eyre::Result<()> {
    let source_wide = source.easy_pcwstr()?;
    let destination_wide = destination.easy_pcwstr()?;
    // SAFETY: Both wide path strings are NUL-terminated and live for the duration of the call.
    unsafe { MoveFileExW(source_wide.as_ref(), destination_wide.as_ref(), flags) }.wrap_err_with(
        || {
            format!(
                "MoveFileExW({} -> {}) failed",
                source.display(),
                destination.display()
            )
        },
    )
}

#[cfg(test)]
mod tests {
    use super::apply_signed_update_with_hooks;
    use super::cleanup_previous_service_binary;
    use super::previous_service_exe_path;
    use super::replace_running_binary;
    use crate::daemon::ApplySignedUpdateRequest;
    use crate::machine::MachineConfig;
    use crate::machine::update::SignedUpdateManifest;
    use crate::machine::update::SignedUpdatePolicy;
    use crate::machine::update::UpdateStateStore;
    use crate::machine::update::VerifiedSignatureInfo;
    use crate::machine::update::sha256::sha256_bytes;
    use crate::machine::update::signed_update_manifest::SIGNED_UPDATE_MANIFEST_SCHEMA_VERSION;
    use std::path::PathBuf;
    use std::process::Child;
    use std::process::Stdio;

    struct KillOnDrop(Child);

    impl Drop for KillOnDrop {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    fn windows_blocking_helper_exe() -> PathBuf {
        let system_root = std::env::var_os("SystemRoot")
            .map_or_else(|| PathBuf::from(r"C:\Windows"), PathBuf::from);
        let sort_exe = system_root.join(r"System32\sort.exe");
        assert!(
            sort_exe.is_file(),
            "expected System32\\sort.exe to exist for running-binary swap test"
        );
        sort_exe
    }

    #[test]
    fn previous_service_exe_path_appends_prev_preserving_exe_extension() {
        assert_eq!(
            previous_service_exe_path(std::path::Path::new(
                r"C:\ProgramData\teamy_mft\bin\teamy-mft.exe"
            )),
            PathBuf::from(r"C:\ProgramData\teamy_mft\bin\teamy-mft.exe.prev")
        );
    }

    #[test]
    fn replace_running_binary_swaps_active_process_image_and_allows_prev_cleanup_after_exit()
    -> eyre::Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let bin_dir = temp_dir.path().join("bin");
        std::fs::create_dir_all(&bin_dir)?;

        let installed_exe = bin_dir.join("teamy-mft.exe");
        let staged_exe = bin_dir.join("teamy-mft.staged.exe");
        let prev_exe = previous_service_exe_path(&installed_exe);

        std::fs::copy(windows_blocking_helper_exe(), &installed_exe)?;
        let replacement_bytes = b"verified-v2-replacement-payload";
        std::fs::write(&staged_exe, replacement_bytes)?;

        #[expect(
            clippy::disallowed_methods,
            reason = "Test spawns a temporary copied system binary to hold an active Windows image lock during MoveFileExW"
        )]
        let child = std::process::Command::new(&installed_exe)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        let mut child_guard = KillOnDrop(child);

        // Confirm the child process is genuinely still running before the swap.
        assert!(
            child_guard.0.try_wait()?.is_none(),
            "test child process should still be running while holding the image lock"
        );

        // Perform the two-step same-directory MoveFileExW swap while `installed_exe` is running.
        replace_running_binary(&staged_exe, &installed_exe, &prev_exe)?;

        assert!(
            child_guard.0.try_wait()?.is_none(),
            "running child process continues executing from the renamed .prev image"
        );
        assert_eq!(std::fs::read(&installed_exe)?, replacement_bytes);
        assert!(prev_exe.is_file(), ".prev rollback image must exist");
        assert!(
            !staged_exe.exists(),
            "staged file must have been moved to installed_exe"
        );

        // Terminate the running child and confirm startup cleanup can now delete `.prev`.
        drop(child_guard);
        cleanup_previous_service_binary(&installed_exe);
        assert!(
            !prev_exe.exists(),
            "v2 startup cleanup must delete .prev once v1 exits"
        );
        Ok(())
    }

    #[test]
    fn apply_signed_update_rejects_missing_policy_wrong_service_bad_sha_and_dev_paths()
    -> eyre::Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let bin_dir = temp_dir.path().join("bin");
        std::fs::create_dir_all(&bin_dir)?;
        let installed_exe = bin_dir.join("teamy-mft.exe");
        std::fs::write(&installed_exe, b"old-v1-binary")?;
        let candidate_exe = temp_dir.path().join("candidate.exe");
        let new_bytes = b"new-v2-signed-binary";
        std::fs::write(&candidate_exe, new_bytes)?;
        let new_sha = sha256_bytes(new_bytes)?;
        let state_path = temp_dir.path().join("update_state.json");

        let manifest = SignedUpdateManifest {
            schema_version: SIGNED_UPDATE_MANIFEST_SCHEMA_VERSION,
            target_service: String::from("teamy-mft-daemon"),
            app_version: String::from("0.7.2"),
            git_revision: String::from("newrev1"),
            build_unix_ms: 2_000,
            update_sequence: 2,
            exe_sha256: new_sha,
        };
        let request = ApplySignedUpdateRequest {
            candidate_exe_path: candidate_exe.display().to_string(),
            manifest: manifest.clone(),
            phone_cosignature_b64: None,
        };

        let mut config = MachineConfig::new(String::from("S-1-5-21-1-2-3-1001"), None);
        assert!(config.signed_update_policy.is_none());
        let error = apply_signed_update_with_hooks(
            &config,
            &request,
            &bin_dir,
            &installed_exe,
            &state_path,
            1_000,
            false,
            |_path, _policy| panic!("verifier must not run when policy is absent"),
            |_path| Ok(()),
            |_path| Ok(()),
        )
        .expect_err("missing signed_update_policy must fail closed");
        assert!(
            error
                .to_string()
                .contains("Signed self-updates are disabled")
        );

        config.signed_update_policy = Some(SignedUpdatePolicy::new(&"b".repeat(64))?);

        let mut wrong_service_req = request.clone();
        wrong_service_req.manifest.target_service = String::from("other-service");
        let error = apply_signed_update_with_hooks(
            &config,
            &wrong_service_req,
            &bin_dir,
            &installed_exe,
            &state_path,
            1_000,
            false,
            |_path, _policy| panic!("verifier must not run for wrong target_service"),
            |_path| Ok(()),
            |_path| Ok(()),
        )
        .expect_err("mismatched target_service must be rejected");
        assert!(error.to_string().contains("target_service"));

        let mut bad_sha_req = request;
        bad_sha_req.manifest.exe_sha256 = "0".repeat(64);
        let error = apply_signed_update_with_hooks(
            &config,
            &bad_sha_req,
            &bin_dir,
            &installed_exe,
            &state_path,
            1_000,
            false,
            |_path, _policy| panic!("verifier must not run when SHA-256 mismatches"),
            |_path| Ok(()),
            |_path| Ok(()),
        )
        .expect_err("SHA-256 mismatch must be rejected");
        assert!(error.to_string().contains("SHA-256 mismatch"));
        assert_eq!(std::fs::read(&installed_exe)?, b"old-v1-binary");

        let dev_req = ApplySignedUpdateRequest {
            candidate_exe_path: r"G:\repo\target\release\teamy-mft.exe".to_owned(),
            manifest,
            phone_cosignature_b64: None,
        };
        let _ = apply_signed_update_with_hooks(
            &config,
            &dev_req,
            &bin_dir,
            &installed_exe,
            &state_path,
            1_000,
            true,
            |_path, _policy| panic!("verifier must not run on dev target path"),
            |_path| Ok(()),
            |_path| Ok(()),
        )
        .expect_err("cargo target path must be rejected");
        Ok(())
    }

    #[test]
    fn apply_signed_update_stages_privately_swaps_records_state_and_blocks_replay()
    -> eyre::Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let bin_dir = temp_dir.path().join("bin");
        std::fs::create_dir_all(&bin_dir)?;
        let installed_exe = bin_dir.join("teamy-mft.exe");
        std::fs::write(&installed_exe, b"old-v1-binary")?;
        let candidate_exe = temp_dir.path().join("candidate.exe");
        let new_bytes = b"new-v2-signed-binary";
        std::fs::write(&candidate_exe, new_bytes)?;
        let new_sha = sha256_bytes(new_bytes)?;
        let state_path = temp_dir.path().join("update_state.json");

        let pinned = "b".repeat(64);
        let mut config = MachineConfig::new(String::from("S-1-5-21-1-2-3-1001"), None);
        config.signed_update_policy = Some(SignedUpdatePolicy::new(&pinned)?);

        let request = ApplySignedUpdateRequest {
            candidate_exe_path: candidate_exe.display().to_string(),
            manifest: SignedUpdateManifest {
                schema_version: SIGNED_UPDATE_MANIFEST_SCHEMA_VERSION,
                target_service: String::from("teamy-mft-daemon"),
                app_version: String::from("0.7.2"),
                git_revision: String::from("newrev1"),
                build_unix_ms: 2_000,
                update_sequence: 2,
                exe_sha256: new_sha.clone(),
            },
            phone_cosignature_b64: None,
        };

        let mut verifier_saw_private_staged_path = false;
        let response = apply_signed_update_with_hooks(
            &config,
            &request,
            &bin_dir,
            &installed_exe,
            &state_path,
            1_000,
            false,
            |staged_path, policy| {
                assert_ne!(staged_path, candidate_exe.as_path());
                assert_eq!(staged_path.parent(), Some(bin_dir.as_path()));
                assert_eq!(policy.pinned_signer_sha256, pinned);
                verifier_saw_private_staged_path = true;
                Ok(VerifiedSignatureInfo {
                    signer_sha256: pinned.clone(),
                    subject: String::from("CN=Teamy Service Update Signing"),
                })
            },
            |_path| Ok(()),
            |_path| Ok(()),
        )?;
        assert!(verifier_saw_private_staged_path);
        assert_eq!(response.staged_sha256, new_sha);
        assert_eq!(response.signer_sha256, pinned);
        assert_eq!(response.update_sequence, 2);
        assert!(response.restarting);
        assert_eq!(std::fs::read(&installed_exe)?, new_bytes);
        assert_eq!(
            std::fs::read(previous_service_exe_path(&installed_exe))?,
            b"old-v1-binary"
        );
        let stored = UpdateStateStore::new(state_path.clone())
            .load()?
            .expect("monotonic state must be persisted");
        assert_eq!(stored.last_update_sequence, 2);
        assert_eq!(stored.last_build_unix_ms, 2_000);
        assert_eq!(stored.last_applied_sha256, new_sha);

        let error = apply_signed_update_with_hooks(
            &config,
            &request,
            &bin_dir,
            &installed_exe,
            &state_path,
            1_000,
            false,
            |_path, _policy| panic!("verifier must not run on replayed manifest"),
            |_path| Ok(()),
            |_path| Ok(()),
        )
        .expect_err("replay must be rejected");
        assert!(error.to_string().contains("rollback/replay"));
        Ok(())
    }

    #[test]
    fn apply_signed_update_enforces_optional_phone_cosigner_fail_closed() -> eyre::Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let bin_dir = temp_dir.path().join("bin");
        std::fs::create_dir_all(&bin_dir)?;
        let installed_exe = bin_dir.join("teamy-mft.exe");
        std::fs::write(&installed_exe, b"old-v1")?;
        let candidate_exe = temp_dir.path().join("candidate.exe");
        let new_bytes = b"new-v2-cosigned";
        std::fs::write(&candidate_exe, new_bytes)?;
        let new_sha = sha256_bytes(new_bytes)?;
        let state_path = temp_dir.path().join("update_state.json");

        let manifest = SignedUpdateManifest {
            schema_version: SIGNED_UPDATE_MANIFEST_SCHEMA_VERSION,
            target_service: String::from("teamy-mft-daemon"),
            app_version: String::from("0.7.2"),
            git_revision: String::from("cosig01"),
            build_unix_ms: 5_000,
            update_sequence: 5,
            exe_sha256: new_sha,
        };
        let payload = manifest.canonical_signing_payload()?;
        let (spki_b64, valid_cosig_b64) =
            crate::machine::update::phone_cosignature::tests::generate_p256_spki_and_der_signature(
                &payload,
            )?;

        let pinned = "c".repeat(64);
        let mut policy = SignedUpdatePolicy::new(&pinned)?;
        policy.phone_cosigner_p256_spki_b64 = Some(spki_b64);
        let mut config = MachineConfig::new(String::from("S-1-5-21-1-2-3-1001"), None);
        config.signed_update_policy = Some(policy);

        // Missing co-signature must fail closed without touching installed_exe.
        let missing_cosig_req = ApplySignedUpdateRequest {
            candidate_exe_path: candidate_exe.display().to_string(),
            manifest: manifest.clone(),
            phone_cosignature_b64: None,
        };
        let error = apply_signed_update_with_hooks(
            &config,
            &missing_cosig_req,
            &bin_dir,
            &installed_exe,
            &state_path,
            1_000,
            false,
            |_path, _policy| {
                Ok(VerifiedSignatureInfo {
                    signer_sha256: pinned.clone(),
                    subject: String::from("CN=Teamy Service Update Signing"),
                })
            },
            |_path| Ok(()),
            |_path| Ok(()),
        )
        .expect_err("missing co-signature must fail closed");
        assert!(error.to_string().contains("phone co-signature"));
        assert_eq!(std::fs::read(&installed_exe)?, b"old-v1");

        // Valid co-signature succeeds.
        let valid_cosig_req = ApplySignedUpdateRequest {
            candidate_exe_path: candidate_exe.display().to_string(),
            manifest,
            phone_cosignature_b64: Some(valid_cosig_b64),
        };
        let response = apply_signed_update_with_hooks(
            &config,
            &valid_cosig_req,
            &bin_dir,
            &installed_exe,
            &state_path,
            1_000,
            false,
            |_path, _policy| {
                Ok(VerifiedSignatureInfo {
                    signer_sha256: pinned.clone(),
                    subject: String::from("CN=Teamy Service Update Signing"),
                })
            },
            |_path| Ok(()),
            |_path| Ok(()),
        )?;
        assert_eq!(response.update_sequence, 5);
        assert_eq!(std::fs::read(&installed_exe)?, new_bytes);
        Ok(())
    }

    #[test]
    fn replace_running_binary_rejects_cross_directory_swap() -> eyre::Result<()> {
        let dir_a = tempfile::tempdir()?;
        let dir_b = tempfile::tempdir()?;
        let staged = dir_a.path().join("staged.exe");
        let installed = dir_b.path().join("teamy-mft.exe");
        let prev = previous_service_exe_path(&installed);
        std::fs::write(&staged, b"new")?;
        std::fs::write(&installed, b"old")?;

        let error = replace_running_binary(&staged, &installed, &prev)
            .expect_err("cross-directory swap must be rejected");
        assert!(error.to_string().contains("cross-directory"));
        Ok(())
    }
}
