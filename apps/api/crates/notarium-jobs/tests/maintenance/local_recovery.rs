use std::os::unix::fs::MetadataExt;

use super::*;
use notarium_core::{
    DomainError,
    error::{CommitEffect, PortError, ValidationReason},
};
use notarium_jobs::RestoreReport;

fn identity(path: &Path) -> serde_json::Value {
    let metadata = fs::metadata(path).unwrap();
    serde_json::json!({"device": metadata.dev(), "inode": metadata.ino()})
}

fn write_private_file(path: &Path, data: &[u8]) {
    fs::write(path, data).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
    }
}

pub(super) fn write_install_journal(
    root: &DataRoot,
    stage: &DataRoot,
    report: &RestoreReport,
    existing: bool,
) -> PathBuf {
    let data = if existing { root } else { stage };
    let components: Vec<_> = ["v1", "blobs", "secret-keyring"]
        .into_iter()
        .filter(|name| existing || *name != "secret-keyring")
        .map(|name| (name, identity(&data.root().join(name))))
        .collect();
    let journal = serde_json::json!({
        "version": 1, "installation": report.installation, "digest": report.archive_digest,
        "existing": existing.then(|| identity(root.root())), "external_keyring": !existing,
        "histories": report.histories, "stage": stage.root().file_name().unwrap().to_str().unwrap(),
        "phase": {"name": "Install", "directory": identity(stage.root()), "components": components},
        "published_manifest": null
    });
    let key = blake3::hash(root.root().file_name().unwrap().as_encoded_bytes());
    let parent = root.root().parent().unwrap();
    let pending = parent.join(format!(".notarium-restore-{key}.json"));
    write_private_file(&pending, &serde_json::to_vec(&journal).unwrap());
    pending
}

fn prepare_install(
    root: &DataRoot,
    keys: &Path,
    report: &RestoreReport,
    existing: bool,
) -> (DataRoot, RestoreKeyring, PathBuf) {
    // Reconstruct the durable state immediately before publishing either the
    // manifest link in a guarded root or the entire directory by rename.
    let parent = root.root().parent().unwrap();
    let name = codec::new_prefixed_hex_id(".notarium-restore-generation-").unwrap();
    let stage = DataRoot::new(parent.join(name));
    let keyring = if existing {
        fs::create_dir(stage.root()).unwrap();
        fs::write(stage.restore_guard(), report.archive_digest.to_hex()).unwrap();
        fs::hard_link(stage.restore_guard(), root.restore_guard()).unwrap();
        fs::rename(root.manifest(), stage.manifest()).unwrap();
        RestoreKeyring::ProvisionDefault {
            separately_saved: keys.to_path_buf(),
        }
    } else {
        fs::rename(root.root(), stage.root()).unwrap();
        RestoreKeyring::External(keys.to_path_buf())
    };
    let journal = write_install_journal(root, &stage, report, existing);
    (stage, keyring, journal)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn creation_receipts_must_match_the_archive_and_unpublished_installation() {
    let scratch = Scratch::new();
    let source = DataRoot::new(scratch.0.join("source"));
    let (_, control, backup, store, runtime) = local_backup_fixture(&source).await;
    let (space, owner) = bootstrap_spaces(&store, &control).await;
    let change_space = |root: &DataRoot, sql: &str, old: &str, new: &str| {
        let db = rusqlite::Connection::open(root.canonical()).unwrap();
        let changed = db
            .execute(
                sql,
                rusqlite::named_params! { "$1": new, "$2": space.as_str(), "$3": old },
            )
            .unwrap();
        assert_eq!(changed, 1, "{sql}");
    };
    let archive = scratch.0.join("receipts.zip");
    run_backup(
        authority(ServicePurpose::Backup),
        &store,
        &backup,
        &archive,
        sqlite_backup_options(),
    )
    .await
    .unwrap();
    let receipt = |root: &DataRoot| -> String {
        rusqlite::Connection::open(root.control())
            .unwrap()
            .query_row(
                "SELECT canonical_receipt FROM control_operations WHERE target_space=?1",
                [space.as_str()],
                |row| row.get(0),
            )
            .unwrap()
    };
    let original = receipt(&source);
    let update = |db: &rusqlite::Connection, value: &str| {
        assert_eq!(
            db.execute(
                "UPDATE control_operations SET canonical_receipt=?1 WHERE target_space=?2",
                (value, space.as_str()),
            )
            .unwrap(),
            1
        );
    };
    let change = |db: &rusqlite::Connection, sql: &str| {
        assert_eq!(db.execute(sql, []).unwrap(), 1, "{sql}");
    };
    let restore = |input, root: &DataRoot, keyring| {
        run_restore(
            authority(ServicePurpose::Restore),
            input,
            RestoreTarget::Local {
                root: root.clone(),
                keyring,
            },
            sqlite_backup_options(),
        )
    };
    let parent = scratch.0.join("empty");
    fs::create_dir(&parent).unwrap();
    let reject = async |bytes: Cursor<Vec<u8>>, reason: ValidationReason| {
        assert!(matches!(
            restore(
                ArchiveInput::new(bytes).unwrap(),
                &DataRoot::new(parent.join("target")),
                RestoreKeyring::External(source.keyring()),
            ).await,
            Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
                if diagnostic.reason == reason
        ));
        assert_eq!(fs::read_dir(&parent).unwrap().count(), 0);
    };
    for (forged, reason) in invalid_receipts(&original) {
        let bytes =
            change_sqlite_archive(&archive, &scratch.0, "control", |db| update(db, &forged));
        reject(bytes, reason).await;
    }
    for (fault, _) in CREATION_FAULTS {
        let bytes = change_sqlite_archive(&archive, &scratch.0, "control", |db| change(db, fault));
        reject(bytes, ValidationReason::InvalidArchive).await;
    }

    // Consistent legacy 12-char installation_id across BOTH manifest.json and
    // control.sqlite (`v1_storage_epoch`) must be rejected by both `run_fsck`
    // and `run_restore` before creating any target directory or journal.
    let legacy_inst = "abcdefghijkl";
    let legacy_bytes = {
        let patched_control = change_sqlite_archive(&archive, &scratch.0, "control", |db| {
            assert_eq!(
                db.execute(
                    "UPDATE v1_storage_epoch SET installation_id=?1 WHERE singleton=1",
                    [legacy_inst],
                )
                .unwrap(),
                1
            );
        });
        let mut src = zip::ZipArchive::new(patched_control).unwrap();
        let read_entry = |z: &mut zip::ZipArchive<Cursor<Vec<u8>>>, name: &str| {
            let mut buf = Vec::new();
            z.by_name(name).unwrap().read_to_end(&mut buf).unwrap();
            buf
        };
        let mut manifest: serde_json::Value =
            serde_json::from_slice(&read_entry(&mut src, "manifest.json")).unwrap();
        manifest["installation"] = serde_json::Value::String(legacy_inst.into());
        let opts = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored)
            .large_file(true);
        let mut out = zip::ZipWriter::new(Cursor::new(Vec::new()));
        for (name, data) in [
            ("manifest.json", serde_json::to_vec(&manifest).unwrap()),
            ("db/control", read_entry(&mut src, "db/control")),
            ("db/canonical", read_entry(&mut src, "db/canonical")),
            ("cas/index", read_entry(&mut src, "cas/index")),
            ("cas/data", read_entry(&mut src, "cas/data")),
        ] {
            out.start_file(name, opts).unwrap();
            out.write_all(&data).unwrap();
        }
        out.finish().unwrap()
    };
    let fsck_err = run_fsck(
        authority(ServicePurpose::Fsck),
        FsckInput::Archive(ArchiveInput::new(Cursor::new(legacy_bytes.get_ref().clone())).unwrap()),
        &source.keyring(),
        sqlite_backup_options(),
    )
    .await
    .expect_err("run_fsck must reject archive with legacy 12-char installation_id");
    assert!(
        matches!(
            fsck_err,
            PortError::Domain(DomainError::ValidationFailed { ref diagnostic })
                if matches!(
                    diagnostic.reason,
                    ValidationReason::InvalidId | ValidationReason::InvalidArchive
                )
        ),
        "expected InvalidId/InvalidArchive from run_fsck on legacy installation_id, got {fsck_err:?}"
    );
    let restore_err = restore(
        ArchiveInput::new(legacy_bytes).unwrap(),
        &DataRoot::new(parent.join("target")),
        RestoreKeyring::External(source.keyring()),
    )
    .await
    .expect_err("run_restore must reject archive with legacy 12-char installation_id");
    assert!(
        matches!(
            restore_err,
            PortError::Domain(DomainError::ValidationFailed { ref diagnostic })
                if matches!(
                    diagnostic.reason,
                    ValidationReason::InvalidId | ValidationReason::InvalidArchive
                )
        ),
        "expected InvalidId/InvalidArchive from run_restore on legacy installation_id, got {restore_err:?}"
    );
    assert_eq!(
        fs::read_dir(&parent).unwrap().count(),
        0,
        "legacy installation_id archive must fail BEFORE creating any restore directory/journal"
    );

    for existing in [false, true] {
        let root = DataRoot::new(parent.join(if existing { "existing" } else { "absent" }));
        let keyring = if existing {
            fs::create_dir(root.root()).unwrap();
            RestoreKeyring::ProvisionDefault {
                separately_saved: source.keyring(),
            }
        } else {
            RestoreKeyring::External(source.keyring())
        };
        let result = restore(open(&archive), &root, keyring).await;
        if !LOCAL_RESTORE_SUPPORTED {
            assert_unsupported_local_restore(result, &root, existing);
            continue;
        }
        let report = result.unwrap();
        let rotated = receipt(&root);
        assert_ne!(rotated, original);
        let (stage, keyring, journal) =
            prepare_install(&root, &source.keyring(), &report, existing);
        let pending = if existing { &root } else { &stage };
        let reject_pending = async |reason: ValidationReason| {
            assert!(matches!(
                restore(open(&archive), &root, keyring.clone()).await,
                Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
                    if diagnostic.reason == reason
            ));
            assert!(journal.exists());
            assert!(!root.manifest().exists());
            assert_eq!(root.restore_guard().exists(), existing);
        };
        update(
            &rusqlite::Connection::open(pending.control()).unwrap(),
            &original,
        );
        reject_pending(ValidationReason::HistoryIncarnationMismatch).await;
        update(
            &rusqlite::Connection::open(pending.control()).unwrap(),
            &rotated,
        );
        let intact = fs::read(pending.control()).unwrap();
        for (fault, _) in CREATION_FAULTS {
            change(
                &rusqlite::Connection::open(pending.control()).unwrap(),
                fault,
            );
            reject_pending(ValidationReason::InvalidArchive).await;
            fs::write(pending.control(), &intact).unwrap();
        }
        for (sql, original, changed) in personal_space_faults(&owner) {
            change_space(pending, sql, &original, &changed);
            reject_pending(ValidationReason::InvalidArchive).await;
            change_space(pending, sql, &changed, &original);
        }
        let resumed = restore(open(&archive), &root, keyring).await.unwrap();
        assert_eq!(resumed.histories, report.histories);
        assert_eq!(receipt(&root), rotated);
        if !existing {
            Box::pin(check_restored_backup_pair(
                &backup,
                &resumed,
                RestoreTarget::Local {
                    root,
                    keyring: RestoreKeyring::External(source.keyring()),
                },
                &scratch.0,
            ))
            .await;
        }
    }
    let invalid = scratch.0.join("invalid-space.zip");
    for (sql, original, changed) in personal_space_faults(&owner) {
        change_space(&source, sql, &original, &changed);
        Box::pin(reject_mismatched_space(
            &store,
            &backup,
            &invalid,
            &source.keyring(),
            sqlite_backup_options(),
        ))
        .await;
        change_space(&source, sql, &changed, &original);
    }
    let db = rusqlite::Connection::open(source.control()).unwrap();
    db.execute_batch(SAVE_CREATION_ROWS).unwrap();
    for (fault, repair) in CREATION_FAULTS {
        change(&db, fault);
        assert!(
            matches!(
                run_fsck(
                    authority(ServicePurpose::Fsck),
                    FsckInput::Live {
                        canonical: &store,
                        control: &backup,
                    },
                    &source.keyring(),
                    sqlite_backup_options(),
                )
                .await,
                Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
                    if diagnostic.reason == ValidationReason::InvalidArchive
            ),
            "{fault}"
        );
        change(&db, repair);
    }
    change(&db, EXPIRE_CREATION_COMMAND);
    drop(db);
    Box::pin(capture_verified_archive(
        &store,
        &backup,
        &scratch.0.join("expired-command.zip"),
        &RestoreTarget::Local {
            root: source.clone(),
            keyring: RestoreKeyring::External(source.keyring()),
        },
    ))
    .await;
    drop(backup);
    control.close().await;
    runtime.shutdown().await.unwrap();
}

pub(super) async fn resumed_model_bodies(
    archive: &Path,
    target: &RestoreTarget,
    report: &RestoreReport,
) {
    let RestoreTarget::Local {
        root,
        keyring: RestoreKeyring::External(keys),
    } = target
    else {
        return;
    };
    let (stage, _, journal) = prepare_install(root, keys, report, false);
    let model = ability_history::ModelFixture::Sqlite(stage.canonical());
    let retry = || {
        run_restore(
            authority(ServicePurpose::Restore),
            open(archive),
            target.clone(),
            sqlite_backup_options(),
        )
    };
    // The digest still matches the archived plain reply. Only the format
    // selected by the database changed while publication was interrupted.
    model.set_format(0, 1).await;
    assert!(retry().await.is_err());
    assert!(journal.exists());
    assert!(!root.root().exists());
    model.set_format(1, 0).await;
    assert_eq!(retry().await.unwrap().histories, report.histories);
    assert!(!journal.exists());
}

pub(super) async fn interrupted_install(
    root: &DataRoot,
    source: &DataRoot,
    archive: &Path,
    report: &RestoreReport,
    publication: &str,
    existing: bool,
) {
    let parent = root.root().parent().unwrap();
    let (stage, keyring, journal) = prepare_install(root, &source.keyring(), report, existing);
    let install_journal = fs::read(&journal).unwrap();
    let data = if existing { root } else { &stage };
    let retry = || {
        run_restore(
            authority(ServicePurpose::Restore),
            open(archive),
            RestoreTarget::Local {
                root: root.clone(),
                keyring: keyring.clone(),
            },
            sqlite_backup_options(),
        )
    };
    // Both installation paths persist explicit null identities. An incomplete
    // journal must fail before replay can publish or discard any component.
    let mut incomplete: serde_json::Value = serde_json::from_slice(&install_journal).unwrap();
    assert_eq!(
        incomplete
            .as_object_mut()
            .unwrap()
            .remove("published_manifest"),
        Some(serde_json::Value::Null)
    );
    let incomplete = serde_json::to_vec(&incomplete).unwrap();
    write_private_file(&journal, &incomplete);
    assert!(matches!(
        retry().await,
        Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
            if diagnostic.reason == ValidationReason::InvalidState
    ));
    assert_eq!(fs::read(&journal).unwrap(), incomplete);
    assert!(!root.manifest().exists());
    assert_eq!(root.restore_guard().exists(), existing);
    write_private_file(&journal, &install_journal);

    let expected = fs::read(stage.manifest()).unwrap();
    let mut stale: notarium_core::epoch::EpochManifestV1 =
        serde_json::from_slice(&expected).unwrap();
    stale.receipt_sha256 = Some(ContentDigest::from_bytes([7; 32]));
    let stale = serde_json::to_vec(&stale).unwrap();
    fs::write(stage.manifest(), &stale).unwrap();
    assert!(retry().await.is_err());
    assert!(journal.exists());
    assert!(!root.manifest().exists());
    assert_eq!(root.restore_guard().exists(), existing);
    fs::write(stage.manifest(), &expected).unwrap();

    let backups = stage.staging().join("backups");
    fs::create_dir_all(&backups).unwrap();
    let space = &report.histories[0].scope.space_id;
    let blob = data.blob(space, publication);
    let blobs = data.root().join("blobs");
    let extra_blob = (0..65536)
        .map(|n| data.blob(space, &format!("pub_{n:032x}")))
        .find(|path| path.parent() == blob.parent() && !path.exists())
        .unwrap();
    let external_file = source.keyring().join("operator.txt");
    let mut unexpected = vec![
        stage.migration_journal(),
        backups.join("foreign"),
        data.active_projection_generation(),
        blobs.join(".staging/foreign"),
        extra_blob,
    ];
    if existing {
        unexpected.push(root.migration_journal());
        unexpected.push(data.keyring().join("foreign"));
        unexpected.push(data.keyring().join("keys/foreign.json"));
    } else {
        fs::write(&external_file, b"external").unwrap();
    }
    for path in unexpected {
        fs::write(&path, b"preserve").unwrap();
        assert!(retry().await.is_err(), "published with {path:?}");
        assert_eq!(fs::read(&path).unwrap(), b"preserve");
        assert!(journal.exists());
        assert!(!root.manifest().exists());
        assert_eq!(root.restore_guard().exists(), existing);
        fs::remove_file(path).unwrap();
    }
    let empty_shard = (0..256)
        .map(|n| blobs.join(space.as_str()).join(format!("{n:02x}")))
        .find(|path| !path.exists())
        .unwrap();
    for path in [
        empty_shard,
        blobs.join(SpaceId::from_bytes([97; 16]).as_str()),
    ] {
        fs::create_dir(&path).unwrap();
        assert!(retry().await.is_err(), "published with empty {path:?}");
        assert!(journal.exists());
        assert!(!root.manifest().exists());
        assert_eq!(root.restore_guard().exists(), existing);
        fs::remove_dir(path).unwrap();
    }

    // An empty directory behind a link is not part of this generation.
    let staging = blobs.join(".staging");
    let saved = parent.join("saved-staging");
    fs::rename(&staging, &saved).unwrap();
    std::os::unix::fs::symlink(&saved, &staging).unwrap();
    assert!(retry().await.is_err());
    assert_eq!(fs::read_link(&staging).unwrap(), saved);
    assert!(journal.exists());
    assert!(!root.manifest().exists());
    assert_eq!(root.restore_guard().exists(), existing);
    fs::remove_file(&staging).unwrap();
    fs::rename(saved, staging).unwrap();

    let mut files = vec![blob.clone(), blobs.join(".pairing.json")];
    if existing {
        files.push(data.keyring().join("active.json"));
    }
    let missing = parent.join("missing");
    for file in files {
        fs::rename(&file, &missing).unwrap();
        assert!(retry().await.is_err(), "published with missing {file:?}");
        assert!(journal.exists());
        assert!(!root.manifest().exists());
        assert_eq!(root.restore_guard().exists(), existing);
        fs::rename(&missing, file).unwrap();
    }

    // A pending generation must have rotated its writer exactly once,
    // even if the new history and every visible sequence are correct.
    let adjust_epoch = |delta: i64| {
        assert_eq!(
            rusqlite::Connection::open(data.canonical())
                .unwrap()
                .execute(
                    "UPDATE spaces SET active_epoch=active_epoch+?1 WHERE space_id=?2",
                    (delta, space.as_str())
                )
                .unwrap(),
            1
        );
    };
    for delta in [-1, 1] {
        adjust_epoch(delta);
        assert!(retry().await.is_err());
        assert!(journal.exists());
        assert!(!root.manifest().exists());
        adjust_epoch(-delta);
    }

    // Neither SQL length may drift from the restored frame, even when both
    // rows agree with each other. Keep the file and all ownership intact.
    let adjust_sizes = |publication_delta: i64, catalog_delta: i64| {
        let db = rusqlite::Connection::open(data.canonical()).unwrap();
        assert_eq!(
            db.execute(
                "UPDATE blob_publications SET compressed_size=compressed_size+?1
                 WHERE publication_id=?2 AND state='active'",
                (publication_delta, publication),
            )
            .unwrap(),
            1
        );
        assert_eq!(
            db.execute(
                "UPDATE blob_catalog SET compressed_size=compressed_size+?1
                 WHERE current_publication_id=?2",
                (catalog_delta, publication),
            )
            .unwrap(),
            1
        );
    };
    for (published, catalog) in [(1, 0), (0, 1), (1, 1)] {
        adjust_sizes(published, catalog);
        assert!(matches!(
            retry().await,
            Err(PortError::Domain(DomainError::ValidationFailed { .. }))
        ));
        assert_eq!(fs::read(&journal).unwrap(), install_journal);
        assert!(!root.manifest().exists());
        assert_eq!(root.restore_guard().exists(), existing);
        adjust_sizes(-published, -catalog);
    }

    // Drop a superseded thread revision. No head, cut, or blob owner changes.
    // First, leaving a dangling parent_rev_id chain must be caught by fsck as InvalidArchive.
    // Next, splicing the successor's parent_rev_id leaves an internally valid chain whose
    // revision count still disagrees with the archive report (InvalidDigest).
    let intact = fs::read(data.canonical()).unwrap();
    let (space_id, rev_id, parent_rev_id): (String, String, Option<String>) = {
        let conn = rusqlite::Connection::open(data.canonical()).unwrap();
        let row = conn
            .query_row(
                "SELECT r.space_id, r.rev_id, r.parent_rev_id FROM revisions r JOIN chat_threads t
                   ON t.space_id=r.space_id AND t.thread_id=r.entity_key
                 WHERE r.entity_type='thread' AND r.space_seq>t.created_seq AND r.rev_id<>t.head_rev_id LIMIT 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        let deleted = conn
            .execute(
                "DELETE FROM revisions WHERE space_id=?1 AND rev_id=?2",
                (&row.0, &row.1),
            )
            .unwrap();
        assert_eq!(deleted, 1);
        row
    };
    assert!(matches!(
        retry().await,
        Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
            if diagnostic.reason == ValidationReason::InvalidArchive
    ));
    let spliced = rusqlite::Connection::open(data.canonical())
        .unwrap()
        .execute(
            "UPDATE revisions SET parent_rev_id=?1 WHERE space_id=?2 AND parent_rev_id=?3",
            (&parent_rev_id, &space_id, &rev_id),
        )
        .unwrap();
    assert_eq!(spliced, 1);
    assert!(matches!(
        retry().await,
        Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
            if diagnostic.reason == ValidationReason::InvalidDigest
    ));
    assert!(journal.exists());
    assert!(!root.manifest().exists());
    assert_eq!(root.restore_guard().exists(), existing);
    fs::write(data.canonical(), intact).unwrap();
    if existing {
        // Even after the manifest link, the guard still protects an
        // unpublished installation. Its Space cut alone cannot prove that
        // the retained owners or their on-disk contents survived.
        fs::hard_link(stage.manifest(), root.manifest()).unwrap();
        fs::write(stage.manifest(), stale).unwrap();
        assert!(retry().await.is_err());
        assert!(root.restore_guard().exists());
        fs::write(stage.manifest(), expected).unwrap();
        let mut bytes = fs::read(&blob).unwrap();
        bytes[0] ^= 1;
        fs::write(&blob, &bytes).unwrap();
        assert!(retry().await.is_err());
        assert!(root.restore_guard().exists());
        bytes[0] ^= 1;
        fs::write(&blob, bytes).unwrap();

        let adjust = |delta| {
            rusqlite::Connection::open(data.canonical())
                .unwrap()
                .execute("UPDATE blob_catalog SET ref_count=ref_count+?1", [delta])
                .unwrap();
        };
        adjust(1);
        assert!(retry().await.is_err());
        assert!(root.restore_guard().exists());
        adjust(-1);
    }
    let result = retry().await.unwrap();
    assert_eq!(result.histories, report.histories);
    assert!(!journal.exists());
    if existing {
        // A crash after removing the guard can leave the linked manifest
        // and the Install journal in place.
        fs::create_dir(stage.root()).unwrap();
        fs::hard_link(root.manifest(), stage.manifest()).unwrap();
        fs::write(stage.restore_guard(), report.archive_digest.to_hex()).unwrap();
        assert_eq!(write_install_journal(root, &stage, report, true), journal);
    } else {
        // Simulate a crash after the directory rename, before journal removal.
        // The root still matches even if a component has been moved or replaced.
        write_private_file(&journal, &install_journal);
        let installed = root.root().join("blobs");
        let saved = parent.join("saved-blobs");
        fs::rename(&installed, &saved).unwrap();
        assert!(retry().await.is_err());
        assert_eq!(fs::read(&journal).unwrap(), install_journal);
        fs::create_dir(&installed).unwrap();
        assert!(retry().await.is_err());
        assert_eq!(fs::read(&journal).unwrap(), install_journal);
        fs::remove_dir(&installed).unwrap();
        fs::rename(saved, &installed).unwrap();
        let guard = report.archive_digest.to_hex();
        fs::write(root.restore_guard(), &guard).unwrap();
        assert!(retry().await.is_err());
        assert_eq!(fs::read(&journal).unwrap(), install_journal);
        assert_eq!(fs::read_to_string(root.restore_guard()).unwrap(), guard);
        fs::remove_file(root.restore_guard()).unwrap();
    }

    // Keep component inodes and history intact. Neither publication path
    // may acknowledge databases that cannot reopen together.
    let published = fs::read(&journal).unwrap();
    let other = InstallationId::from_bytes([27; 16]);
    let canonical = root.canonical();
    let control = root.control();
    let pristine = fs::read(&canonical).unwrap();
    rusqlite::Connection::open(&canonical)
        .unwrap()
        .execute_batch("DROP INDEX idx_folder_heads_parent_lifecycle")
        .unwrap();
    assert!(
        matches!(retry().await, Err(PortError::Unavailable(failure)) if failure.effect() == CommitEffect::Unknown)
    );
    assert_eq!(fs::read(&journal).unwrap(), published);
    fs::write(&canonical, pristine).unwrap();
    for (database, change) in [
        (
            &canonical,
            format!("UPDATE spaces SET active_epoch=active_epoch-1 WHERE space_id='{space}'"),
        ),
        (
            &canonical,
            format!("UPDATE schema_meta SET installation_id='{other}'"),
        ),
        (
            &canonical,
            "UPDATE schema_meta SET migration_state='migrating'".into(),
        ),
        (&canonical, "UPDATE schema_meta SET epoch_version=2".into()),
        (&canonical, "UPDATE schema_meta SET schema_version=2".into()),
        (
            &canonical,
            "UPDATE schema_meta SET manifest_checksum=zeroblob(32)".into(),
        ),
        (
            &canonical,
            "UPDATE schema_meta SET initialized_at_sec=initialized_at_sec+1".into(),
        ),
        (
            &control,
            format!("UPDATE v1_storage_epoch SET installation_id='{other}'"),
        ),
        (
            &control,
            "UPDATE v1_storage_epoch SET state='migrating'".into(),
        ),
        (
            &control,
            "UPDATE v1_storage_epoch SET epoch_version=2".into(),
        ),
        (
            &control,
            "UPDATE _sqlx_migrations SET checksum=zeroblob(48) WHERE version=1".into(),
        ),
        (
            &control,
            "UPDATE secret_keyring SET generation=generation+1 WHERE state='active'".into(),
        ),
    ] {
        let pristine = fs::read(database).unwrap();
        assert_eq!(
            rusqlite::Connection::open(database)
                .unwrap()
                .execute(&change, [])
                .unwrap(),
            1
        );
        assert!(
            matches!(
                retry().await,
                Err(PortError::Unavailable(failure)) if failure.effect() == CommitEffect::Unknown
            ),
            "{change}"
        );
        assert_eq!(fs::read(&journal).unwrap(), published);
        fs::write(database, pristine).unwrap();
    }

    // A real command committed after publication must survive replay.
    let (store, runtime) = CanonicalRuntime::open(CanonicalConfig::local_default(
        report.installation.clone(),
        root.clone(),
    ))
    .await
    .unwrap();
    let before = store.read_space(space).await.unwrap();
    held_export(&store, &before.scope, &before.owner)
        .await
        .release()
        .await
        .unwrap();
    let advanced = store.read_space(space).await.unwrap().last_seq;
    assert!(advanced > report.histories[0].after);
    runtime.shutdown().await.unwrap();
    let live = root.active_projection_generation().with_extension("lock");
    fs::write(&live, b"").unwrap();
    let lock_id = identity(&live);
    let replayed = retry().await.unwrap();
    assert_eq!(replayed.histories, report.histories);
    assert_eq!(replayed.installation, report.installation);
    let seq: i64 = rusqlite::Connection::open(&canonical)
        .unwrap()
        .query_row(
            "SELECT last_seq FROM spaces WHERE space_id=?1",
            [space.as_str()],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(seq, advanced.get() as i64);
    assert!(root.blob(space, publication).is_file());
    assert_eq!(identity(&live), lock_id);
    fs::remove_file(live).unwrap();
    if !existing {
        assert_eq!(fs::read(&external_file).unwrap(), b"external");
        fs::remove_file(external_file).unwrap();
    }
    assert!(root.manifest().exists());
    assert!(!root.restore_guard().exists());
    assert!(!journal.exists());
    assert!(!stage.root().exists());
}
