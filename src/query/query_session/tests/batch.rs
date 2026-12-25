use super::QuerySession;
use super::write_drive_index;
use super::write_overlay_drive_index;
use crate::cancellation::CancellationToken;
use crate::domain::DriveLetter;
use crate::query::BatchLookupHit;
use crate::query::BatchLookupMode;
use crate::query::BatchLookupRequest;
use crate::search_index::SearchIndexPathRow;
use crate::windows_utils::storage::DriveLetterPattern;
use std::ops::ControlFlow;
use tempfile::TempDir;

#[test]
fn session_visit_batch_hits_reuses_cached_layout_across_overlay_and_calls() -> eyre::Result<()> {
    let temp_dir = TempDir::new()?;
    write_drive_index(
        &temp_dir,
        DriveLetter::C,
        &[
            SearchIndexPathRow {
                path: String::from(r"C:\Media\Old [yt_abc123DEF45].mp4").into(),
                has_deleted_entries: false,
            },
            SearchIndexPathRow {
                path: String::from(r"C:\Media\Keep [ig_ShortCode99].mp4").into(),
                has_deleted_entries: false,
            },
        ],
    )?;
    write_overlay_drive_index(
        &temp_dir,
        DriveLetter::C,
        &[
            SearchIndexPathRow {
                path: String::from(r"C:\Media\Old [yt_abc123DEF45].mp4").into(),
                has_deleted_entries: true,
            },
            SearchIndexPathRow {
                path: String::from(r"C:\Media\Fresh [x_1234567890123456789].json").into(),
                has_deleted_entries: false,
            },
        ],
    )?;

    let mut session = QuerySession::local_in_sync_dir(temp_dir.path().to_path_buf());
    CancellationToken::new().with_scope(|scope| {
        let request = BatchLookupRequest {
            needles: vec![
                String::from("abc123DEF45"),
                String::from("ShortCode99"),
                String::from("1234567890123456789"),
            ],
            mode: BatchLookupMode::BracketedToken,
            case_sensitive: true,
            drive_letter_pattern: DriveLetterPattern(String::from("C")),
            ..Default::default()
        };

        let mut first_hits = Vec::new();
        session.visit_batch_hits(request.clone(), &scope, |hit| {
            first_hits.push(hit);
            Ok(ControlFlow::Continue(()))
        })?;
        assert_eq!(
            first_hits,
            vec![
                BatchLookupHit {
                    needle_index: 1,
                    path: String::from(r"C:\Media\Keep [ig_ShortCode99].mp4").into(),
                    has_deleted_entries: false,
                },
                BatchLookupHit {
                    needle_index: 2,
                    path: String::from(r"C:\Media\Fresh [x_1234567890123456789].json").into(),
                    has_deleted_entries: false,
                },
            ]
        );

        let mut second_hits = Vec::new();
        session.visit_batch_hits(request, &scope, |hit| {
            second_hits.push(hit);
            Ok(ControlFlow::Continue(()))
        })?;
        assert_eq!(second_hits, first_hits);
        Ok(())
    })
}
