use crate::domain::DriveLetter;
use crate::sync::SyncDrivePhase;
use crate::sync::SyncPlannedDrive;
use std::time::Duration;

/// Per-drive live progress state rendered inside [`super::InlineSyncState`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriveSyncRow {
    pub drive_letter: DriveLetter,
    pub estimated_mft_bytes: u64,
    pub estimated_index_ram_bytes: u64,
    pub phase: SyncDrivePhase,
    pub completed: u64,
    pub total: u64,
    pub unit: String,
    pub detail: Option<String>,
    pub started_at: Option<Duration>,
    pub finished_elapsed: Option<Duration>,
}

impl DriveSyncRow {
    #[must_use]
    pub fn from_planned(planned: &SyncPlannedDrive) -> Self {
        Self {
            drive_letter: planned.drive_letter,
            estimated_mft_bytes: planned.estimated_mft_bytes,
            estimated_index_ram_bytes: planned.estimated_index_ram_bytes,
            phase: if planned.skipped {
                SyncDrivePhase::Skipped
            } else {
                SyncDrivePhase::Queued
            },
            completed: 0,
            total: 0,
            unit: String::new(),
            detail: None,
            started_at: None,
            finished_elapsed: None,
        }
    }

    #[must_use]
    pub fn new_discovered(drive_letter: DriveLetter) -> Self {
        Self {
            drive_letter,
            estimated_mft_bytes: 0,
            estimated_index_ram_bytes: 0,
            phase: SyncDrivePhase::Queued,
            completed: 0,
            total: 0,
            unit: String::new(),
            detail: None,
            started_at: None,
            finished_elapsed: None,
        }
    }

    #[must_use]
    #[expect(
        clippy::cast_precision_loss,
        reason = "progress bar ratio tolerates f64 mantissa precision for byte/record counts"
    )]
    pub fn phase_ratio(&self) -> f64 {
        match self.phase {
            SyncDrivePhase::Completed | SyncDrivePhase::Skipped => 1.0,
            SyncDrivePhase::Queued | SyncDrivePhase::Failed => 0.0,
            _ if self.total > 0 => ((self.completed as f64) / (self.total as f64)).clamp(0.0, 1.0),
            _ => 0.0,
        }
    }

    #[must_use]
    pub fn overall_ratio(&self) -> f64 {
        if self.phase == SyncDrivePhase::Failed {
            return 0.0;
        }
        let (start, end) = self.phase.overall_bounds();
        if self.phase.is_terminal() {
            return 1.0;
        }
        (start + (end - start) * self.phase_ratio()).clamp(0.0, 1.0)
    }

    #[must_use]
    pub fn display_priority(&self) -> u8 {
        if self.phase.is_active() {
            0
        } else if self.phase == SyncDrivePhase::Queued {
            1
        } else if self.phase == SyncDrivePhase::Failed {
            2
        } else {
            3
        }
    }
}
