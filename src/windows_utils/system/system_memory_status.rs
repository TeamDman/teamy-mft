use eyre::Context;
use windows::Win32::System::ProcessStatus::K32GetProcessMemoryInfo;
use windows::Win32::System::ProcessStatus::PROCESS_MEMORY_COUNTERS_EX;
use windows::Win32::System::SystemInformation::GlobalMemoryStatusEx;
use windows::Win32::System::SystemInformation::MEMORYSTATUSEX;
use windows::Win32::System::Threading::GetCurrentProcess;

/// Snapshot of live Windows physical memory headroom via `GlobalMemoryStatusEx`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SystemMemoryStatus {
    pub total_physical_bytes: u64,
    pub available_physical_bytes: u64,
}

impl SystemMemoryStatus {
    /// Query current physical RAM totals from Windows `GlobalMemoryStatusEx`.
    ///
    /// # Errors
    ///
    /// Returns an error if `GlobalMemoryStatusEx` fails.
    pub fn query() -> eyre::Result<Self> {
        let mut status = MEMORYSTATUSEX {
            dwLength: u32::try_from(size_of::<MEMORYSTATUSEX>())
                .wrap_err("MEMORYSTATUSEX size overflow")?,
            ..Default::default()
        };
        // SAFETY: `status.dwLength` is initialized to the exact struct size and `status` is valid for writes.
        unsafe { GlobalMemoryStatusEx(&raw mut status) }
            .wrap_err("Failed querying system memory via GlobalMemoryStatusEx")?;
        Ok(Self {
            total_physical_bytes: status.ullTotalPhys,
            available_physical_bytes: status.ullAvailPhys,
        })
    }

    #[must_use]
    pub fn used_physical_bytes(self) -> u64 {
        self.total_physical_bytes
            .saturating_sub(self.available_physical_bytes)
    }

    #[must_use]
    #[expect(
        clippy::cast_precision_loss,
        reason = "percentage display tolerates f64 mantissa precision for RAM byte totals"
    )]
    pub fn available_percent(self) -> f64 {
        if self.total_physical_bytes == 0 {
            return 0.0;
        }
        ((self.available_physical_bytes as f64) / (self.total_physical_bytes as f64) * 100.0)
            .clamp(0.0, 100.0)
    }

    #[must_use]
    #[expect(
        clippy::cast_precision_loss,
        reason = "percentage display tolerates f64 mantissa precision for RAM byte totals"
    )]
    pub fn used_percent(self) -> f64 {
        if self.total_physical_bytes == 0 {
            return 0.0;
        }
        ((self.used_physical_bytes() as f64) / (self.total_physical_bytes as f64) * 100.0)
            .clamp(0.0, 100.0)
    }
}

/// Query this process's current working set bytes (`WorkingSetSize`) via `K32GetProcessMemoryInfo`.
#[must_use]
pub fn current_process_working_set_bytes() -> Option<u64> {
    let cb = u32::try_from(size_of::<PROCESS_MEMORY_COUNTERS_EX>()).ok()?;
    let mut counters = PROCESS_MEMORY_COUNTERS_EX {
        cb,
        ..Default::default()
    };
    // SAFETY: `GetCurrentProcess()` returns the current process pseudo-handle and `counters`
    // is a valid `PROCESS_MEMORY_COUNTERS_EX` buffer whose `cb` matches its exact byte size.
    let ok =
        unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), (&raw mut counters).cast(), cb) };
    if !ok.as_bool() {
        return None;
    }
    u64::try_from(counters.WorkingSetSize).ok()
}

#[cfg(test)]
mod tests {
    use super::SystemMemoryStatus;
    use super::current_process_working_set_bytes;

    #[test]
    fn queries_live_windows_memory_and_process_working_set() -> eyre::Result<()> {
        let memory = SystemMemoryStatus::query()?;
        assert!(memory.total_physical_bytes > 0);
        assert!(memory.available_physical_bytes <= memory.total_physical_bytes);
        assert!(memory.used_physical_bytes() <= memory.total_physical_bytes);
        assert!((0.0..=100.0).contains(&memory.available_percent()));
        assert!((0.0..=100.0).contains(&memory.used_percent()));
        assert!(current_process_working_set_bytes().is_some_and(|bytes| bytes > 0));
        Ok(())
    }
}
