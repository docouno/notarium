use super::{
    authority, change_note_metadata, change_sqlite_archive, change_sqlite_archive_unchecked,
    repackage_database, stale_carrier,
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
    ids::{FolderId, PrincipalId, RevisionId},
    ports::ServicePurpose,
};
use notarium_jobs::{ArchiveInput, BackupOptions, FsckInput, RestoreTarget, run_fsck, run_restore};
use std::{io::Cursor, path::Path};

pub(super) fn column_index(table: &str, column: &str) -> usize {
    CANONICAL_TABLES
        .iter()
        .find(|t| t.name == table)
        .unwrap()
        .columns
        .iter()
        .position(|c| c.name == column)
        .unwrap()
}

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
    InlineWithoutRefs,
    MissingAppend,
    WrongAppendKind,
    StaleAppendRevision,
    LostEntryTaint,
    BodyFormat(&'static str),
    FolderLifecycle,
    FolderCutoff,
    ThreadCutoff,
    ThreadCreationCut,
    ThreadCreated,
    MissingThreadCreation,
    MissingRank,
    WrongPlacementActor,
    RankAfterRemoval,
    ModelBlobFormat,
    PlainBlob(i64),
    NoteCutoff,
    NoteTitle,
    NoteTitleKey,
    NoteSlug(usize),
    MissingPayloadOwner,
    MissingPayload,
    MissingEvent,
    UnlinkedEvent,
    EventEntity,
    EventRevision,
    JobInputMissing,
    JobInputMalformed,
    MissingJobOwner,
    ErasedJobWithPayload,
    IncompleteSpaceExportMask,
    ErasedExportWithoutEncryptedClass,
    BinaryTitle,
    TitleMismatch,
    RoomEpoch(i64),
    PrivacyGeneration(i64),
    InvalidToolCall,
    ExcessiveDepth,
    InvalidRevisionTime(&'static str),
    EmptyId(&'static str, &'static str),
    InvalidHeadTime(&'static str, &'static str),
    FutureSequence(&'static str, &'static str),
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

// Turn the whole-Space export into a readable selection without adding
// the corresponding purge owner.
fn selected_export(note: &str) -> Vec<u8> {
    notarium_canonical::codec::encode_msgpack(&serde_json::json!({
        "kind": "export", "data": {"notes": [note], "encrypted": false}
    }))
    .unwrap()
}

fn effect_note(data: &[u8]) -> Option<String> {
    use notarium_canonical::{EffectBodyV1, EffectEnvelopeV1};
    match EffectEnvelopeV1::decode(data).unwrap().body {
        EffectBodyV1::Notes { notes } => notes.first().map(|note| note.note_id.to_string()),
        _ => None,
    }
}

fn with_secret_taint(bytes: &[u8]) -> Vec<u8> {
    let mut envelope = RevisionMetadataEnvelope::decode(bytes).unwrap();
    let RevisionMetadataPayload::Thread(thread) = &mut envelope.payload else {
        panic!("expected a thread revision")
    };
    thread.taint_mask = TAINT_SECRET_CONTENT;
    envelope.encode().unwrap()
}

// Keep a matching overlay, revision ID and visibility cut. The removal
// flag alone makes the overlay invalid.
fn mark_rank_removed(bytes: &[u8]) -> Vec<u8> {
    let mut envelope = RevisionMetadataEnvelope::decode(bytes).unwrap();
    let RevisionMetadataPayload::Rank(rank) = &mut envelope.payload else {
        panic!("expected a rank revision")
    };
    assert!(!rank.removed);
    rank.removed = true;
    envelope.encode().unwrap()
}

// Keep the head, folded key and selected revision in agreement so the
// only difference at the boundary is the final Markdown filename.
fn with_note_slug(bytes: &[u8], slug: &str) -> Vec<u8> {
    change_note_metadata(bytes, |note| {
        slug.clone_into(&mut note.slug);
        slug.clone_into(&mut note.slug_fold);
    })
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

    fn archive(
        self,
        path: &Path,
        scratch: &Path,
        target: &RestoreTarget,
        carrier: &[u8],
    ) -> Cursor<Vec<u8>> {
        match target {
            RestoreTarget::Local { .. }
                if matches!(
                    self,
                    Self::JobInputMissing
                        | Self::ErasedJobWithPayload
                        | Self::ErasedExportWithoutEncryptedClass
                ) =>
            {
                change_sqlite_archive_unchecked(path, scratch, "canonical", |db| {
                    self.sqlite(db, carrier)
                })
            }
            RestoreTarget::Local { .. } => {
                change_sqlite_archive(path, scratch, "canonical", |db| self.sqlite(db, carrier))
            }
            RestoreTarget::Cloud(_) => {
                repackage_database(path, "canonical", |spool| self.postgres(spool, carrier))
            }
        }
    }

    fn sqlite(self, db: &rusqlite::Connection, carrier: &[u8]) {
        use HistoryCase::*;
        match self {
            MissingRank => assert_eq!(db.execute("DELETE FROM view_rank_overlays", []).unwrap(), 1),
            WrongPlacementActor => assert_eq!(db.execute(
                "UPDATE view_rank_overlays SET placement_actor_id=?1 WHERE placement_actor_id<>?1",
                [PrincipalId::from_bytes([0x9b; 16]).as_str()],
            ).unwrap(), 1),
            RankAfterRemoval => {
                let bytes: Vec<u8> = db.query_row(
                    "SELECT metadata_msgpack FROM revisions WHERE rev_id=(SELECT rank_rev_id FROM view_rank_overlays)",
                    [], |row| row.get(0),
                ).unwrap();
                assert_eq!(db.execute(
                    "UPDATE revisions SET metadata_msgpack=?1 WHERE rev_id=(SELECT rank_rev_id FROM view_rank_overlays)",
                    [mark_rank_removed(&bytes)],
                ).unwrap(), 1);
            }
            JobInputMissing | JobInputMalformed => {
                let wire=(self==JobInputMalformed).then_some(vec![0xc1u8]);
                assert_eq!(db.execute("UPDATE content_jobs SET payload_msgpack=?1 WHERE job_kind='import' AND payload_erased_by_purge=0",[wire]).unwrap(),1);
            }
            MissingJobOwner => {
                let note: String = db.query_row("SELECT note_id FROM note_heads LIMIT 1", [], |row| row.get(0)).unwrap();
                assert_eq!(db.execute(
                    "UPDATE content_jobs SET payload_msgpack=?1 WHERE job_kind='export' AND payload_erased_by_purge=0",
                    [selected_export(&note)],
                ).unwrap(), 1);
            }
            ErasedJobWithPayload => assert_eq!(db.execute(
                "UPDATE content_jobs SET payload_erased_by_purge=1,payload_msgpack=0.1 WHERE job_kind='export'",
                [],
            ).unwrap(), 1),
            IncompleteSpaceExportMask => assert_eq!(db.execute(
                "UPDATE content_jobs SET required_classes_mask=15 WHERE job_kind='export' AND required_classes_mask=31",
                [],
            ).unwrap(), 1),
            ErasedExportWithoutEncryptedClass => assert_eq!(db.execute(
                "UPDATE content_jobs SET payload_erased_by_purge=1,payload_msgpack=NULL,required_classes_mask=1
                 WHERE job_kind='export'",
                [],
            ).unwrap(), 1),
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
            InlineWithoutRefs => {
                assert_eq!(db.execute("DELETE FROM chat_entry_note_refs", []).unwrap(), 1);
                assert_eq!(db.execute(
                    "UPDATE chat_entries SET referenced_notes_json='[]'
                     WHERE inline_text IS NOT NULL AND revision_id<>(SELECT head_rev_id FROM chat_threads)",
                    [],
                ).unwrap(), 1);
            }
            MissingAppend | WrongAppendKind | StaleAppendRevision => {
                let action = match self {
                    MissingAppend => "DELETE FROM change_log",
                    WrongAppendKind => "UPDATE change_log SET op_kind='create'",
                    _ => "UPDATE change_log SET rev_id=(SELECT rev_id FROM change_log
                          WHERE entity_type='thread' AND op_kind='create')",
                };
                assert_eq!(db.execute(
                    &format!("{action} WHERE space_seq=(SELECT created_space_seq FROM chat_entries)"),
                    [],
                ).unwrap(), 1);
            }
            LostEntryTaint => assert_eq!(db.execute(
                "UPDATE chat_entries SET ext_space_tainted=1 WHERE ext_space_tainted=0", [],
            ).unwrap(), 1),
            BodyFormat(kind) => assert_eq!(db.execute(
                "UPDATE chat_entries SET kind=?1,body_format=1", [kind],
            ).unwrap(), 1),
            PlainBlob(size) => {
                let seq: i64=db.query_row("SELECT min(created_space_seq) FROM chat_entries
                    WHERE kind='human' AND inline_text IS NOT NULL",[],|row|row.get(0)).unwrap();
                assert_eq!(db.execute("INSERT INTO blob_references
                    SELECT e.space_id,'chat_entry',e.thread_id||':'||e.entry_seq,e.revision_id,
                           'body',b.content_blake3,b.current_publication_id,e.created_space_seq
                    FROM chat_entries e JOIN blob_catalog b USING(space_id)
                    WHERE e.created_space_seq=?1 AND b.raw_size=?2",[seq,size]).unwrap(),1);
                assert_eq!(db.execute("UPDATE chat_entries SET inline_text=NULL,payload_blake3=(
                    SELECT content_blake3 FROM blob_catalog WHERE raw_size=?2)
                    WHERE created_space_seq=?1",[seq,size]).unwrap(),1);
                assert_eq!(db.execute("UPDATE blob_catalog SET ref_count=ref_count+1 WHERE raw_size=?1",[size]).unwrap(),1);
            }
            ModelBlobFormat => {
                let count = db.query_row("SELECT count(*) FROM chat_entries WHERE kind='model'
                    AND body_format=1 AND payload_blake3 IS NOT NULL", [], |row| row.get::<_,i64>(0)).unwrap();
                assert_eq!(count,1);
                assert_eq!(db.execute("UPDATE chat_entries SET body_format=1
                    WHERE kind='model' AND body_format=0 AND payload_blake3 IS NOT NULL",[]).unwrap(),1);
            }
            NoteCutoff => assert_eq!(db.execute("UPDATE note_heads SET updated_seq=created_seq
                WHERE slug='renamed-schema' AND updated_seq>created_seq",[]).unwrap(),1),
            NoteTitle => assert_eq!(db.execute("UPDATE note_heads SET title='Other', title_fold='other'
                WHERE slug='renamed-schema'",[]).unwrap(),1),
            NoteTitleKey => assert_eq!(db.execute("UPDATE note_heads SET title_fold='other'
                WHERE slug='renamed-schema' AND title_fold<>'other'",[]).unwrap(),1),
            NoteSlug(size) => {
                let slug = "x".repeat(size);
                let (rev, bytes): (String, Vec<u8>) = db.query_row(
                    "SELECT r.rev_id,r.metadata_msgpack FROM note_heads n
                     JOIN revisions r ON r.space_id=n.space_id AND r.rev_id=n.head_rev_id
                     WHERE n.slug='restored'", [], |row| Ok((row.get(0)?, row.get(1)?)),
                ).unwrap();
                assert_eq!(db.execute(
                    "UPDATE note_heads SET slug=?1,slug_fold=?1 WHERE head_rev_id=?2",
                    [&slug, &rev],
                ).unwrap(), 1);
                assert_eq!(db.execute(
                    "UPDATE revisions SET metadata_msgpack=?1 WHERE rev_id=?2",
                    rusqlite::params![with_note_slug(&bytes, &slug), rev],
                ).unwrap(), 1);
            }
            MissingPayloadOwner => {
                let mut data=db.prepare("SELECT space_id,payload_id,effect_msgpack FROM change_payloads
                    WHERE codec='effect_v1' AND erased_by_purge=0").unwrap();
                let (space,id,note)=data.query_map([], |r| Ok((
                    r.get::<_,String>(0)?, r.get::<_,String>(1)?, r.get::<_,Vec<u8>>(2)?,
                ))).unwrap().map(Result::unwrap).find_map(|(space,id,bytes)| {
                    effect_note(&bytes).map(|note|(space,id,note))
                }).expect("retained note effect");
                assert_eq!(db.execute("DELETE FROM payload_owners
                    WHERE space_id=?1 AND note_id=?2 AND payload_kind='change_payload' AND payload_id=?3",
                    [space,note,id]).unwrap(),1);
            }
            MissingPayload => assert_eq!(db.execute("DELETE FROM change_payloads WHERE payload_id=(
                SELECT payload_id FROM change_log WHERE entity_type='note' AND payload_id IS NOT NULL
                ORDER BY space_seq DESC LIMIT 1)",[]).unwrap(),1),
            MissingEvent | UnlinkedEvent | EventEntity | EventRevision => {
                let action = match self {
                    MissingEvent => "DELETE FROM change_log",
                    EventEntity => "UPDATE change_log SET entity_id=''",
                    EventRevision => "UPDATE change_log SET rev_id=''",
                    _ => "UPDATE change_log SET command_id='different'",
                };
                assert_eq!(db.execute(&format!("{action} WHERE space_seq=(
                    SELECT min(space_seq) FROM change_log WHERE entity_type='note')"),[]).unwrap(),1);
            }
            FolderLifecycle => assert!(db.execute(
                "UPDATE folder_heads SET lifecycle_state='trashed' WHERE is_root=0 AND lifecycle_state='active'", [],
            ).unwrap() > 0),
            FolderCutoff => assert_eq!(db.execute(
                "UPDATE folder_heads SET updated_seq=created_seq
                 WHERE slug='.abilities' AND created_seq=rev_seq AND created_seq<updated_seq", [],
            ).unwrap(), 1),
            MissingThreadCreation => assert_eq!(db.execute(
                "DELETE FROM revisions WHERE entity_type='thread' AND space_seq=(
                    SELECT min(space_seq) FROM revisions WHERE entity_type='thread')",[]
            ).unwrap(),1),
            ThreadCreated => assert_eq!(db.execute(
                "UPDATE chat_threads SET created_seq=created_seq+1 WHERE head_rev_id=(
                    SELECT head_rev_id FROM chat_threads WHERE updated_seq>created_seq LIMIT 1)",[]
            ).unwrap(),1),
            ThreadCreationCut => assert_eq!(db.execute(
                "UPDATE revisions SET visibility_seq=visibility_seq+1 WHERE entity_type='thread'
                 AND space_seq=(SELECT min(space_seq) FROM revisions WHERE entity_type='thread')", []
            ).unwrap(), 1),
            ThreadCutoff => assert_eq!(db.execute(
                "UPDATE chat_threads SET updated_seq=updated_seq+1 WHERE head_rev_id=(
                    SELECT head_rev_id FROM chat_threads JOIN spaces USING(space_id)
                    WHERE updated_seq<last_seq LIMIT 1)", [],
            ).unwrap(), 1),
            BinaryTitle => assert_eq!(db.execute(
                "UPDATE chat_threads SET title=CAST(title AS BLOB)", [],
            ).unwrap(), 1),
            TitleMismatch => assert_eq!(db.execute(
                "UPDATE chat_threads SET title=title||' copy'", [],
            ).unwrap(), 1),
            RoomEpoch(epoch) => assert!(db.execute(
                "UPDATE collab_sessions SET lease_epoch=?1 WHERE room_state='active'", [epoch],
            ).unwrap() > 0),
            PrivacyGeneration(generation) => assert_eq!(db.execute(
                "INSERT OR REPLACE INTO archive_privacy SELECT space_id,?1 FROM spaces ORDER BY space_id LIMIT 1",
                [generation],
            ).unwrap(), 1),
            InvalidToolCall => db.execute_batch(
                "UPDATE chat_entries SET kind='tool',tool_call_id=''",
            ).unwrap(),
            ExcessiveDepth => db.execute_batch(
                "UPDATE chat_entries SET branch_depth=4294967296",
            ).unwrap(),
            InvalidRevisionTime(kind) => assert_eq!(db.execute(
                "UPDATE revisions SET created_at_sec=?1 WHERE rev_id=(
                 SELECT rev_id FROM revisions WHERE entity_type=?2 ORDER BY space_seq LIMIT 1)",
                rusqlite::params![i64::MAX, kind],
            ).unwrap(), 1),
            EmptyId(table, column) => db.execute_batch(&format!("UPDATE {table} SET {column}=''")).unwrap(),
            InvalidHeadTime(table, column) => assert!(db.execute(
                &format!("UPDATE {table} SET {column}=?1"), [i64::MAX],
            ).unwrap() > 0),
            FutureSequence(table, column) => assert!(db.execute(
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
                     SELECT n.space_id,s.history_incarnation,n.note_id,s.last_seq,n.lifecycle_state,NULL,0,0,0
                     FROM note_heads n JOIN spaces s ON s.space_id=n.space_id WHERE n.slug='restored';",
                ).unwrap();
                assert_eq!(db.execute(
                    "UPDATE note_heads SET lifecycle_state='purged',content_blake3=NULL,byte_size=0,
                        title='',title_fold='',slug='purged-'||note_id,slug_fold='purged-'||note_id,
                        head_rev_id=?1,updated_seq=(SELECT purge_seq FROM revision_purge_fences p
                            WHERE p.space_id=note_heads.space_id AND p.note_id=note_heads.note_id)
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
        fn set_column(spool: &mut Vec<u8>, table: &str, column: &str, value: PostgresSpoolValue) {
            let index = column_index(table, column);
            change_table(spool, table, |rows| rows[0][index] = value);
        }
        match self {
            MissingRank => {
                return change_table(spool, "view_rank_overlays", |rows| {
                    assert_eq!(rows.len(), 1);
                    rows.clear();
                });
            }
            WrongPlacementActor => {
                return set_column(
                    spool,
                    "view_rank_overlays",
                    "placement_actor_id",
                    Text(PrincipalId::from_bytes([0x9b; 16]).to_string()),
                );
            }
            RankAfterRemoval => {
                let rank = table_rows(spool, "view_rank_overlays")[0][7].clone();
                return change_table(spool, "revisions", |rows| {
                    let row = rows.iter_mut().find(|row| row[2] == rank).unwrap();
                    let Bytes(bytes) = &mut row[11] else {
                        panic!("expected rank metadata")
                    };
                    *bytes = mark_rank_removed(bytes);
                });
            }
            JobInputMissing | JobInputMalformed => {
                return change_table(spool, "content_jobs", |rows| {
                    let job = rows
                        .iter_mut()
                        .find(|r| matches!(&r[2],Text(kind) if kind=="import"))
                        .unwrap();
                    assert_eq!(job[7], Int(0));
                    job[3] = if self == JobInputMissing {
                        Null
                    } else {
                        Bytes(vec![0xc1])
                    };
                });
            }
            MissingJobOwner
            | ErasedJobWithPayload
            | IncompleteSpaceExportMask
            | ErasedExportWithoutEncryptedClass => {
                let notes = table_rows(spool, "note_heads");
                let Text(note) = &notes[0][1] else {
                    unreachable!()
                };
                return change_table(spool, "content_jobs", |rows| {
                    let job = rows
                        .iter_mut()
                        .find(|r| matches!(&r[2], Text(kind) if kind=="export"))
                        .unwrap();
                    assert_eq!(job[7], Int(0));
                    assert!(matches!(job[3], Bytes(_)));
                    assert_eq!(job[8], Int(31));
                    match self {
                        MissingJobOwner => job[3] = Bytes(selected_export(note)),
                        ErasedJobWithPayload => job[7] = Int(1),
                        IncompleteSpaceExportMask => job[8] = Int(15),
                        ErasedExportWithoutEncryptedClass => {
                            job[3] = Null;
                            job[4] = Null;
                            job[7] = Int(1);
                            job[8] = Int(1);
                        }
                        _ => unreachable!(),
                    }
                });
            }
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
            InlineWithoutRefs => {
                let head = table_rows(spool, "chat_threads")[0][8].clone();
                change_table(spool, "chat_entry_note_refs", |rows| {
                    assert_eq!(rows.len(), 1);
                    rows.clear();
                });
                return change_table(spool, "chat_entries", |rows| {
                    assert_eq!(rows.len(), 1);
                    assert!(matches!(rows[0][9], Text(_)));
                    assert_ne!(rows[0][4], head);
                    rows[0][11] = Text("[]".into());
                });
            }
            MissingAppend | WrongAppendKind | StaleAppendRevision => {
                let seq = table_rows(spool, "chat_entries")[0][17].clone();
                return change_table(spool, "change_log", |rows| {
                    let event = rows.iter().position(|row| row[1] == seq).unwrap();
                    match self {
                        MissingAppend => {
                            rows.remove(event);
                        }
                        WrongAppendKind => rows[event][8] = Text("create".into()),
                        _ => {
                            let create = rows
                                .iter()
                                .find(|row| {
                                    matches!(&row[6], Text(t) if t == "thread")
                                        && matches!(&row[8], Text(op) if op == "create")
                                })
                                .unwrap();
                            rows[event][9] = create[9].clone();
                        }
                    }
                });
            }
            LostEntryTaint => {
                return set_column(spool, "chat_entries", "ext_space_tainted", Int(1));
            }
            BodyFormat(kind) => {
                set_column(spool, "chat_entries", "kind", Text(kind.into()));
                return set_column(spool, "chat_entries", "body_format", Int(1));
            }
            PlainBlob(size) => {
                let entry = table_rows(spool, "chat_entries")
                    .into_iter()
                    .find(|r| {
                        matches!(&r[5],Text(kind) if kind=="human") && matches!(&r[9], Text(_))
                    })
                    .unwrap();
                let blob = table_rows(spool, "blob_catalog")
                    .into_iter()
                    .find(|r| r[0] == entry[0] && r[2] == Int(size))
                    .unwrap();
                let (Text(thread), Int(seq)) = (&entry[1], &entry[2]) else {
                    unreachable!()
                };
                change_table(spool, "blob_references", |rows| {
                    let claim = vec![
                        entry[0].clone(),
                        Text("chat_entry".into()),
                        Text(format!("{thread}:{seq}")),
                        entry[4].clone(),
                        Text("body".into()),
                        blob[1].clone(),
                        blob[5].clone(),
                        entry[17].clone(),
                    ];
                    let id = |row: &Vec<PostgresSpoolValue>| {
                        [0, 1, 3, 2, 4].map(|i| {
                            let Text(value) = &row[i] else { unreachable!() };
                            value.clone()
                        })
                    };
                    let pos = rows.binary_search_by_key(&id(&claim), id).unwrap_err();
                    rows.insert(pos, claim);
                });
                change_table(spool, "chat_entries", |rows| {
                    let row = rows.iter_mut().find(|r| **r == entry).unwrap();
                    row[9] = Null;
                    row[10] = blob[1].clone();
                });
                return change_table(spool, "blob_catalog", |rows| {
                    let row = rows.iter_mut().find(|r| **r == blob).unwrap();
                    let Int(count) = &mut row[4] else {
                        unreachable!()
                    };
                    *count += 1;
                });
            }
            ModelBlobFormat => {
                return change_table(spool, "chat_entries", |rows| {
                    let mut models = rows.iter_mut().filter(|r| {
                        matches!(&r[5], Text(kind) if kind=="model") && matches!(&r[10], Bytes(_))
                    });
                    let plain = models.next().unwrap();
                    assert_eq!(plain[21], Int(0));
                    plain[21] = Int(1);
                    assert_eq!(models.next().unwrap()[21], Int(1));
                });
            }
            NoteCutoff | NoteTitle | NoteTitleKey => {
                return change_table(spool, "note_heads", |rows| {
                    let head = rows
                        .iter_mut()
                        .find(|r| matches!(&r[3], Text(slug) if slug=="renamed-schema"))
                        .unwrap();
                    if self == NoteCutoff {
                        assert_ne!(head[14], head[15]);
                        head[15] = head[14].clone();
                    } else {
                        if self == NoteTitle {
                            head[5] = Text("Other".into());
                        }
                        head[6] = Text("other".into());
                    }
                });
            }
            NoteSlug(size) => {
                let slug = "x".repeat(size);
                let rev = table_rows(spool, "note_heads")[0][8].clone();
                change_table(spool, "note_heads", |rows| {
                    rows[0][3] = Text(slug.clone());
                    rows[0][4] = Text(slug.clone());
                });
                return change_table(spool, "revisions", |rows| {
                    let row = rows.iter_mut().find(|row| row[2] == rev).unwrap();
                    let Bytes(bytes) = &row[11] else {
                        unreachable!()
                    };
                    row[11] = Bytes(with_note_slug(bytes, &slug));
                });
            }
            MissingPayloadOwner => {
                let (space, id, note) = table_rows(spool, "change_payloads")
                    .into_iter()
                    .find_map(|row| match (&row[2], &row[4]) {
                        (Text(codec), Bytes(data)) if codec == "effect_v1" => effect_note(data)
                            .map(|note| (row[0].clone(), row[1].clone(), Text(note))),
                        _ => None,
                    })
                    .expect("retained note effect");
                return change_table(spool, "payload_owners", |rows| {
                    let owner = rows
                        .iter()
                        .position(|r| {
                            r[0] == space
                                && r[2] == id
                                && r[3] == note
                                && matches!(&r[1],Text(kind) if kind=="change_payload")
                        })
                        .unwrap();
                    rows.remove(owner);
                });
            }
            MissingPayload => {
                let event = table_rows(spool, "change_log")
                    .into_iter()
                    .rev()
                    .find(|r| {
                        matches!(&r[6], Text(kind) if kind=="note") && matches!(&r[12], Text(_))
                    })
                    .unwrap();
                return change_table(spool, "change_payloads", |rows| {
                    let index = rows
                        .iter()
                        .position(|p| p[0] == event[0] && p[1] == event[12])
                        .unwrap();
                    rows.remove(index);
                });
            }
            MissingEvent | UnlinkedEvent | EventEntity | EventRevision => {
                return change_table(spool, "change_log", |rows| {
                    let index = rows
                        .iter()
                        .position(|r| matches!(&r[6], Text(kind) if kind=="note"))
                        .unwrap();
                    match self {
                        MissingEvent => {
                            rows.remove(index);
                        }
                        EventEntity => rows[index][7] = Text(String::new()),
                        EventRevision => rows[index][9] = Text(String::new()),
                        _ => rows[index][3] = Text("different".into()),
                    }
                });
            }
            FolderLifecycle => {
                return change_table(spool, "folder_heads", |rows| {
                    let child = rows.iter_mut().find(|r| matches!(r[3], Int(0))).unwrap();
                    let state = column_index("folder_heads", "lifecycle_state");
                    assert!(matches!(&child[state], Text(value) if value=="active"));
                    child[state] = Text("trashed".into());
                });
            }
            FolderCutoff => {
                return change_table(spool, "folder_heads", |rows| {
                    let folder = rows
                        .iter_mut()
                        .find(|r| matches!(&r[4], Text(slug) if slug==".abilities"))
                        .unwrap();
                    let created = column_index("folder_heads", "created_seq");
                    let updated = column_index("folder_heads", "updated_seq");
                    assert_eq!(
                        folder[column_index("folder_heads", "rev_seq")],
                        folder[created]
                    );
                    assert_ne!(folder[created], folder[updated]);
                    folder[updated] = folder[created].clone();
                });
            }
            MissingThreadCreation => {
                return change_table(spool, "revisions", |rows| {
                    let kind = column_index("revisions", "entity_type");
                    let seq = column_index("revisions", "space_seq");
                    let i = rows
                        .iter()
                        .enumerate()
                        .filter(|(_, r)| matches!(&r[kind],Text(t) if t=="thread"))
                        .min_by_key(|(_, r)| match r[seq] {
                            Int(n) => n,
                            _ => panic!(),
                        })
                        .unwrap()
                        .0;
                    rows.remove(i);
                });
            }
            ThreadCreated => {
                return change_table(spool, "chat_threads", |rows| {
                    let col = column_index("chat_threads", "created_seq");
                    let Int(created) = &mut rows[0][col] else {
                        panic!()
                    };
                    *created += 1;
                });
            }
            ThreadCreationCut => {
                return change_table(spool, "revisions", |rows| {
                    let kind = column_index("revisions", "entity_type");
                    let cut = column_index("revisions", "visibility_seq");
                    let first = rows
                        .iter_mut()
                        .filter(|row| matches!(&row[kind],Text(t) if t=="thread"))
                        .min_by_key(|row| match row[cut] {
                            Int(n) => n,
                            _ => panic!(),
                        })
                        .unwrap();
                    let Int(visibility) = &mut first[cut] else {
                        panic!()
                    };
                    *visibility += 1;
                });
            }
            ThreadCutoff => {
                let spaces = table_rows(spool, "spaces");
                return change_table(spool, "chat_threads", |rows| {
                    let thread = &mut rows[0];
                    let space = spaces.iter().find(|s| s[0] == thread[0]).unwrap();
                    let (Int(updated), Int(last)) = (&mut thread[13], &space[9]) else {
                        unreachable!()
                    };
                    assert!(*updated < *last);
                    *updated += 1;
                });
            }
            BinaryTitle => unreachable!("PostgreSQL requires a text title"),
            TitleMismatch => {
                return change_table(spool, "chat_threads", |rows| {
                    let Text(title) = &mut rows[0][6] else {
                        panic!("expected chat title")
                    };
                    title.push_str(" copy");
                });
            }
            PrivacyGeneration(generation) => {
                let space = table_rows(spool, "spaces")[0][0].clone();
                return change_table(spool, "archive_privacy", |rows| {
                    if let Some(first) = rows.first_mut() {
                        first[1] = Int(generation);
                    } else {
                        rows.push(vec![space, Int(generation)]);
                    }
                });
            }
            InvalidToolCall => {
                return change_table(spool, "chat_entries", |rows| {
                    rows[0][5] = Text("tool".into());
                    rows[0][6] = Text(String::new());
                });
            }
            ExcessiveDepth => unreachable!("PostgreSQL limits branch depth to int4"),
            InvalidRevisionTime(kind) => {
                return change_table(spool, "revisions", |rows| {
                    let revision = rows
                        .iter_mut()
                        .filter(|row| matches!(&row[3], Text(t) if t == kind))
                        .min_by_key(|row| match row[5] {
                            Int(seq) => seq,
                            _ => unreachable!(),
                        })
                        .unwrap();
                    revision[17] = Int(i64::MAX);
                });
            }
            EmptyId(table, column) => {
                return set_column(spool, table, column, Text(String::new()));
            }
            InvalidHeadTime(table, column) => {
                return set_column(spool, table, column, Int(i64::MAX));
            }
            FutureSequence(table, column) => {
                let Int(last) = table_rows(spool, "spaces")[0][9] else {
                    unreachable!()
                };
                return set_column(spool, table, column, Int(last + 1));
            }
            EmptyCover | WrongCover => {
                let cover = if self == EmptyCover {
                    Text(String::new())
                } else {
                    table_rows(spool, "note_heads")[0][1].clone()
                };
                return set_column(spool, "folder_heads", "cover_note_id", cover);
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
        let (epoch, state) = match self {
            RoomEpoch(epoch) => (epoch, "active"),
            _ if fenced => (2, "fenced"),
            _ => (1, "closed"),
        };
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
                    Int(epoch),
                    Int(1),
                    if stale {
                        claim[3].clone()
                    } else {
                        head[8].clone()
                    },
                    digest,
                    Text(state.into()),
                    if self == FencedWithOwner || state == "active" {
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
            claim[3] = table_rows(spool, "folder_heads")[0]
                [column_index("folder_heads", "head_rev_id")]
            .clone();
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
    scratch: &Path,
    target: &RestoreTarget,
    carrier: &[u8],
) {
    use HistoryCase::*;
    let (options, keyring) = super::backup_parameters(target);
    for case in [
        MissingTip,
        OccupiedNext,
        LostTaint,
        ReplacedTaint,
        AddedTaint,
        RoomEpoch(i64::MAX - 1),
        PrivacyGeneration(i64::MAX - 1),
        EmptyId("note_heads", "last_actor_id"),
        EmptyId("note_heads", "settlement_successor_id"),
        EmptyId("chat_threads", "active_run_id"),
        NoteSlug(252),
        InvalidHeadTime("note_heads", "created_at_sec"),
        InvalidHeadTime("note_heads", "updated_at_sec"),
        InvalidHeadTime("folder_heads", "updated_at_sec"),
        InvalidHeadTime("chat_threads", "created_at_sec"),
        InvalidHeadTime("chat_threads", "updated_at_sec"),
        FutureSequence("note_heads", "created_seq"),
        FutureSequence("note_heads", "updated_seq"),
        FutureSequence("folder_heads", "created_seq"),
        FutureSequence("chat_threads", "created_seq"),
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
        let archive = case.archive(path, scratch, target, carrier);
        let checked = run_fsck(
            authority(ServicePurpose::Fsck),
            FsckInput::Archive(ArchiveInput::new(archive).unwrap()),
            keyring,
            options.clone(),
        )
        .await;
        if matches!(
            case,
            SharedSnapshot
                | Fenced
                | AddedTaint
                | RoomEpoch(_)
                | PrivacyGeneration(_)
                | NoteSlug(252)
        ) {
            checked.unwrap();
        } else {
            let reason = match (target, case) {
                (
                    RestoreTarget::Local { .. },
                    MissingRoom | WrongResource | WrongDigest | WrongRevision,
                ) => ValidationReason::InvalidDigest,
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

    // Prove the inline message is valid without a blob or reference rows
    // before corrupting any single field. Neither join can catch these faults.
    let inline = scratch.join("inline-chat.zip");
    let archive = InlineWithoutRefs.archive(path, scratch, target, carrier);
    std::fs::write(&inline, archive.get_ref()).unwrap();
    run_fsck(
        authority(ServicePurpose::Fsck),
        FsckInput::Archive(ArchiveInput::new(archive).unwrap()),
        keyring,
        options,
    )
    .await
    .unwrap();
    for case in [
        // The first folder is the root at zero. The first thread revision
        // was superseded by the append and is no longer the head.
        InvalidRevisionTime("folder"),
        InvalidRevisionTime("thread"),
        InvalidRevisionTime("note"),
        MissingJobOwner,
        ErasedJobWithPayload,
        IncompleteSpaceExportMask,
        ErasedExportWithoutEncryptedClass,
        FutureSequence("chat_entries", "created_space_seq"),
        MissingAppend,
        WrongAppendKind,
        StaleAppendRevision,
        LostEntryTaint,
        BodyFormat("human"),
        BodyFormat("model"),
        BinaryTitle,
        TitleMismatch,
        NoteSlug(253),
        RoomEpoch(i64::MAX),
        PrivacyGeneration(i64::MAX),
        EmptyId("chat_entries", "revision_id"),
        EmptyId("chat_entries", "author_id"),
        EmptyId("chat_entries", "agent_run_id"),
        InvalidToolCall,
        ExcessiveDepth,
    ] {
        if matches!(case, ExcessiveDepth | BinaryTitle) && matches!(target, RestoreTarget::Cloud(_))
        {
            continue;
        }
        let forged = case.archive(&inline, scratch, target, carrier);
        reject_archive(target, forged, case).await;
    }
    assert_uninstalled(target).await;

    // A closed room keeps a valid historical carrier revision ID, whereas an
    // unreadable carrier_rev_id must fail both fsck and restore before target writes.
    let older = RevisionId::from_bytes([0x77; 16]);
    let valid_closed = match target {
        RestoreTarget::Local { .. } => change_sqlite_archive(&inline, scratch, "canonical", |db| {
            assert_eq!(
                db.execute(
                    "UPDATE collab_sessions SET room_state='closed',owner_id=NULL,carrier_rev_id=?1",
                    [older.as_str()],
                )
                .unwrap(),
                1
            );
            db.execute_batch(
                "DELETE FROM collab_update_log; UPDATE collab_checkpoints SET carrier_dirty=0;",
            )
            .unwrap();
        }),
        RestoreTarget::Cloud(_) => {
            repackage_database(&inline, "canonical", |spool| {
                let head = table_rows(spool, "note_heads")
                .into_iter()
                .find(|row| matches!(&row[7], PostgresSpoolValue::Text(class) if class == "user-doc"))
                .unwrap();
                change_table(spool, "collab_sessions", |rows| {
                    rows.push(vec![
                        head[0].clone(),
                        head[1].clone(),
                        PostgresSpoolValue::Int(1),
                        PostgresSpoolValue::Int(1),
                        PostgresSpoolValue::Text(older.to_string()),
                        PostgresSpoolValue::Null,
                        PostgresSpoolValue::Text("closed".into()),
                        PostgresSpoolValue::Null,
                        head[15].clone(),
                        PostgresSpoolValue::Null,
                    ]);
                });
            })
        }
    };
    let (options, keyring) = super::backup_parameters(target);
    run_fsck(
        authority(ServicePurpose::Fsck),
        FsckInput::Archive(ArchiveInput::new(valid_closed).unwrap()),
        keyring,
        options,
    )
    .await
    .expect("closed room with valid older carrier_rev_id must pass fsck");

    for bad_carrier in ["", "bad rev id!"] {
        let broken_closed = match target {
            RestoreTarget::Local { .. } => {
                change_sqlite_archive(&inline, scratch, "canonical", |db| {
                    assert_eq!(
                        db.execute(
                            "UPDATE collab_sessions SET room_state='closed',owner_id=NULL,carrier_rev_id=?1",
                            [bad_carrier],
                        )
                        .unwrap(),
                        1
                    );
                    db.execute_batch(
                        "DELETE FROM collab_update_log; UPDATE collab_checkpoints SET carrier_dirty=0;",
                    )
                    .unwrap();
                })
            }
            RestoreTarget::Cloud(_) => repackage_database(&inline, "canonical", |spool| {
                let head = table_rows(spool, "note_heads")
                    .into_iter()
                    .find(|row| matches!(&row[7], PostgresSpoolValue::Text(class) if class == "user-doc"))
                    .unwrap();
                change_table(spool, "collab_sessions", |rows| {
                    rows.push(vec![
                        head[0].clone(),
                        head[1].clone(),
                        PostgresSpoolValue::Int(1),
                        PostgresSpoolValue::Int(1),
                        PostgresSpoolValue::Text(bad_carrier.into()),
                        PostgresSpoolValue::Null,
                        PostgresSpoolValue::Text("closed".into()),
                        PostgresSpoolValue::Null,
                        head[15].clone(),
                        PostgresSpoolValue::Null,
                    ]);
                });
            }),
        };
        reject_archive(
            target,
            broken_closed,
            ("closed room bad carrier", bad_carrier),
        )
        .await;
    }
    assert_uninstalled(target).await;
}

pub(super) async fn reject_archive(
    target: &RestoreTarget,
    archive: Cursor<Vec<u8>>,
    case: impl std::fmt::Debug,
) {
    reject_with_reason(target, archive, case, ValidationReason::InvalidArchive).await;
}

async fn reject_with_reason(
    target: &RestoreTarget,
    archive: Cursor<Vec<u8>>,
    case: impl std::fmt::Debug,
    reason: ValidationReason,
) {
    let (options, keyring) = super::backup_parameters(target);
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
        options,
    )
    .await;
    for result in [checked.map(|_| ()), restored.map(|_| ())] {
        assert!(
            matches!(&result, Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
            if diagnostic.reason == reason),
            "{case:?}: {result:?}"
        );
    }
}

pub(super) async fn assert_uninstalled(target: &RestoreTarget) {
    use notarium_canonical::build_pg_connect_options;
    use sqlx::{Connection, PgConnection};

    match target {
        RestoreTarget::Local { root, .. } => assert!(!root.root().exists()),
        RestoreTarget::Cloud(cloud) => {
            let mut db = PgConnection::connect_with(&build_pg_connect_options(&cloud.database))
                .await
                .unwrap();
            let empty: bool = sqlx::query_scalar(
                "SELECT NOT EXISTS (SELECT 1 FROM pg_namespace
                WHERE nspname IN ('notarium_restore','v1_canonical','v1_control'))",
            )
            .fetch_one(&mut db)
            .await
            .unwrap();
            assert!(empty);
        }
    }
}

pub(super) async fn reject_broken_links(
    path: &Path,
    scratch: &Path,
    target: &RestoreTarget,
    tombstone: &RevisionId,
    rollback: &RevisionId,
    skill: &RevisionId,
) {
    use PostgresSpoolValue::Text;

    // Keep every revision, carrier and cut intact. A well-formed ID
    // from another note, the same event or a later event must fail.
    let missing = RevisionId::from_bytes([0x93; 16]);
    for (revision, column, replacement) in [
        (tombstone, "parent_rev_id", &missing),
        (rollback, "restored_from_rev_id", &missing),
        (rollback, "restored_from_rev_id", skill),
        (skill, "parent_rev_id", tombstone),
        (tombstone, "parent_rev_id", tombstone),
        (rollback, "restored_from_rev_id", rollback),
        (tombstone, "parent_rev_id", rollback),
    ] {
        let archive = match target {
            RestoreTarget::Local { .. } => {
                change_sqlite_archive(path, scratch, "canonical", |db| {
                    assert_eq!(
                    db.execute(
                        &format!("UPDATE revisions SET {column}=?1 WHERE rev_id=?2 AND {column} IS NOT NULL"),
                        [replacement.as_str(), revision.as_str()],
                    ).unwrap(),
                    1,
                );
                })
            }
            RestoreTarget::Cloud(_) => change_postgres_revisions(path, |rows| {
                let row = rows
                    .iter_mut()
                    .find(|r| matches!(&r[2], Text(id) if id == revision.as_str()))
                    .unwrap();
                let index = if column == "parent_rev_id" { 7 } else { 9 };
                assert!(matches!(row[index], Text(_)));
                row[index] = Text(replacement.to_string());
            }),
        };
        reject_archive(target, archive, (revision, column, replacement)).await;
    }
    assert_uninstalled(target).await;
}

pub(super) async fn reject_corrupt_history(path: &Path, scratch: &Path, target: &RestoreTarget) {
    use PostgresSpoolValue::{Bytes, Int, Text};

    // Give a plain message a second claim on an existing note frame. The
    // checksum, owner and count match in both cases. Only the size differs.
    let max = notarium_core::ports::ChatInputBody::MAX_ENTRY_BYTES as i64;
    let valid = HistoryCase::PlainBlob(max).archive(path, scratch, target, &[]);
    let (options, keyring) = super::backup_parameters(target);
    run_fsck(
        authority(ServicePurpose::Fsck),
        FsckInput::Archive(ArchiveInput::new(valid).unwrap()),
        keyring,
        options,
    )
    .await
    .unwrap();
    let large = HistoryCase::PlainBlob(max + 1);
    reject_with_reason(
        target,
        large.archive(path, scratch, target, &[]),
        large,
        ValidationReason::BudgetExceeded,
    )
    .await;

    // The writer created .abilities and its first skill in one command.
    // The folder's own sequence precedes the shared visibility boundary.
    // Later schema commands also leave room to advance just a thread's
    // updated_seq without exceeding the Space cut or losing any entry.
    for case in [
        HistoryCase::FolderLifecycle,
        HistoryCase::FolderCutoff,
        HistoryCase::ThreadCutoff,
        HistoryCase::ThreadCreationCut,
        HistoryCase::ThreadCreated,
        HistoryCase::MissingThreadCreation,
        HistoryCase::MissingRank,
        HistoryCase::WrongPlacementActor,
        HistoryCase::RankAfterRemoval,
        HistoryCase::ModelBlobFormat,
        HistoryCase::NoteCutoff,
        HistoryCase::NoteTitle,
        HistoryCase::NoteTitleKey,
        HistoryCase::MissingPayloadOwner,
        HistoryCase::EventEntity,
        HistoryCase::EventRevision,
        HistoryCase::JobInputMissing,
        HistoryCase::JobInputMalformed,
        HistoryCase::MissingPayload,
        HistoryCase::MissingEvent,
        HistoryCase::UnlinkedEvent,
    ] {
        reject_archive(target, case.archive(path, scratch, target, &[]), case).await;
    }
    assert_uninstalled(target).await;

    // The writer's purged skill has no carrier. Its head still needs a revision ID.
    let archive = match target {
        RestoreTarget::Local { .. } => change_sqlite_archive(path, scratch, "canonical", |db| {
            assert_eq!(
                db.execute(
                    "UPDATE note_heads SET head_rev_id='' WHERE lifecycle_state='purged' AND doc_class='skill'",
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
                    .find(|row| matches!(&row[11], Text(state) if state == "purged")
                        && matches!(&row[column_index("note_heads", "doc_class")], Text(class) if class == "skill"))
                    .unwrap();
                purged[8] = Text(String::new());
            });
        }),
    };
    reject_archive(target, archive, "purged skill ID").await;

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
        reject_archive(target, archive, ("inactive schema", reinstate_old)).await;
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
        reject_archive(target, archive, ("schema descriptor", current, fingerprint)).await;
    }
    assert_uninstalled(target).await;

    // A regular UserDoc revision with slug != "index" must never pass with
    // folder_page=true, while the archive's valid trashed cover replacement stays accepted.
    let false_cover = match target {
        RestoreTarget::Local { .. } => change_sqlite_archive(path, scratch, "canonical", |db| {
            let (rev_id, raw): (String, Vec<u8>) = db
                .query_row(
                    "SELECT r.rev_id, r.metadata_msgpack
                     FROM revisions r
                     JOIN note_heads h ON h.space_id=r.space_id AND h.head_rev_id=r.rev_id
                     WHERE h.slug='renamed-schema'",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .unwrap();
            let forged = change_note_metadata(&raw, |note| {
                assert_eq!(note.slug, "renamed-schema");
                assert!(!note.folder_page);
                note.folder_page = true;
            });
            assert_eq!(
                db.execute(
                    "UPDATE revisions SET metadata_msgpack=?1 WHERE rev_id=?2",
                    rusqlite::params![forged, rev_id],
                )
                .unwrap(),
                1
            );
        }),
        RestoreTarget::Cloud(_) => repackage_database(path, "canonical", |spool| {
            let note_rev = table_rows(spool, "note_heads")
                .into_iter()
                .find(|row| matches!(&row[3], Text(slug) if slug == "renamed-schema"))
                .unwrap()[8]
                .clone();
            change_table(spool, "revisions", |rows| {
                let row = rows.iter_mut().find(|row| row[2] == note_rev).unwrap();
                let Bytes(raw) = &row[11] else {
                    panic!("expected note metadata bytes");
                };
                row[11] = Bytes(change_note_metadata(raw, |note| {
                    assert_eq!(note.slug, "renamed-schema");
                    assert!(!note.folder_page);
                    note.folder_page = true;
                }));
            });
        }),
    };
    reject_archive(target, false_cover, "false folder_page on non-index note").await;
    assert_uninstalled(target).await;

    // Bidirectional `folder_heads.cover_note_id` invariant:
    // (1) clearing cover_note_id while an active `index` note exists must fail,
    // (2) pointing cover_note_id at a non-index note must fail.
    for clear_cover in [true, false] {
        let broken_cover = match target {
            RestoreTarget::Local { .. } => {
                change_sqlite_archive(path, scratch, "canonical", |db| {
                    if clear_cover {
                        assert_eq!(
                        db.execute(
                            "UPDATE folder_heads SET cover_note_id=NULL WHERE cover_note_id IS NOT NULL",
                            [],
                        )
                        .unwrap(),
                        1
                    );
                    } else {
                        let non_index: String = db
                            .query_row(
                                "SELECT note_id FROM note_heads WHERE slug='renamed-schema'",
                                [],
                                |row| row.get(0),
                            )
                            .unwrap();
                        assert_eq!(
                            db.execute(
                                "UPDATE folder_heads SET cover_note_id=?1 WHERE is_root=1",
                                [non_index],
                            )
                            .unwrap(),
                            1
                        );
                    }
                })
            }
            RestoreTarget::Cloud(_) => repackage_database(path, "canonical", |spool| {
                let non_index = table_rows(spool, "note_heads")
                    .into_iter()
                    .find(|row| matches!(&row[3], Text(slug) if slug == "renamed-schema"))
                    .unwrap()[1]
                    .clone();
                change_table(spool, "folder_heads", |rows| {
                    let cover = column_index("folder_heads", "cover_note_id");
                    if clear_cover {
                        let covered = rows
                            .iter_mut()
                            .find(|row| !matches!(row[cover], PostgresSpoolValue::Null))
                            .unwrap();
                        covered[cover] = PostgresSpoolValue::Null;
                    } else {
                        let root = rows.iter_mut().find(|row| row[3] == Int(1)).unwrap();
                        root[cover] = non_index;
                    }
                });
            }),
        };
        reject_archive(
            target,
            broken_cover,
            ("folder cover invariant", clear_cover),
        )
        .await;
    }

    let cycle = match target {
        RestoreTarget::Local { .. } => {
            change_sqlite_archive_unchecked(path, scratch, "canonical", |db| {
                assert_eq!(
                    db.execute(
                        "UPDATE folder_heads SET parent_folder_id=folder_id
                         WHERE (space_id, folder_id) = (
                             SELECT space_id, folder_id FROM folder_heads WHERE is_root=0 LIMIT 1
                         )",
                        []
                    )
                    .unwrap(),
                    1
                );
            })
        }
        RestoreTarget::Cloud(_) => repackage_database(path, "canonical", |spool| {
            change_table(spool, "folder_heads", |rows| {
                let child = rows.iter_mut().find(|row| row[3] == Int(0)).unwrap();
                child[2] = child[1].clone();
            });
        }),
    };
    reject_archive(target, cycle, "self-referential folder").await;

    // A closed collab session on a purged note, a closed session with an
    // active owner_id, and a checkpoint with lease=0 and seq=1 must fail.
    for case in [
        "closed_on_purged",
        "closed_with_owner",
        "checkpoint_zero_lease",
    ] {
        let bad_collab = match target {
            RestoreTarget::Local { .. } => {
                change_sqlite_archive_unchecked(path, scratch, "canonical", |db| {
                    let (space_id, purged_note, purged_rev, purged_seq): (
                        String,
                        String,
                        String,
                        i64,
                    ) = db
                        .query_row(
                            "SELECT space_id, note_id, head_rev_id, updated_seq
                         FROM note_heads WHERE lifecycle_state='purged' LIMIT 1",
                            [],
                            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                        )
                        .unwrap();
                    let (active_note, active_rev, active_seq): (String, String, i64) = db
                    .query_row(
                        "SELECT note_id, head_rev_id, updated_seq
                         FROM note_heads WHERE doc_class='user-doc' AND lifecycle_state='active' LIMIT 1",
                        [],
                        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                    )
                    .unwrap();
                    match case {
                        "closed_on_purged" => {
                            db.execute(
                            "INSERT INTO collab_sessions
                                (space_id,note_id,lease_epoch,lineage_epoch,carrier_rev_id,
                                 yrs_snapshot_blake3,room_state,owner_id,updated_seq,yrs_snapshot_blob)
                             VALUES(?1,?2,1,1,?3,NULL,'closed',NULL,?4,NULL)",
                            rusqlite::params![space_id, purged_note, purged_rev, purged_seq],
                        )
                        .unwrap();
                            db.execute(
                                "INSERT INTO collab_checkpoints VALUES(?1,?2,0,0,0)",
                                rusqlite::params![space_id, purged_note],
                            )
                            .unwrap();
                        }
                        "closed_with_owner" => {
                            db.execute(
                            "INSERT INTO collab_sessions
                                (space_id,note_id,lease_epoch,lineage_epoch,carrier_rev_id,
                                 yrs_snapshot_blake3,room_state,owner_id,updated_seq,yrs_snapshot_blob)
                             VALUES(?1,?2,1,1,?3,NULL,'closed','ghost-owner',?4,NULL)",
                            rusqlite::params![space_id, active_note, active_rev, active_seq],
                        )
                        .unwrap();
                            db.execute(
                                "INSERT INTO collab_checkpoints VALUES(?1,?2,0,0,0)",
                                rusqlite::params![space_id, active_note],
                            )
                            .unwrap();
                        }
                        _ => {
                            db.execute(
                            "INSERT INTO collab_sessions
                                (space_id,note_id,lease_epoch,lineage_epoch,carrier_rev_id,
                                 yrs_snapshot_blake3,room_state,owner_id,updated_seq,yrs_snapshot_blob)
                             VALUES(?1,?2,1,1,?3,NULL,'closed',NULL,?4,NULL)",
                            rusqlite::params![space_id, active_note, active_rev, active_seq],
                        )
                        .unwrap();
                            db.execute(
                                "INSERT INTO collab_checkpoints VALUES(?1,?2,0,1,0)",
                                rusqlite::params![space_id, active_note],
                            )
                            .unwrap();
                        }
                    }
                })
            }
            RestoreTarget::Cloud(_) => repackage_database(path, "canonical", |spool| {
                let heads = table_rows(spool, "note_heads");
                let purged = heads
                    .iter()
                    .find(|r| matches!(&r[11], Text(s) if s == "purged"))
                    .unwrap()
                    .clone();
                let active = heads
                    .iter()
                    .find(|r| {
                        matches!(&r[7], Text(c) if c == "user-doc")
                            && matches!(&r[11], Text(s) if s == "active")
                    })
                    .unwrap()
                    .clone();
                let (target_note, owner_val, cp_seq) = match case {
                    "closed_on_purged" => (&purged, PostgresSpoolValue::Null, 0_i64),
                    "closed_with_owner" => (&active, Text("ghost-owner".into()), 0_i64),
                    _ => (&active, PostgresSpoolValue::Null, 1_i64),
                };
                change_table(spool, "collab_sessions", |rows| {
                    rows.push(vec![
                        target_note[0].clone(),
                        target_note[1].clone(),
                        Int(1),
                        Int(1),
                        target_note[8].clone(),
                        PostgresSpoolValue::Null,
                        Text("closed".into()),
                        owner_val,
                        target_note[15].clone(),
                        PostgresSpoolValue::Null,
                    ]);
                });
                change_table(spool, "collab_checkpoints", |rows| {
                    rows.push(vec![
                        target_note[0].clone(),
                        target_note[1].clone(),
                        Int(0),
                        Int(cp_seq),
                        Int(0),
                    ]);
                });
            }),
        };
        reject_archive(target, bad_collab, ("collab invariant", case)).await;
    }

    // A chat_proposals row referencing a non-tool entry or mismatched call_id
    // must be rejected on both SQLite and Cloud archives.
    let bad_proposal = match target {
        RestoreTarget::Local { .. } => change_sqlite_archive(path, scratch, "canonical", |db| {
            let (space_id, thread_id, entry_seq, created_seq): (String, String, i64, i64) = db
                .query_row(
                    "SELECT space_id, thread_id, entry_seq, created_space_seq
                     FROM chat_entries WHERE entry_seq >= 2 LIMIT 1",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                )
                .unwrap();
            let envelope = "{}";
            let digest = blake3::hash(envelope.as_bytes());
            db.execute(
                "INSERT INTO chat_proposals
                    (space_id,thread_id,entry_seq,model_entry_seq,call_id,effect_kind,
                     envelope_json,envelope_blake3,created_space_seq)
                 VALUES(?1,?2,?3,?4,'call_mismatch','create_note',?5,?6,?7)",
                rusqlite::params![
                    space_id,
                    thread_id,
                    entry_seq,
                    entry_seq - 1,
                    envelope,
                    digest.as_bytes().as_slice(),
                    created_seq,
                ],
            )
            .unwrap();
        }),
        RestoreTarget::Cloud(_) => repackage_database(path, "canonical", |spool| {
            let entry = table_rows(spool, "chat_entries")
                .into_iter()
                .find(|row| matches!(row[2], Int(seq) if seq >= 2))
                .or_else(|| table_rows(spool, "chat_entries").into_iter().next())
                .unwrap();
            let Int(entry_seq) = entry[2] else {
                unreachable!()
            };
            let model_seq = (entry_seq - 1).max(1);
            let envelope = "{}";
            let digest = blake3::hash(envelope.as_bytes());
            change_table(spool, "chat_proposals", |rows| {
                rows.push(vec![
                    entry[0].clone(),
                    entry[1].clone(),
                    entry[2].clone(),
                    Int(model_seq),
                    Text("call_mismatch".into()),
                    Text("create_note".into()),
                    Text(envelope.into()),
                    Bytes(digest.as_bytes().to_vec()),
                    entry[17].clone(),
                ]);
            });
        }),
    };
    reject_archive(target, bad_proposal, "chat_proposals mismatch").await;
    assert_uninstalled(target).await;
}
