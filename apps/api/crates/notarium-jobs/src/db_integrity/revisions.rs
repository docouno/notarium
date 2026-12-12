//! The immutable revision selected by the reader must belong to the retained head.
mod shape;

use super::*;
use notarium_canonical::codec::{
    chat_thread_kind_to_db, doc_class_to_db, lifecycle_to_db, verify_schema_descriptor,
};
use notarium_core::{
    classes::DocClass,
    ids::{AgentRunId, NoteId, PrincipalId, RevisionId},
    model::Lifecycle,
};

fn invalid_history() -> PortError {
    invalid(ValidationReason::InvalidArchive)
}

pub(super) fn metadata(
    kind: &str,
    owner: &str,
    raw: &[u8],
) -> Result<RevisionMetadataPayload, PortError> {
    use RevisionMetadataPayload::*;
    shape::check(kind, raw)?;
    let value = RevisionMetadataEnvelope::decode(raw)
        .map_err(|_| invalid_history())?
        .payload;
    let matches = match (&value, kind) {
        (Folder(f), "folder") => {
            f.folder_id.as_str() == owner
                && f.is_root == f.parent_folder_id.is_none()
                && (!f.is_root || f.lifecycle == Lifecycle::Active)
                && f.parent_folder_id.as_ref() != Some(&f.folder_id)
        }
        (Note(n), "note") => n.note_id.as_str() == owner,
        (Thread(t), "thread") => t.thread_id.as_str() == owner,
        (Rank(r), "rank") => {
            owner == format!("{}:{}:{}", r.view_note_id, r.view_key, r.target_note_id)
        }
        (AgentRun(r), "agent_run") => r.run_id.as_str() == owner,
        _ => false,
    };
    if !matches {
        return Err(invalid_history());
    }
    Ok(value)
}

// Current parents drive live reads. Immutable parents drive seed and historical access.
fn head_link(value: &RevisionMetadataPayload) -> Option<&str> {
    use RevisionMetadataPayload::*;
    match value {
        Folder(f) => f.parent_folder_id.as_ref().map(|p| p.as_str()),
        Note(n) => Some(n.parent_folder_id.as_str()),
        Thread(t) => t.project_folder_id.as_ref().map(|p| p.as_str()),
        AgentRun(_) | Rank(_) => None,
    }
}

// Reader-visible note paths and authorization fields must describe the
// selected revision. Thread taint has a separate monotonicity check.
fn head_witness(rev: &str, value: &RevisionMetadataPayload) -> Key {
    let parent = head_link(value).unwrap_or("");
    match value {
        RevisionMetadataPayload::Folder(f) => key(&[
            rev,
            parent,
            f.cover_note_id.as_ref().map_or("", NoteId::as_str),
        ]),
        RevisionMetadataPayload::Note(n) => key(&[
            rev,
            parent,
            doc_class_to_db(n.doc_class),
            lifecycle_to_db(n.lifecycle),
            &n.byte_size.to_string(),
            &n.visibility_mask.to_string(),
            &n.slug,
            &n.slug_fold,
        ]),
        RevisionMetadataPayload::Thread(t) => key(&[
            rev,
            parent,
            chat_thread_kind_to_db(t.kind),
            t.owner_id.as_str(),
            &t.head_leaf_seq.get().to_string(),
        ]),
        _ => key(&[rev, parent]),
    }
}

fn check_taint(live: i64, required: u32, tainted: bool) -> Result<(), PortError> {
    let live = u32::try_from(live).map_err(|_| invalid_history())?;
    // Older revisions may record only the boolean. Any nonempty mask
    // preserves that witness without inventing a particular taint bit.
    if live & required != required || (tainted && live == 0) {
        return Err(invalid_history());
    }
    Ok(())
}

fn stored_ids(
    rev: &str,
    actor: &str,
    run: Option<&str>,
    restored: Option<&str>,
) -> Result<(), PortError> {
    RevisionId::parse(rev).map_err(|_| invalid_history())?;
    PrincipalId::parse(actor).map_err(|_| invalid_history())?;
    if let Some(id) = run {
        AgentRunId::parse(id).map_err(|_| invalid_history())?;
    }
    if let Some(id) = restored {
        RevisionId::parse(id).map_err(|_| invalid_history())?;
    }
    Ok(())
}

fn schema_descriptor(
    revision: &str,
    note: &str,
    raw: &[u8],
    fingerprint: &[u8],
) -> Result<(NoteId, RevisionId), PortError> {
    let revision = RevisionId::parse(revision).map_err(|_| invalid_history())?;
    let note = NoteId::parse(note).map_err(|_| invalid_history())?;
    verify_schema_descriptor(raw, fingerprint).map_err(|_| invalid_history())?;
    Ok((note, revision))
}

// The installation writes distinct note and schema revision IDs. The note
// head can move afterwards, but the original carrier must remain readable.
fn schema_carrier(
    value: &RevisionMetadataPayload,
    (note, schema): &(NoteId, RevisionId),
) -> Result<(), PortError> {
    if !matches!(value, RevisionMetadataPayload::Note(n)
        if n.note_id == *note && n.schema_revision.as_ref() == Some(schema)
            && n.doc_class == DocClass::UserDoc && n.lifecycle == Lifecycle::Active)
    {
        return Err(invalid_history());
    }
    Ok(())
}

fn sqlite_schemas(db: &Connection, cancellation: &Cancellation) -> Result<(), PortError> {
    // Historical reads can still select a superseded schema.
    let mut schemas = db
        .prepare(
            "SELECT s.schema_rev_id,s.schema_note_id,s.descriptor_msgpack,s.descriptor_fingerprint,
                    s.space_id,p.history_incarnation,s.created_seq,s.visibility_seq
             FROM space_field_schemas s LEFT JOIN spaces p ON p.space_id=s.space_id",
        )
        .map_err(sql_error)?;
    let mut carrier = db
        .prepare(
            "SELECT r.visibility_seq,r.metadata_msgpack FROM revisions r
             JOIN change_commands c ON c.space_id=r.space_id AND c.history_incarnation=r.history_incarnation
               AND c.last_seq=r.space_seq AND c.first_seq=c.last_seq AND c.command_kind='update_space_schema'
             WHERE r.space_id=?1 AND r.history_incarnation=?2 AND r.entity_type='note'
               AND r.entity_key=?3 AND r.space_seq=?4 LIMIT 2",
        )
        .map_err(sql_error)?;
    let mut rows = schemas.query([]).map_err(sql_error)?;
    while let Some(row) = rows.next().map_err(sql_error)? {
        check_cancelled(cancellation)?;
        let value = |column: usize| row.get_ref(column).map_err(sql_error);
        let malformed = |_| invalid_history();
        let note = value(1)?.as_str().map_err(malformed)?;
        let sequence = value(6)?.as_i64().map_err(malformed)?;
        let schema = schema_descriptor(
            value(0)?.as_str().map_err(malformed)?,
            note,
            value(2)?.as_blob().map_err(malformed)?,
            value(3)?.as_blob().map_err(malformed)?,
        )?;
        let mut versions = carrier
            .query(params![
                value(4)?.as_str().map_err(malformed)?,
                value(5)?.as_blob().map_err(malformed)?,
                note,
                sequence,
            ])
            .map_err(sql_error)?;
        let version = versions
            .next()
            .map_err(sql_error)?
            .ok_or_else(invalid_history)?;
        if sequence != value(7)?.as_i64().map_err(malformed)?
            || sequence != version.get::<_, i64>(0).map_err(sql_error)?
        {
            return Err(invalid_history());
        }
        let raw = version
            .get_ref(1)
            .map_err(sql_error)?
            .as_blob()
            .map_err(malformed)?;
        schema_carrier(&metadata("note", note, raw)?, &schema)?;
        if versions.next().map_err(sql_error)?.is_some() {
            return Err(invalid_history());
        }
    }
    Ok(())
}

pub(super) fn sqlite(db: &Connection, cancellation: &Cancellation) -> Result<u64, PortError> {
    sqlite_schemas(db, cancellation)?;
    let bad: bool = db.query_row(
        "SELECT EXISTS (SELECT 1 FROM note_heads n WHERE
           (n.lifecycle_state='purged')<>EXISTS(SELECT 1 FROM revision_purge_fences p
             WHERE p.space_id=n.space_id AND p.note_id=n.note_id))
           OR EXISTS (SELECT 1 FROM revision_purge_fences p WHERE NOT EXISTS(
             SELECT 1 FROM note_heads n WHERE n.space_id=p.space_id AND n.note_id=p.note_id AND n.lifecycle_state='purged'))",
        [], |r| r.get(0)).map_err(sql_error)?;
    if bad {
        return Err(invalid_history());
    }

    let mut all = db.prepare(
        "SELECT r.entity_type,r.entity_key,r.rev_id,r.metadata_msgpack,r.actor_id,r.agent_run_id,r.restored_from_rev_id,
                s.last_seq>=r.visibility_seq AND s.history_incarnation=r.history_incarnation,
                r.space_id,r.content_blake3,c.raw_size,s.root_folder_id,
                CASE r.entity_type
                 WHEN 'folder' THEN EXISTS(SELECT 1 FROM folder_heads f WHERE f.space_id=r.space_id AND f.folder_id=r.entity_key)
                 WHEN 'note' THEN EXISTS(SELECT 1 FROM note_heads n WHERE n.space_id=r.space_id AND n.note_id=r.entity_key
                                          AND (n.lifecycle_state<>'purged' OR r.content_blake3 IS NULL))
                 WHEN 'agent_run' THEN EXISTS(SELECT 1 FROM agent_run_heads a WHERE a.space_id=r.space_id AND a.run_id=r.entity_key)
                 ELSE 1 END,
                CASE WHEN r.entity_type='thread' THEN (SELECT t.ext_space_tainted_mask FROM chat_threads t
                  WHERE t.space_id=r.space_id AND t.thread_id=r.entity_key) END
         FROM revisions r LEFT JOIN spaces s ON s.space_id=r.space_id
         LEFT JOIN blob_catalog c ON r.entity_type='note' AND c.space_id=r.space_id AND c.content_blake3=r.content_blake3",
    ).map_err(sql_error)?;
    let mut revision_count = 0;
    let mut rows = all.query([]).map_err(sql_error)?;
    while let Some(row) = rows.next().map_err(sql_error)? {
        check_cancelled(cancellation)?;
        revision_count += 1;
        if row.get::<_, Option<bool>>(7).map_err(sql_error)? != Some(true)
            || !row.get::<_, bool>(12).map_err(sql_error)?
        {
            return Err(invalid_history());
        }
        let rev: String = row.get(2).map_err(sql_error)?;
        let actor: String = row.get(4).map_err(sql_error)?;
        stored_ids(
            &rev,
            &actor,
            row.get::<_, Option<String>>(5)
                .map_err(sql_error)?
                .as_deref(),
            row.get::<_, Option<String>>(6)
                .map_err(sql_error)?
                .as_deref(),
        )?;
        let kind: String = row.get(0).map_err(sql_error)?;
        let owner: String = row.get(1).map_err(sql_error)?;
        let raw = row
            .get_ref(3)
            .map_err(sql_error)?
            .as_blob()
            .map_err(|_| invalid_history())?;
        let value = metadata(&kind, &owner, raw)?;
        match value {
            RevisionMetadataPayload::Thread(t) => {
                check_taint(row.get(13).map_err(sql_error)?, t.taint_mask, t.tainted)?;
            }
            RevisionMetadataPayload::Note(_) => {
                let digest: Option<Vec<u8>> = row.get(9).map_err(sql_error)?;
                if note_size(&value, digest.as_deref())?
                    != row.get::<_, Option<i64>>(10).map_err(sql_error)?
                {
                    return Err(invalid(ValidationReason::InvalidDigest));
                }
            }
            RevisionMetadataPayload::Folder(folder)
                if folder.is_root
                    != (folder.folder_id.as_str()
                        == row.get::<_, String>(11).map_err(sql_error)?) =>
            {
                return Err(invalid_history());
            }
            _ => {}
        }
    }
    let mut heads = db.prepare(
        "SELECT space_id,'folder',folder_id,head_rev_id,parent_folder_id,cover_note_id,NULL,NULL,NULL,NULL,NULL,NULL FROM folder_heads
         UNION ALL SELECT space_id,'note',note_id,head_rev_id,parent_folder_id,doc_class,lifecycle_state,byte_size,visibility_mask,slug,slug_fold,last_actor_id FROM note_heads
         UNION ALL SELECT space_id,'thread',thread_id,head_rev_id,project_folder_id,kind,owner_id,head_leaf_seq,NULL,NULL,NULL,NULL FROM chat_threads
         UNION ALL SELECT space_id,'rank',view_note_id||':'||view_key||':'||target_note_id,rank_rev_id,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL FROM view_rank_overlays
         UNION ALL SELECT space_id,'agent_run',run_id,run_revision,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL FROM agent_run_heads",
    ).map_err(sql_error)?;
    let mut latest = db
        .prepare(
            "SELECT rev_id,metadata_msgpack,visibility_seq,space_seq FROM revisions
         WHERE space_id=?1 AND entity_type=?2 AND entity_key=?3
         ORDER BY visibility_seq DESC,space_seq DESC LIMIT 2",
        )
        .map_err(sql_error)?;
    let mut roots = db.prepare(
        "SELECT 1 FROM revisions WHERE space_id=?1 AND entity_type='folder' AND entity_key=?2 AND visibility_seq=0 AND space_seq=0",
    ).map_err(sql_error)?;
    let mut rows = heads.query([]).map_err(sql_error)?;
    while let Some(row) = rows.next().map_err(sql_error)? {
        check_cancelled(cancellation)?;
        let space: String = row.get(0).map_err(sql_error)?;
        let kind: String = row.get(1).map_err(sql_error)?;
        if kind == "note" {
            PrincipalId::parse(&row.get::<_, String>(11).map_err(sql_error)?)
                .map_err(|_| invalid_history())?;
            if row.get::<_, String>(6).map_err(sql_error)? == "purged" {
                continue;
            }
        }
        let owner: String = row.get(2).map_err(sql_error)?;
        let expected: String = row.get(3).map_err(sql_error)?;
        let link: Option<String> = row.get(4).map_err(sql_error)?;
        let mut versions = latest
            .query(params![space, kind, owner])
            .map_err(sql_error)?;
        let current = versions
            .next()
            .map_err(sql_error)?
            .ok_or_else(invalid_history)?;
        let rev: String = current.get(0).map_err(sql_error)?;
        let payload = metadata(
            &kind,
            &owner,
            current
                .get_ref(1)
                .map_err(sql_error)?
                .as_blob()
                .map_err(|_| invalid_history())?,
        )?;
        let order = (
            current.get::<_, i64>(2).map_err(sql_error)?,
            current.get::<_, i64>(3).map_err(sql_error)?,
        );
        if rev != expected || head_link(&payload) != link.as_deref() {
            return Err(invalid_history());
        }
        match payload {
            RevisionMetadataPayload::Folder(f)
                if row
                    .get::<_, Option<String>>(5)
                    .map_err(sql_error)?
                    .as_deref()
                    != f.cover_note_id.as_ref().map(NoteId::as_str) =>
            {
                return Err(invalid_history());
            }
            RevisionMetadataPayload::Note(n)
                if row.get::<_, String>(5).map_err(sql_error)? != doc_class_to_db(n.doc_class)
                    || row.get::<_, String>(6).map_err(sql_error)?
                        != lifecycle_to_db(n.lifecycle)
                    || u64::try_from(row.get::<_, i64>(7).map_err(sql_error)?).ok()
                        != Some(n.byte_size)
                    || row.get::<_, i32>(8).map_err(sql_error)? != n.visibility_mask
                    || row.get::<_, String>(9).map_err(sql_error)? != n.slug
                    || row.get::<_, String>(10).map_err(sql_error)? != n.slug_fold =>
            {
                return Err(invalid_history());
            }
            RevisionMetadataPayload::Thread(t)
                if row.get::<_, String>(5).map_err(sql_error)?
                    != chat_thread_kind_to_db(t.kind)
                    || row.get::<_, String>(6).map_err(sql_error)? != t.owner_id.as_str()
                    || u64::try_from(row.get::<_, i64>(7).map_err(sql_error)?).ok()
                        != Some(t.head_leaf_seq.get()) =>
            {
                return Err(invalid_history());
            }
            _ => {}
        }
        if let Some(second) = versions.next().map_err(sql_error)?
            && (
                second.get::<_, i64>(2).map_err(sql_error)?,
                second.get::<_, i64>(3).map_err(sql_error)?,
            ) == order
        {
            return Err(invalid_history());
        }
        if kind == "folder"
            && link.is_none()
            && !roots.exists(params![space, owner]).map_err(sql_error)?
        {
            return Err(invalid_history());
        }
    }
    Ok(revision_count)
}

type Key = [u8; 32];

pub(super) fn key(fields: &[&str]) -> Key {
    let mut hash = blake3::Hasher::new();
    for s in fields {
        scalar(&mut hash, b't', s.as_bytes());
    }
    *hash.finalize().as_bytes()
}

#[derive(Default)]
struct Entity {
    head: Option<Key>,
    latest: Option<((i64, i64), Key)>,
    tie: bool,
    at_zero: bool,
    root: bool,
    folder_is_root: Option<bool>,
    needs_owner: bool,
    has_owner: bool,
    has_note_content: bool,
}

#[derive(Default)]
pub(super) struct Histories {
    entities: BTreeMap<Key, Entity>,
    schemas: BTreeMap<Key, SchemaWitness>,
    threads: BTreeMap<Key, ThreadEntries>,
    // Each Space and its room and revision sequence bounds meet in one
    // partition. Room rows have a Space ID but no incarnation of their own.
    cuts: BTreeMap<Key, SpaceCut>,
    collab: BTreeMap<Key, CollabBounds>,
}

// In spool order an installation first needs its original note revision,
// then its command in that revision's history. A later edit of the same
// note can carry the same schema ID, but cannot satisfy the command check.
enum SchemaWitness {
    Carrier((NoteId, RevisionId)),
    Command([u8; 16]),
}

fn schema_key(space: &str, sequence: i64) -> Key {
    let mut hash = blake3::Hasher::new();
    scalar(&mut hash, b't', space.as_bytes());
    scalar(&mut hash, b'i', &sequence.to_be_bytes());
    *hash.finalize().as_bytes()
}

#[derive(Default)]
struct ThreadEntries {
    missing_tip: i64,
    next: i64,
    largest: i64,
    required_mask: u32,
    tainted: bool,
}

#[derive(Default)]
struct SpaceCut {
    incarnation: Option<[u8; 16]>,
    last_seq: Option<i64>,
    command_end: bool,
    used: i64,
}

#[derive(Default)]
struct CollabBounds {
    session: Option<(i64, bool)>,
    wal_or_snapshot_lease: i64,
    has_coverage: bool,
}

impl Histories {
    pub(super) fn len(&self) -> usize {
        self.entities.len()
            + self.schemas.len()
            + self.threads.len()
            + self.cuts.len()
            + self.collab.len()
    }
}

fn string(value: &PostgresSpoolValue) -> Result<&str, PortError> {
    match value {
        PostgresSpoolValue::Text(s) => Ok(s),
        _ => Err(invalid_history()),
    }
}
fn optional(value: &PostgresSpoolValue) -> Result<Option<&str>, PortError> {
    match value {
        PostgresSpoolValue::Null => Ok(None),
        _ => string(value).map(Some),
    }
}
fn int(value: &PostgresSpoolValue) -> Result<i64, PortError> {
    match value {
        PostgresSpoolValue::Int(n) => Ok(*n),
        _ => Err(invalid_history()),
    }
}
fn bytes(value: &PostgresSpoolValue) -> Result<&[u8], PortError> {
    match value {
        PostgresSpoolValue::Bytes(b) => Ok(b),
        _ => Err(invalid_history()),
    }
}

impl Partition<'_> {
    pub(super) fn includes(&self, key: &Key) -> bool {
        !self.full
            && (self.bits == 0
                || u16::from_be_bytes([key[0], key[1]]) >> (16 - self.bits) == self.prefix)
    }

    pub(super) fn history_row(
        &mut self,
        table: &str,
        row: &[PostgresSpoolValue],
    ) -> Result<Option<RevisionMetadataPayload>, PortError> {
        if self.full {
            return Ok(None);
        }
        if table == "space_field_schemas" {
            let id = schema_key(string(&row[0])?, int(&row[6])?);
            if self.includes(&id) {
                let schema = schema_descriptor(
                    string(&row[1])?,
                    string(&row[2])?,
                    bytes(&row[4])?,
                    bytes(&row[5])?,
                )?;
                if row[6] != row[7]
                    || self
                        .history
                        .schemas
                        .insert(id, SchemaWitness::Carrier(schema))
                        .is_some()
                {
                    return Err(invalid_history());
                }
            }
            return Ok(None);
        }
        if table == "change_commands"
            && !self.history.schemas.is_empty()
            && row[3] == row[4]
            && string(&row[5])? == "update_space_schema"
        {
            let id = schema_key(string(&row[0])?, int(&row[4])?);
            if let Some(SchemaWitness::Command(history)) = self.history.schemas.get(&id)
                && history.as_slice() == bytes(&row[1])?
            {
                self.history.schemas.remove(&id);
            }
        }
        if matches!(
            table,
            "spaces" | "revisions" | "collab_sessions" | "change_commands"
        ) {
            let scope = key(&[string(&row[0])?]);
            if self.includes(&scope) {
                let cut = self.history.cuts.entry(scope).or_default();
                if table == "collab_sessions" {
                    cut.used = cut.used.max(int(&row[8])?);
                } else if table == "change_commands" {
                    // The spool puts spaces first. Keep only the witness for the
                    // advertised boundary, regardless of command ID ordering.
                    let history = bytes(&row[1])?;
                    cut.command_end |= cut.last_seq == Some(int(&row[4])?)
                        && cut.incarnation.is_some_and(|inc| inc.as_slice() == history);
                } else {
                    let incarnation = bytes(&row[1])?.try_into().map_err(|_| invalid_history())?;
                    if cut
                        .incarnation
                        .replace(incarnation)
                        .is_some_and(|old| old != incarnation)
                    {
                        return Err(invalid_history());
                    }
                    if table == "spaces" {
                        cut.last_seq = Some(int(&row[9])?);
                    } else {
                        cut.used = cut.used.max(int(&row[6])?);
                    }
                }
            }
        }
        if matches!(
            table,
            "collab_sessions" | "collab_checkpoints" | "collab_update_log"
        ) {
            let id = key(&[string(&row[0])?, "collab", string(&row[1])?]);
            if self.includes(&id) {
                let bounds = self.history.collab.entry(id).or_default();
                let lease = int(&row[2])?;
                if table == "collab_sessions" {
                    bounds.session = Some((lease, matches!(row[5], PostgresSpoolValue::Bytes(_))));
                } else {
                    bounds.wal_or_snapshot_lease = bounds.wal_or_snapshot_lease.max(lease);
                    bounds.has_coverage |= table == "collab_checkpoints" && int(&row[3])? != 0;
                }
            }
        }
        // The spool orders thread revisions, heads and entries. Accumulate
        // taint first, then check the tip and allocation boundary.
        if table == "chat_entries" {
            let id = key(&[string(&row[0])?, "thread", string(&row[1])?]);
            if self.includes(&id) {
                let thread = self
                    .history
                    .threads
                    .get_mut(&id)
                    .ok_or_else(invalid_history)?;
                let seq = int(&row[2])?;
                thread.largest = thread.largest.max(seq);
                if thread.missing_tip == seq {
                    thread.missing_tip = 0;
                }
            }
            return Ok(None);
        }
        if table == "revisions" {
            let (space, rev, kind, owner) = (
                string(&row[0])?,
                string(&row[2])?,
                string(&row[3])?,
                string(&row[4])?,
            );
            let id = key(&[space, kind, owner]);
            let included = self.includes(&id);
            let carrier = if kind == "note" && !self.history.schemas.is_empty() {
                self.history
                    .schemas
                    .get_mut(&schema_key(space, int(&row[5])?))
            } else {
                None
            };
            if included || carrier.is_some() {
                stored_ids(
                    rev,
                    string(&row[13])?,
                    optional(&row[15])?,
                    optional(&row[9])?,
                )?;
                let value = metadata(kind, owner, bytes(&row[11])?)?;
                if let Some(carrier) = carrier {
                    let SchemaWitness::Carrier(schema) = carrier else {
                        return Err(invalid_history());
                    };
                    if row[5] != row[6] {
                        return Err(invalid_history());
                    }
                    schema_carrier(&value, schema)?;
                    *carrier = SchemaWitness::Command(
                        bytes(&row[1])?.try_into().map_err(|_| invalid_history())?,
                    );
                }
                if !included {
                    return Ok(Some(value));
                }
                if let RevisionMetadataPayload::Thread(t) = &value {
                    let thread = self.history.threads.entry(id).or_default();
                    thread.required_mask |= t.taint_mask;
                    thread.tainted |= t.tainted;
                }
                let state = self.history.entities.entry(id).or_default();
                state.needs_owner = kind != "rank";
                state.has_note_content |=
                    kind == "note" && !matches!(row[10], PostgresSpoolValue::Null);
                if let RevisionMetadataPayload::Folder(f) = &value
                    && state
                        .folder_is_root
                        .replace(f.is_root)
                        .is_some_and(|previous| previous != f.is_root)
                {
                    return Err(invalid_history());
                }
                let order = (int(&row[6])?, int(&row[5])?);
                if order == (0, 0)
                    && matches!(value, RevisionMetadataPayload::Folder(ref f) if f.is_root)
                {
                    state.at_zero = true;
                }
                let witness = head_witness(rev, &value);
                match state.latest {
                    Some((old, _)) if old == order => state.tie = true,
                    Some((old, _)) if old > order => {}
                    _ => {
                        state.latest = Some((order, witness));
                        state.tie = false;
                    }
                }
                return Ok(Some(value));
            }
            return Ok(None);
        }
        let (kind, owner, rev, link): (&str, std::borrow::Cow<'_, str>, &str, Option<&str>) =
            match table {
                "folder_heads" => (
                    "folder",
                    string(&row[1])?.into(),
                    string(&row[15])?,
                    optional(&row[2])?,
                ),
                "note_heads" => (
                    "note",
                    string(&row[1])?.into(),
                    string(&row[8])?,
                    Some(string(&row[2])?),
                ),
                "chat_threads" => (
                    "thread",
                    string(&row[2])?.into(),
                    string(&row[8])?,
                    optional(&row[5])?,
                ),
                "view_rank_overlays" => (
                    "rank",
                    format!(
                        "{}:{}:{}",
                        string(&row[1])?,
                        string(&row[2])?,
                        string(&row[3])?
                    )
                    .into(),
                    string(&row[7])?,
                    None,
                ),
                "agent_run_heads" => ("agent_run", string(&row[2])?.into(), string(&row[3])?, None),
                _ => return Ok(None),
            };
        let space = string(&row[0])?;
        let id = key(&[space, kind, &owner]);
        if self.includes(&id) {
            if table == "chat_threads" {
                let thread = self
                    .history
                    .threads
                    .get_mut(&id)
                    .ok_or_else(invalid_history)?;
                check_taint(int(&row[11])?, thread.required_mask, thread.tainted)?;
                thread.missing_tip = int(&row[7])?;
                thread.next = int(&row[9])?;
            }
            let state = self.history.entities.entry(id).or_default();
            state.has_owner = true;
            if table == "note_heads" {
                PrincipalId::parse(string(&row[20])?).map_err(|_| invalid_history())?;
                // A purge tombstone owns no carrier, including historical versions.
                if string(&row[11])? == "purged" {
                    return Ok(None);
                }
            }
            let parent = link.unwrap_or("");
            state.head = Some(match table {
                "folder_heads" => {
                    let cover = optional(&row[11])?;
                    if let Some(note) = cover {
                        NoteId::parse(note).map_err(|_| invalid_history())?;
                    }
                    key(&[rev, parent, cover.unwrap_or("")])
                }
                "note_heads" => key(&[
                    rev,
                    parent,
                    string(&row[7])?,
                    string(&row[11])?,
                    &int(&row[10])?.to_string(),
                    &int(&row[12])?.to_string(),
                    string(&row[3])?,
                    string(&row[4])?,
                ]),
                "chat_threads" => key(&[
                    rev,
                    parent,
                    string(&row[3])?,
                    string(&row[4])?,
                    &int(&row[7])?.to_string(),
                ]),
                _ => key(&[rev, parent]),
            });
            state.root = kind == "folder" && link.is_none();
        }
        Ok(None)
    }

    pub(super) fn check_histories(&self) -> Result<(), PortError> {
        if self.history.cuts.values().any(|cut| {
            cut.last_seq
                .is_none_or(|last| last < cut.used || (last != 0 && !cut.command_end))
        }) || !self.history.schemas.is_empty()
            || self.history.threads.values().any(|thread| {
                thread.missing_tip != 0 || thread.largest.checked_add(1) != Some(thread.next)
            })
            || self.history.collab.values().any(|bounds| {
                bounds.session.is_none_or(|(lease, snapshot)| {
                    bounds.wal_or_snapshot_lease > lease || bounds.has_coverage && !snapshot
                })
            })
            || self.history.entities.values().any(|e| {
                e.needs_owner && !e.has_owner
                    || e.has_note_content && e.head.is_none()
                    || e.head.is_some()
                        && (e.tie || e.head != e.latest.map(|(_, rev)| rev) || e.root && !e.at_zero)
            })
        {
            return Err(invalid_history());
        }
        Ok(())
    }
}
