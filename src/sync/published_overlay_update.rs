use crate::cli::RecoveryCommand;
use crate::machine::DriveArtifactInfo;
use crate::machine::config::PublishedCheckpoint;
use crate::machine::config::current_unix_ms;
use crate::machine::config::save_checkpoint;
use crate::machine::usn::VolumeUsnJournalHandle;
use crate::query::Pathlike;
use crate::search_index::IndexState;
use crate::search_index::IndexedDriveDelta;
use crate::search_index::IndexedDriveGraph;
use crate::search_index::IndexedFileRecord;
use crate::search_index::IndexedJournalCursor;
use crate::search_index::MappedSearchIndex;
use crate::search_index::SearchIndexHeader;
use crate::search_index::SearchIndexPathRow;
use crate::search_index::format::SEARCH_INDEX_VERSION;
use crate::search_index::search_index_bytes::SearchIndexBytes;
use crate::search_index::search_index_bytes::SearchIndexBytesMut;
use crate::windows_utils::storage::DriveLetterPattern;
use crate::windows_utils::string::EasyPCWSTR;
use eyre::Context;
use rustc_hash::FxHashMap;
use rustc_hash::FxHashSet;
use std::collections::BTreeMap;
use std::path::Path;
use uom::si::information::byte;
use uom::si::usize::Information;
use windows::Win32::Foundation::ERROR_FILE_NOT_FOUND;
use windows::Win32::Foundation::ERROR_PATH_NOT_FOUND;
use windows::Win32::Storage::FileSystem::BY_HANDLE_FILE_INFORMATION;
use windows::Win32::Storage::FileSystem::CreateFileW;
use windows::Win32::Storage::FileSystem::FILE_FLAG_BACKUP_SEMANTICS;
use windows::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
use windows::Win32::Storage::FileSystem::FILE_READ_ATTRIBUTES;
use windows::Win32::Storage::FileSystem::FILE_SHARE_DELETE;
use windows::Win32::Storage::FileSystem::FILE_SHARE_READ;
use windows::Win32::Storage::FileSystem::FILE_SHARE_WRITE;
use windows::Win32::Storage::FileSystem::GetFileInformationByHandle;
use windows::Win32::Storage::FileSystem::OPEN_EXISTING;
use windows::core::Owned;

/// A path correction and the native identities needed to replay later changes to it.
#[derive(Debug)]
pub(super) struct PublishedOverlayUpdate {
    rows_by_path: BTreeMap<Pathlike, SearchIndexPathRow>,
    graph: IndexedDriveGraph,
    delta: IndexedDriveDelta,
    snapshot_cursor: Option<IndexedJournalCursor>,
}

impl PublishedOverlayUpdate {
    pub fn load(paths: &DriveArtifactInfo) -> eyre::Result<Self> {
        let base = MappedSearchIndex::open(&paths.base_index_path)?;
        let Some(IndexState::Base(snapshot)) = SearchIndexBytes::new(base.bytes()).state()? else {
            eyre::bail!(
                "Published base index is missing its identity graph; rebuild with `{}`",
                RecoveryCommand::RebuildSearchIndex(DriveLetterPattern(
                    paths.drive_letter.to_string()
                ))
                .render()?
            );
        };
        eyre::ensure!(
            snapshot.graph.drive_letter == paths.drive_letter
                && base.header.drive_letter == paths.drive_letter,
            "Published base index belongs to another drive"
        );
        let overlay = base.matching_overlay(paths)?;
        let rows_by_path = overlay
            .as_ref()
            .map(MappedSearchIndex::rows)
            .transpose()?
            .unwrap_or_default()
            .into_iter()
            .map(|row| (row.path.clone(), row))
            .collect();
        let mut delta = if let Some(overlay) = overlay {
            let Some(IndexState::Overlay(delta)) =
                SearchIndexBytes::new(overlay.bytes()).state()?
            else {
                eyre::bail!("Published overlay is missing its replay state");
            };
            delta
        } else {
            IndexedDriveDelta {
                base_generation: snapshot.generation,
                journal: snapshot.journal,
                records: FxHashMap::default(),
            }
        };
        if let Some(saved) = delta.journal {
            let original = snapshot
                .journal
                .ok_or_else(|| eyre::eyre!("Overlay has a journal cursor but its base does not"))?;
            eyre::ensure!(
                saved.volume_serial_number == original.volume_serial_number
                    && saved.journal_id == original.journal_id
                    && saved.next_usn >= original.next_usn,
                "Published overlay journal cursor does not continue its base"
            );
        } else {
            delta.journal = snapshot.journal;
        }
        let mut graph = snapshot.graph;
        for (&frn, record) in &delta.records {
            graph.reconcile_record(frn, record.clone())?;
        }
        Ok(Self {
            rows_by_path,
            graph,
            delta,
            snapshot_cursor: snapshot.journal,
        })
    }

    pub fn reconcile_paths(
        &mut self,
        target: &Path,
        recursive: bool,
        current_rows: &[SearchIndexPathRow],
    ) -> eyre::Result<()> {
        let drive = self.graph.drive_letter;
        let expected_volume = self
            .delta
            .journal
            .or(self.snapshot_cursor)
            .map(|cursor| cursor.volume_serial_number);
        let mut current_frns = FxHashSet::default();
        for row in current_rows.iter().filter(|row| !row.has_deleted_entries) {
            let expected_volume = expected_volume.ok_or_else(|| eyre::eyre!(
                "Published index has no volume identity for native path reconciliation; rebuild with a journal-enabled full sync"
            ))?;
            if let Some(frn) =
                Self::current_file_reference(row.path.as_path(), Some(expected_volume))?
            {
                current_frns.insert(frn);
            }
        }
        let mut journal = None;
        self.reconcile_records(target, recursive, current_rows, current_frns, |frn| {
            if journal.is_none() {
                let handle = VolumeUsnJournalHandle::open(drive)?;
                if let Some(expected) = expected_volume {
                    eyre::ensure!(
                        handle.volume_serial_number()? == expected,
                        "Volume identity changed during path sync"
                    );
                }
                journal = Some(handle);
            }
            journal
                .as_ref()
                .expect("journal was opened for this read")
                .read_file_record(frn)
        })?;
        Ok(())
    }

    fn reconcile_records(
        &mut self,
        target: &Path,
        recursive: bool,
        current_rows: &[SearchIndexPathRow],
        current_frns: FxHashSet<u64>,
        mut read_record: impl FnMut(u64) -> eyre::Result<Option<IndexedFileRecord>>,
    ) -> eyre::Result<()> {
        let has_volume_identity = self.delta.journal.or(self.snapshot_cursor).is_some();
        let graph = &mut self.graph;
        let delta = &mut self.delta;
        let path = Pathlike::from(target.display().to_string());
        let mut seeds = graph
            .records_at_path(&path)
            .into_keys()
            .collect::<FxHashSet<_>>();
        if recursive {
            seeds = graph.affected_frns(seeds);
        }
        seeds.extend(current_frns);
        eyre::ensure!(
            has_volume_identity || seeds.iter().all(|&frn| frn == graph.root_frn),
            "Published index has no volume identity for native path reconciliation; rebuild with a journal-enabled full sync"
        );
        let mut changed_paths = current_rows
            .iter()
            .map(|row| row.path.clone())
            .collect::<FxHashSet<_>>();
        changed_paths.insert(path);
        let mut memo = FxHashMap::default();
        for frn in graph.affected_frns(seeds.iter().copied()) {
            changed_paths.extend(
                graph
                    .projected_paths_for(frn, &mut memo, &mut FxHashSet::default())
                    .into_iter()
                    .map(|entry| entry.path),
            );
        }
        let mut pending = seeds.iter().copied().collect::<Vec<_>>();
        let mut visited = FxHashSet::default();
        while let Some(frn) = pending.pop() {
            if frn == graph.root_frn || !visited.insert(frn) {
                continue;
            }
            let previous = graph.records().get(&frn);
            let record = if let Some(record) = read_record(frn)? {
                record
            } else {
                let Some(previous) = previous else {
                    continue;
                };
                let mut deleted = previous.clone();
                for link in &mut deleted.links {
                    link.is_deleted = true;
                }
                deleted
            };
            pending.extend(record.links.iter().map(|link| link.parent_frn));
            if previous.is_some_and(|previous| {
                previous.is_directory == record.is_directory
                    && record
                        .links
                        .iter()
                        .all(|link| previous.links.contains(link))
                    && previous
                        .links
                        .iter()
                        .filter(|link| !link.is_deleted)
                        .all(|link| record.links.contains(link))
            }) {
                continue;
            }
            let mut memo = FxHashMap::default();
            for affected in graph.affected_frns([frn]) {
                changed_paths.extend(
                    graph
                        .projected_paths_for(affected, &mut memo, &mut FxHashSet::default())
                        .into_iter()
                        .map(|entry| entry.path),
                );
            }
            graph.reconcile_record(frn, record)?;
            delta.records.insert(frn, graph.records()[&frn].clone());
            seeds.insert(frn);
        }
        let mut memo = FxHashMap::default();
        for frn in graph.affected_frns(seeds) {
            changed_paths.extend(
                graph
                    .projected_paths_for(frn, &mut memo, &mut FxHashSet::default())
                    .into_iter()
                    .map(|entry| entry.path),
            );
        }
        for path in changed_paths {
            self.rows_by_path.insert(
                path.clone(),
                SearchIndexPathRow {
                    has_deleted_entries: graph.path_state(&path) != Some(true),
                    path,
                },
            );
        }
        Ok(())
    }

    fn current_file_reference(
        path: &Path,
        expected_volume: Option<u32>,
    ) -> eyre::Result<Option<u64>> {
        let wide = path.easy_pcwstr()?;
        // SAFETY: the path buffer lives through the call and all optional pointers are null.
        let handle = unsafe {
            CreateFileW(
                wide.as_ref(),
                FILE_READ_ATTRIBUTES.0,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                None,
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
                None,
            )
        };
        let handle = match handle {
            Ok(handle) => handle,
            Err(error)
                if [
                    ERROR_FILE_NOT_FOUND.to_hresult(),
                    ERROR_PATH_NOT_FOUND.to_hresult(),
                ]
                .contains(&error.code()) =>
            {
                return Ok(None);
            }
            Err(error) => {
                return Err(error).wrap_err_with(|| {
                    format!("Failed opening path identity for {}", path.display())
                });
            }
        };
        // SAFETY: CreateFileW returned a new owned handle, transferred exactly once.
        let handle = unsafe { Owned::new(handle) };
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        // SAFETY: info is a valid output buffer and the owned handle remains live.
        unsafe { GetFileInformationByHandle(*handle, &raw mut info) }
            .wrap_err_with(|| format!("Failed reading path identity for {}", path.display()))?;
        if let Some(expected) = expected_volume {
            eyre::ensure!(
                info.dwVolumeSerialNumber == expected,
                "Path {} belongs to a different volume",
                path.display()
            );
        }
        Ok(Some(
            (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
        ))
    }

    pub fn publish(self, paths: &DriveArtifactInfo) -> eyre::Result<()> {
        let rows = self.rows_by_path.into_values().collect::<Vec<_>>();
        let delta = self.delta;
        let cursor = delta.journal.or(self.snapshot_cursor);
        let index = SearchIndexBytesMut::from_owned_rows(
            SearchIndexHeader::new(
                paths.drive_letter,
                Information::new::<byte>(0),
                u64::try_from(rows.len())?,
            ),
            rows,
        )?
        .with_state(IndexState::Overlay(delta));
        let row_count = index.header().node_count;
        index.write_to_path(&paths.overlay_index_path)?;
        save_checkpoint(
            &paths.checkpoint_path,
            &PublishedCheckpoint {
                drive_letter: paths.drive_letter,
                volume_serial_number: cursor.map(|cursor| cursor.volume_serial_number),
                journal_id: cursor.map(|cursor| cursor.journal_id),
                snapshot_usn: self.snapshot_cursor.map(|cursor| cursor.next_usn),
                last_usn: cursor.map(|cursor| cursor.next_usn),
                published_at_unix_ms: current_unix_ms(),
                overlay_row_count: row_count,
                base_index_version: SEARCH_INDEX_VERSION,
            },
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests;
