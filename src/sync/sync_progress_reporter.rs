use crate::domain::DriveLetter;
use crate::sync::SyncDrivePhase;
use crate::sync::SyncPlannedDrive;
use crate::sync::SyncProgressEvent;
use std::fmt;
use std::sync::Arc;

type ProgressSink = Arc<dyn Fn(SyncProgressEvent) + Send + Sync>;

/// Cheaply cloneable sink for emitting structured sync progress events without
/// coupling sync operations to a TUI or IPC transport.
#[derive(Clone, Default)]
pub struct SyncProgressReporter {
    sink: Option<ProgressSink>,
}

impl fmt::Debug for SyncProgressReporter {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SyncProgressReporter")
            .field("active", &self.sink.is_some())
            .finish()
    }
}

impl SyncProgressReporter {
    #[must_use]
    pub fn noop() -> Self {
        Self { sink: None }
    }

    #[must_use]
    pub fn new(sink: impl Fn(SyncProgressEvent) + Send + Sync + 'static) -> Self {
        Self {
            sink: Some(Arc::new(sink)),
        }
    }

    #[must_use]
    pub fn is_active(&self) -> bool {
        self.sink.is_some()
    }

    pub fn emit(&self, event: SyncProgressEvent) {
        if let Some(sink) = &self.sink {
            sink(event);
        }
    }

    pub fn emit_plan(
        &self,
        drives: Vec<SyncPlannedDrive>,
        parallelism_label: String,
        ram_budget_bytes: u64,
    ) {
        if self.is_active() {
            self.emit(SyncProgressEvent::PlanReady {
                drives,
                parallelism_label,
                ram_budget_bytes,
            });
        }
    }

    pub fn emit_phase(
        &self,
        drive_letter: DriveLetter,
        phase: SyncDrivePhase,
        detail: Option<String>,
    ) {
        if self.is_active() {
            self.emit(SyncProgressEvent::DriveProgress {
                drive_letter,
                phase,
                completed: 0,
                total: 0,
                unit: String::new(),
                detail,
            });
        }
    }

    pub fn emit_progress(
        &self,
        drive_letter: DriveLetter,
        phase: SyncDrivePhase,
        completed: u64,
        total: u64,
        unit: &'static str,
        detail: Option<String>,
    ) {
        if self.is_active() {
            self.emit(SyncProgressEvent::DriveProgress {
                drive_letter,
                phase,
                completed,
                total,
                unit: unit.to_owned(),
                detail,
            });
        }
    }

    pub fn emit_system_metrics(
        &self,
        ram_used_bytes: u64,
        ram_total_bytes: u64,
        ram_available_bytes: u64,
        cpu_percent_tenths: Option<u16>,
        in_flight_index_builds: u32,
        reserved_index_ram_bytes: u64,
    ) {
        if self.is_active() {
            self.emit(SyncProgressEvent::SystemMetrics {
                ram_used_bytes,
                ram_total_bytes,
                ram_available_bytes,
                cpu_percent_tenths,
                in_flight_index_builds,
                reserved_index_ram_bytes,
            });
        }
    }
}
