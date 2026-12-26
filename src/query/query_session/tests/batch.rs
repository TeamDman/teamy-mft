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
                frn: Some(11),
                modified_unix_ms: Some(1000),
                size_bytes: Some(100),
            },
            SearchIndexPathRow {
                path: String::from(r"C:\Media\Keep [ig_ShortCode99].mp4").into(),
                has_deleted_entries: false,
                frn: Some(12),
                modified_unix_ms: Some(2000),
                size_bytes: Some(200),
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
                frn: Some(11),
                modified_unix_ms: Some(1000),
                size_bytes: Some(100),
            },
            SearchIndexPathRow {
                path: String::from(r"C:\Media\Fresh [x_1234567890123456789].json").into(),
                has_deleted_entries: false,
                frn: Some(13),
                modified_unix_ms: Some(3000),
                size_bytes: Some(300),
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
                    frn: Some(12),
                    size_bytes: Some(200),
                    modified_unix_ms: Some(2000),
                },
                BatchLookupHit {
                    needle_index: 2,
                    path: String::from(r"C:\Media\Fresh [x_1234567890123456789].json").into(),
                    has_deleted_entries: false,
                    frn: Some(13),
                    size_bytes: Some(300),
                    modified_unix_ms: Some(3000),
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

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "end-to-end FRN lookup and BatchLookupMode::Frn scenario covers base/overlay replacement, hardlinks, and tombstones"
)]
fn frn_lookup_and_batch_mode_handle_hex_hardlinks_and_overlay_replacement() -> eyre::Result<()> {
    let temp_dir = TempDir::new()?;
    let reused_path_old_frn = (1_u64 << 48) | 0x0010;
    let reused_path_new_frn = (2_u64 << 48) | 0x0010;
    let hardlink_frn = (3_u64 << 48) | 0x002a;
    let deleted_frn = (4_u64 << 48) | 0x0033;

    write_drive_index(
        &temp_dir,
        DriveLetter::C,
        &[
            SearchIndexPathRow {
                path: String::from(r"C:\work\reused.txt").into(),
                has_deleted_entries: false,
                frn: Some(reused_path_old_frn),
                modified_unix_ms: Some(1_000),
                size_bytes: Some(10),
            },
            SearchIndexPathRow {
                path: String::from(r"C:\work\hard_a.bin").into(),
                has_deleted_entries: false,
                frn: Some(hardlink_frn),
                modified_unix_ms: Some(2_000),
                size_bytes: Some(200),
            },
            SearchIndexPathRow {
                path: String::from(r"C:\work\hard_b.bin").into(),
                has_deleted_entries: false,
                frn: Some(hardlink_frn),
                modified_unix_ms: Some(2_000),
                size_bytes: Some(200),
            },
            SearchIndexPathRow {
                path: String::from(r"C:\work\gone.txt").into(),
                has_deleted_entries: false,
                frn: Some(deleted_frn),
                modified_unix_ms: Some(3_000),
                size_bytes: Some(30),
            },
        ],
    )?;
    write_overlay_drive_index(
        &temp_dir,
        DriveLetter::C,
        &[
            // Same path now owned by a brand-new FRN (old FRN must NOT match C:\work\reused.txt).
            SearchIndexPathRow {
                path: String::from(r"C:\work\reused.txt").into(),
                has_deleted_entries: false,
                frn: Some(reused_path_new_frn),
                modified_unix_ms: Some(5_000),
                size_bytes: Some(55),
            },
            // Hard link A modified in place with newer timestamp and size.
            SearchIndexPathRow {
                path: String::from(r"C:\work\hard_a.bin").into(),
                has_deleted_entries: false,
                frn: Some(hardlink_frn),
                modified_unix_ms: Some(6_000),
                size_bytes: Some(400),
            },
            // Deleted FRN tombstoned in overlay.
            SearchIndexPathRow {
                path: String::from(r"C:\work\gone.txt").into(),
                has_deleted_entries: true,
                frn: Some(deleted_frn),
                modified_unix_ms: Some(3_000),
                size_bytes: Some(30),
            },
        ],
    )?;

    let mut session = QuerySession::local_in_sync_dir(temp_dir.path().to_path_buf());
    CancellationToken::new().with_scope(|scope| {
        assert_eq!(
            session.lookup_frn(DriveLetter::C, reused_path_old_frn, false, &scope)?,
            Vec::new()
        );
        let replaced = session.lookup_frn(DriveLetter::C, reused_path_new_frn, false, &scope)?;
        assert_eq!(replaced.len(), 1);
        assert_eq!(replaced[0].path.as_str(), r"C:\work\reused.txt");
        assert_eq!(replaced[0].size_bytes, Some(55));
        assert_eq!(replaced[0].modified_unix_ms, Some(5_000));

        let links = session.lookup_frn(DriveLetter::C, hardlink_frn, false, &scope)?;
        assert_eq!(links.len(), 2);
        assert_eq!(links[0].path.as_str(), r"C:\work\hard_a.bin");
        assert_eq!(links[0].size_bytes, Some(400));
        assert_eq!(links[1].path.as_str(), r"C:\work\hard_b.bin");

        assert_eq!(
            session.lookup_frn(DriveLetter::C, deleted_frn, false, &scope)?,
            Vec::new()
        );
        assert_eq!(
            session
                .lookup_frn(DriveLetter::C, deleted_frn, true, &scope)?
                .len(),
            1
        );

        // BatchLookupMode::Frn supports decimal and 0x-prefixed hex needles.
        let mut batch_hits = Vec::new();
        session.visit_batch_hits(
            BatchLookupRequest {
                needles: vec![
                    format!("0x{reused_path_new_frn:x}"),
                    hardlink_frn.to_string(),
                    reused_path_old_frn.to_string(),
                ],
                mode: BatchLookupMode::Frn,
                drive_letter_pattern: DriveLetterPattern(String::from("C")),
                ..Default::default()
            },
            &scope,
            |hit| {
                batch_hits.push(hit);
                Ok(ControlFlow::Continue(()))
            },
        )?;
        assert_eq!(batch_hits.len(), 3);
        assert_eq!(batch_hits[0].needle_index, 0);
        assert_eq!(batch_hits[0].frn, Some(reused_path_new_frn));
        assert_eq!(batch_hits[1].needle_index, 1);
        assert_eq!(batch_hits[2].needle_index, 1);
        Ok(())
    })
}

#[test]
fn session_subtree_max_modified_merges_overlay_deletes_and_mtime_updates() -> eyre::Result<()> {
    let temp_dir = TempDir::new()?;
    write_drive_index(
        &temp_dir,
        DriveLetter::C,
        &[
            SearchIndexPathRow {
                path: String::from(r"C:\Repos\demo\src\a.rs").into(),
                has_deleted_entries: false,
                frn: Some(10),
                modified_unix_ms: Some(1_000),
                size_bytes: Some(10),
            },
            SearchIndexPathRow {
                path: String::from(r"C:\Repos\demo\src\deleted_later.rs").into(),
                has_deleted_entries: false,
                frn: Some(11),
                modified_unix_ms: Some(9_000),
                size_bytes: Some(10),
            },
            SearchIndexPathRow {
                path: String::from(r"C:\Repos\demo\src\rewound.rs").into(),
                has_deleted_entries: false,
                frn: Some(12),
                modified_unix_ms: Some(8_000),
                size_bytes: Some(10),
            },
            SearchIndexPathRow {
                path: String::from(r"C:\Repos\demo\.git\HEAD").into(),
                has_deleted_entries: false,
                frn: Some(13),
                modified_unix_ms: Some(99_000),
                size_bytes: Some(10),
            },
        ],
    )?;
    write_overlay_drive_index(
        &temp_dir,
        DriveLetter::C,
        &[
            // Suppress base's newest file (9_000).
            SearchIndexPathRow {
                path: String::from(r"C:\Repos\demo\src\deleted_later.rs").into(),
                has_deleted_entries: true,
                frn: Some(11),
                modified_unix_ms: Some(9_000),
                size_bytes: Some(10),
            },
            // Rewind base's second-newest file from 8_000 back to 500.
            SearchIndexPathRow {
                path: String::from(r"C:\Repos\demo\src\rewound.rs").into(),
                has_deleted_entries: false,
                frn: Some(12),
                modified_unix_ms: Some(500),
                size_bytes: Some(10),
            },
            // New excluded build artifact in target\ must be ignored.
            SearchIndexPathRow {
                path: String::from(r"C:\Repos\demo\target\debug\out.bin").into(),
                has_deleted_entries: false,
                frn: Some(14),
                modified_unix_ms: Some(50_000),
                size_bytes: Some(100),
            },
            // Fresh source file at 2_500 becomes the true max.
            SearchIndexPathRow {
                path: String::from(r"C:\Repos\demo\src\fresh.rs").into(),
                has_deleted_entries: false,
                frn: Some(15),
                modified_unix_ms: Some(2_500),
                size_bytes: Some(42),
            },
        ],
    )?;

    let mut session = QuerySession::local_in_sync_dir(temp_dir.path().to_path_buf());
    CancellationToken::new().with_scope(|scope| {
        assert_eq!(
            session.subtree_max_modified_unix_ms(
                r"\\?\C:\Repos\demo\",
                &[".git", "target"],
                &scope
            )?,
            Some(2_500)
        );
        // Without excluding `target`, the overlay build artifact wins over `.git` excluded.
        assert_eq!(
            session.subtree_max_modified_unix_ms(r"C:\Repos\demo", &[".git"], &scope)?,
            Some(50_000)
        );
        Ok(())
    })
}
