mod sync_disk_space_preflight_drive;
mod sync_disk_space_preflight_report;

use crate::domain::DriveLetter;
use crate::machine::DriveArtifactInfo;
use crate::mft::query_mft_size_bytes;
use crate::sync::SyncDecision;
use crate::windows_utils::storage::available_disk_bytes;
use humansize::BINARY;
use humansize::format_size;
use itertools::Itertools;
use std::collections::BTreeMap;
use std::path::Path;
use std::path::PathBuf;
pub use sync_disk_space_preflight_drive::SyncDiskSpacePreflightDrive;
pub use sync_disk_space_preflight_report::SyncDiskSpacePreflightReport;
use tracing::warn;

/// Upfront disk-space preflight check for atomic `.mft` and `.mft_search_index` staging.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncDiskSpacePreflight {
    pub sync_dir: PathBuf,
    pub available_bytes: u64,
    pub parallel: usize,
    pub drives: Vec<SyncDiskSpacePreflightDrive>,
}

impl SyncDiskSpacePreflight {
    /// Collect live free disk space for `sync_dir` and per-drive MFT/index sizes.
    ///
    /// If querying an individual NTFS drive's live MFT size fails (for example,
    /// an offline or non-NTFS volume), logs a warning and omits that drive's
    /// live MFT estimate so downstream acquisition reports the exact volume error.
    ///
    /// # Errors
    ///
    /// Returns an error if free disk space for `sync_dir` cannot be queried.
    pub fn collect(
        sync_dir: &Path,
        drives: &BTreeMap<DriveLetter, (DriveArtifactInfo, SyncDecision)>,
        parallel: usize,
    ) -> eyre::Result<Self> {
        let available_bytes = available_disk_bytes(sync_dir)?;
        let mut planned_drives = Vec::with_capacity(drives.len());
        for (&drive_letter, (info, decision)) in drives {
            let existing_mft_bytes = file_len_or_zero(&info.mft_path);
            let existing_index_bytes = file_len_or_zero(&info.base_index_path);
            let estimated_mft_bytes = match decision {
                SyncDecision::Skip => None,
                SyncDecision::Index => Some(existing_mft_bytes),
                SyncDecision::MftAndIndex => match query_mft_size_bytes(drive_letter) {
                    Ok(bytes) => Some(bytes),
                    Err(error) => {
                        warn!(
                            drive = %drive_letter,
                            error = %format!("{error:#}"),
                            "Unable to query live NTFS MFT size for disk-space preflight; omitting MFT estimate for this drive"
                        );
                        None
                    }
                },
            };
            planned_drives.push(SyncDiskSpacePreflightDrive {
                drive_letter,
                decision: *decision,
                estimated_mft_bytes,
                existing_mft_bytes,
                existing_index_bytes,
            });
        }
        Ok(Self {
            sync_dir: sync_dir.to_path_buf(),
            available_bytes,
            parallel,
            drives: planned_drives,
        })
    }

    /// Compute the peak transient staging and net-growth lower bounds for this sync plan.
    #[must_use]
    pub fn evaluate(&self) -> SyncDiskSpacePreflightReport {
        let effective_parallel = self.parallel.max(1);
        let peak_mft_staging_bytes = self.peak_mft_staging_for(effective_parallel);
        let peak_index_staging_bytes = self.peak_index_staging_for(effective_parallel);
        let peak_combined_staging_bytes = self.peak_combined_staging_for(effective_parallel);
        let net_mft_growth_bytes = self.net_mft_growth_bytes();

        let required_peak_bytes = peak_combined_staging_bytes
            .max(peak_mft_staging_bytes)
            .max(peak_index_staging_bytes)
            .max(net_mft_growth_bytes);
        let serial_required_peak_bytes = self
            .peak_combined_staging_for(1)
            .max(self.peak_mft_staging_for(1))
            .max(self.peak_index_staging_for(1))
            .max(net_mft_growth_bytes);

        SyncDiskSpacePreflightReport {
            available_bytes: self.available_bytes,
            effective_parallel,
            peak_mft_staging_bytes,
            peak_index_staging_bytes,
            net_mft_growth_bytes,
            required_peak_bytes,
            serial_required_peak_bytes,
        }
    }

    /// Verify that `available_bytes` satisfies the computed peak lower bound.
    ///
    /// # Errors
    ///
    /// Returns a detailed error describing the required peak staging space, available
    /// free space, planned active drives, and (when applicable) a `--parallel 1` hint.
    pub fn verify(&self) -> eyre::Result<SyncDiskSpacePreflightReport> {
        let report = self.evaluate();
        if report.has_sufficient_space() {
            return Ok(report);
        }

        let active_summary = self
            .drives
            .iter()
            .filter(|drive| drive.decision != SyncDecision::Skip)
            .map(format_drive_summary)
            .join(", ");

        let guidance = if report.fits_with_parallel_one() {
            format!(
                "Re-run with `--parallel 1` (requires ~{} peak instead of ~{}).",
                format_size(report.serial_required_peak_bytes, BINARY),
                format_size(report.required_peak_bytes, BINARY),
            )
        } else {
            format!(
                "Atomic snapshot/index replacement stages new files before replacing existing ones; free at least {} or sync fewer drives.",
                format_size(report.shortfall_bytes(), BINARY),
            )
        };

        eyre::bail!(
            "Insufficient free disk space in {} for sync preflight: need at least {} peak staging space (parallel={}), but only {} is available (short by {}). Planned active drives: {}. {}",
            self.sync_dir.display(),
            format_size(report.required_peak_bytes, BINARY),
            report.effective_parallel,
            format_size(report.available_bytes, BINARY),
            format_size(report.shortfall_bytes(), BINARY),
            active_summary,
            guidance,
        );
    }

    fn peak_mft_staging_for(&self, concurrency: usize) -> u64 {
        let values = self
            .drives
            .iter()
            .map(SyncDiskSpacePreflightDrive::mft_staging_bytes)
            .filter(|&bytes| bytes > 0)
            .collect();
        sum_top_k(values, concurrency)
    }

    fn peak_index_staging_for(&self, concurrency: usize) -> u64 {
        let values = self
            .drives
            .iter()
            .map(SyncDiskSpacePreflightDrive::index_staging_bytes)
            .filter(|&bytes| bytes > 0)
            .collect();
        sum_top_k(values, concurrency)
    }

    fn peak_combined_staging_for(&self, concurrency: usize) -> u64 {
        let values = self
            .drives
            .iter()
            .map(SyncDiskSpacePreflightDrive::peak_drive_staging_bytes)
            .filter(|&bytes| bytes > 0)
            .collect();
        sum_top_k(values, concurrency)
    }

    fn net_mft_growth_bytes(&self) -> u64 {
        let mut total_estimated = 0u64;
        let mut total_existing = 0u64;
        for drive in &self.drives {
            if drive.decision != SyncDecision::MftAndIndex {
                continue;
            }
            if let Some(estimated) = drive.estimated_mft_bytes {
                total_estimated = total_estimated.saturating_add(estimated);
                total_existing = total_existing.saturating_add(drive.existing_mft_bytes);
            }
        }
        total_estimated.saturating_sub(total_existing)
    }
}

fn file_len_or_zero(path: &Path) -> u64 {
    std::fs::metadata(path).map_or(0, |metadata| metadata.len())
}

fn sum_top_k(mut values: Vec<u64>, k: usize) -> u64 {
    if k == 0 || values.is_empty() {
        return 0;
    }
    values.sort_unstable_by(|left, right| right.cmp(left));
    values.into_iter().take(k).fold(0u64, u64::saturating_add)
}

fn format_drive_summary(drive: &SyncDiskSpacePreflightDrive) -> String {
    match drive.decision {
        SyncDecision::MftAndIndex => match drive.estimated_mft_bytes {
            Some(estimated) if drive.existing_mft_bytes > 0 => format!(
                "{}: {} MFT (existing {})",
                drive.drive_letter,
                format_size(estimated, BINARY),
                format_size(drive.existing_mft_bytes, BINARY),
            ),
            Some(estimated) => format!(
                "{}: {} MFT",
                drive.drive_letter,
                format_size(estimated, BINARY),
            ),
            None if drive.existing_index_bytes > 0 => format!(
                "{}: {} index",
                drive.drive_letter,
                format_size(drive.existing_index_bytes, BINARY),
            ),
            None => format!("{}: MFT size unavailable", drive.drive_letter),
        },
        SyncDecision::Index if drive.existing_index_bytes > 0 => format!(
            "{}: {} index",
            drive.drive_letter,
            format_size(drive.existing_index_bytes, BINARY),
        ),
        SyncDecision::Index => format!("{}: index", drive.drive_letter),
        SyncDecision::Skip => format!("{}: skip", drive.drive_letter),
    }
}

#[cfg(test)]
mod tests {
    use super::SyncDiskSpacePreflight;
    use super::SyncDiskSpacePreflightDrive;
    use crate::domain::DriveLetter;
    use crate::machine::DriveArtifactInfo;
    use crate::sync::SyncDecision;
    use std::collections::BTreeMap;
    use std::path::PathBuf;

    const GIB: u64 = 1024 * 1024 * 1024;

    #[test]
    fn rejects_single_drive_overwrite_when_free_space_below_new_mft_size() {
        let preflight = SyncDiskSpacePreflight {
            sync_dir: PathBuf::from(r"X:\sync-cache"),
            available_bytes: 2 * GIB,
            parallel: 1,
            drives: vec![SyncDiskSpacePreflightDrive {
                drive_letter: DriveLetter::C,
                decision: SyncDecision::MftAndIndex,
                estimated_mft_bytes: Some(11 * GIB),
                existing_mft_bytes: 10 * GIB,
                existing_index_bytes: 0,
            }],
        };

        let error = preflight
            .verify()
            .expect_err("2 GiB free must fail preflight for an 11 GiB MFT rewrite");
        let message = error.to_string();
        assert!(message.contains("11 GiB"), "message was: {message}");
        assert!(message.contains("2 GiB"), "message was: {message}");
        assert!(message.contains("9 GiB"), "message was: {message}");
        assert!(
            !message.contains("--parallel 1"),
            "already at parallel=1 so must not recommend --parallel 1: {message}"
        );
    }

    #[test]
    fn accepts_single_drive_overwrite_when_free_space_covers_new_mft_size() -> eyre::Result<()> {
        let preflight = SyncDiskSpacePreflight {
            sync_dir: PathBuf::from(r"X:\sync-cache"),
            available_bytes: 12 * GIB,
            parallel: 1,
            drives: vec![SyncDiskSpacePreflightDrive {
                drive_letter: DriveLetter::C,
                decision: SyncDecision::MftAndIndex,
                estimated_mft_bytes: Some(11 * GIB),
                existing_mft_bytes: 10 * GIB,
                existing_index_bytes: 0,
            }],
        };

        let report = preflight.verify()?;
        assert_eq!(report.required_peak_bytes, 11 * GIB);
        assert_eq!(report.net_mft_growth_bytes, GIB);
        assert_eq!(report.shortfall_bytes(), 0);
        Ok(())
    }

    #[test]
    fn rejects_multi_drive_parallel_sync_and_recommends_parallel_one_when_serial_fits() {
        let preflight = SyncDiskSpacePreflight {
            sync_dir: PathBuf::from(r"X:\sync-cache"),
            available_bytes: 10 * GIB,
            parallel: 4,
            drives: vec![
                SyncDiskSpacePreflightDrive {
                    drive_letter: DriveLetter::D,
                    decision: SyncDecision::MftAndIndex,
                    estimated_mft_bytes: Some(8 * GIB),
                    existing_mft_bytes: 8 * GIB,
                    existing_index_bytes: 0,
                },
                SyncDiskSpacePreflightDrive {
                    drive_letter: DriveLetter::C,
                    decision: SyncDecision::MftAndIndex,
                    estimated_mft_bytes: Some(4 * GIB),
                    existing_mft_bytes: 4 * GIB,
                    existing_index_bytes: 0,
                },
                SyncDiskSpacePreflightDrive {
                    drive_letter: DriveLetter::G,
                    decision: SyncDecision::MftAndIndex,
                    estimated_mft_bytes: Some(5 * GIB),
                    existing_mft_bytes: 5 * GIB,
                    existing_index_bytes: 0,
                },
            ],
        };

        let error = preflight
            .verify()
            .expect_err("parallel=4 peak of 17 GiB must fail when only 10 GiB is free");
        let message = error.to_string();
        assert!(message.contains("17 GiB"), "message was: {message}");
        assert!(message.contains("10 GiB"), "message was: {message}");
        assert!(message.contains("--parallel 1"), "message was: {message}");
        assert!(message.contains("8 GiB"), "message was: {message}");
    }

    #[test]
    fn accepts_multi_drive_sync_with_parallel_one_when_largest_drive_fits() -> eyre::Result<()> {
        let preflight = SyncDiskSpacePreflight {
            sync_dir: PathBuf::from(r"X:\sync-cache"),
            available_bytes: 10 * GIB,
            parallel: 1,
            drives: vec![
                SyncDiskSpacePreflightDrive {
                    drive_letter: DriveLetter::D,
                    decision: SyncDecision::MftAndIndex,
                    estimated_mft_bytes: Some(8 * GIB),
                    existing_mft_bytes: 8 * GIB,
                    existing_index_bytes: 0,
                },
                SyncDiskSpacePreflightDrive {
                    drive_letter: DriveLetter::C,
                    decision: SyncDecision::MftAndIndex,
                    estimated_mft_bytes: Some(4 * GIB),
                    existing_mft_bytes: 4 * GIB,
                    existing_index_bytes: 0,
                },
                SyncDiskSpacePreflightDrive {
                    drive_letter: DriveLetter::G,
                    decision: SyncDecision::MftAndIndex,
                    estimated_mft_bytes: Some(5 * GIB),
                    existing_mft_bytes: 5 * GIB,
                    existing_index_bytes: 0,
                },
            ],
        };

        let report = preflight.verify()?;
        assert_eq!(report.required_peak_bytes, 8 * GIB);
        assert_eq!(report.serial_required_peak_bytes, 8 * GIB);
        Ok(())
    }

    #[test]
    fn rejects_multi_drive_fresh_sync_without_false_parallel_one_hint() {
        let preflight = SyncDiskSpacePreflight {
            sync_dir: PathBuf::from(r"X:\sync-cache"),
            available_bytes: 10 * GIB,
            parallel: 4,
            drives: vec![
                SyncDiskSpacePreflightDrive {
                    drive_letter: DriveLetter::D,
                    decision: SyncDecision::MftAndIndex,
                    estimated_mft_bytes: Some(8 * GIB),
                    existing_mft_bytes: 0,
                    existing_index_bytes: 0,
                },
                SyncDiskSpacePreflightDrive {
                    drive_letter: DriveLetter::C,
                    decision: SyncDecision::MftAndIndex,
                    estimated_mft_bytes: Some(4 * GIB),
                    existing_mft_bytes: 0,
                    existing_index_bytes: 0,
                },
                SyncDiskSpacePreflightDrive {
                    drive_letter: DriveLetter::G,
                    decision: SyncDecision::MftAndIndex,
                    estimated_mft_bytes: Some(5 * GIB),
                    existing_mft_bytes: 0,
                    existing_index_bytes: 0,
                },
            ],
        };

        let error = preflight
            .verify()
            .expect_err("17 GiB net new MFTs cannot fit in 10 GiB even serially");
        let message = error.to_string();
        assert!(
            !message.contains("--parallel 1"),
            "fresh sync needs 17 GiB even at parallel=1, must not suggest --parallel 1: {message}"
        );
    }

    #[test]
    fn skip_drives_contribute_zero_required_bytes() -> eyre::Result<()> {
        let preflight = SyncDiskSpacePreflight {
            sync_dir: PathBuf::from(r"X:\sync-cache"),
            available_bytes: 0,
            parallel: 4,
            drives: vec![SyncDiskSpacePreflightDrive {
                drive_letter: DriveLetter::C,
                decision: SyncDecision::Skip,
                estimated_mft_bytes: Some(50 * GIB),
                existing_mft_bytes: 50 * GIB,
                existing_index_bytes: 20 * GIB,
            }],
        };

        let report = preflight.verify()?;
        assert_eq!(report.required_peak_bytes, 0);
        assert_eq!(report.peak_mft_staging_bytes, 0);
        assert_eq!(report.peak_index_staging_bytes, 0);
        assert_eq!(report.net_mft_growth_bytes, 0);
        Ok(())
    }

    #[test]
    fn index_only_drives_check_existing_index_staging_bytes() -> eyre::Result<()> {
        let failing = SyncDiskSpacePreflight {
            sync_dir: PathBuf::from(r"X:\sync-cache"),
            available_bytes: 5 * GIB,
            parallel: 2,
            drives: vec![
                SyncDiskSpacePreflightDrive {
                    drive_letter: DriveLetter::C,
                    decision: SyncDecision::Index,
                    estimated_mft_bytes: Some(20 * GIB),
                    existing_mft_bytes: 20 * GIB,
                    existing_index_bytes: 4 * GIB,
                },
                SyncDiskSpacePreflightDrive {
                    drive_letter: DriveLetter::D,
                    decision: SyncDecision::Index,
                    estimated_mft_bytes: Some(15 * GIB),
                    existing_mft_bytes: 15 * GIB,
                    existing_index_bytes: 3 * GIB,
                },
            ],
        };
        let error = failing
            .verify()
            .expect_err("7 GiB concurrent index staging must fail with 5 GiB free");
        let message = error.to_string();
        assert!(message.contains("7 GiB"), "message was: {message}");
        assert!(message.contains("--parallel 1"), "message was: {message}");

        let mut serial = failing;
        serial.parallel = 1;
        let report = serial.verify()?;
        assert_eq!(report.peak_mft_staging_bytes, 0);
        assert_eq!(report.peak_index_staging_bytes, 4 * GIB);
        assert_eq!(report.required_peak_bytes, 4 * GIB);
        Ok(())
    }

    #[test]
    fn collect_reads_live_free_space_and_local_artifact_sizes() -> eyre::Result<()> {
        let temp = tempfile::tempdir()?;
        let info = DriveArtifactInfo::new(temp.path(), DriveLetter::C);
        std::fs::write(&info.mft_path, [0u8; 4096])?;
        std::fs::write(&info.base_index_path, [0u8; 1024])?;
        let drives = BTreeMap::from([(DriveLetter::C, (info, SyncDecision::Index))]);

        let preflight = SyncDiskSpacePreflight::collect(temp.path(), &drives, 1)?;
        assert!(preflight.available_bytes > 0);
        assert_eq!(preflight.drives.len(), 1);
        assert_eq!(preflight.drives[0].estimated_mft_bytes, Some(4096));
        assert_eq!(preflight.drives[0].existing_mft_bytes, 4096);
        assert_eq!(preflight.drives[0].existing_index_bytes, 1024);
        let report = preflight.verify()?;
        assert_eq!(report.required_peak_bytes, 1024);
        Ok(())
    }
}
