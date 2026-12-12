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
    error::{PortError, ValidationReason},
    ids::FolderId,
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

fn change_table(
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

fn table_rows(spool: &[u8], name: &str) -> Vec<Vec<PostgresSpoolValue>> {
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
    StaleCarrier,
    SharedSnapshot,
    MissingRoom,
    WrongResource,
    WrongDigest,
    WrongRevision,
}

impl HistoryCase {
    fn sqlite(self, db: &rusqlite::Connection, carrier: &[u8]) {
        use HistoryCase::*;
        match self {
            MissingTip => db.execute_batch(
                "DELETE FROM chat_entry_note_refs; DELETE FROM chat_entries;
                 UPDATE chat_threads SET next_entry_seq=1;",
            ).unwrap(),
            OccupiedNext => db.execute_batch("UPDATE chat_threads SET next_entry_seq=1").unwrap(),
            StaleCarrier => db.execute_batch(
                "UPDATE collab_sessions SET carrier_rev_id=(
                    SELECT head_rev_id FROM note_heads WHERE note_id<>collab_sessions.note_id LIMIT 1)",
            ).unwrap(),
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
        if matches!(self, MissingTip | OccupiedNext) {
            if self == MissingTip {
                change_table(spool, "chat_entry_note_refs", Vec::clear);
                change_table(spool, "chat_entries", Vec::clear);
            }
            change_table(spool, "chat_threads", |rows| rows[0][9] = Int(1));
            return;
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
        let stale = self == StaleCarrier;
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
                    Int(1),
                    Int(1),
                    if stale {
                        claim[3].clone()
                    } else {
                        head[8].clone()
                    },
                    digest,
                    Text(if stale { "fenced" } else { "closed" }.into()),
                    Null,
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
                    Int(i64::from(stale)),
                ]);
            });
            if stale {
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
        StaleCarrier,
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
        if case == SharedSnapshot {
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
