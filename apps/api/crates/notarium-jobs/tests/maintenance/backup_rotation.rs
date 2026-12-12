use super::*;
use notarium_core::{
    DomainError,
    error::{PortError, ValidationReason},
};
use sqlx::PgConnection;

// Each fixture starts with a root revision and no command, then creates
// notes with distinct bodies. Leave its history and rooms intact.
pub(super) async fn check(
    canonical: &CanonicalStore,
    control: &ControlBackup,
    root: &DataRoot,
    mut pg: Option<&mut PgConnection>,
    notes: u64,
) {
    let options = if let Some(db) = pg.as_deref_mut() {
        sqlx::query("SET search_path = v1_canonical")
            .execute(db)
            .await
            .unwrap();
        BackupOptions::default()
    } else {
        sqlite_backup_options()
    };
    let path = root.root().join("unrestorable.zip");
    let cases: &[_] = if notes == 0 {
        &[
            (
                "UPDATE spaces SET active_epoch=9223372036854775807",
                "UPDATE spaces SET active_epoch=1",
                true,
            ),
            (
                "INSERT INTO archive_privacy SELECT space_id,9223372036854775807 FROM spaces",
                "DELETE FROM archive_privacy",
                true,
            ),
            (
                "UPDATE spaces SET last_seq=5",
                "UPDATE spaces SET last_seq=0",
                false,
            ),
        ]
    } else {
        &[(
            "INSERT INTO collab_sessions(space_id,note_id,lease_epoch,lineage_epoch,
                 carrier_rev_id,room_state,owner_id,updated_seq)
             SELECT space_id,note_id,9223372036854775807,1,head_rev_id,'active',
                 'rotation-check',updated_seq FROM note_heads LIMIT 1",
            "DELETE FROM collab_sessions WHERE owner_id='rotation-check'",
            true,
        )]
    };
    for &(change, undo, valid_live) in cases {
        update(root, pg.as_deref_mut(), change).await;
        let error = run_backup(
            authority(ServicePurpose::Backup),
            canonical,
            control,
            &path,
            options.clone(),
        )
        .await
        .unwrap_err();
        assert!(
            matches!(&error, PortError::Domain(DomainError::ValidationFailed { diagnostic })
            if diagnostic.reason == ValidationReason::InvalidArchive),
            "{change}: {error:?}"
        );
        assert!(!path.exists());
        assert_eq!(
            canonical
                .execute_diagnostic_read_sql_for_test(None, "SELECT count(*) FROM backup_holds")
                .await
                .unwrap(),
            0,
        );
        assert!(paired_load::artifact_files(&root.staging().join("control")).is_empty());
        if valid_live {
            let report = run_fsck(
                authority(ServicePurpose::Fsck),
                FsckInput::Live { canonical, control },
                &root.keyring(),
                options.clone(),
            )
            .await
            .unwrap();
            assert_eq!(
                (report.spaces, report.revisions, report.blobs),
                (1, 1 + notes, notes)
            );
        }
        update(root, pg.as_deref_mut(), undo).await;
    }
    if let Some(db) = pg {
        sqlx::query("RESET search_path").execute(db).await.unwrap();
    }
}

async fn update(root: &DataRoot, pg: Option<&mut PgConnection>, sql: &'static str) {
    if let Some(db) = pg {
        assert_eq!(
            sqlx::query(sql).execute(db).await.unwrap().rows_affected(),
            1
        );
    } else {
        let db = rusqlite::Connection::open(root.canonical()).unwrap();
        assert_eq!(db.execute(sql, []).unwrap(), 1);
    }
}
