use crate::machine::MachineConfig;
use crate::machine::config::DEFAULT_SERVICE_NAME;
use crate::machine::service::query_service_state;
use crate::machine::update::SignedUpdatePolicy;
use crate::machine::update::phone_cosignature::p256_spki_sha256_hex;
use arbitrary::Arbitrary;
use facet::Facet;
use std::io::Write;
use teamy_cancellation::CancellableWriter;
use teamy_cancellation::CancellationScope;

#[derive(Facet, Arbitrary, PartialEq, Debug, Default)]
pub struct ServiceStatusArgs;

impl ServiceStatusArgs {
    /// # Errors
    ///
    /// Returns an error if the service state cannot be queried.
    pub fn invoke(self, cancellation_scope: &CancellationScope) -> eyre::Result<()> {
        cancellation_scope.bail_if_cancelled()?;
        let config = MachineConfig::load_if_present()?;
        let service_name = config.as_ref().map_or_else(
            || String::from(DEFAULT_SERVICE_NAME),
            |config| config.service_name.clone(),
        );
        let mut service_state = query_service_state(&service_name)?;
        let daemon_ready = MachineConfig::load_for_client()
            .and_then(|config| crate::machine::ipc::ensure_daemon_ready(&config))
            .ok();
        if daemon_ready.is_some() {
            service_state = crate::machine::service::WindowsServiceState::Running;
        }
        let mut stdout = std::io::stdout().lock();
        let mut writer = CancellableWriter::new(&mut stdout, cancellation_scope);
        writeln!(writer, "machine-service-name={service_name}")?;
        writeln!(writer, "machine-service-state={}", service_state.as_str())?;
        writeln!(
            writer,
            "machine-daemon-reachable={}",
            daemon_ready.is_some()
        )?;
        if let Some(config) = config {
            writeln!(writer, "machine-cache-root={}", config.sync_dir.display())?;
            writeln!(writer, "machine-pipe-name={}", config.pipe_name)?;
            if let Some(installed_service_exe_path) = &config.installed_service_exe_path {
                writeln!(
                    writer,
                    "machine-service-binary={}",
                    installed_service_exe_path.display()
                )?;
            }
            if let Some(policy) = &config.signed_update_policy {
                write_signed_update_policy_status(&mut writer, policy)?;
            }
        }
        if let Some(ready_daemon) = daemon_ready {
            writeln!(
                writer,
                "machine-daemon-app-version={}",
                ready_daemon.ping.build.app_version
            )?;
            writeln!(
                writer,
                "machine-daemon-git-revision={}",
                ready_daemon.ping.build.git_revision
            )?;
            writeln!(
                writer,
                "machine-daemon-build-unix-ms={}",
                ready_daemon.ping.build.build_unix_ms
            )?;
            writeln!(
                writer,
                "machine-daemon-rpc-compat-version={}",
                ready_daemon.ping.build.rpc_compat_version
            )?;
            writeln!(
                writer,
                "machine-daemon-cli-app-version={}",
                crate::APP_SEMVER
            )?;
            writeln!(
                writer,
                "machine-daemon-cli-git-revision={}",
                crate::APP_GIT_REVISION
            )?;
            writeln!(
                writer,
                "machine-daemon-cli-build-unix-ms={}",
                crate::APP_BUILD_UNIX_MS
            )?;
            writeln!(
                writer,
                "machine-daemon-cli-rpc-compat-version={}",
                crate::DAEMON_RPC_COMPAT_VERSION
            )?;
            writeln!(
                writer,
                "machine-daemon-build-fully-matching={}",
                ready_daemon.compatibility.is_fully_matching()
            )?;
        }
        writer.flush()?;
        Ok(())
    }
}

fn write_signed_update_policy_status(
    writer: &mut impl Write,
    policy: &SignedUpdatePolicy,
) -> eyre::Result<()> {
    writeln!(
        writer,
        "machine-signed-update-pinned-signer={}",
        policy.pinned_signer_sha256
    )?;
    writeln!(
        writer,
        "machine-signed-update-phone-cosigner-pinned={}",
        policy.phone_cosigner_p256_spki_b64.is_some()
    )?;
    if let Some(spki_b64) = &policy.phone_cosigner_p256_spki_b64 {
        let fingerprint = p256_spki_sha256_hex(spki_b64)?;
        writeln!(
            writer,
            "machine-signed-update-phone-cosigner-sha256={fingerprint}"
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::write_signed_update_policy_status;
    use crate::machine::update::SignedUpdatePolicy;
    use crate::machine::update::phone_cosignature::p256_spki_sha256_hex;
    use crate::machine::update::phone_cosignature::tests::generate_p256_spki_and_der_signature;

    #[test]
    fn writes_signed_update_status_without_phone_cosigner() -> eyre::Result<()> {
        let thumb = "a".repeat(64);
        let policy = SignedUpdatePolicy::new(&thumb)?;
        let mut buf = Vec::new();
        write_signed_update_policy_status(&mut buf, &policy)?;
        let output = String::from_utf8(buf)?;
        assert_eq!(
            output,
            format!(
                "machine-signed-update-pinned-signer={thumb}\nmachine-signed-update-phone-cosigner-pinned=false\n"
            )
        );
        Ok(())
    }

    #[test]
    fn writes_signed_update_status_with_phone_cosigner_fingerprint() -> eyre::Result<()> {
        let thumb = "b".repeat(64);
        let (spki_b64, _sig) = generate_p256_spki_and_der_signature(b"status-test")?;
        let expected_sha = p256_spki_sha256_hex(&spki_b64)?;
        let mut policy = SignedUpdatePolicy::new(&thumb)?;
        policy.phone_cosigner_p256_spki_b64 = Some(spki_b64);

        let mut buf = Vec::new();
        write_signed_update_policy_status(&mut buf, &policy)?;
        let output = String::from_utf8(buf)?;
        assert_eq!(
            output,
            format!(
                "machine-signed-update-pinned-signer={thumb}\nmachine-signed-update-phone-cosigner-pinned=true\nmachine-signed-update-phone-cosigner-sha256={expected_sha}\n"
            )
        );
        Ok(())
    }
}
