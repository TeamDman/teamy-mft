//! Fast fixup application utilities for zero-copy / slice-based MFT processing.
//!
//! These functions operate directly on raw entry byte slices without constructing
//! higher level structs. They are intended for the high-performance pipeline
//! (mutable bytes -> parallel fixups -> attribute scan).
//!
//! Design goals:
//! - Minimal branching in the hot path.
//! - No heap allocation per entry.
//! - Optional parallelism (feature `rayon`).
//!
//! Safety: All functions perform conservative bounds checks before touching
//! slice indices. No unsafe code is used here.

use humansize::BINARY;
use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::time::Instant;
use teamy_uom_extensions::HumanInformationRateExt;
use teamy_uom_extensions::HumanTimeExt;
use teamy_uom_extensions::InformationOverExt;
use thousands::Separable;
use tracing::debug;
use tracing::debug_span;
use tracing::instrument;
use tracing::trace;
use uom::si::f64::Information;
use uom::si::f64::Time;
use uom::si::information::byte;
use uom::si::time::second;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct FixupStats {
    pub applied: u64,
    pub already_applied: u64,
    pub invalid: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FixupState {
    Applied,
    AlreadyApplied,
    Invalid,
}

impl FixupStats {
    #[inline]
    pub fn record(&mut self, state: FixupState) {
        match state {
            FixupState::Applied => self.applied += 1,
            FixupState::AlreadyApplied => self.already_applied += 1,
            FixupState::Invalid => self.invalid += 1,
        }
    }
}

const SECTOR: usize = 512; // NTFS logical sector (fixup stride)
const FIXUP_PROGRESS_CHUNK_ENTRIES: usize = 4_096;
const FIXUP_PROGRESS_INTERVAL: Duration = Duration::from_millis(60);

#[inline]
fn read_update_sequence_array_fields(entry: &[u8]) -> Option<(usize, usize)> {
    if entry.len() < 8 {
        return None;
    }
    let usa_offset = u16::from_le_bytes([entry[4], entry[5]]) as usize;
    let usa_size = u16::from_le_bytes([entry[6], entry[7]]) as usize; // count of u16 elements (first is update sequence value)
    Some((usa_offset, usa_size))
}

/// Apply fixups in place for a single entry slice using all-or-nothing sector validation.
///
/// A raw on-disk NTFS record has the update sequence number (`usa[0]`) at the end of every
/// 512-byte sector, while an already-restored clean record has each sector tail equal to its
/// corresponding saved word (`usa[i + 1]`). Mixed or torn records are never partially mutated
/// and return [`FixupState::Invalid`].
#[inline]
pub fn apply_fixup_in_place(entry: &mut [u8]) -> FixupState {
    let Some((usa_offset, usa_size)) = read_update_sequence_array_fields(entry) else {
        return FixupState::Invalid;
    };
    if usa_size < 2 {
        return FixupState::AlreadyApplied;
    }
    let Some(total_fixup_bytes) = usa_size.checked_mul(2) else {
        return FixupState::Invalid;
    };
    let Some(usa_end) = usa_offset.checked_add(total_fixup_bytes) else {
        return FixupState::Invalid;
    };
    if usa_end > entry.len() {
        return FixupState::Invalid;
    }

    let sectors = usa_size - 1; // first element reserved for update sequence value
    if sectors
        .checked_mul(SECTOR)
        .is_none_or(|end| end > entry.len())
    {
        return FixupState::Invalid;
    }

    let update_sequence = [entry[usa_offset], entry[usa_offset + 1]];
    let mut all_match_usn = true;
    let mut all_match_original = true;
    for i in 0..sectors {
        let tail_start = (i + 1) * SECTOR - 2;
        let tail = [entry[tail_start], entry[tail_start + 1]];
        let orig_offset = usa_offset + 2 + i * 2;
        let original = [entry[orig_offset], entry[orig_offset + 1]];
        if tail != update_sequence {
            all_match_usn = false;
        }
        if tail != original {
            all_match_original = false;
        }
        if !all_match_usn && !all_match_original {
            return FixupState::Invalid;
        }
    }

    if all_match_usn {
        if all_match_original {
            return FixupState::AlreadyApplied;
        }
        for i in 0..sectors {
            let tail_start = (i + 1) * SECTOR - 2;
            let orig_offset = usa_offset + 2 + i * 2;
            let original = [entry[orig_offset], entry[orig_offset + 1]];
            entry[tail_start] = original[0];
            entry[tail_start + 1] = original[1];
        }
        FixupState::Applied
    } else if all_match_original {
        FixupState::AlreadyApplied
    } else {
        FixupState::Invalid
    }
}

/// Apply fixups to all entries in the buffer using parallelism when the `rayon` feature is enabled.
/// Also logs basic telemetry: detected entry size, entry count, elapsed time and throughput, and outcome stats.
#[instrument(level = "debug", skip_all)]
pub fn apply_fixups_parallel(buf: &mut [u8], entry_size: usize) -> FixupStats {
    apply_fixups_parallel_with_progress(buf, entry_size, |_, _| {})
}

/// Apply fixups to all entries in `buf`, invoking `on_progress(done_entries, total_entries)`
/// periodically from worker threads.
#[instrument(level = "debug", skip_all)]
pub fn apply_fixups_parallel_with_progress(
    buf: &mut [u8],
    entry_size: usize,
    on_progress: impl Fn(u64, u64) + Send + Sync,
) -> FixupStats {
    use rayon::prelude::*;
    {
        let _span = debug_span!("validate_entry_alignment").entered();
        if entry_size == 0 || !buf.len().is_multiple_of(entry_size) {
            debug!(
                "Invalid/unaligned entry size: entry_size={} buf_len={}",
                entry_size,
                buf.len()
            );
            return FixupStats::default();
        }
    }

    let entry_count = {
        let _span = debug_span!("compute_entry_count").entered();
        buf.len() / entry_size
    };
    let total_entries = entry_count as u64;
    on_progress(0, total_entries);

    trace!(
        "Detected entry size: {} bytes, total entries: {}",
        entry_size.separate_with_commas(),
        entry_count.separate_with_commas()
    );

    let start = Instant::now();
    let completed = AtomicU64::new(0);
    let last_report_ms = AtomicU64::new(0);
    let chunk_bytes = entry_size
        .saturating_mul(FIXUP_PROGRESS_CHUNK_ENTRIES)
        .max(entry_size);

    let stats = {
        let _span = debug_span!("parallel_apply_fixups").entered();
        buf.par_chunks_mut(chunk_bytes)
            .map(|chunk| {
                let mut local = FixupStats::default();
                let mut processed = 0u64;
                for entry in chunk.chunks_exact_mut(entry_size) {
                    #[cfg(feature = "extended_observability_per_record")]
                    let _span = debug_span!("apply_fixup_to_entry").entered();
                    local.record(apply_fixup_in_place(entry));
                    processed += 1;
                }
                let done = completed.fetch_add(processed, Ordering::Relaxed) + processed;
                let elapsed_ms = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
                let prev_ms = last_report_ms.load(Ordering::Relaxed);
                let interval_ms = u64::try_from(FIXUP_PROGRESS_INTERVAL.as_millis()).unwrap_or(60);
                if elapsed_ms.saturating_sub(prev_ms) >= interval_ms
                    && last_report_ms
                        .compare_exchange(prev_ms, elapsed_ms, Ordering::Relaxed, Ordering::Relaxed)
                        .is_ok()
                {
                    on_progress(done, total_entries);
                }
                local
            })
            .reduce(FixupStats::default, |a, b| {
                #[cfg(feature = "extended_observability_per_record")]
                let _span = debug_span!("reduce_fixup_stats").entered();
                FixupStats {
                    applied: a.applied + b.applied,
                    already_applied: a.already_applied + b.already_applied,
                    invalid: a.invalid + b.invalid,
                }
            })
    };
    on_progress(total_entries, total_entries);

    let (elapsed, rate) = {
        let _span = debug_span!("compute_fixup_telemetry").entered();
        let elapsed = Time::new::<second>(start.elapsed().as_secs_f64());
        #[expect(
            clippy::cast_precision_loss,
            reason = "precision loss is acceptable for size estimation"
        )]
        let total_size = Information::new::<byte>(buf.len() as f64);
        let rate = total_size.over(elapsed);
        (elapsed, rate)
    };

    trace!(
        "Took {elapsed} to process {count} records ({rate}) - fixup stats: applied={applied} already-applied={already_applied} invalid={invalid}",
        elapsed = elapsed.format_human(),
        count = entry_count.separate_with_commas(),
        rate = rate.format_human(BINARY),
        applied = stats.applied.separate_with_commas(),
        already_applied = stats.already_applied.separate_with_commas(),
        invalid = stats.invalid.separate_with_commas()
    );

    stats
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw_two_sector_record() -> Vec<u8> {
        let mut entry = vec![0u8; 1024];
        entry[..4].copy_from_slice(b"FILE");
        entry[4..6].copy_from_slice(&0x30u16.to_le_bytes());
        entry[6..8].copy_from_slice(&3u16.to_le_bytes());
        entry[0x30..0x32].copy_from_slice(&0x0020u16.to_le_bytes()); // USN = 0x0020 (' ')
        entry[0x32..0x34].copy_from_slice(&0x1122u16.to_le_bytes());
        entry[0x34..0x36].copy_from_slice(&0x3344u16.to_le_bytes());
        entry[510..512].copy_from_slice(&0x0020u16.to_le_bytes());
        entry[1022..1024].copy_from_slice(&0x0020u16.to_le_bytes());
        entry
    }

    #[test]
    fn applies_raw_and_accepts_already_applied_clean_records() {
        let mut raw = raw_two_sector_record();
        assert_eq!(apply_fixup_in_place(&mut raw), FixupState::Applied);
        assert_eq!(&raw[510..512], &0x1122u16.to_le_bytes());
        assert_eq!(&raw[1022..1024], &0x3344u16.to_le_bytes());

        assert_eq!(apply_fixup_in_place(&mut raw), FixupState::AlreadyApplied);
        assert_eq!(&raw[510..512], &0x1122u16.to_le_bytes());
        assert_eq!(&raw[1022..1024], &0x3344u16.to_le_bytes());
    }

    #[test]
    fn mixed_sector_dirty_or_torn_record_is_rejected_without_mutating_bytes() {
        // Sector 0 happens to contain 0x0020 (matching stale USN), while sector 1 holds its
        // restored tail 0x3344 (different from USN). Must NOT overwrite sector 0 with stale 0x1122!
        let mut mixed = raw_two_sector_record();
        mixed[1022..1024].copy_from_slice(&0x3344u16.to_le_bytes());
        let before = mixed.clone();
        assert_eq!(apply_fixup_in_place(&mut mixed), FixupState::Invalid);
        assert_eq!(mixed, before);

        // Torn record where sector 0 has USN and sector 1 has unrelated bytes must not mutate sector 0.
        let mut torn = raw_two_sector_record();
        torn[1022..1024].copy_from_slice(&0x9999u16.to_le_bytes());
        let before_torn = torn.clone();
        assert_eq!(apply_fixup_in_place(&mut torn), FixupState::Invalid);
        assert_eq!(torn, before_torn);
    }
}
