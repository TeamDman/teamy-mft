use super::CachedPublishedDriveQuery;
use super::QuerySession;
use super::QuerySessionBackend;
use crate::cancellation::CancellationToken;
use crate::domain::DriveLetter;
use crate::machine::DriveArtifactInfo;
use crate::query::QueryPlan;
use crate::search_index::IndexState;
use crate::search_index::IndexedDriveDelta;
use crate::search_index::IndexedDriveGraph;
use crate::search_index::IndexedDriveSnapshot;
use crate::search_index::IndexedFileLink;
use crate::search_index::IndexedFileRecord;
use crate::search_index::SearchIndexHeader;
use crate::search_index::SearchIndexPathRow;
use crate::search_index::search_index_bytes::SearchIndexBytesMut;
use crate::windows_utils::storage::DriveLetterPattern;
use std::ops::ControlFlow;
use tempfile::TempDir;
use uom::si::information::byte;
use uom::si::usize::Information;
use uuid::Uuid;

fn collect_visited_paths(
    session: &mut QuerySession,
    query_plan: QueryPlan,
) -> eyre::Result<Vec<String>> {
    CancellationToken::new().with_scope(|scope| {
        let mut rows = Vec::new();
        let cancel = scope.clone();
        session.visit_rows(query_plan, &cancel, |row| {
            rows.push(row.path.to_string());
            Ok(ControlFlow::Continue(()))
        })?;
        Ok(rows)
    })
}

fn write_drive_index(
    temp_dir: &TempDir,
    drive: DriveLetter,
    rows: &[SearchIndexPathRow],
) -> eyre::Result<()> {
    let paths = DriveArtifactInfo::new(temp_dir.path(), drive);
    std::fs::create_dir_all(
        paths
            .base_index_path
            .parent()
            .expect("published index path should have a parent"),
    )?;
    SearchIndexBytesMut::from_rows(
        SearchIndexHeader::new(drive, Information::new::<byte>(123), rows.len() as u64),
        rows,
    )?
    .write_to_path(&paths.base_index_path)?;
    Ok(())
}

fn write_overlay_drive_index(
    temp_dir: &TempDir,
    drive: DriveLetter,
    rows: &[SearchIndexPathRow],
) -> eyre::Result<()> {
    let paths = DriveArtifactInfo::new(temp_dir.path(), drive);
    std::fs::create_dir_all(
        paths
            .overlay_index_path
            .parent()
            .expect("published overlay index path should have a parent"),
    )?;
    SearchIndexBytesMut::from_rows(
        SearchIndexHeader::new(drive, Information::new::<byte>(123), rows.len() as u64),
        rows,
    )?
    .write_to_path(&paths.overlay_index_path)?;
    Ok(())
}

fn fixture_drive_plan(pattern: &str) -> QueryPlan {
    QueryPlan {
        drive_letter_pattern: DriveLetterPattern(String::from("C")),
        ..QueryPlan::new(pattern)
    }
}

fn collect_selected_fixture_paths(
    temp_dir: &TempDir,
    plan: &QueryPlan,
    drives: Vec<DriveLetter>,
) -> eyre::Result<Vec<String>> {
    CancellationToken::new().with_scope(|scope| {
        let mut session = QuerySession {
            backend: super::QuerySessionBackend::Local,
            sync_dir: temp_dir.path().to_owned(),
            published_index_cache: std::collections::HashMap::new(),
        };
        let mut rows = Vec::new();
        session.visit_selected_published_index_rows(plan, &scope, drives, |row| {
            rows.push(row.path.to_string());
            Ok(ControlFlow::Continue(()))
        })?;
        Ok(rows)
    })
}

struct QueryWarningCounter(std::sync::Arc<std::sync::atomic::AtomicUsize>);

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for QueryWarningCounter {
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        if *event.metadata().level() == tracing::Level::WARN
            && event.metadata().target() == "teamy_mft::query::query_session"
        {
            self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }
}

mod batch;
mod drive_selection;
mod execution;
mod overlays;
mod rules;
