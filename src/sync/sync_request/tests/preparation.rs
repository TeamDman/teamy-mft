use super::*;

#[test]
fn preparation_preserves_skip_overwrite_and_abort_behavior() -> eyre::Result<()> {
    for (mft_exists, index_exists) in [(false, false), (true, false), (false, true), (true, true)] {
        let temp = tempfile::tempdir()?;
        let paths = DriveArtifactInfo::new(temp.path(), DriveLetter::C);
        if mft_exists {
            std::fs::write(&paths.mft_path, b"MFT")?;
        }
        if index_exists {
            std::fs::write(&paths.base_index_path, b"base")?;
        }
        for policy in [
            IfExistsOutputBehaviour::Skip,
            IfExistsOutputBehaviour::Overwrite,
            IfExistsOutputBehaviour::Abort,
        ] {
            let request = SyncRequest {
                sync_dir: temp.path().to_path_buf(),
                drive_letters: vec![DriveLetter::C],
                if_exists: policy,
                parallel: 1.into(),
                console_pid: None,
            };
            let result = request.prepare();
            if policy == IfExistsOutputBehaviour::Abort && (mft_exists || index_exists) {
                let error = result.unwrap_err();
                assert!(error.to_string().contains("Aborting sync"));
            } else {
                let work = result?;
                let expected_decision = match (policy, mft_exists, index_exists) {
                    (IfExistsOutputBehaviour::Skip, _, true) => SyncDecision::Skip,
                    (IfExistsOutputBehaviour::Skip, true, false) => SyncDecision::Index,
                    _ => SyncDecision::MftAndIndex,
                };
                assert_eq!(work[&DriveLetter::C].1, expected_decision);
                assert_eq!(work[&DriveLetter::C].0, paths);
            }
        }
        if mft_exists {
            assert_eq!(std::fs::read(&paths.mft_path)?, b"MFT");
        }
        if index_exists {
            assert_eq!(std::fs::read(&paths.base_index_path)?, b"base");
        }
    }
    Ok(())
}

#[test]
fn mixed_drive_decisions_keep_artifacts_attached_and_skips_visible() -> eyre::Result<()> {
    let temp = tempfile::tempdir()?;
    let cached_mft = DriveArtifactInfo::new(temp.path(), DriveLetter::C);
    let retained_index = DriveArtifactInfo::new(temp.path(), DriveLetter::D);
    let retained_snapshot = DriveArtifactInfo::new(temp.path(), DriveLetter::E);
    std::fs::write(&cached_mft.mft_path, b"cached MFT")?;
    std::fs::write(&retained_index.base_index_path, b"retained index")?;
    std::fs::write(&retained_snapshot.mft_path, b"retained MFT")?;
    std::fs::write(&retained_snapshot.base_index_path, b"retained index")?;

    let request = SyncRequest {
        sync_dir: temp.path().to_path_buf(),
        drive_letters: vec![
            DriveLetter::G,
            DriveLetter::E,
            DriveLetter::C,
            DriveLetter::D,
            DriveLetter::C,
        ],
        if_exists: IfExistsOutputBehaviour::Skip,
        parallel: 1.into(),
        console_pid: None,
    };
    let work = request.prepare()?;

    assert_eq!(
        work.iter()
            .map(|(&drive, (_, decision))| (drive, *decision))
            .collect::<Vec<_>>(),
        [
            (DriveLetter::C, SyncDecision::Index),
            (DriveLetter::D, SyncDecision::Skip),
            (DriveLetter::E, SyncDecision::Skip),
            (DriveLetter::G, SyncDecision::MftAndIndex),
        ]
    );
    for (&drive, (info, _)) in &work {
        assert_eq!(drive, info.drive_letter);
        assert_eq!(*info, DriveArtifactInfo::new(temp.path(), drive));
    }
    assert!(!work[&DriveLetter::G].0.mft_path.exists());
    assert!(!work[&DriveLetter::D].0.mft_path.exists());
    Ok(())
}
