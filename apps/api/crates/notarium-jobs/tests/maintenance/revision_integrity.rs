use super::{
    authority, change_note_metadata, change_sqlite_archive, repackage_database,
    sqlite_backup_options, stale_carrier,
};
use notarium_canonical::{
    backup::{PG_SLICE_MAX_BYTES, PostgresSpoolValue, scan_postgres_spool_v1},
    codec::{RevisionMetadataEnvelope, RevisionMetadataPayload},
    schema::manifest::CANONICAL_TABLES,
};
use notarium_core::{
    DomainError,
    auth::{TAINT_EXTERNAL_SPACE, TAINT_SECRET_CONTENT},
    error::{PortError, ValidationReason},
    ids::{FolderId, RevisionId},
    ports::ServicePurpose,
};
use notarium_jobs::{ArchiveInput, BackupOptions, FsckInput, run_fsck};
use std::{io::Cursor, path::Path};

pub(super) fn foreign_folder_owner(bytes: &[u8]) -> Vec<u8> {
    let mut envelope = RevisionMetadataEnvelope::decode(bytes).unwrap();
    let RevisionMetadataPayload::Folder(folder) = &mut envelope.payload else {
        panic!("expected a folder revision");
    };
    folder.folder_id = FolderId::from_bytes([0x91; 16]);
    envelope.encode().unwrap()
}

#[derive(Clone, Copy, Debug)]
pub(super) enum RevisionFault {
    NoteCarrier,
    MissingRoot,
    MalformedFolder,
    ForeignFolderOwner,
    FutureVisibility,
}

impl RevisionFault {
    pub(super) fn reason(self) -> ValidationReason {
        match self {
            Self::NoteCarrier => ValidationReason::InvalidDigest,
            _ => ValidationReason::InvalidArchive,
        }
    }

    pub(super) fn postgres_archive(self, path: &Path, note_metadata: &[u8]) -> Cursor<Vec<u8>> {
        use PostgresSpoolValue::{Bytes, Int, Text};
        change_postgres_revisions(path, |rows| {
            // This space began at sequence zero, before any user command.
            let root = rows
                .iter()
                .position(|row| matches!(&row[3], Text(kind) if kind == "folder"))
                .unwrap();
            assert_eq!(rows[root][5..7], [Int(0), Int(0)]);
            match self {
                Self::NoteCarrier => {
                    let row = rows
                        .iter_mut()
                        .find(|row| matches!(&row[11], Bytes(value) if value == note_metadata))
                        .unwrap();
                    row[11] = Bytes(change_note_metadata(note_metadata, stale_carrier));
                }
                Self::MissingRoot => {
                    rows.remove(root);
                }
                Self::MalformedFolder => rows[root][11] = Bytes(vec![0xc1]),
                Self::ForeignFolderOwner => {
                    let Bytes(metadata) = &rows[root][11] else {
                        panic!("expected folder metadata")
                    };
                    rows[root][11] = Bytes(foreign_folder_owner(metadata));
                }
                Self::FutureVisibility => rows[root][6] = Int(i64::MAX),
            }
        })
    }
}

pub(super) fn change_postgres_revisions(
    path: &Path,
    change: impl FnOnce(&mut Vec<Vec<PostgresSpoolValue>>),
) -> Cursor<Vec<u8>> {
    repackage_database(path, "canonical", |spool| {
        change_table(spool, "revisions", change);
    })
}

pub(super) fn change_table(
    spool: &mut Vec<u8>,
    name: &str,
    change: impl FnOnce(&mut Vec<Vec<PostgresSpoolValue>>),
) {
    let columns = CANONICAL_TABLES
        .iter()
        .find(|table| table.name == name)
        .unwrap()
        .columns
        .len();
    let mut header = (name.len() as u16).to_be_bytes().to_vec();
    header.extend_from_slice(name.as_bytes());
    header.extend_from_slice(&(columns as u16).to_be_bytes());
    let offset = spool
        .windows(header.len())
        .position(|v| v == header)
        .unwrap()
        + header.len();
    let mut rows = table_rows(spool, name);
    let original = encode_rows(&rows);
    assert_eq!(&spool[offset..offset + original.len()], original);
    change(&mut rows);
    spool.splice(offset..offset + original.len(), encode_rows(&rows));
    let body_len = spool.len() - 32;
    let (body, trailer) = spool.split_at_mut(body_len);
    trailer.copy_from_slice(blake3::hash(body).as_bytes());
    // The scanner replaces streamed snapshot bytes with their digest.
    let decoded = table_rows(spool, name);
    if name != "collab_sessions" {
        assert_eq!(decoded, rows);
    }
}

pub(super) fn table_rows(spool: &[u8], name: &str) -> Vec<Vec<PostgresSpoolValue>> {
    let mut rows = Vec::new();
    scan_postgres_spool_v1(
        spool,
        spool.len() as u64,
        spool.len() as u64,
        BackupOptions::default().max_pg_row_bytes,
        |table, row| {
            if table.name == name {
                rows.push(row.to_vec());
            }
            Ok(())
        },
    )
    .unwrap();
    rows
}

// Replace only one table's framed rows and count. The production
// scanner verifies both the original byte representation and the modified spool.
fn encode_rows(rows: &[Vec<PostgresSpoolValue>]) -> Vec<u8> {
    let mut bytes = Vec::new();
    for row in rows {
        bytes.push(1);
        for value in row {
            bytes.push(u8::from(!matches!(value, PostgresSpoolValue::Null)));
            let data = match value {
                PostgresSpoolValue::Null => continue,
                PostgresSpoolValue::Int(number) => {
                    bytes.extend_from_slice(&number.to_be_bytes());
                    continue;
                }
                PostgresSpoolValue::Text(text) => text.as_bytes(),
                PostgresSpoolValue::Bytes(data) => data.as_slice(),
                PostgresSpoolValue::StreamedSnapshot(_) => {
                    panic!("cannot rewrite an already streamed checkpoint")
                }
            };
            bytes.extend_from_slice(&(data.len() as u64).to_be_bytes());
            for chunk in data.chunks(PG_SLICE_MAX_BYTES) {
                bytes.extend_from_slice(&(chunk.len() as u32).to_be_bytes());
                bytes.extend_from_slice(chunk);
            }
        }
    }
    bytes.push(0);
    bytes.extend_from_slice(&(rows.len() as u64).to_be_bytes());
    bytes
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum HistoryCase {
    MissingTip,
    OccupiedNext,
    LostTaint,
    ReplacedTaint,
    AddedTaint,
    EmptyHeadId(&'static str, &'static str),
    InvalidHeadTime(&'static str),
    FutureHeadSequence(&'static str, &'static str),
    EmptyCover,
    WrongCover,
    StaleCarrier,
    Fenced,
    FencedWithOwner,
    PurgedWithContent,
    SharedSnapshot,
    MissingRoom,
    WrongResource,
    WrongDigest,
    WrongRevision,
}

fn with_secret_taint(bytes: &[u8]) -> Vec<u8> {
    let mut envelope = RevisionMetadataEnvelope::decode(bytes).unwrap();
    let RevisionMetadataPayload::Thread(thread) = &mut envelope.payload else {
        panic!("expected a thread revision")
    };
    thread.taint_mask = TAINT_SECRET_CONTENT;
    thread.tainted = true;
    envelope.encode().unwrap()
}

impl HistoryCase {
    fn live_mask(self) -> i64 {
        i64::from(match self {
            Self::LostTaint => 0,
            Self::ReplacedTaint => TAINT_EXTERNAL_SPACE,
            Self::AddedTaint => TAINT_SECRET_CONTENT | TAINT_EXTERNAL_SPACE,
            _ => unreachable!(),
        })
    }

    fn sqlite(self, db: &rusqlite::Connection, carrier: &[u8]) {
        use HistoryCase::*;
        match self {
            MissingTip => db.execute_batch(
                "DELETE FROM chat_entry_note_refs; DELETE FROM chat_entries;
                 UPDATE chat_threads SET next_entry_seq=1;",
            ).unwrap(),
            OccupiedNext => db.execute_batch("UPDATE chat_threads SET next_entry_seq=1").unwrap(),
            LostTaint | ReplacedTaint | AddedTaint => {
                let bytes: Vec<u8> = db.query_row(
                    "SELECT metadata_msgpack FROM revisions WHERE rev_id=(SELECT head_rev_id FROM chat_threads)",
                    [], |row| row.get(0),
                ).unwrap();
                assert_eq!(db.execute(
                    "UPDATE revisions SET metadata_msgpack=?1 WHERE rev_id=(SELECT head_rev_id FROM chat_threads)",
                    [with_secret_taint(&bytes)],
                ).unwrap(), 1);
                assert_eq!(db.execute(
                    "UPDATE chat_threads SET ext_space_tainted_mask=?1", [self.live_mask()],
                ).unwrap(), 1);
            }
            EmptyHeadId(table, column) => db.execute_batch(&format!("UPDATE {table} SET {column}=''")).unwrap(),
            InvalidHeadTime(column) => assert!(db.execute(
                &format!("UPDATE note_heads SET {column}=?1"), [i64::MAX],
            ).unwrap() > 0),
            FutureHeadSequence(table, column) => assert!(db.execute(
                &format!("UPDATE {table} SET {column}=(SELECT last_seq+1 FROM spaces)"),
                [],
            ).unwrap() > 0),
            EmptyCover => db.execute_batch("UPDATE folder_heads SET cover_note_id=''").unwrap(),
            WrongCover => db.execute_batch(
                "UPDATE folder_heads SET cover_note_id=(SELECT note_id FROM note_heads LIMIT 1)",
            ).unwrap(),
            StaleCarrier => db.execute_batch(
                "UPDATE collab_sessions SET carrier_rev_id=(
                    SELECT head_rev_id FROM note_heads WHERE note_id<>collab_sessions.note_id LIMIT 1)",
            ).unwrap(),
            Fenced | FencedWithOwner => {
                let owner = (self == FencedWithOwner).then_some("checkpoint-owner");
                assert_eq!(db.execute(
                    "UPDATE collab_sessions SET room_state='fenced',lease_epoch=lease_epoch+1,owner_id=?1
                     WHERE EXISTS(SELECT 1 FROM collab_update_log w
                       WHERE w.space_id=collab_sessions.space_id AND w.note_id=collab_sessions.note_id)",
                    [owner],
                ).unwrap(), 1);
            }
            PurgedWithContent => {
                // Leave the immutable revision, blob claim and CAS counts intact.
                db.execute_batch(
                    "PRAGMA foreign_keys=ON;
                     INSERT INTO revision_purge_fences
                     SELECT n.space_id,s.history_incarnation,n.note_id,s.last_seq,n.lifecycle_state,NULL,0,0
                     FROM note_heads n JOIN spaces s ON s.space_id=n.space_id WHERE n.slug='restored';",
                ).unwrap();
                assert_eq!(db.execute(
                    "UPDATE note_heads SET lifecycle_state='purged',content_blake3=NULL,byte_size=0,
                        title='',title_fold='',slug='purged-'||note_id,slug_fold='purged-'||note_id,
                        head_rev_id=?1,updated_seq=(SELECT purge_seq FROM revision_purge_fences)
                     WHERE slug='restored'",
                    [RevisionId::from_bytes([0x92; 16]).as_str()],
                ).unwrap(), 1);
            }
            _ => {
                let snapshot = if self == WrongDigest { &[0, 0][..] } else { carrier };
                assert_eq!(db.execute(
                    "UPDATE collab_sessions SET room_state='closed',owner_id=NULL,
                        yrs_snapshot_blob=?1,yrs_snapshot_blake3=?2",
                    rusqlite::params![snapshot, blake3::hash(snapshot).as_bytes().as_slice()],
                ).unwrap(), 1);
                db.execute_batch(
                    "DELETE FROM collab_update_log;
                     UPDATE collab_checkpoints SET carrier_dirty=0;
                     INSERT INTO blob_references
                     SELECT r.space_id,'collab_snapshot',r.owner_id,r.owner_rev_id,'snapshot',
                            r.content_blake3,r.publication_id,r.created_seq
                     FROM blob_references r JOIN collab_sessions c
                       ON c.space_id=r.space_id AND c.note_id=r.owner_id
                     WHERE r.owner_kind='note_revision';
                     UPDATE blob_catalog SET ref_count=ref_count+1 WHERE content_blake3 IN
                       (SELECT content_blake3 FROM blob_references WHERE owner_kind='collab_snapshot');",
                ).unwrap();
                match self {
                    MissingRoom => db.execute_batch(
                        "DELETE FROM collab_checkpoints; DELETE FROM collab_sessions;",
                    ).unwrap(),
                    WrongResource => db.execute_batch(
                        "UPDATE blob_references SET resource_key='carrier' WHERE owner_kind='collab_snapshot'",
                    ).unwrap(),
                    WrongRevision => db.execute_batch(
                        "UPDATE blob_references SET owner_rev_id=(
                           SELECT head_rev_id FROM note_heads WHERE note_id<>blob_references.owner_id LIMIT 1)
                         WHERE owner_kind='collab_snapshot'",
                    ).unwrap(),
                    _ => {}
                }
            }
        }
        assert!(
            !db.prepare("PRAGMA foreign_key_check")
                .unwrap()
                .exists([])
                .unwrap()
        );
    }

    fn postgres(self, spool: &mut Vec<u8>, carrier: &[u8]) {
        use HistoryCase::*;
        use PostgresSpoolValue::{Bytes, Int, Null, Text};
        fn set_head(spool: &mut Vec<u8>, table: &str, column: &str, value: PostgresSpoolValue) {
            let index = CANONICAL_TABLES
                .iter()
                .find(|t| t.name == table)
                .unwrap()
                .columns
                .iter()
                .position(|c| c.name == column)
                .unwrap();
            change_table(spool, table, |rows| rows[0][index] = value);
        }
        match self {
            MissingTip | OccupiedNext => {
                if self == MissingTip {
                    change_table(spool, "chat_entry_note_refs", Vec::clear);
                    change_table(spool, "chat_entries", Vec::clear);
                }
                return change_table(spool, "chat_threads", |rows| rows[0][9] = Int(1));
            }
            LostTaint | ReplacedTaint | AddedTaint => {
                let head = table_rows(spool, "chat_threads")[0][8].clone();
                change_table(spool, "revisions", |rows| {
                    let row = rows.iter_mut().find(|row| row[2] == head).unwrap();
                    let Bytes(bytes) = &row[11] else {
                        unreachable!()
                    };
                    row[11] = Bytes(with_secret_taint(bytes));
                });
                return change_table(spool, "chat_threads", |rows| {
                    rows[0][11] = Int(self.live_mask())
                });
            }
            EmptyHeadId(table, column) => {
                return set_head(spool, table, column, Text(String::new()));
            }
            InvalidHeadTime(column) => return set_head(spool, "note_heads", column, Int(i64::MAX)),
            FutureHeadSequence(table, column) => {
                let Int(last) = table_rows(spool, "spaces")[0][9] else {
                    unreachable!()
                };
                return set_head(spool, table, column, Int(last + 1));
            }
            EmptyCover | WrongCover => {
                let cover = if self == EmptyCover {
                    Text(String::new())
                } else {
                    table_rows(spool, "note_heads")[0][1].clone()
                };
                return change_table(spool, "folder_heads", |rows| rows[0][11] = cover);
            }
            _ => {}
        }

        // The renamed note has two revisions sharing one publication. A
        // settled snapshot may refer to the earlier one.
        let heads = table_rows(spool, "note_heads");
        let mut claim = table_rows(spool, "blob_references")
            .into_iter()
            .find(|r| heads.iter().any(|h| h[1] == r[2] && h[8] != r[3]))
            .unwrap();
        let head = heads.iter().find(|h| h[1] == claim[2]).unwrap();
        let space = head[0].clone();
        let note = head[1].clone();
        if self == PurgedWithContent {
            let spaces = table_rows(spool, "spaces");
            let scope = spaces.iter().find(|s| s[0] == space).unwrap();
            change_table(spool, "revision_purge_fences", |rows| {
                rows.push(vec![
                    space,
                    scope[1].clone(),
                    note.clone(),
                    scope[9].clone(),
                    head[11].clone(),
                    Null,
                    Int(0),
                    Int(0),
                ]);
            });
            change_table(spool, "note_heads", |rows| {
                let row = rows.iter_mut().find(|h| h[1] == note).unwrap();
                let Text(id) = &note else { unreachable!() };
                row[3] = Text(format!("purged-{id}"));
                row[4] = row[3].clone();
                row[5] = Text(String::new());
                row[6] = Text(String::new());
                row[8] = Text(RevisionId::from_bytes([0x92; 16]).to_string());
                row[9] = Null;
                row[10] = Int(0);
                row[11] = Text("purged".into());
                row[15] = scope[9].clone();
            });
            return;
        }
        let stale = self == StaleCarrier;
        let fenced = matches!(self, StaleCarrier | Fenced | FencedWithOwner);
        if self != MissingRoom {
            let snapshot = if self == WrongDigest {
                &[0, 0][..]
            } else {
                carrier
            };
            let digest = Bytes(blake3::hash(snapshot).as_bytes().to_vec());
            change_table(spool, "collab_sessions", |rows| {
                rows.push(vec![
                    space.clone(),
                    note.clone(),
                    Int(if fenced { 2 } else { 1 }),
                    Int(1),
                    if stale {
                        claim[3].clone()
                    } else {
                        head[8].clone()
                    },
                    digest,
                    Text(if fenced { "fenced" } else { "closed" }.into()),
                    if self == FencedWithOwner {
                        Text("checkpoint-owner".into())
                    } else {
                        Null
                    },
                    head[15].clone(),
                    Bytes(snapshot.to_vec()),
                ]);
            });
            change_table(spool, "collab_checkpoints", |rows| {
                rows.push(vec![
                    space.clone(),
                    note.clone(),
                    Int(1),
                    Int(1),
                    Int(i64::from(fenced)),
                ]);
            });
            if fenced {
                change_table(spool, "collab_update_log", |rows| {
                    rows.push(vec![
                        space,
                        note,
                        Int(1),
                        Int(2),
                        Bytes(vec![1, 2, 3]),
                        Int(1),
                    ]);
                });
                return;
            }
        }
        claim[1] = Text("collab_snapshot".into());
        if self != WrongResource {
            claim[4] = Text("snapshot".into());
        }
        if self == WrongRevision {
            claim[3] = table_rows(spool, "folder_heads")[0][15].clone();
        }
        change_table(spool, "blob_catalog", |rows| {
            let row = rows.iter_mut().find(|r| r[1] == claim[5]).unwrap();
            let Int(count) = &mut row[4] else {
                panic!("expected blob count")
            };
            *count += 1;
        });
        change_table(spool, "blob_references", |rows| rows.insert(0, claim));
    }
}

pub(super) async fn check_chats_and_rooms(
    path: &Path,
    keyring: &Path,
    sqlite_scratch: Option<&Path>,
    carrier: &[u8],
) {
    use HistoryCase::*;
    for case in [
        MissingTip,
        OccupiedNext,
        LostTaint,
        ReplacedTaint,
        AddedTaint,
        EmptyHeadId("note_heads", "last_actor_id"),
        EmptyHeadId("note_heads", "settlement_successor_id"),
        EmptyHeadId("chat_threads", "active_run_id"),
        InvalidHeadTime("created_at_sec"),
        InvalidHeadTime("updated_at_sec"),
        FutureHeadSequence("note_heads", "created_seq"),
        FutureHeadSequence("note_heads", "updated_seq"),
        FutureHeadSequence("folder_heads", "created_seq"),
        FutureHeadSequence("chat_threads", "created_seq"),
        EmptyCover,
        WrongCover,
        StaleCarrier,
        Fenced,
        FencedWithOwner,
        PurgedWithContent,
        SharedSnapshot,
        MissingRoom,
        WrongResource,
        WrongDigest,
        WrongRevision,
    ] {
        let (archive, options) = match sqlite_scratch {
            Some(scratch) => (
                change_sqlite_archive(path, scratch, "canonical", |db| case.sqlite(db, carrier)),
                sqlite_backup_options(),
            ),
            None => (
                repackage_database(path, "canonical", |spool| case.postgres(spool, carrier)),
                BackupOptions::default(),
            ),
        };
        let checked = run_fsck(
            authority(ServicePurpose::Fsck),
            FsckInput::Archive(ArchiveInput::new(archive).unwrap()),
            keyring,
            options,
        )
        .await;
        if matches!(case, SharedSnapshot | Fenced | AddedTaint) {
            checked.unwrap();
        } else {
            let reason = match (sqlite_scratch, case) {
                (Some(_), MissingRoom | WrongResource | WrongDigest | WrongRevision) => {
                    ValidationReason::InvalidDigest
                }
                _ => ValidationReason::InvalidArchive,
            };
            assert!(
                matches!(
                    &checked,
                    Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
                        if diagnostic.reason == reason
                ),
                "{case:?}: {checked:?}"
            );
        }
    }
}

pub(super) async fn reject_corrupt_history(
    path: &Path,
    scratch: &Path,
    target: &notarium_jobs::RestoreTarget,
) {
    use PostgresSpoolValue::{Bytes, Int, Text};
    use notarium_jobs::{RestoreTarget, run_restore};

    let (options, keyring) = super::backup_parameters(target);
    let reject = async |archive: Cursor<Vec<u8>>| {
        let checked = run_fsck(
            authority(ServicePurpose::Fsck),
            FsckInput::Archive(ArchiveInput::new(archive.clone()).unwrap()),
            keyring,
            options.clone(),
        )
        .await;
        let restored = run_restore(
            authority(ServicePurpose::Restore),
            ArchiveInput::new(archive).unwrap(),
            target.clone(),
            options.clone(),
        )
        .await;
        for error in [checked.unwrap_err(), restored.unwrap_err()] {
            assert!(
                matches!(&error, PortError::Domain(DomainError::ValidationFailed { diagnostic })
                if diagnostic.reason == ValidationReason::InvalidArchive),
                "{error:?}"
            );
        }
    };
    // The writer's purged skill has no carrier. Its head still needs a revision ID.
    let archive = match target {
        RestoreTarget::Local { .. } => change_sqlite_archive(path, scratch, "canonical", |db| {
            assert_eq!(
                db.execute(
                    "UPDATE note_heads SET head_rev_id='' WHERE lifecycle_state='purged'",
                    []
                )
                .unwrap(),
                1
            );
        }),
        RestoreTarget::Cloud(_) => repackage_database(path, "canonical", |spool| {
            change_table(spool, "note_heads", |rows| {
                let purged = rows
                    .iter_mut()
                    .find(|row| matches!(&row[11], Text(state) if state == "purged"))
                    .unwrap();
                purged[8] = Text(String::new());
            });
        }),
    };
    reject(archive).await;

    // Both changes preserve the partial unique index. Neither agrees with
    // the latest installation visible to the projection reader.
    for reinstate_old in [false, true] {
        let archive = match target {
            RestoreTarget::Local { .. } => {
                change_sqlite_archive(path, scratch, "canonical", |db| {
                    assert_eq!(
                        db.execute(
                            "UPDATE space_field_schemas SET is_current=0 WHERE is_current=1",
                            []
                        )
                        .unwrap(),
                        1
                    );
                    if reinstate_old {
                        assert_eq!(db.execute(
                            "UPDATE space_field_schemas SET is_current=1
                             WHERE visibility_seq=(SELECT min(visibility_seq) FROM space_field_schemas)",
                            [],
                        ).unwrap(), 1);
                    }
                })
            }
            RestoreTarget::Cloud(_) => repackage_database(path, "canonical", |spool| {
                change_table(spool, "space_field_schemas", |rows| {
                    assert_eq!(rows.len(), 2);
                    for row in rows {
                        row[3] = Int(i64::from(reinstate_old && row[3] == Int(0)));
                    }
                });
            }),
        };
        reject(archive).await;
    }

    // Forge a matching digest for undecodable bytes on the current row.
    // On the historical row, keep a valid descriptor and break only the digest.
    let malformed = [0xc1u8];
    let mut hash = blake3::Hasher::new();
    hash.update(b"notarium-space-schema-v1:");
    hash.update(&malformed);
    // Redirect both sequences to a real edit with the SQL foreign keys
    // intact. It belongs to another note for the current schema, and to
    // the same note with the same schema ID for the historical one.
    for (current, fingerprint) in [
        (1_i64, Some(*hash.finalize().as_bytes())),
        (0, Some([0; 32])),
        (1, None),
        (0, None),
    ] {
        let archive = match target {
            RestoreTarget::Local { .. } => {
                change_sqlite_archive(path, scratch, "canonical", |db| {
                    let changed = if let Some(fingerprint) = fingerprint {
                        db.execute(
                            "UPDATE space_field_schemas SET descriptor_fingerprint=?1,
                             descriptor_msgpack=CASE WHEN is_current=1 THEN ?2 ELSE descriptor_msgpack END
                             WHERE is_current=?3",
                            rusqlite::params![fingerprint.as_slice(), malformed.as_slice(), current],
                        )
                    } else {
                        db.execute(
                            "UPDATE space_field_schemas SET (created_seq,visibility_seq)=(
                                SELECT updated_seq,updated_seq FROM note_heads WHERE slug='renamed-schema')
                             WHERE is_current=?1",
                            [current],
                        )
                    };
                    assert_eq!(changed.unwrap(), 1);
                })
            }
            RestoreTarget::Cloud(_) => repackage_database(path, "canonical", |spool| {
                let edit = table_rows(spool, "note_heads")
                    .into_iter()
                    .find(|row| matches!(&row[3], Text(slug) if slug == "renamed-schema"))
                    .unwrap();
                change_table(spool, "space_field_schemas", |rows| {
                    let row = rows.iter_mut().find(|row| row[3] == Int(current)).unwrap();
                    if let Some(fingerprint) = fingerprint {
                        row[5] = Bytes(fingerprint.to_vec());
                        if current == 1 {
                            row[4] = Bytes(malformed.to_vec());
                        }
                    } else {
                        assert_eq!(edit[1] == row[2], current == 0);
                        row[6] = edit[15].clone();
                        row[7] = edit[15].clone();
                    }
                });
            }),
        };
        reject(archive).await;
    }
}
