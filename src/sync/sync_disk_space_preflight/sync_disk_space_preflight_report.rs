/// Computed peak disk-space lower bounds for a planned sync operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SyncDiskSpacePreflightReport {
    pub available_bytes: u64,
    pub effective_parallel: usize,
    pub peak_mft_staging_bytes: u64,
    pub peak_index_staging_bytes: u64,
    pub net_mft_growth_bytes: u64,
    pub required_peak_bytes: u64,
    pub serial_required_peak_bytes: u64,
}

impl SyncDiskSpacePreflightReport {
    #[must_use]
    pub fn has_sufficient_space(&self) -> bool {
        self.available_bytes >= self.required_peak_bytes
    }

    #[must_use]
    pub fn shortfall_bytes(&self) -> u64 {
        self.required_peak_bytes
            .saturating_sub(self.available_bytes)
    }

    #[must_use]
    pub fn fits_with_parallel_one(&self) -> bool {
        self.effective_parallel > 1 && self.available_bytes >= self.serial_required_peak_bytes
    }
}
