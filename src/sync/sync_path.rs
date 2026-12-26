use crate::cli::RecoveryCommand;
use crate::domain::DirectoryExclusivityGuard;
use crate::domain::DriveLetter;
use crate::machine::DriveArtifactInfo;
use crate::search_index::SearchIndexPathRow;
use crate::sync::published_overlay_update::PublishedOverlayUpdate;
use crate::windows_utils::storage::DriveLetterPattern;
use eyre::Context;
use std::ffi::OsString;
use std::path::Path;
use std::path::PathBuf;

/// # Errors
///
/// Returns an error if the input path is empty, cannot be resolved to an absolute drive path,
/// the published base index is missing, or the overlay/checkpoint cannot be updated.
pub fn sync_path_into_published_overlay(sync_dir: &Path, path: &str) -> eyre::Result<DriveLetter> {
    let target_path = resolve_sync_target_path(path)?;
    let rendered_path = target_path.display().to_string();
    let drive_letter = DriveLetter::from_absolute_windows_path(&target_path)?;
    crate::machine::security::verify_no_reparse_point_in_path(sync_dir)?;
    let published_paths = DriveArtifactInfo::new(sync_dir, drive_letter);
    let _guard = DirectoryExclusivityGuard::acquire(sync_dir)?;
    if !published_paths.base_index_path.is_file() {
        eyre::bail!(
            "Cannot sync path {} because {} is missing. Run `{}` first.",
            rendered_path,
            published_paths.base_index_path.display(),
            RecoveryCommand::RebuildSearchIndex(DriveLetterPattern(drive_letter.to_string()))
                .render()?
        );
    }
    let mut update = PublishedOverlayUpdate::load(&published_paths)?;
    let row = SearchIndexPathRow {
        path: rendered_path.into(),
        has_deleted_entries: !target_path.exists(),
        frn: None,
        modified_unix_ms: None,
        size_bytes: None,
    };
    update.reconcile_paths(&target_path, false, std::slice::from_ref(&row))?;
    update.publish(&published_paths)?;
    Ok(drive_letter)
}

/// # Errors
///
/// Returns an error if the input path is empty, does not resolve to a directory subtree on an
/// absolute Windows drive, the published base index is missing, or the overlay/checkpoint cannot
/// be updated.
pub fn sync_path_recursively_into_published_overlay(
    sync_dir: &Path,
    path: &str,
) -> eyre::Result<DriveLetter> {
    let target_path = resolve_sync_target_path(path)?;
    if target_path.exists() && !target_path.is_dir() {
        eyre::bail!(
            "Recursive sync requires a directory path, but {} is not a directory",
            target_path.display()
        );
    }

    let rendered_path = target_path.display().to_string();
    let drive_letter = DriveLetter::from_absolute_windows_path(&target_path)?;
    crate::machine::security::verify_no_reparse_point_in_path(sync_dir)?;
    let published_paths = DriveArtifactInfo::new(sync_dir, drive_letter);
    let _guard = DirectoryExclusivityGuard::acquire(sync_dir)?;
    if !published_paths.base_index_path.is_file() {
        eyre::bail!(
            "Cannot sync path {} because {} is missing. Run `{}` first.",
            rendered_path,
            published_paths.base_index_path.display(),
            RecoveryCommand::RebuildSearchIndex(DriveLetterPattern(drive_letter.to_string()))
                .render()?
        );
    }

    let current_rows = collect_recursive_rows(&target_path)?;
    let mut update = PublishedOverlayUpdate::load(&published_paths)?;
    update.reconcile_paths(&target_path, true, &current_rows)?;
    update.publish(&published_paths)?;
    Ok(drive_letter)
}

fn collect_recursive_rows(target_path: &Path) -> eyre::Result<Vec<SearchIndexPathRow>> {
    if !target_path.exists() {
        return Ok(Vec::new());
    }

    let mut rows = vec![SearchIndexPathRow {
        path: target_path.display().to_string().into(),
        has_deleted_entries: false,
        frn: None,
        modified_unix_ms: None,
        size_bytes: None,
    }];
    let mut directories = vec![target_path.to_path_buf()];
    while let Some(directory) = directories.pop() {
        for entry in std::fs::read_dir(&directory)
            .wrap_err_with(|| format!("Failed reading directory {}", directory.display()))?
        {
            let entry = entry.wrap_err_with(|| {
                format!("Failed reading directory entry in {}", directory.display())
            })?;
            let entry_path = entry.path();
            let file_type = entry.file_type().wrap_err_with(|| {
                format!("Failed reading file type for {}", entry_path.display())
            })?;
            rows.push(SearchIndexPathRow {
                path: entry_path.display().to_string().into(),
                has_deleted_entries: false,
                frn: None,
                modified_unix_ms: None,
                size_bytes: None,
            });
            if file_type.is_dir() {
                directories.push(entry_path);
            }
        }
    }

    Ok(rows)
}

fn resolve_sync_target_path(path: &str) -> eyre::Result<PathBuf> {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        eyre::bail!("sync path must not be empty");
    }

    let target_path = if Path::new(trimmed).is_absolute() {
        PathBuf::from(trimmed)
    } else {
        std::env::current_dir()?.join(trimmed)
    };
    if target_path.exists() {
        return Ok(dunce::canonicalize(&target_path)?);
    }

    let mut suffix = Vec::<OsString>::new();
    let mut existing_ancestor = target_path.as_path();
    while !existing_ancestor.exists() {
        let Some(file_name) = existing_ancestor.file_name() else {
            return Ok(target_path);
        };
        suffix.push(file_name.to_owned());
        let Some(parent) = existing_ancestor.parent() else {
            return Ok(target_path);
        };
        existing_ancestor = parent;
    }

    let mut resolved = dunce::canonicalize(existing_ancestor)?;
    for component in suffix.into_iter().rev() {
        resolved.push(component);
    }
    Ok(resolved)
}

#[cfg(test)]
mod tests {
    use super::sync_path_into_published_overlay;
    use super::sync_path_recursively_into_published_overlay;
    use crate::cli::RecoveryCommand;
    use crate::domain::DriveLetter;
    use crate::machine::DriveArtifactInfo;
    use crate::machine::config::PublishedCheckpoint;
    use crate::machine::config::load_checkpoint;
    use crate::search_index::IndexState;
    use crate::search_index::IndexedDriveDelta;
    use crate::search_index::IndexedDriveGraph;
    use crate::search_index::IndexedDriveSnapshot;
    use crate::search_index::IndexedFileLink;
    use crate::search_index::IndexedFileRecord;
    use crate::search_index::IndexedJournalCursor;
    use crate::search_index::SearchIndexHeader;
    use crate::search_index::SearchIndexPathRow;
    use crate::search_index::format::SEARCH_INDEX_VERSION;
    use crate::search_index::search_index_bytes::SearchIndexBytes;
    use crate::search_index::search_index_bytes::SearchIndexBytesMut;
    use crate::search_index::search_index_bytes::SearchIndexPathRowView;
    use crate::windows_utils::storage::DriveLetterPattern;
    use uom::si::information::byte;
    use uom::si::usize::Information;
    use uuid::Uuid;

    #[test]
    fn sync_path_into_overlay_upserts_one_row_and_checkpoint() -> eyre::Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let paths = DriveArtifactInfo::new(temp_dir.path(), DriveLetter::C);
        let generation = Uuid::new_v4();
        let snapshot_cursor = IndexedJournalCursor {
            volume_serial_number: 42,
            journal_id: 7,
            next_usn: 100,
        };
        let delta = IndexedDriveDelta {
            base_generation: generation,
            journal: Some(IndexedJournalCursor {
                next_usn: 150,
                ..snapshot_cursor
            }),
            records: [(
                9,
                IndexedFileRecord {
                    is_directory: false,
                    modified_unix_ms: None,
                    size_bytes: None,
                    links: vec![IndexedFileLink {
                        parent_frn: 5,
                        name: "existing.txt".into(),
                        is_deleted: false,
                    }],
                },
            )]
            .into_iter()
            .collect(),
        };
        SearchIndexBytesMut::from_rows(
            SearchIndexHeader::new(DriveLetter::C, Information::new::<byte>(123), 0),
            &[],
        )?
        .with_state(IndexState::Base(IndexedDriveSnapshot {
            generation,
            journal: Some(snapshot_cursor),
            graph: IndexedDriveGraph::from_records(
                DriveLetter::C,
                5,
                [(
                    5,
                    IndexedFileRecord {
                        is_directory: true,
                        modified_unix_ms: None,
                        size_bytes: None,
                        links: Vec::new(),
                    },
                )]
                .into_iter()
                .collect(),
            )?,
        }))
        .write_to_path(&paths.base_index_path)?;
        SearchIndexBytesMut::from_rows(
            SearchIndexHeader::new(DriveLetter::C, Information::new::<byte>(0), 1),
            &[SearchIndexPathRow {
                path: String::from(r"C:\existing.txt").into(),
                has_deleted_entries: false,
                frn: None,
                modified_unix_ms: None,
                size_bytes: None,
            }],
        )?
        .with_state(IndexState::Overlay(delta.clone()))
        .write_to_path(&paths.overlay_index_path)?;
        crate::machine::config::save_checkpoint(
            &paths.checkpoint_path,
            &PublishedCheckpoint::empty(DriveLetter::C, SEARCH_INDEX_VERSION),
        )?;

        let missing_path = format!(r"C:\__teamy_mft_missing_{}.rules", Uuid::new_v4());
        let drive = sync_path_into_published_overlay(temp_dir.path(), &missing_path)?;

        assert_eq!(drive, DriveLetter::C);
        let overlay_bytes = std::fs::read(&paths.overlay_index_path)?;
        let overlay_rows = SearchIndexBytes::new(&overlay_bytes)
            .row_views()?
            .map(|row| row.map(SearchIndexPathRowView::to_owned))
            .collect::<eyre::Result<Vec<_>>>()?;
        assert!(
            overlay_rows
                .iter()
                .any(|row| row.path.as_str() == r"C:\existing.txt")
        );
        assert!(
            overlay_rows
                .iter()
                .any(|row| row.path.as_str() == missing_path)
        );
        let checkpoint = load_checkpoint(&paths.checkpoint_path)?.expect("checkpoint should exist");
        assert_eq!(checkpoint.overlay_row_count, 2);
        assert_eq!(checkpoint.volume_serial_number, Some(42));
        assert_eq!(checkpoint.journal_id, Some(7));
        assert_eq!(checkpoint.snapshot_usn, Some(100));
        assert_eq!(checkpoint.last_usn, Some(150));
        assert_eq!(
            SearchIndexBytes::new(&overlay_bytes).state()?,
            Some(IndexState::Overlay(delta))
        );
        Ok(())
    }

    #[test]
    fn sync_path_requires_existing_base_index() -> eyre::Result<()> {
        let temp_dir = tempfile::tempdir().expect("temp dir");
        let error = sync_path_into_published_overlay(temp_dir.path(), r"C:\repo\filters.rules")
            .expect_err("base index should be required");
        assert!(error.to_string().contains(
            &RecoveryCommand::RebuildSearchIndex(DriveLetterPattern("C".into())).render()?
        ));
        Ok(())
    }

    #[test]
    fn recursive_rows_include_directories_and_files() -> eyre::Result<()> {
        let temp = tempfile::tempdir()?;
        let nested = temp.path().join("nested");
        std::fs::create_dir(&nested)?;
        let file = nested.join("kept.txt");
        std::fs::write(&file, [])?;
        let rows = super::collect_recursive_rows(temp.path())?;
        assert_eq!(rows.len(), 3);
        assert!(rows.iter().any(|row| row.path.as_path() == file));
        assert!(rows.iter().any(|row| row.path.as_path() == nested));
        assert!(rows.iter().all(|row| !row.has_deleted_entries));
        Ok(())
    }
    #[cfg(windows)]
    #[test]
    fn recursive_sync_requires_directory_path() -> eyre::Result<()> {
        let temp_dir = tempfile::tempdir()?;
        let file_path = temp_dir.path().join("filters.txt");
        std::fs::write(&file_path, "content")?;
        let file_path = dunce::canonicalize(&file_path)?;

        let error = sync_path_recursively_into_published_overlay(
            temp_dir.path(),
            &file_path.display().to_string(),
        )
        .expect_err("existing file path should be rejected for recursive sync");

        assert!(error.to_string().contains("is not a directory"));
        Ok(())
    }
}
