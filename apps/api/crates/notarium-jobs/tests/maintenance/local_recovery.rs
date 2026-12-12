use std::os::unix::fs::MetadataExt;

use super::*;
use notarium_core::{
    DomainError,
    error::{PortError, ValidationReason},
};
use notarium_jobs::RestoreReport;

fn identity(path: &Path) -> serde_json::Value {
    let metadata = fs::metadata(path).unwrap();
    serde_json::json!({"device": metadata.dev(), "inode": metadata.ino()})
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
        "phase": {"name": "Install", "directory": identity(stage.root()), "components": components}
    });
    let key = blake3::hash(root.root().file_name().unwrap().as_encoded_bytes());
    let parent = root.root().parent().unwrap();
    let pending = parent.join(format!(".notarium-restore-{key}.json"));
    fs::write(&pending, serde_json::to_vec(&journal).unwrap()).unwrap();
    pending
}

pub(super) async fn interrupted_install(
    root: &DataRoot,
    source: &DataRoot,
    archive: &Path,
    report: &RestoreReport,
    publication: &str,
    existing: bool,
) {
    // Reconstruct the durable state immediately before publishing either the
    // manifest link in a guarded root or the entire directory by rename.
    let parent = root.root().parent().unwrap();
    let name = codec::new_prefixed_hex_id(".notarium-restore-generation-").unwrap();
    let stage = DataRoot::new(parent.join(name));
    let (data, keyring) = if existing {
        fs::create_dir(stage.root()).unwrap();
        fs::write(stage.restore_guard(), report.archive_digest.to_hex()).unwrap();
        fs::hard_link(stage.restore_guard(), root.restore_guard()).unwrap();
        fs::rename(root.manifest(), stage.manifest()).unwrap();
        (
            root,
            RestoreKeyring::ProvisionDefault {
                separately_saved: source.keyring(),
            },
        )
    } else {
        fs::rename(root.root(), stage.root()).unwrap();
        (&stage, RestoreKeyring::External(source.keyring()))
    };
    let journal = write_install_journal(root, &stage, report, existing);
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
    let mut unexpected = vec![stage.migration_journal(), backups.join("foreign")];
    if existing {
        unexpected.push(root.migration_journal());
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
    let mut files = vec![
        data.blob(&report.histories[0].scope.space_id, publication),
        data.root().join("blobs/.pairing.json"),
    ];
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
    // Drop a superseded thread revision. No head, cut, or blob owner changes.
    let intact = fs::read(data.canonical()).unwrap();
    let deleted = rusqlite::Connection::open(data.canonical())
        .unwrap()
        .execute(
            "DELETE FROM revisions WHERE rowid=(
               SELECT r.rowid FROM revisions r JOIN chat_threads t
                 ON t.space_id=r.space_id AND t.thread_id=r.entity_key
               WHERE r.entity_type='thread' AND r.rev_id<>t.head_rev_id LIMIT 1)",
            [],
        )
        .unwrap();
    assert_eq!(deleted, 1);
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
        let blob = data.blob(&report.histories[0].scope.space_id, publication);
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
    assert!(root.manifest().exists());
    assert!(!root.restore_guard().exists());
    assert!(!journal.exists());
    assert!(!stage.root().exists());
}
