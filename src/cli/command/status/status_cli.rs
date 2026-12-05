use crate::machine::MachineConfig;
use crate::windows_utils::storage::DriveLetterPattern;
use arbitrary::Arbitrary;
use facet::Facet;
use figue::{self as args};
use std::borrow::Cow;
use std::io;
use std::io::Write;
use std::time::SystemTime;
use teamy_cancellation::CancellableWriter;
use teamy_cancellation::CancellationScope;

/// Show freshness information for cached `.mft` and `.mft_search_index` files.
#[derive(Facet, Arbitrary, PartialEq, Debug, Default)]
#[facet(rename_all = "kebab-case")]
#[expect(
    clippy::struct_excessive_bools,
    reason = "These booleans are independent CLI flags rather than internal state"
)]
pub struct StatusArgs {
    /// Drive letter pattern to inspect (e.g., `*`, `C`, `CD`, `C,D`). Compatibility alias: `--drive`.
    #[facet(args::named, args::alias = "drive", default)]
    pub drive_letter_pattern: DriveLetterPattern,

    /// Show per-drive artifact paths and timestamps.
    #[facet(args::named, default)]
    pub verbose: bool,

    /// Bypass the machine daemon and inspect published files directly from this process
    #[facet(args::named, default)]
    pub no_daemon: bool,

    /// Ask the machine daemon for live status
    #[facet(args::named, default)]
    pub daemon: bool,

    /// Allow falling back to direct local inspection if the daemon cannot be reached
    #[facet(args::named, default)]
    pub allow_fallback: bool,
}

#[derive(Debug)]
struct DaemonStatusSummary {
    ping: Option<crate::machine::ipc::PingResponse>,
    compatibility: Option<crate::machine::ipc::DaemonCompatibility>,
    runtime_status: Option<crate::machine::ipc::StatusResponse>,
    warning: Option<String>,
}

impl StatusArgs {
    /// # Errors
    ///
    /// Returns an error if drive letters cannot be resolved or cached file metadata cannot be read.
    pub fn invoke(self, cancellation_scope: &CancellationScope) -> eyre::Result<()> {
        cancellation_scope.bail_if_cancelled()?;
        eyre::ensure!(
            !(self.daemon && self.no_daemon),
            "`--daemon` and `--no-daemon` cannot be used together"
        );

        let mut machine_status =
            crate::machine::status::load_machine_status(&self.drive_letter_pattern)?;
        cancellation_scope.bail_if_cancelled()?;
        let daemon_status = load_daemon_status_summary(
            &self.drive_letter_pattern,
            self.daemon,
            self.allow_fallback,
        )?;
        cancellation_scope.bail_if_cancelled()?;
        if daemon_status.ping.is_some() {
            machine_status.service_state = crate::machine::service::WindowsServiceState::Running;
        }
        let include_direct_drive_details =
            !self.daemon && self.verbose && crate::windows_utils::elevation::is_elevated();
        let mut stdout = io::stdout().lock();
        let mut writer = CancellableWriter::new(&mut stdout, cancellation_scope);
        write_machine_summary(
            &mut writer,
            &machine_status,
            self.verbose,
            include_direct_drive_details,
        )?;
        write_daemon_summary(&mut writer, &daemon_status, self.verbose)?;
        let now = SystemTime::now();
        write_cache_summary(
            &mut writer,
            &machine_status,
            daemon_status.runtime_status.as_ref(),
            now,
            self.verbose,
        )?;
        writer.flush()?;

        Ok(())
    }
}

fn load_daemon_status_summary(
    drive_letter_pattern: &DriveLetterPattern,
    daemon: bool,
    allow_fallback: bool,
) -> eyre::Result<DaemonStatusSummary> {
    if !daemon {
        return Ok(DaemonStatusSummary {
            ping: None,
            compatibility: None,
            runtime_status: None,
            warning: None,
        });
    }
    let config = MachineConfig::load_for_client()?;
    let ready_daemon = match crate::machine::ipc::ensure_daemon_ready(&config) {
        Ok(ready_daemon) => ready_daemon,
        Err(error) if allow_fallback => {
            return Ok(DaemonStatusSummary {
                ping: None,
                compatibility: None,
                runtime_status: None,
                warning: Some(format!("daemon readiness failed: {error}")),
            });
        }
        Err(error) => return Err(error),
    };
    let ping = ready_daemon.ping;
    let compatibility = ready_daemon.compatibility;
    let warning = if compatibility.rpc_compat_matches {
        if compatibility.is_fully_matching() {
            None
        } else {
            Some(String::from(
                "daemon build metadata differs from the current CLI; reinstall or restart the daemon to fully resync versions",
            ))
        }
    } else {
        Some(String::from(
            "daemon RPC compatibility version differs from the current CLI; reinstall or restart the daemon before relying on live RPC features",
        ))
    };

    let runtime_status = if compatibility.rpc_compat_matches {
        let (logs_tx, logs_rx) = vox::channel::<crate::machine::daemon_log::DaemonLogWireEvent>();
        let log_drain = crate::machine::daemon_log::spawn_stderr_log_drain(logs_rx);
        let response = crate::machine::ipc::status(
            &config,
            crate::machine::ipc::StatusRequest {
                drive_letters: drive_letter_pattern.clone().into_drive_letters()?,
            },
            logs_tx,
        );
        drop(log_drain);
        match response {
            Ok(status) => Some(status),
            Err(error) if allow_fallback => {
                return Ok(DaemonStatusSummary {
                    ping: Some(ping),
                    compatibility: Some(compatibility),
                    runtime_status: None,
                    warning: Some(format!("daemon status failed: {error}")),
                });
            }
            Err(error) => return Err(error),
        }
    } else {
        None
    };

    Ok(DaemonStatusSummary {
        ping: Some(ping),
        compatibility: Some(compatibility),
        runtime_status,
        warning,
    })
}

fn write_daemon_runtime_summary<W: Write + ?Sized>(
    writer: &mut W,
    status: &crate::machine::ipc::StatusResponse,
) -> io::Result<()> {
    writeln!(
        writer,
        "machine-daemon-loaded-drive-count={}",
        status.loaded_drive_letters.len()
    )?;
    writeln!(
        writer,
        "machine-daemon-loading-drive-count={}",
        status.loading_drive_letters.len()
    )?;
    writeln!(
        writer,
        "machine-daemon-snapshot-only-drive-count={}",
        status.snapshot_only_drive_letters.len()
    )?;
    writeln!(
        writer,
        "machine-daemon-degraded-drive-count={}",
        status.degraded_drives.len()
    )?;
    writeln!(
        writer,
        "machine-daemon-active-job-count={}",
        status.active_job_count
    )?;
    writeln!(
        writer,
        "machine-daemon-buffered-log-count={}",
        status.buffered_log_count
    )?;
    for degraded_drive in &status.degraded_drives {
        writeln!(
            writer,
            "machine-daemon-drive-{}-degraded={}",
            degraded_drive.drive_letter, degraded_drive.message
        )?;
    }
    for drive_letter in &status.snapshot_only_drive_letters {
        writeln!(
            writer,
            "machine-daemon-drive-{drive_letter}-snapshot-only=true"
        )?;
    }
    Ok(())
}

fn write_daemon_summary<W: Write + ?Sized>(
    writer: &mut W,
    summary: &DaemonStatusSummary,
    verbose: bool,
) -> io::Result<()> {
    writeln!(
        writer,
        "machine-daemon-reachable={}",
        summary.ping.is_some()
    )?;

    if let Some(ping) = &summary.ping
        && verbose
    {
        writeln!(writer, "machine-daemon-service-name={}", ping.service_name)?;
        writeln!(
            writer,
            "machine-daemon-app-version={}",
            ping.build.app_version
        )?;
        writeln!(
            writer,
            "machine-daemon-git-revision={}",
            ping.build.git_revision
        )?;
        writeln!(
            writer,
            "machine-daemon-build-unix-ms={}",
            ping.build.build_unix_ms
        )?;
        writeln!(
            writer,
            "machine-daemon-rpc-compat-version={}",
            ping.build.rpc_compat_version
        )?;
    }

    if let Some(compatibility) = &summary.compatibility {
        writeln!(
            writer,
            "machine-daemon-build-fully-matching={}",
            compatibility.is_fully_matching()
        )?;
        if verbose || !compatibility.is_fully_matching() {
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
                "machine-daemon-rpc-compat-match={}",
                compatibility.rpc_compat_matches
            )?;
            writeln!(
                writer,
                "machine-daemon-app-version-match={}",
                compatibility.app_version_matches
            )?;
            writeln!(
                writer,
                "machine-daemon-git-revision-match={}",
                compatibility.git_revision_matches
            )?;
            writeln!(
                writer,
                "machine-daemon-build-unix-ms-match={}",
                compatibility.build_unix_ms_matches
            )?;
        }
    }

    if let Some(warning) = &summary.warning {
        writeln!(writer, "machine-daemon-warning={warning}")?;
    }

    if verbose && let Some(status) = &summary.runtime_status {
        write_daemon_runtime_summary(writer, status)?;
    }
    Ok(())
}

#[expect(
    clippy::too_many_lines,
    reason = "Verbose status output is intentionally emitted as a flat summary block"
)]
fn write_machine_summary<W: Write + ?Sized>(
    writer: &mut W,
    machine_status: &crate::machine::status::MachineStatus,
    verbose: bool,
    include_direct_drive_details: bool,
) -> io::Result<()> {
    writeln!(
        writer,
        "machine-managed={}",
        machine_status.config.is_some()
    )?;
    writeln!(
        writer,
        "machine-service-state={}",
        match machine_status.service_state {
            crate::machine::service::WindowsServiceState::Missing => "missing",
            crate::machine::service::WindowsServiceState::Stopped => "stopped",
            crate::machine::service::WindowsServiceState::StartPending => "start-pending",
            crate::machine::service::WindowsServiceState::Running => "running",
            crate::machine::service::WindowsServiceState::Unknown(_) => "unknown",
        }
    )?;
    if verbose {
        writeln!(
            writer,
            "machine-current-user-sid={}",
            machine_status
                .current_user_sid
                .as_deref()
                .unwrap_or("unknown")
        )?;
    }
    if let Some(config_warning) = &machine_status.config_warning {
        writeln!(writer, "machine-config-warning={config_warning}")?;
    }
    if let Some(service_warning) = &machine_status.service_warning {
        writeln!(writer, "machine-service-warning={service_warning}")?;
    }

    if let Some(config) = &machine_status.config {
        writeln!(writer, "machine-cache-root={}", config.sync_dir.display())?;
        write_protection_summary(writer, config)?;
        if verbose {
            writeln!(writer, "machine-service-name={}", config.service_name)?;
            writeln!(writer, "machine-owner-sid={}", config.owner_sid)?;
            writeln!(
                writer,
                "machine-owner-access={}",
                machine_status.owner_access
            )?;
        }
    }

    if include_direct_drive_details && let Some(_config) = &machine_status.config {
        writeln!(
            writer,
            "machine-drive-count={}",
            machine_status.drives.len()
        )?;
        writeln!(
            writer,
            "machine-published-drive-count={}",
            machine_status
                .drives
                .iter()
                .filter(|drive| drive.base_index_modified_at.is_some() && drive.checkpoint.is_some())
                .count()
        )?;
        for drive in &machine_status.drives {
            writeln!(
                writer,
                "machine-drive-{}-published={}",
                drive.drive_letter,
                drive.base_index_modified_at.is_some() && drive.checkpoint.is_some()
            )?;
            writeln!(
                writer,
                "machine-drive-{}-overlay-present={}",
                drive.drive_letter,
                drive.overlay_index_modified_at.is_some()
            )?;
            writeln!(
                writer,
                "machine-drive-{}-snapshot-usn={}",
                drive.drive_letter,
                drive
                    .checkpoint
                    .as_ref()
                    .and_then(|checkpoint| checkpoint.snapshot_usn)
                    .map_or_else(|| Cow::from("none"), |value| Cow::from(value.to_string()))
            )?;
            writeln!(
                writer,
                "machine-drive-{}-last-usn={}",
                drive.drive_letter,
                drive
                    .checkpoint
                    .as_ref()
                    .and_then(|checkpoint| checkpoint.last_usn)
                    .map_or_else(|| Cow::from("none"), |value| Cow::from(value.to_string()))
            )?;
            if let Some(warning) = &drive.warning {
                writeln!(
                    writer,
                    "machine-drive-{}-warning={warning}",
                    drive.drive_letter
                )?;
            }
            if verbose {
                writeln!(
                    writer,
                    "machine-drive-{}-mft-path={}",
                    drive.drive_letter,
                    drive.mft_path.display()
                )?;
                writeln!(
                    writer,
                    "machine-drive-{}-mft-modified-at={}",
                    drive.drive_letter,
                    drive.mft_modified_at.map_or_else(
                        || Cow::from("none"),
                        |value| Cow::from(
                            chrono::DateTime::<chrono::Utc>::from(value).to_rfc3339()
                        )
                    )
                )?;
                writeln!(
                    writer,
                    "machine-drive-{}-base-index-path={}",
                    drive.drive_letter,
                    drive.base_index_path.display()
                )?;
                writeln!(
                    writer,
                    "machine-drive-{}-base-index-modified-at={}",
                    drive.drive_letter,
                    drive.base_index_modified_at.map_or_else(
                        || Cow::from("none"),
                        |value| Cow::from(
                            chrono::DateTime::<chrono::Utc>::from(value).to_rfc3339()
                        )
                    )
                )?;
                writeln!(
                    writer,
                    "machine-drive-{}-overlay-index-path={}",
                    drive.drive_letter,
                    drive.overlay_index_path.display()
                )?;
                writeln!(
                    writer,
                    "machine-drive-{}-overlay-index-modified-at={}",
                    drive.drive_letter,
                    drive.overlay_index_modified_at.map_or_else(
                        || Cow::from("none"),
                        |value| Cow::from(
                            chrono::DateTime::<chrono::Utc>::from(value).to_rfc3339()
                        )
                    )
                )?;
                writeln!(
                    writer,
                    "machine-drive-{}-checkpoint-path={}",
                    drive.drive_letter,
                    drive.checkpoint_path.display()
                )?;
                writeln!(
                    writer,
                    "machine-drive-{}-checkpoint-modified-at={}",
                    drive.drive_letter,
                    drive.checkpoint_modified_at.map_or_else(
                        || Cow::from("none"),
                        |value| Cow::from(
                            chrono::DateTime::<chrono::Utc>::from(value).to_rfc3339()
                        )
                    )
                )?;
                writeln!(
                    writer,
                    "machine-drive-{}-journal-id={}",
                    drive.drive_letter,
                    drive
                        .checkpoint
                        .as_ref()
                        .and_then(|checkpoint| checkpoint.journal_id)
                        .map_or_else(|| Cow::from("none"), |value| Cow::from(value.to_string()))
                )?;
            }
        }
    }
    Ok(())
}

fn write_protection_summary<W: Write + ?Sized>(
    writer: &mut W,
    config: &MachineConfig,
) -> io::Result<()> {
    match crate::machine::security::query_path_protection_status(
        &config.sync_dir,
        &config.owner_sid,
    ) {
        Ok(status) => {
            crate::machine::security::warn_if_path_protection_disabled(&config.sync_dir, &status);
            crate::machine::security::write_path_protection_status(writer, &status)?;
        }
        Err(error) => {
            writeln!(writer, "machine-protection-enabled=unknown")?;
            writeln!(
                writer,
                "machine-protection-warning=failed to inspect protection status: {error}"
            )?;
        }
    }
    Ok(())
}

#[expect(
    clippy::too_many_lines,
    reason = "status output intentionally prints a flat machine-readable cache report"
)]
fn write_cache_summary<W: Write + ?Sized>(
    writer: &mut W,
    machine_status: &crate::machine::status::MachineStatus,
    daemon_status: Option<&crate::machine::ipc::StatusResponse>,
    now: SystemTime,
    verbose: bool,
) -> io::Result<()> {
    if let Some(daemon_status) = daemon_status {
        return write_cache_summary_from_daemon(writer, daemon_status, now, verbose);
    }

    let query_ready_drives = machine_status
        .drives
        .iter()
        .filter(|drive| drive.mft_modified_at.is_some() && drive.base_index_modified_at.is_some())
        .collect::<Vec<_>>();
    writeln!(
        writer,
        "machine-drive-count={}",
        machine_status.drives.len()
    )?;
    writeln!(
        writer,
        "machine-published-drive-count={}",
        query_ready_drives.len()
    )?;
    let oldest_query_ready_at = query_ready_drives
        .iter()
        .filter_map(
            |drive| match (drive.mft_modified_at, drive.base_index_modified_at) {
                (Some(mft_modified_at), Some(index_modified_at)) => {
                    Some(mft_modified_at.min(index_modified_at))
                }
                _ => None,
            },
        )
        .min();
    let newest_query_ready_at = query_ready_drives
        .iter()
        .filter_map(
            |drive| match (drive.mft_modified_at, drive.base_index_modified_at) {
                (Some(mft_modified_at), Some(index_modified_at)) => {
                    Some(mft_modified_at.min(index_modified_at))
                }
                _ => None,
            },
        )
        .max();

    writeln!(
        writer,
        "machine-cache-query-ready-drive-count={}",
        query_ready_drives.len()
    )?;
    writeln!(
        writer,
        "machine-cache-oldest-query-ready-age={}",
        oldest_query_ready_at.map_or_else(
            || Cow::from("none"),
            |value| humantime::format_duration(
                now.duration_since(value)
                    .unwrap_or(std::time::Duration::ZERO)
            )
            .to_string()
            .into()
        )
    )?;
    writeln!(
        writer,
        "machine-cache-newest-query-ready-age={}",
        newest_query_ready_at.map_or_else(
            || Cow::from("none"),
            |value| humantime::format_duration(
                now.duration_since(value)
                    .unwrap_or(std::time::Duration::ZERO)
            )
            .to_string()
            .into()
        )
    )?;

    if !verbose {
        return Ok(());
    }

    writeln!(
        writer,
        "machine-cache-oldest-query-ready-at={}",
        oldest_query_ready_at.map_or_else(
            || Cow::from("none"),
            |value| Cow::from(chrono::DateTime::<chrono::Utc>::from(value).to_rfc3339())
        )
    )?;
    writeln!(
        writer,
        "machine-cache-newest-query-ready-at={}",
        newest_query_ready_at.map_or_else(
            || Cow::from("none"),
            |value| Cow::from(chrono::DateTime::<chrono::Utc>::from(value).to_rfc3339())
        )
    )?;

    for drive in &machine_status.drives {
        let query_ready_at = match (drive.mft_modified_at, drive.base_index_modified_at) {
            (Some(mft_modified_at), Some(index_modified_at)) => {
                Some(mft_modified_at.min(index_modified_at))
            }
            _ => None,
        };
        writeln!(
            writer,
            "machine-cache-drive-{}-query-ready={}",
            drive.drive_letter,
            query_ready_at.is_some()
        )?;
        writeln!(
            writer,
            "machine-cache-drive-{}-query-ready-age={}",
            drive.drive_letter,
            query_ready_at.map_or_else(
                || Cow::from("none"),
                |value| humantime::format_duration(
                    now.duration_since(value)
                        .unwrap_or(std::time::Duration::ZERO)
                )
                .to_string()
                .into()
            )
        )?;
        writeln!(
            writer,
            "machine-cache-drive-{}-mft-path={}",
            drive.drive_letter,
            drive.mft_path.display()
        )?;
        writeln!(
            writer,
            "machine-cache-drive-{}-mft-modified-at={}",
            drive.drive_letter,
            drive.mft_modified_at.map_or_else(
                || Cow::from("none"),
                |value| Cow::from(chrono::DateTime::<chrono::Utc>::from(value).to_rfc3339())
            )
        )?;
        writeln!(
            writer,
            "machine-cache-drive-{}-index-path={}",
            drive.drive_letter,
            drive.base_index_path.display()
        )?;
        writeln!(
            writer,
            "machine-cache-drive-{}-index-modified-at={}",
            drive.drive_letter,
            drive.base_index_modified_at.map_or_else(
                || Cow::from("none"),
                |value| Cow::from(chrono::DateTime::<chrono::Utc>::from(value).to_rfc3339())
            )
        )?;
    }
    Ok(())
}

#[expect(
    clippy::too_many_lines,
    reason = "Verbose daemon-backed cache status is intentionally emitted as a flat summary block"
)]
fn write_cache_summary_from_daemon<W: Write + ?Sized>(
    writer: &mut W,
    daemon_status: &crate::machine::ipc::StatusResponse,
    now: SystemTime,
    verbose: bool,
) -> io::Result<()> {
    let query_ready_drives = daemon_status
        .published_drives
        .iter()
        .filter(|drive| {
            drive.mft_modified_at_unix_ms.is_some()
                && drive.base_index_modified_at_unix_ms.is_some()
        })
        .collect::<Vec<_>>();
    let oldest_query_ready_at = query_ready_drives
        .iter()
        .filter_map(|drive| {
            match (
                drive
                    .mft_modified_at_unix_ms
                    .map(|value| std::time::UNIX_EPOCH + std::time::Duration::from_millis(value)),
                drive
                    .base_index_modified_at_unix_ms
                    .map(|value| std::time::UNIX_EPOCH + std::time::Duration::from_millis(value)),
            ) {
                (Some(mft_modified_at), Some(index_modified_at)) => {
                    Some(mft_modified_at.min(index_modified_at))
                }
                _ => None,
            }
        })
        .min();
    let newest_query_ready_at = query_ready_drives
        .iter()
        .filter_map(|drive| {
            match (
                drive
                    .mft_modified_at_unix_ms
                    .map(|value| std::time::UNIX_EPOCH + std::time::Duration::from_millis(value)),
                drive
                    .base_index_modified_at_unix_ms
                    .map(|value| std::time::UNIX_EPOCH + std::time::Duration::from_millis(value)),
            ) {
                (Some(mft_modified_at), Some(index_modified_at)) => {
                    Some(mft_modified_at.min(index_modified_at))
                }
                _ => None,
            }
        })
        .max();

    writeln!(
        writer,
        "machine-drive-count={}",
        daemon_status.published_drives.len()
    )?;
    writeln!(
        writer,
        "machine-published-drive-count={}",
        daemon_status.published_drives.len()
    )?;
    writeln!(
        writer,
        "machine-cache-query-ready-drive-count={}",
        query_ready_drives.len()
    )?;
    writeln!(
        writer,
        "machine-cache-oldest-query-ready-age={}",
        oldest_query_ready_at.map_or_else(
            || Cow::from("none"),
            |value| humantime::format_duration(
                now.duration_since(value)
                    .unwrap_or(std::time::Duration::ZERO)
            )
            .to_string()
            .into()
        )
    )?;
    writeln!(
        writer,
        "machine-cache-newest-query-ready-age={}",
        newest_query_ready_at.map_or_else(
            || Cow::from("none"),
            |value| humantime::format_duration(
                now.duration_since(value)
                    .unwrap_or(std::time::Duration::ZERO)
            )
            .to_string()
            .into()
        )
    )?;

    if !verbose {
        return Ok(());
    }

    writeln!(writer, "machine-sync-dir={}", daemon_status.sync_dir)?;
    writeln!(writer, "machine-owner-sid={}", daemon_status.owner_sid)?;
    writeln!(
        writer,
        "machine-cache-oldest-query-ready-at={}",
        oldest_query_ready_at.map_or_else(
            || Cow::from("none"),
            |value| Cow::from(chrono::DateTime::<chrono::Utc>::from(value).to_rfc3339())
        )
    )?;
    writeln!(
        writer,
        "machine-cache-newest-query-ready-at={}",
        newest_query_ready_at.map_or_else(
            || Cow::from("none"),
            |value| Cow::from(chrono::DateTime::<chrono::Utc>::from(value).to_rfc3339())
        )
    )?;

    for drive in &daemon_status.published_drives {
        writeln!(
            writer,
            "machine-drive-{}-published=true",
            drive.drive_letter
        )?;
        writeln!(
            writer,
            "machine-drive-{}-overlay-present={}",
            drive.drive_letter,
            drive.overlay_index_modified_at_unix_ms.is_some()
        )?;
        writeln!(
            writer,
            "machine-drive-{}-snapshot-usn={}",
            drive.drive_letter,
            drive
                .snapshot_usn
                .map_or_else(|| Cow::from("none"), |value| Cow::from(value.to_string()))
        )?;
        writeln!(
            writer,
            "machine-drive-{}-last-usn={}",
            drive.drive_letter,
            drive
                .last_usn
                .map_or_else(|| Cow::from("none"), |value| Cow::from(value.to_string()))
        )?;
        if let Some(warning) = &drive.warning {
            writeln!(
                writer,
                "machine-drive-{}-warning={warning}",
                drive.drive_letter
            )?;
        }
        let query_ready_at = match (
            drive
                .mft_modified_at_unix_ms
                .map(|value| std::time::UNIX_EPOCH + std::time::Duration::from_millis(value)),
            drive
                .base_index_modified_at_unix_ms
                .map(|value| std::time::UNIX_EPOCH + std::time::Duration::from_millis(value)),
        ) {
            (Some(mft_modified_at), Some(index_modified_at)) => {
                Some(mft_modified_at.min(index_modified_at))
            }
            _ => None,
        };
        writeln!(
            writer,
            "machine-cache-drive-{}-query-ready={}",
            drive.drive_letter,
            query_ready_at.is_some()
        )?;
        writeln!(
            writer,
            "machine-cache-drive-{}-query-ready-age={}",
            drive.drive_letter,
            query_ready_at.map_or_else(
                || Cow::from("none"),
                |value| humantime::format_duration(
                    now.duration_since(value)
                        .unwrap_or(std::time::Duration::ZERO)
                )
                .to_string()
                .into()
            )
        )?;
        writeln!(
            writer,
            "machine-cache-drive-{}-mft-path={}",
            drive.drive_letter, drive.mft_path
        )?;
        writeln!(
            writer,
            "machine-cache-drive-{}-mft-modified-at={}",
            drive.drive_letter,
            drive.mft_modified_at_unix_ms.map_or_else(
                || Cow::from("none"),
                |value| chrono::DateTime::<chrono::Utc>::from(
                    std::time::UNIX_EPOCH + std::time::Duration::from_millis(value)
                )
                .to_rfc3339()
                .into()
            )
        )?;
        writeln!(
            writer,
            "machine-cache-drive-{}-index-path={}",
            drive.drive_letter, drive.base_index_path
        )?;
        writeln!(
            writer,
            "machine-cache-drive-{}-index-modified-at={}",
            drive.drive_letter,
            drive.base_index_modified_at_unix_ms.map_or_else(
                || Cow::from("none"),
                |value| chrono::DateTime::<chrono::Utc>::from(
                    std::time::UNIX_EPOCH + std::time::Duration::from_millis(value)
                )
                .to_rfc3339()
                .into()
            )
        )?;
        if verbose {
            writeln!(
                writer,
                "machine-drive-{}-mft-path={}",
                drive.drive_letter, drive.mft_path
            )?;
            writeln!(
                writer,
                "machine-drive-{}-mft-modified-at={}",
                drive.drive_letter,
                drive.mft_modified_at_unix_ms.map_or_else(
                    || Cow::from("none"),
                    |value| chrono::DateTime::<chrono::Utc>::from(
                        std::time::UNIX_EPOCH + std::time::Duration::from_millis(value)
                    )
                    .to_rfc3339()
                    .into()
                )
            )?;
            writeln!(
                writer,
                "machine-drive-{}-base-index-path={}",
                drive.drive_letter, drive.base_index_path
            )?;
            writeln!(
                writer,
                "machine-drive-{}-base-index-modified-at={}",
                drive.drive_letter,
                drive.base_index_modified_at_unix_ms.map_or_else(
                    || Cow::from("none"),
                    |value| chrono::DateTime::<chrono::Utc>::from(
                        std::time::UNIX_EPOCH + std::time::Duration::from_millis(value)
                    )
                    .to_rfc3339()
                    .into()
                )
            )?;
            writeln!(
                writer,
                "machine-drive-{}-overlay-index-path={}",
                drive.drive_letter, drive.overlay_index_path
            )?;
            writeln!(
                writer,
                "machine-drive-{}-overlay-index-modified-at={}",
                drive.drive_letter,
                drive.overlay_index_modified_at_unix_ms.map_or_else(
                    || Cow::from("none"),
                    |value| chrono::DateTime::<chrono::Utc>::from(
                        std::time::UNIX_EPOCH + std::time::Duration::from_millis(value)
                    )
                    .to_rfc3339()
                    .into()
                )
            )?;
            writeln!(
                writer,
                "machine-drive-{}-checkpoint-path={}",
                drive.drive_letter, drive.checkpoint_path
            )?;
            writeln!(
                writer,
                "machine-drive-{}-checkpoint-modified-at={}",
                drive.drive_letter,
                drive.checkpoint_modified_at_unix_ms.map_or_else(
                    || Cow::from("none"),
                    |value| chrono::DateTime::<chrono::Utc>::from(
                        std::time::UNIX_EPOCH + std::time::Duration::from_millis(value)
                    )
                    .to_rfc3339()
                    .into()
                )
            )?;
            writeln!(
                writer,
                "machine-drive-{}-journal-id={}",
                drive.drive_letter,
                drive
                    .journal_id
                    .map_or_else(|| Cow::from("none"), |value| Cow::from(value.to_string()))
            )?;
        }
    }
    Ok(())
}
