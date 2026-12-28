use crate::domain::DriveLetter;
use crate::sync::SyncDrivePhase;
use crate::sync::SyncPlannedDrive;

/// Structured progress event streamed from both direct and `--daemon` sync execution.
#[derive(Debug, Clone, PartialEq, Eq, vox::facet::Facet)]
#[repr(u8)]
#[facet(rename_all = "kebab-case")]
pub enum SyncProgressEvent {
    /// Announced once drives, MFT sizes, and the parallelism policy have been resolved.
    PlanReady {
        drives: Vec<SyncPlannedDrive>,
        parallelism_label: String,
        ram_budget_bytes: u64,
    },
    /// Per-drive phase transition or quantitative progress update.
    DriveProgress {
        drive_letter: DriveLetter,
        phase: SyncDrivePhase,
        completed: u64,
        total: u64,
        unit: String,
        detail: Option<String>,
    },
    /// Live host RAM/CPU and scheduler reservation snapshot from the executing process.
    SystemMetrics {
        ram_used_bytes: u64,
        ram_total_bytes: u64,
        ram_available_bytes: u64,
        cpu_percent_tenths: Option<u16>,
        in_flight_index_builds: u32,
        reserved_index_ram_bytes: u64,
    },
}

// SAFETY: `SyncProgressEvent` owns all nested fields used for vox transport.
unsafe impl vox_types::Reborrow for SyncProgressEvent {
    type Ref<'a> = SyncProgressEvent;
}
