/// Active stage for a single drive during `teamy-mft sync`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, vox::facet::Facet)]
#[repr(u8)]
#[facet(rename_all = "kebab-case")]
pub enum SyncDrivePhase {
    Queued,
    ReadingMft,
    FlushingMft,
    LoadingMft,
    ApplyingFixups,
    CollectingRecords,
    ResolvingPaths,
    EncodingState,
    BuildingSearchIndex,
    WritingSearchIndex,
    PublishingSidecars,
    ReplayingUsn,
    Completed,
    Skipped,
    Failed,
}

impl SyncDrivePhase {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Queued => "Queued",
            Self::ReadingMft => "Reading MFT",
            Self::FlushingMft => "Flushing MFT",
            Self::LoadingMft => "Loading MFT",
            Self::ApplyingFixups => "Fixups",
            Self::CollectingRecords => "Parsing MFT",
            Self::ResolvingPaths => "Resolving paths",
            Self::EncodingState => "Encoding state",
            Self::BuildingSearchIndex => "Building index",
            Self::WritingSearchIndex => "Writing index",
            Self::PublishingSidecars => "Sidecars",
            Self::ReplayingUsn => "USN catch-up",
            Self::Completed => "Done",
            Self::Skipped => "Skipped",
            Self::Failed => "Failed",
        }
    }

    #[must_use]
    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Skipped | Self::Failed)
    }

    #[must_use]
    pub const fn is_active(self) -> bool {
        !matches!(
            self,
            Self::Queued | Self::Completed | Self::Skipped | Self::Failed
        )
    }

    /// Coarse weighted start/end bounds `(start, end)` in `0.0..=1.0` for computing
    /// an overall per-drive completion fraction across multi-stage sync work.
    #[must_use]
    pub const fn overall_bounds(self) -> (f64, f64) {
        match self {
            Self::Queued | Self::Failed => (0.0, 0.0),
            Self::ReadingMft => (0.00, 0.25),
            Self::FlushingMft => (0.25, 0.28),
            Self::LoadingMft => (0.28, 0.34),
            Self::ApplyingFixups => (0.34, 0.40),
            Self::CollectingRecords => (0.40, 0.56),
            Self::ResolvingPaths => (0.56, 0.68),
            Self::EncodingState => (0.68, 0.76),
            Self::BuildingSearchIndex => (0.76, 0.90),
            Self::WritingSearchIndex => (0.90, 0.96),
            Self::PublishingSidecars => (0.96, 0.98),
            Self::ReplayingUsn => (0.98, 1.00),
            Self::Completed | Self::Skipped => (1.0, 1.0),
        }
    }
}
