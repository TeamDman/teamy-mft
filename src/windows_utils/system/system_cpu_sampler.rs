use windows::Win32::Foundation::FILETIME;
use windows::Win32::System::Threading::GetSystemTimes;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CpuTimesSample {
    idle: u64,
    kernel: u64,
    user: u64,
}

/// Samples overall system CPU utilization percentage via `GetSystemTimes`.
#[derive(Debug, Default, Clone)]
pub struct SystemCpuSampler {
    previous: Option<CpuTimesSample>,
    last_percent: Option<f64>,
}

impl SystemCpuSampler {
    #[must_use]
    pub fn new() -> Self {
        let mut sampler = Self::default();
        let _ = sampler.sample_percent();
        sampler
    }

    /// Sample current system-wide CPU utilization (0.0..=100.0).
    ///
    /// The first call seeds the baseline counters and returns `None`; subsequent calls
    /// return the utilization over the interval since the previous sample.
    pub fn sample_percent(&mut self) -> Option<f64> {
        let current = read_system_times()?;
        let percent = self
            .previous
            .and_then(|previous| cpu_percent_between(previous, current));
        self.previous = Some(current);
        if let Some(percent) = percent {
            self.last_percent = Some(percent);
        }
        self.last_percent
    }

    #[must_use]
    pub fn last_percent(&self) -> Option<f64> {
        self.last_percent
    }
}

fn filetime_to_u64(ft: FILETIME) -> u64 {
    (u64::from(ft.dwHighDateTime) << 32) | u64::from(ft.dwLowDateTime)
}

fn read_system_times() -> Option<CpuTimesSample> {
    let mut idle = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    // SAFETY: all three pointers refer to valid local `FILETIME` output slots.
    unsafe {
        GetSystemTimes(
            Some(&raw mut idle),
            Some(&raw mut kernel),
            Some(&raw mut user),
        )
    }
    .ok()?;
    Some(CpuTimesSample {
        idle: filetime_to_u64(idle),
        kernel: filetime_to_u64(kernel),
        user: filetime_to_u64(user),
    })
}

#[expect(
    clippy::cast_precision_loss,
    reason = "CPU percentage display tolerates f64 mantissa precision for 100ns tick deltas"
)]
fn cpu_percent_between(previous: CpuTimesSample, current: CpuTimesSample) -> Option<f64> {
    let idle_delta = current.idle.saturating_sub(previous.idle);
    let kernel_delta = current.kernel.saturating_sub(previous.kernel);
    let user_delta = current.user.saturating_sub(previous.user);
    // On Windows, `kernel` time includes `idle` time.
    let total_delta = kernel_delta.saturating_add(user_delta);
    if total_delta == 0 {
        return None;
    }
    let busy_delta = total_delta.saturating_sub(idle_delta);
    Some(((busy_delta as f64) / (total_delta as f64) * 100.0).clamp(0.0, 100.0))
}

#[cfg(test)]
mod tests {
    use super::CpuTimesSample;
    use super::SystemCpuSampler;
    use super::cpu_percent_between;

    #[test]
    fn cpu_percent_math_accounts_for_idle_inside_kernel_time() {
        let prev = CpuTimesSample {
            idle: 1000,
            kernel: 2000,
            user: 500,
        };
        // +1000 kernel (of which +600 idle) and +200 user => total 1200, busy 600 => 50%.
        let curr = CpuTimesSample {
            idle: 1600,
            kernel: 3000,
            user: 700,
        };
        let percent = cpu_percent_between(prev, curr).expect("nonzero total delta");
        assert!((percent - 50.0).abs() < 1e-6, "got {percent}");
        assert_eq!(cpu_percent_between(curr, curr), None);
    }

    #[test]
    fn live_sampler_initializes_without_error() {
        let mut sampler = SystemCpuSampler::new();
        std::thread::sleep(std::time::Duration::from_millis(20));
        if let Some(percent) = sampler.sample_percent() {
            assert!((0.0..=100.0).contains(&percent));
        }
    }
}
