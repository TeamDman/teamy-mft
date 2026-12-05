use super::*;

#[cfg(windows)]
#[test]
#[ignore = "requires NTFS journal access, elevation, and a full-drive MFT sync"]
fn live_refresh_observes_new_file_after_base_sync() -> eyre::Result<()> {
    CancellationToken::new().with_scope(|scope| {
        let scope_dir = tempfile::tempdir()?;
        let cache_dir = tempfile::tempdir()?;
        let drive_letter = drive_letter_from_path(scope_dir.path());
        let needle = format!("__teamy_mft_live_refresh_{}__", current_unix_ms());
        let created_path = scope_dir.path().join(format!("{needle}.txt"));
        let cancel = scope.clone();

        let request = SyncRequest {
            sync_dir: cache_dir.path().to_path_buf(),
            drive_letters: vec![drive_letter],
            if_exists: IfExistsOutputBehaviour::Overwrite,
            parallel: 1.into(),
            console_pid: None,
        };
        let runtime = Builder::new_current_thread().enable_all().build()?;
        runtime.block_on(request.execute(&cancel))?;

        let mut state = LiveDriveState::load(
            cache_dir.path(),
            DriveArtifactInfo::new(cache_dir.path(), drive_letter),
            &cancel,
        )?;
        let base_request = QueryPlan {
            r#in: vec![scope_dir.path().to_string_lossy().into_owned()],
            include_deleted: true,
            show_filtered: true,
            ..QueryPlan::new(needle.clone())
        };
        assert!(
            state
                .query(&base_request, &cancel)
                .map_err(|error| eyre::eyre!(error.message.clone()))?
                .is_empty()
        );

        std::fs::write(&created_path, b"hello from live refresh")?;
        std::thread::sleep(Duration::from_millis(250));
        state.refresh(&cancel)?;
        let rows = state
            .query(&base_request, &cancel)
            .map_err(|error| eyre::eyre!(error.message.clone()))?;
        assert!(
            rows.iter().any(|row| row
                .path
                .as_str()
                .eq_ignore_ascii_case(&created_path.to_string_lossy())),
            "expected query to include {}, rows were {:?}",
            created_path.display(),
            rows
        );

        Ok(())
    })
}
