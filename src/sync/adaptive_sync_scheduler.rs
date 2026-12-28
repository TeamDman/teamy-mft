use crate::domain::DriveLetter;
use crate::domain::ParallelismLimit;
use crate::windows_utils::system::SystemMemoryStatus;
use rustc_hash::FxHashMap;

/// RAM-budgeted concurrency scheduler for multi-drive sync index builds.
///
/// Empirical Tracy profiles of `teamy-mft sync` showed ~12.0 GiB of raw MFTs across 6 drives
/// spiking process working set to ~67 GiB (~5.6x raw MFT size) during concurrent path
/// resolution and search-index table construction. In automatic mode (`ParallelismLimit::Automatic`),
/// this scheduler estimates 6x raw MFT bytes per concurrent index build, preserves an OS RAM
/// headroom floor (at least 25% of total RAM and 12 GiB, capped at 50% on small-RAM systems),
/// and dynamically packs ready drives while always allowing at least one build at a time.
#[derive(Debug, Clone)]
pub struct AdaptiveSyncScheduler {
    policy: ParallelismLimit,
    max_concurrency: usize,
    baseline_process_bytes: u64,
    estimated_ram_by_drive: FxHashMap<DriveLetter, u64>,
    in_flight: FxHashMap<DriveLetter, u64>,
}

impl AdaptiveSyncScheduler {
    /// Conservative working-set multiplier relative to a drive's raw `.mft` byte length.
    pub const INDEX_PEAK_RAM_MULTIPLIER: u64 = 6;
    /// Floor for tiny/empty MFTs so overhead is still accounted for.
    pub const MIN_DRIVE_INDEX_RAM_BYTES: u64 = 256 * 1024 * 1024;
    /// Conservative fallback MFT estimate when live NTFS volume size cannot be queried.
    pub const UNKNOWN_DRIVE_MFT_ESTIMATE_BYTES: u64 = 1024 * 1024 * 1024;
    /// Minimum physical RAM reserved for OS and other processes on high-RAM hosts.
    pub const MIN_OS_HEADROOM_BYTES: u64 = 12 * 1024 * 1024 * 1024;

    #[must_use]
    pub fn new(
        policy: ParallelismLimit,
        max_concurrency: usize,
        baseline_process_bytes: u64,
        drive_mft_bytes: impl IntoIterator<Item = (DriveLetter, Option<u64>)>,
    ) -> Self {
        let estimated_ram_by_drive = drive_mft_bytes
            .into_iter()
            .map(|(drive, mft_bytes)| (drive, Self::estimated_index_ram_bytes(mft_bytes)))
            .collect();
        Self {
            policy,
            max_concurrency: max_concurrency.max(1),
            baseline_process_bytes,
            estimated_ram_by_drive,
            in_flight: FxHashMap::default(),
        }
    }

    #[must_use]
    pub const fn estimated_index_ram_bytes(mft_bytes: Option<u64>) -> u64 {
        let raw = match mft_bytes {
            Some(bytes) => bytes,
            None => Self::UNKNOWN_DRIVE_MFT_ESTIMATE_BYTES,
        };
        let scaled = raw.saturating_mul(Self::INDEX_PEAK_RAM_MULTIPLIER);
        if scaled < Self::MIN_DRIVE_INDEX_RAM_BYTES {
            Self::MIN_DRIVE_INDEX_RAM_BYTES
        } else {
            scaled
        }
    }

    /// Physical RAM floor kept free for the OS and concurrent desktop workloads.
    ///
    /// Keeps at least `max(25% of total RAM, 12 GiB)` free, capped at 50% of total RAM
    /// so smaller machines (8–16 GiB) still leave a usable budget instead of zero.
    #[must_use]
    pub const fn os_headroom_floor_bytes(total_physical_bytes: u64) -> u64 {
        let quarter = total_physical_bytes / 4;
        let half = total_physical_bytes / 2;
        let floor = if quarter > Self::MIN_OS_HEADROOM_BYTES {
            quarter
        } else {
            Self::MIN_OS_HEADROOM_BYTES
        };
        if floor > half { half } else { floor }
    }

    /// Compute the live RAM budget available for concurrent index builds without
    /// double-counting memory already allocated by this sync process since sync start.
    #[must_use]
    pub fn live_ram_budget_bytes(
        memory: SystemMemoryStatus,
        baseline_process_bytes: u64,
        current_process_bytes: u64,
    ) -> u64 {
        let safety_floor = Self::os_headroom_floor_bytes(memory.total_physical_bytes);
        let process_delta = current_process_bytes.saturating_sub(baseline_process_bytes);
        memory
            .available_physical_bytes
            .saturating_add(process_delta)
            .saturating_sub(safety_floor)
    }

    /// Compute the upper bound on concurrent drives that could overlap under the initial
    /// RAM budget and CPU count. Always returns at least `1`.
    #[must_use]
    pub fn max_initial_concurrency(
        policy: ParallelismLimit,
        cpu_threads: usize,
        active_drive_mft_bytes: &[Option<u64>],
        initial_ram_budget_bytes: u64,
    ) -> usize {
        match policy {
            ParallelismLimit::Fixed(limit) => limit.get(),
            ParallelismLimit::Automatic => {
                if active_drive_mft_bytes.is_empty() {
                    return 1;
                }
                let mut estimates = active_drive_mft_bytes
                    .iter()
                    .copied()
                    .map(Self::estimated_index_ram_bytes)
                    .collect::<Vec<_>>();
                estimates.sort_unstable();
                let mut packed = 0usize;
                let mut used = 0u64;
                for estimate in estimates {
                    if packed > 0 && used.saturating_add(estimate) > initial_ram_budget_bytes {
                        break;
                    }
                    used = used.saturating_add(estimate);
                    packed += 1;
                }
                packed
                    .max(1)
                    .min(cpu_threads.max(1))
                    .min(active_drive_mft_bytes.len())
            }
        }
    }

    #[must_use]
    pub fn policy(&self) -> ParallelismLimit {
        self.policy
    }

    #[must_use]
    pub fn max_concurrency(&self) -> usize {
        self.max_concurrency
    }

    #[must_use]
    pub fn estimated_ram_for(&self, drive: DriveLetter) -> u64 {
        self.estimated_ram_by_drive
            .get(&drive)
            .copied()
            .unwrap_or_else(|| Self::estimated_index_ram_bytes(None))
    }

    #[must_use]
    pub fn in_flight_count(&self) -> usize {
        self.in_flight.len()
    }

    #[must_use]
    pub fn reserved_bytes(&self) -> u64 {
        self.in_flight
            .values()
            .copied()
            .fold(0u64, u64::saturating_add)
    }

    /// Select the index in `pending_drives` that should start indexing next, or `None`
    /// if all slots are full or remaining RAM headroom cannot safely admit another drive.
    #[must_use]
    pub fn select_next_ready_index(
        &self,
        pending_drives: &[DriveLetter],
        memory: SystemMemoryStatus,
        current_process_bytes: u64,
    ) -> Option<usize> {
        if pending_drives.is_empty() || self.in_flight.len() >= self.max_concurrency {
            return None;
        }
        match self.policy {
            ParallelismLimit::Fixed(_) => Some(0),
            ParallelismLimit::Automatic => {
                if self.in_flight.is_empty() {
                    // Always run at least one drive even on tight RAM; start the largest ready
                    // drive first (LPT) so smaller drives can pack alongside it.
                    return pending_drives
                        .iter()
                        .enumerate()
                        .max_by_key(|&(_, &drive)| self.estimated_ram_for(drive))
                        .map(|(index, _)| index);
                }

                let safety_floor = Self::os_headroom_floor_bytes(memory.total_physical_bytes);
                // Hard live-pressure brake: if actual available RAM has already dropped below
                // half the safety floor, hold off launching additional concurrent index builds.
                if memory.available_physical_bytes < safety_floor / 2 {
                    return None;
                }

                let budget = Self::live_ram_budget_bytes(
                    memory,
                    self.baseline_process_bytes,
                    current_process_bytes,
                );
                let remaining = budget.saturating_sub(self.reserved_bytes());
                // Best-fit decreasing: admit the largest ready drive that fits in remaining headroom.
                pending_drives
                    .iter()
                    .enumerate()
                    .filter(|&(_, &drive)| self.estimated_ram_for(drive) <= remaining)
                    .max_by_key(|&(_, &drive)| self.estimated_ram_for(drive))
                    .map(|(index, _)| index)
            }
        }
    }

    /// Mark `drive` as actively indexing and return its reserved RAM estimate in bytes.
    pub fn reserve(&mut self, drive: DriveLetter) -> u64 {
        let estimate = self.estimated_ram_for(drive);
        self.in_flight.insert(drive, estimate);
        estimate
    }

    /// Release `drive`'s reservation after indexing finishes or fails.
    pub fn release(&mut self, drive: DriveLetter) {
        self.in_flight.remove(&drive);
    }
}

#[cfg(test)]
mod tests {
    use super::AdaptiveSyncScheduler;
    use crate::domain::DriveLetter;
    use crate::domain::ParallelismLimit;
    use crate::windows_utils::system::SystemMemoryStatus;

    const MIB: u64 = 1024 * 1024;
    const GIB: u64 = 1024 * MIB;

    #[test]
    fn tracy_profile_six_drives_on_64gib_host_never_overcommits_ram() {
        // Reproduces Teamy's 6-drive Tracy profile (~12.0 GiB total MFT on 64 GiB RAM).
        let drives = [
            (DriveLetter::K, Some(3_020 * MIB)), // 2.95 GiB -> ~17.7 GiB est
            (DriveLetter::D, Some(3_020 * MIB)), // 2.95 GiB -> ~17.7 GiB est
            (DriveLetter::G, Some(3_645 * MIB)), // 3.56 GiB -> ~21.4 GiB est
            (DriveLetter::J, Some(735 * MIB)),   // 735 MiB  -> ~4.3 GiB est
            (DriveLetter::F, Some(252 * MIB)),   // 252 MiB  -> ~1.5 GiB est
            (DriveLetter::E, Some(1_628 * MIB)), // 1.59 GiB -> ~9.5 GiB est
        ];
        let mem = SystemMemoryStatus {
            total_physical_bytes: 64 * GIB,
            available_physical_bytes: 50 * GIB,
        };
        // Safety floor on 64 GiB is 16 GiB => initial budget = 34 GiB.
        let budget = AdaptiveSyncScheduler::live_ram_budget_bytes(mem, 200 * MIB, 200 * MIB);
        assert_eq!(budget, 34 * GIB);

        let mft_sizes = drives.iter().map(|(_, s)| *s).collect::<Vec<_>>();
        let max_conc = AdaptiveSyncScheduler::max_initial_concurrency(
            ParallelismLimit::Automatic,
            16,
            &mft_sizes,
            budget,
        );
        // F(1.5) + J(4.3) + E(9.5) + D(17.7) = 33.0 GiB <= 34 GiB => max_conc = 4 (not 6!).
        assert_eq!(max_conc, 4);

        let mut scheduler =
            AdaptiveSyncScheduler::new(ParallelismLimit::Automatic, max_conc, 200 * MIB, drives);
        let mut pending: Vec<DriveLetter> = drives.iter().map(|(d, _)| *d).collect();

        // First pick when idle is the largest ready drive: G (21.4 GiB).
        let first = scheduler
            .select_next_ready_index(&pending, mem, 200 * MIB)
            .unwrap();
        let d1 = pending.remove(first);
        assert_eq!(d1, DriveLetter::G);
        scheduler.reserve(d1);

        // Second pick packs the largest drive that fits in remaining 12.6 GiB: E (9.5 GiB).
        // D (17.7 GiB) and K (17.7 GiB) MUST NOT start alongside G!
        let second = scheduler
            .select_next_ready_index(&pending, mem, 200 * MIB)
            .unwrap();
        let d2 = pending.remove(second);
        assert_eq!(d2, DriveLetter::E);
        scheduler.reserve(d2);

        // Third pick packs F (1.5 GiB) in remaining 3.1 GiB (J needs 4.3 GiB, won't fit).
        let third = scheduler
            .select_next_ready_index(&pending, mem, 200 * MIB)
            .unwrap();
        let d3 = pending.remove(third);
        assert_eq!(d3, DriveLetter::F);
        scheduler.reserve(d3);

        // Now no more drives fit in remaining 1.6 GiB: D, K, J wait safely!
        assert_eq!(
            scheduler.select_next_ready_index(&pending, mem, 200 * MIB),
            None
        );
        assert!(scheduler.reserved_bytes() <= budget);

        // Even as G/E/F allocate 25 GiB (dropping live available from 50 -> 25 GiB while
        // process working set rises by 25 GiB), budget stays consistent once F finishes
        // and J still waits until enough reserved RAM frees up.
        let mem_mid = SystemMemoryStatus {
            total_physical_bytes: 64 * GIB,
            available_physical_bytes: 25 * GIB,
        };
        scheduler.release(DriveLetter::F);
        assert_eq!(
            scheduler.select_next_ready_index(&pending, mem_mid, 25 * GIB + 200 * MIB),
            None
        );
        // Once E finishes too, J (4.3 GiB) now fits alongside G (21.4 + 4.3 = 25.7 <= 34 GiB)!
        scheduler.release(DriveLetter::E);
        let next = scheduler
            .select_next_ready_index(&pending, mem_mid, 25 * GIB + 200 * MIB)
            .unwrap();
        assert_eq!(pending[next], DriveLetter::J);
    }

    #[test]
    fn tight_ram_still_admits_one_drive_and_blocks_second() {
        let drives = [
            (DriveLetter::C, Some(3 * GIB)),
            (DriveLetter::D, Some(512 * MIB)),
        ];
        let tight = SystemMemoryStatus {
            total_physical_bytes: 16 * GIB,
            available_physical_bytes: 3 * GIB,
        };
        let mut scheduler =
            AdaptiveSyncScheduler::new(ParallelismLimit::Automatic, 2, 100 * MIB, drives);
        let mut pending = vec![DriveLetter::C, DriveLetter::D];

        // Idle scheduler must still start one drive so sync never deadlocks.
        let first = scheduler
            .select_next_ready_index(&pending, tight, 100 * MIB)
            .expect("must admit at least one drive when idle");
        let started = pending.remove(first);
        scheduler.reserve(started);

        // Second drive must wait until the first completes.
        assert_eq!(
            scheduler.select_next_ready_index(&pending, tight, 100 * MIB),
            None
        );
    }

    #[test]
    fn external_ram_pressure_pauses_new_admissions() {
        let drives = [
            (DriveLetter::C, Some(GIB)), // 6 GiB est
            (DriveLetter::D, Some(GIB)), // 6 GiB est
        ];
        let mut scheduler =
            AdaptiveSyncScheduler::new(ParallelismLimit::Automatic, 4, 100 * MIB, drives);
        scheduler.reserve(DriveLetter::C);
        let pending = vec![DriveLetter::D];

        // Plenty of RAM -> D admitted.
        let healthy = SystemMemoryStatus {
            total_physical_bytes: 64 * GIB,
            available_physical_bytes: 40 * GIB,
        };
        assert_eq!(
            scheduler.select_next_ready_index(&pending, healthy, 100 * MIB),
            Some(0)
        );

        // Another app suddenly consumes RAM leaving only 6 GiB free (below half of 16 GiB floor) -> paused.
        let pressured = SystemMemoryStatus {
            total_physical_bytes: 64 * GIB,
            available_physical_bytes: 6 * GIB,
        };
        assert_eq!(
            scheduler.select_next_ready_index(&pending, pressured, 100 * MIB),
            None
        );
    }

    #[test]
    fn fixed_parallelism_overrides_ram_budget() {
        let drives = [
            (DriveLetter::C, Some(4 * GIB)),
            (DriveLetter::D, Some(4 * GIB)),
            (DriveLetter::E, Some(4 * GIB)),
        ];
        let tight = SystemMemoryStatus {
            total_physical_bytes: 16 * GIB,
            available_physical_bytes: 2 * GIB,
        };
        let mut scheduler = AdaptiveSyncScheduler::new(2.into(), 2, 0, drives);
        let mut pending = vec![DriveLetter::C, DriveLetter::D, DriveLetter::E];

        let first = scheduler
            .select_next_ready_index(&pending, tight, 0)
            .unwrap();
        let d1 = pending.remove(first);
        scheduler.reserve(d1);
        let second = scheduler
            .select_next_ready_index(&pending, tight, 0)
            .unwrap();
        let d2 = pending.remove(second);
        scheduler.reserve(d2);
        assert_eq!(scheduler.select_next_ready_index(&pending, tight, 0), None);
    }
}
