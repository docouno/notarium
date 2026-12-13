//! The immutable revision selected by the reader must belong to the retained head.
mod changes;
mod ranks;
mod shape;

use super::*;
use notarium_canonical::chats::{valid_chat_title, verify_chat_body};
use notarium_canonical::codec::{
    FolderRevisionMetadata, chat_thread_kind_to_db, doc_class_to_db, lifecycle_to_db,
    normalize_slug_key, normalize_title_key, verify_schema_descriptor,
};
use notarium_core::{
    classes::DocClass,
    ids::{AgentRunId, CommandKey, NoteId, PrincipalId, RevisionId},
    model::Lifecycle,
    ports::ChatThreadKind,
};
use notarium_syntax::unicode::PortableFilename;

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
                && f.is_project == f.project_slug.is_some()
                && (!f.is_root || f.lifecycle == Lifecycle::Active)
                && f.parent_folder_id.as_ref() != Some(&f.folder_id)
        }
        (Note(n), "note") => {
            n.note_id.as_str() == owner
                && (!n.folder_page
                    || (n.doc_class == DocClass::UserDoc
                        && n.slug == "index"
                        && n.slug_fold == "index"))
        }
        (Thread(t), "thread") => t.thread_id.as_str() == owner && valid_chat_title(&t.title),
        (Rank(r), "rank") => {
            owner == format!("{}:{}:{}", r.view_note_id, r.view_key, r.target_note_id)
                && notarium_canonical::domain::board::decode_rank_u128(&r.sort_rank_lexo).is_ok()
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

// The DDL binds is_root to the parent and is_project to the project slug.
// The reader uses lock presence, independent of the JSON spelling.
#[derive(PartialEq)]
struct FolderFields<'a> {
    lifecycle: &'a str,
    slug: &'a str,
    slug_fold: &'a str,
    display_name: &'a str,
    project_slug: Option<&'a str>,
    description: Option<&'a str>,
    cover: Option<&'a str>,
    write_locked: bool,
}

impl<'a> From<&'a FolderRevisionMetadata> for FolderFields<'a> {
    fn from(f: &'a FolderRevisionMetadata) -> Self {
        Self {
            lifecycle: lifecycle_to_db(f.lifecycle),
            slug: &f.slug,
            slug_fold: &f.slug_fold,
            display_name: &f.display_name,
            project_slug: f.project_slug.as_deref(),
            description: f.description.as_deref(),
            cover: f.cover_note_id.as_ref().map(NoteId::as_str),
            write_locked: f.write_locked,
        }
    }
}

impl FolderFields<'_> {
    fn check_paths(&self, project_fold: Option<&str>) -> Result<(), PortError> {
        // A project may use a different key from its folder's sibling key.
        let fold = |slug: &str| normalize_slug_key(slug).map_err(|_| invalid_history());
        if fold(self.slug)? != self.slug_fold
            || self.project_slug.map(fold).transpose()?.as_deref() != project_fold
        {
            return Err(invalid_history());
        }
        Ok(())
    }

    fn witness(&self, rev: &str, parent: &str, visibility_seq: i64) -> Key {
        let mut hash = blake3::Hasher::new();
        scalar(&mut hash, b'i', &visibility_seq.to_be_bytes());
        for field in [
            rev,
            parent,
            self.lifecycle,
            self.slug,
            self.slug_fold,
            self.display_name,
        ] {
            scalar(&mut hash, b't', field.as_bytes());
        }
        for field in [self.project_slug, self.description, self.cover] {
            match field {
                Some(text) => scalar(&mut hash, b't', text.as_bytes()),
                None => scalar(&mut hash, b'n', &[]),
            };
        }
        hash.update(&[u8::from(self.write_locked)]);
        *hash.finalize().as_bytes()
    }
}

// Reader-visible paths and authorization fields must describe the
// selected revision. Thread taint has a separate monotonicity check.
fn head_witness(
    rev: &str,
    visibility_seq: i64,
    value: &RevisionMetadataPayload,
) -> Result<Option<Key>, PortError> {
    let parent = head_link(value).unwrap_or("");
    Ok(Some(match value {
        RevisionMetadataPayload::Folder(f) => {
            FolderFields::from(f).witness(rev, parent, visibility_seq)
        }
        RevisionMetadataPayload::Note(n) => key(&[
            rev,
            parent,
            doc_class_to_db(n.doc_class),
            lifecycle_to_db(n.lifecycle),
            &n.byte_size.to_string(),
            &n.visibility_mask.to_string(),
            &n.slug,
            &n.slug_fold,
            &n.title,
            &visibility_seq.to_string(),
        ]),
        RevisionMetadataPayload::Thread(t) => key(&[
            rev,
            parent,
            chat_thread_kind_to_db(t.kind),
            t.owner_id.as_str(),
            &t.head_leaf_seq.get().to_string(),
            &t.title,
            &visibility_seq.to_string(),
        ]),
        RevisionMetadataPayload::Rank(r) => return ranks::expected(rev, visibility_seq, r),
        RevisionMetadataPayload::AgentRun(_) => key(&[rev, parent, &visibility_seq.to_string()]),
    }))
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

fn timestamp(sec: i64, nsec: i64) -> Result<(), PortError> {
    let nsec = i32::try_from(nsec).map_err(|_| invalid_history())?;
    decode_timestamp_parts(sec, nsec).map_err(|_| invalid_history())?;
    Ok(())
}

// The parent and the two skip pointers exist exactly when the branch
// reaches their distance. A fork can start another root at any entry seq.
pub(super) fn parent_depth(depth: i64, links: [Option<i64>; 3]) -> Result<Option<i64>, PortError> {
    let depth = u32::try_from(depth).map_err(|_| invalid_history())?;
    if links.map(|link| link.is_some()) != [depth >= 1, depth >= 16, depth >= 256] {
        return Err(invalid_history());
    }
    Ok(depth.checked_sub(1).map(i64::from))
}

// The projection reads the entry's own revision. The branch reader also
// decodes the author, optional run and tool key, even without links.
pub(super) fn chat_entry(
    rev: &str,
    author: &str,
    run: Option<&str>,
    tool: Option<&str>,
    tainted: bool,
    live_mask: i64,
) -> Result<(), PortError> {
    stored_ids(rev, author, run, None)?;
    if let Some(id) = tool {
        CommandKey::parse(id).map_err(|_| invalid_history())?;
    }
    check_taint(live_mask, 0, tainted)
}

pub(super) fn chat_content(
    kind: &str,
    format: i64,
    inline: Option<&str>,
    human_origin: Option<i64>,
) -> Result<(), PortError> {
    // Queue handoff reads the original author category. Redaction keeps
    // it, and readers conservatively handle missing historical values.
    if kind != "redacted" && human_origin.is_some_and(|value| value != i64::from(kind == "human")) {
        return Err(invalid_history());
    }
    let format = i32::try_from(format).map_err(|_| invalid_history())?;
    verify_chat_body(format, kind, inline).map_err(|_| invalid_history())
}

// A purge keeps a readable head, even when no revision remains to witness it.
fn note_head(
    note: &str,
    parent: &str,
    revision: &str,
    actor: &str,
    successor: Option<&str>,
    created: (i64, i64),
    updated: (i64, i64),
) -> Result<(), PortError> {
    let malformed = |_| invalid_history();
    NoteId::parse(note).map_err(malformed)?;
    FolderId::parse(parent).map_err(malformed)?;
    stored_ids(revision, actor, None, None)?;
    if let Some(id) = successor {
        NoteId::parse(id).map_err(malformed)?;
    }
    timestamp(created.0, created.1)?;
    timestamp(updated.0, updated.1)
}

fn note_lookup_keys(
    note: &str,
    slug: &str,
    slug_fold: &str,
    title: &str,
    title_fold: &str,
    purged: bool,
) -> Result<(), PortError> {
    let valid = if purged {
        // The purge writer preserves the exact ID spelling, including legacy case.
        slug.strip_prefix("purged-") == Some(note)
            && slug_fold == slug
            && title.is_empty()
            && title_fold.is_empty()
    } else {
        // Every current slug must fit with the Markdown extension, including
        // folder covers. Historical titles can exceed the current write limit.
        normalize_slug_key(slug).map_err(|_| invalid_history())? == slug_fold
            && PortableFilename::note_slug(slug).is_ok()
            && normalize_title_key(title) == title_fold
    };
    if !valid {
        return Err(invalid_history());
    }
    Ok(())
}

// Both sequences must fit the Space cut. The initial root can start at zero.
fn head_sequence(created: i64, updated: i64) -> Result<i64, PortError> {
    if created < 0 || created > updated {
        return Err(invalid_history());
    }
    Ok(updated)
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

// Incarnation and upper sequence columns of every RebindOnRestore table,
// in canonical manifest order. A retirement's owner epoch is not a Space seq.
pub(super) fn rebound_columns(table: &str) -> Option<(usize, Option<usize>)> {
    Some(match table {
        "space_schema_clears" => (1, Some(2)),
        "revisions" => (1, Some(6)),
        "revision_purge_fences" => (1, Some(3)),
        "blob_retirements" => (2, None),
        "change_commands" => (1, Some(4)),
        "change_log" => (2, Some(5)),
        "agent_run_heads" => (1, Some(4)),
        "chat_threads" => (1, Some(13)),
        "pending_purges" => (2, Some(9)),
        _ => return None,
    })
}

fn sqlite_rebound(db: &Connection, cancellation: &Cancellation) -> Result<(), PortError> {
    use notarium_canonical::schema::manifest::{CANONICAL_TABLES, HistoryIncarnationPolicy};

    for table in CANONICAL_TABLES {
        // The revision and journal scans already check the Space and history.
        if table.history_incarnation != HistoryIncarnationPolicy::RebindOnRestore
            || matches!(table.name, "revisions" | "change_commands" | "change_log")
        {
            continue;
        }
        check_cancelled(cancellation)?;
        let (_, upper) = rebound_columns(table.name).ok_or_else(invalid_history)?;
        let bound = upper.map_or_else(String::new, |index| {
            let column = table.columns[index].name;
            format!(" OR typeof(r.{column})<>'integer' OR r.{column}>s.last_seq")
        });
        // Only compiled manifest identifiers are interpolated.
        let sql = format!(
            "SELECT 1 FROM {} r LEFT JOIN spaces s ON s.space_id=r.space_id
             WHERE r.history_incarnation IS NOT s.history_incarnation{bound} LIMIT 1",
            table.name
        );
        if db
            .prepare(&sql)
            .map_err(sql_error)?
            .exists([])
            .map_err(sql_error)?
        {
            return Err(invalid_history());
        }
    }
    Ok(())
}

fn sqlite_schemas(db: &Connection, cancellation: &Cancellation) -> Result<(), PortError> {
    // Historical reads can still select a superseded schema.
    let mut schemas = db
        .prepare(
            "SELECT s.schema_rev_id,s.schema_note_id,s.descriptor_msgpack,s.descriptor_fingerprint,
                    s.space_id,p.history_incarnation,s.created_seq,s.visibility_seq,
                    s.is_current=(
                      NOT EXISTS(SELECT 1 FROM space_field_schemas n
                        WHERE n.space_id=s.space_id AND n.visibility_seq>s.visibility_seq)
                      AND NOT EXISTS(SELECT 1 FROM space_schema_clears c
                        WHERE c.space_id=s.space_id AND c.history_incarnation=p.history_incarnation
                          AND c.clear_seq>=s.visibility_seq))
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
        if !row.get::<_, bool>(8).map_err(sql_error)?
            || sequence != value(7)?.as_i64().map_err(malformed)?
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

pub(super) fn sqlite_optional_text(value: ValueRef<'_>) -> Result<Option<&str>, PortError> {
    match value {
        ValueRef::Null => Ok(None),
        value => value.as_str().map(Some).map_err(|_| invalid_history()),
    }
}

fn sqlite_note_heads(db: &Connection, cancellation: &Cancellation) -> Result<(), PortError> {
    let bad: bool = db.query_row(
        "SELECT EXISTS (SELECT 1 FROM revision_purge_fences p WHERE NOT EXISTS(
             SELECT 1 FROM note_heads n WHERE n.space_id=p.space_id AND n.note_id=p.note_id AND n.lifecycle_state='purged'))",
        [], |r| r.get(0)).map_err(sql_error)?;
    if bad {
        return Err(invalid_history());
    }
    // Validate the folded title here so only the original is held alongside revision metadata.
    let mut notes = db
        .prepare(
            "SELECT note_id,parent_folder_id,head_rev_id,last_actor_id,settlement_successor_id,
                created_at_sec,created_at_nsec,updated_at_sec,updated_at_nsec,
                visibility_mask,slug,slug_fold,title,title_fold,lifecycle_state,
                EXISTS(SELECT 1 FROM revision_purge_fences p
                  WHERE p.space_id=n.space_id AND p.note_id=n.note_id)
         FROM note_heads n",
        )
        .map_err(sql_error)?;
    let mut rows = notes.query([]).map_err(sql_error)?;
    while let Some(row) = rows.next().map_err(sql_error)? {
        check_cancelled(cancellation)?;
        let text = |index: usize| {
            row.get_ref(index)
                .map_err(sql_error)?
                .as_str()
                .map_err(|_| invalid_history())
        };
        let integer = |index: usize| row.get::<_, i64>(index).map_err(sql_error);
        note_head(
            text(0)?,
            text(1)?,
            text(2)?,
            text(3)?,
            sqlite_optional_text(row.get_ref(4).map_err(sql_error)?)?,
            (integer(5)?, integer(6)?),
            (integer(7)?, integer(8)?),
        )?;
        row.get::<_, i32>(9).map_err(sql_error)?;
        let purged = text(14)? == "purged";
        if purged != row.get::<_, bool>(15).map_err(sql_error)? {
            return Err(invalid_history());
        }
        note_lookup_keys(text(0)?, text(10)?, text(11)?, text(12)?, text(13)?, purged)?;
    }
    Ok(())
}

pub(super) fn sqlite(db: &Connection, cancellation: &Cancellation) -> Result<u64, PortError> {
    sqlite_rebound(db, cancellation)?;
    changes::sqlite(db, cancellation)?;
    sqlite_schemas(db, cancellation)?;
    sqlite_note_heads(db, cancellation)?;
    let mut all = db.prepare(
        "SELECT r.entity_type,r.entity_key,r.rev_id,r.metadata_msgpack,r.actor_id,r.agent_run_id,r.restored_from_rev_id,
                typeof(r.space_seq)='integer' AND typeof(r.visibility_seq)='integer'
                  AND s.last_seq>=r.visibility_seq AND s.history_incarnation=r.history_incarnation,
                r.space_id,r.content_blake3,c.raw_size,s.root_folder_id,
                CASE r.entity_type
                 WHEN 'folder' THEN EXISTS(SELECT 1 FROM folder_heads f WHERE f.space_id=r.space_id AND f.folder_id=r.entity_key)
                 WHEN 'note' THEN EXISTS(SELECT 1 FROM note_heads n WHERE n.space_id=r.space_id AND n.note_id=r.entity_key
                                          AND (n.lifecycle_state<>'purged' OR r.content_blake3 IS NULL))
                   AND (r.parent_rev_id IS NULL OR EXISTS(
                     SELECT 1 FROM revisions p WHERE p.space_id=r.space_id AND p.rev_id=r.parent_rev_id
                       AND p.entity_type='note' AND p.entity_key=r.entity_key AND p.space_seq<r.space_seq))
                   AND (r.restored_from_rev_id IS NULL OR EXISTS(
                     SELECT 1 FROM revisions p WHERE p.space_id=r.space_id AND p.rev_id=r.restored_from_rev_id
                       AND p.entity_type='note' AND p.entity_key=r.entity_key AND p.space_seq<r.space_seq))
                 WHEN 'agent_run' THEN EXISTS(SELECT 1 FROM agent_run_heads a WHERE a.space_id=r.space_id AND a.run_id=r.entity_key)
                 ELSE 1 END,
                t.ext_space_tainted_mask,
                r.created_at_sec,r.created_at_nsec,e.entry_seq,
                CASE WHEN r.entity_type='thread' AND e.entry_seq IS NULL THEN EXISTS(
                  SELECT 1 FROM change_commands c INDEXED BY uq_change_commands_last_seq
                  WHERE c.space_id=r.space_id AND c.history_incarnation=r.history_incarnation
                    AND c.last_seq=r.space_seq AND c.first_seq=r.space_seq
                    AND c.command_kind IN ('append_chat','consume_chat_input')) ELSE 0 END,t.kind
         FROM revisions r LEFT JOIN spaces s ON s.space_id=r.space_id
         LEFT JOIN blob_catalog c ON r.entity_type='note' AND c.space_id=r.space_id AND c.content_blake3=r.content_blake3
         LEFT JOIN chat_threads t ON t.space_id=r.space_id AND t.thread_id=CASE WHEN r.entity_type='thread' THEN r.entity_key END
         LEFT JOIN chat_entries e INDEXED BY idx_chat_entries_created_change
           ON e.space_id=r.space_id AND e.created_space_seq=r.space_seq
             AND e.thread_id=CASE WHEN r.entity_type='thread' THEN r.entity_key END",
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
        timestamp(
            row.get(14).map_err(sql_error)?,
            row.get(15).map_err(sql_error)?,
        )?;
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
                // A fork can later select another leaf. At creation the new
                // entry itself was the leaf, even if it has since been erased.
                if row.get::<_, String>(18).map_err(sql_error)? != chat_thread_kind_to_db(t.kind)
                    || row.get::<_, bool>(17).map_err(sql_error)?
                    || row
                        .get::<_, Option<i64>>(16)
                        .map_err(sql_error)?
                        .is_some_and(|seq| u64::try_from(seq).ok() != Some(t.head_leaf_seq.get()))
                {
                    return Err(invalid_history());
                }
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
    ranks::sqlite(db, cancellation)?;
    let mut heads = db.prepare(
        "SELECT space_id,'folder',folder_id,head_rev_id,parent_folder_id,cover_note_id,f.lifecycle_state,display_name,project_slug,f.slug,f.slug_fold,
                created_seq,updated_seq,last_seq,project_slug_fold,description,write_lock_json,
                f.updated_at_sec,f.updated_at_nsec,NULL,NULL FROM folder_heads f JOIN spaces USING(space_id)
         UNION ALL SELECT space_id,'note',note_id,head_rev_id,parent_folder_id,doc_class,n.lifecycle_state,byte_size,visibility_mask,n.slug,n.slug_fold,
                created_seq,updated_seq,last_seq,n.title,NULL,NULL,NULL,NULL,NULL,NULL FROM note_heads n JOIN spaces USING(space_id)
         UNION ALL SELECT space_id,'thread',thread_id,head_rev_id,project_folder_id,kind,t.owner_id,head_leaf_seq,active_run_id,t.title,NULL,
                created_seq,updated_seq,last_seq,active_run_epoch,active_run_generation,active_epoch,
                t.updated_at_sec,t.updated_at_nsec,t.created_at_sec,t.created_at_nsec FROM chat_threads t JOIN spaces USING(space_id)
         UNION ALL SELECT space_id,'agent_run',run_id,run_revision,NULL,NULL,NULL,NULL,NULL,NULL,NULL,
                NULL,last_seq,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL FROM agent_run_heads",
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
        if matches!(kind.as_str(), "folder" | "note" | "thread")
            && head_sequence(
                row.get(11).map_err(sql_error)?,
                row.get(12).map_err(sql_error)?,
            )? > row.get::<_, i64>(13).map_err(sql_error)?
        {
            return Err(invalid_history());
        }
        let text = |index: usize| {
            row.get_ref(index)
                .map_err(sql_error)?
                .as_str()
                .map_err(|_| invalid_history())
        };
        if kind == "note" && text(6)? == "purged" {
            continue;
        }
        let owner: String = row.get(2).map_err(sql_error)?;
        let expected: String = row.get(3).map_err(sql_error)?;
        let optional = |index: usize| sqlite_optional_text(row.get_ref(index).map_err(sql_error)?);
        if matches!(kind.as_str(), "folder" | "thread") {
            timestamp(
                row.get(17).map_err(sql_error)?,
                row.get(18).map_err(sql_error)?,
            )?;
        }
        if kind == "thread" {
            timestamp(
                row.get(19).map_err(sql_error)?,
                row.get(20).map_err(sql_error)?,
            )?;
            stored_ids(&expected, text(6)?, None, None)?;
            chat::active_run(
                optional(8)?,
                row.get(14).map_err(sql_error)?,
                optional(15)?,
                row.get(16).map_err(sql_error)?,
            )?;
        }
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
        // A command can publish several effects at the same visibility sequence.
        if rev != expected
            || head_link(&payload) != link.as_deref()
            || row.get::<_, i64>(12).map_err(sql_error)? != order.0
        {
            return Err(invalid_history());
        }
        match payload {
            RevisionMetadataPayload::Folder(f) => {
                let fields = FolderFields {
                    lifecycle: text(6)?,
                    slug: text(9)?,
                    slug_fold: text(10)?,
                    display_name: text(7)?,
                    project_slug: optional(8)?,
                    description: optional(15)?,
                    cover: optional(5)?,
                    write_locked: optional(16)?.is_some(),
                };
                if fields != FolderFields::from(&f) {
                    return Err(invalid_history());
                }
                fields.check_paths(optional(14)?)?;
            }
            RevisionMetadataPayload::Note(n)
                if text(5)? != doc_class_to_db(n.doc_class)
                    || text(6)? != lifecycle_to_db(n.lifecycle)
                    || u64::try_from(row.get::<_, i64>(7).map_err(sql_error)?).ok()
                        != Some(n.byte_size)
                    || row.get::<_, i32>(8).map_err(sql_error)? != n.visibility_mask
                    || text(9)? != n.slug
                    || text(10)? != n.slug_fold
                    || text(14)? != n.title =>
            {
                return Err(invalid_history());
            }
            RevisionMetadataPayload::Thread(t)
                if text(5)? != chat_thread_kind_to_db(t.kind)
                    || text(6)? != t.owner_id.as_str()
                    || text(9)? != t.title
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
    // A rollback revision witnesses the absence of a rank overlay.
    latest: Option<((i64, i64), Option<Key>)>,
    tie: bool,
    at_zero: bool,
    root: bool,
    folder_is_root: Option<bool>,
    purged: bool,
    requires_note_head: bool,
}

#[derive(Default)]
struct NoteRevision {
    sequence: Option<i64>,
    first_reference: Option<i64>,
}

#[derive(Default)]
pub(super) struct Histories {
    entities: BTreeMap<Key, Entity>,
    note_revisions: BTreeMap<Key, NoteRevision>,
    effects: BTreeMap<Key, changes::EffectSource>,
    effect_owners: BTreeSet<(Key, Key)>,
    schemas: BTreeMap<Key, SchemaWitness>,
    threads: BTreeMap<Key, ThreadEntries>,
    thread_changes: BTreeMap<Key, ThreadChange>,
    input_targets: BTreeMap<Key, bool>,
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

fn sequence_key(space: &str, sequence: i64) -> Key {
    let mut hash = blake3::Hasher::new();
    scalar(&mut hash, b't', space.as_bytes());
    scalar(&mut hash, b'i', &sequence.to_be_bytes());
    *hash.finalize().as_bytes()
}

#[derive(Default)]
struct ThreadEntries {
    kind: Option<ChatThreadKind>,
    pending: u8,
    missing_tip: i64,
    next: i64,
    largest: i64,
    required_mask: u32,
    tainted: bool,
    live_mask: i64,
    created: i64,
    updated: i64,
}

// Only an append can bind an entry to a thread revision. A fork can
// select an old leaf without creating an entry. Some queue commands
// record an event without a revision. Follow the spool order, retaining
// only fixed-size witnesses partitioned by Space and sequence.
struct ThreadChange {
    revision: Key,
    leaf: i64,
    keeper: bool,
    consume: bool,
    event: ChatEvent,
}

enum ChatEvent {
    RevisionOnly,
    AppendCommand(Key),
    LoggedThread(Key),
}

#[derive(Default)]
struct SpaceCut {
    incarnation: [u8; 16],
    active_epoch: i64,
    last_seq: i64,
    logged: i64,
    command_end: i64,
    latest_schema: i64,
    current_schema: i64,
    last_clear: i64,
}

impl SpaceCut {
    fn valid(&self) -> bool {
        let expected = if self.latest_schema > self.last_clear {
            self.latest_schema
        } else {
            0
        };
        self.logged == self.last_seq && self.current_schema == expected
    }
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
            + self.note_revisions.len()
            + self.effects.len()
            + self.effect_owners.len()
            + self.schemas.len()
            + self.threads.len()
            + self.thread_changes.len()
            + self.input_targets.len()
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

    // The spool puts spaces first. Check each rebound row in its Space's
    // partition without retaining a second set of command or clear keys.
    fn check_cut(&mut self, table: &str, row: &[PostgresSpoolValue]) -> Result<(), PortError> {
        let (history, upper) = match table {
            "spaces" => {
                let scope = key(&[string(&row[0])?]);
                if self.includes(&scope) {
                    self.history.cuts.insert(
                        scope,
                        SpaceCut {
                            incarnation: bytes(&row[1])?
                                .try_into()
                                .map_err(|_| invalid_history())?,
                            active_epoch: int(&row[8])?,
                            last_seq: int(&row[9])?,
                            ..SpaceCut::default()
                        },
                    );
                }
                return Ok(());
            }
            "folder_heads" => (None, Some(17)),
            "note_heads" => (None, Some(15)),
            "space_field_schemas" => (None, Some(7)),
            "collab_sessions" => (None, Some(8)),
            _ => {
                let Some((history, upper)) = rebound_columns(table) else {
                    return Ok(());
                };
                (Some(history), upper)
            }
        };
        let scope = key(&[string(&row[0])?]);
        if !self.includes(&scope) {
            return Ok(());
        }
        let cut = self
            .history
            .cuts
            .get_mut(&scope)
            .ok_or_else(invalid_history)?;
        if let Some(column) = history
            && bytes(&row[column])? != cut.incarnation
        {
            return Err(invalid_history());
        }
        let Some(column) = upper else {
            return Ok(());
        };
        let sequence = int(&row[column])?;
        if sequence > cut.last_seq {
            return Err(invalid_history());
        }
        match table {
            "folder_heads" | "note_heads" | "chat_threads" => {
                head_sequence(int(&row[column - 1])?, sequence)?;
                if table == "chat_threads" {
                    let epoch = match &row[18] {
                        PostgresSpoolValue::Null => None,
                        value => Some(int(value)?),
                    };
                    chat::active_run(
                        optional(&row[10])?,
                        epoch,
                        optional(&row[19])?,
                        cut.active_epoch,
                    )?;
                }
            }
            "change_log" => {
                changes::check_event(row)?;
                cut.event(int(&row[1])?, int(&row[4])?, sequence)?;
            }
            "space_schema_clears" => cut.last_clear = cut.last_clear.max(sequence),
            "space_field_schemas" => {
                cut.latest_schema = cut.latest_schema.max(sequence);
                if int(&row[3])? == 1 {
                    cut.current_schema = sequence;
                }
            }
            _ => {}
        }
        Ok(())
    }

    pub(super) fn chat_branch(&mut self, row: &[PostgresSpoolValue]) -> Result<(), PortError> {
        let space = string(&row[0])?;
        let thread = string(&row[1])?;
        let seq = int(&row[2])?;
        let link = |index: usize| match &row[index] {
            PostgresSpoolValue::Null => Ok(None),
            value => int(value).map(Some),
        };
        let links = [link(3)?, link(15)?, link(16)?];
        let depth = int(&row[14])?;
        let parent_depth = parent_depth(depth, links)?;
        // Compare depths in the parent's partition. Check each longer
        // jump exactly once, in the partition of the originating entry.
        if !self.replay {
            let mut record = |entry: i64, depth: i64, flag| {
                self.domain_key(
                    "chat_depth",
                    &[space, thread, &entry.to_string()],
                    &depth.to_be_bytes(),
                    flag,
                );
            };
            record(seq, depth, PRESENT);
            if let (Some(parent), Some(depth)) = (links[0], parent_depth) {
                record(parent, depth, REQUIRED);
            }
        }
        let check = !self.replay && self.includes(&sequence_key(space, int(&row[17])?));
        let anchor = egress::Anchor::new(optional(&row[8])?, link(24)?);
        self.branches.push(
            key(&[space, thread]),
            seq,
            (links, anchor),
            link(22)?,
            check,
            |_| Ok(None),
        )
    }

    pub(super) fn history_row(
        &mut self,
        table: &str,
        row: &[PostgresSpoolValue],
    ) -> Result<Option<RevisionMetadataPayload>, PortError> {
        if self.full {
            return Ok(None);
        }
        self.check_cut(table, row)?;
        self.check_change(table, row)?;
        if table == "chat_pending_inputs" {
            let space = string(&row[0])?;
            let owner = string(&row[1])?;
            let id = key(&[space, "thread", owner]);
            let consumed = match &row[12] {
                PostgresSpoolValue::Null => None,
                value => Some(int(value)?),
            };
            if self.includes(&id) {
                let thread = self
                    .history
                    .threads
                    .get_mut(&id)
                    .ok_or_else(invalid_history)?;
                let input = chat::QueuedInput {
                    id: string(&row[2])?,
                    ordinal: int(&row[3])?,
                    author: string(&row[4])?,
                    inline: optional(&row[5])?,
                    base: int(&row[7])?,
                    run: string(&row[8])?,
                    status: string(&row[10])?,
                    enqueued: int(&row[11])?,
                    consumed,
                    cancelled_by: optional(&row[13])?,
                };
                input.check(thread.next)?;
                if input.status == "pending" {
                    if thread.pending >= PENDING_CHAT_QUEUE_LIMIT {
                        return Err(invalid_history());
                    }
                    thread.pending += 1;
                }
            }
            // This witness can belong to a different partition than the thread.
            if let Some(seq) = consumed {
                // Visit the creation event's partition too. A direct append
                // cannot satisfy a queued handoff even if its author matches.
                let target = key(&[space, owner, &seq.to_string()]);
                if self.history.input_targets.remove(&target) == Some(false) {
                    return Err(invalid_history());
                }
                self.domain_key(
                    "consumed_input",
                    &[space, owner, string(&row[4])?],
                    &seq.to_be_bytes(),
                    REQUIRED | UNIQUE,
                );
            }
            return Ok(None);
        }
        if table == "space_field_schemas" {
            let id = sequence_key(string(&row[0])?, int(&row[6])?);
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
            && row[3] == row[4]
            && (!self.history.schemas.is_empty() || !self.history.thread_changes.is_empty())
        {
            match string(&row[5])? {
                "update_space_schema" => {
                    let id = sequence_key(string(&row[0])?, int(&row[4])?);
                    if let Some(SchemaWitness::Command(history)) = self.history.schemas.get(&id)
                        && history.as_slice() == bytes(&row[1])?
                    {
                        self.history.schemas.remove(&id);
                    }
                }
                kind @ ("append_chat" | "consume_chat_input") => {
                    let id = sequence_key(string(&row[0])?, int(&row[4])?);
                    if let Some(change) = self.history.thread_changes.get_mut(&id) {
                        change.consume = kind == "consume_chat_input";
                        change.event = ChatEvent::AppendCommand(key(&[string(&row[2])?]));
                    }
                }
                _ => {}
            }
        }
        if table == "change_log"
            && row[4] == row[5]
            && string(&row[6])? == "thread"
            && string(&row[8])? == "edit"
        {
            let space = string(&row[0])?;
            let thread = string(&row[7])?;
            let id = sequence_key(space, int(&row[1])?);
            if let Some(change) = self.history.thread_changes.get_mut(&id)
                && let ChatEvent::AppendCommand(command) = &change.event
                && *command == key(&[string(&row[3])?])
                && change.revision == key(&[thread, string(&row[9])?])
            {
                change.event = ChatEvent::LoggedThread(key(&[space, "thread", thread]));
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
            let space = string(&row[0])?;
            let owner = string(&row[1])?;
            let rev = string(&row[4])?;
            let id = key(&[space, "thread", owner]);
            let seq = int(&row[2])?;
            self.chat_branch(row)?;
            let created = int(&row[17])?;
            // Handoff reads the consumed human entry under the run that
            // processed it, which can differ from the run at enqueue.
            let kind = string(&row[5])?;
            let handoff = matches!(row[8], PostgresSpoolValue::Text(_))
                && (kind == "human"
                    || (kind == "redacted" && matches!(row[20], PostgresSpoolValue::Int(1))));
            if handoff {
                self.domain_key(
                    "consumed_input",
                    &[space, owner, string(&row[7])?],
                    &seq.to_be_bytes(),
                    PRESENT,
                );
            }
            let event = sequence_key(space, created);
            if self.includes(&event) {
                let change = self
                    .history
                    .thread_changes
                    .remove(&event)
                    .ok_or_else(invalid_history)?;
                if !matches!(change.event, ChatEvent::LoggedThread(thread) if thread == id)
                    || change.leaf != seq
                    || change.revision == key(&[owner, rev])
                    || (change.consume && !handoff)
                {
                    return Err(invalid_history());
                }
                self.branches.check_scope(
                    space,
                    optional(&row[23])?,
                    change.consume,
                    change.keeper,
                )?;
                // The queue follows entries in the spool. Keep the command
                // requirement in this partition until its input arrives.
                if handoff {
                    let target = key(&[space, owner, &seq.to_string()]);
                    self.history.input_targets.insert(target, change.consume);
                }
            }
            if self.includes(&id) {
                let thread = self
                    .history
                    .threads
                    .get_mut(&id)
                    .ok_or_else(invalid_history)?;
                chat_entry(
                    rev,
                    string(&row[7])?,
                    optional(&row[8])?,
                    optional(&row[6])?,
                    int(&row[12])? != 0,
                    thread.live_mask,
                )?;
                let origin = match &row[20] {
                    PostgresSpoolValue::Null => None,
                    value => Some(int(value)?),
                };
                chat_content(string(&row[5])?, int(&row[21])?, optional(&row[9])?, origin)?;
                if created <= thread.created
                    || created > thread.updated
                    || matches!(&row[18], PostgresSpoolValue::Int(redacted)
                        if *redacted <= created || *redacted > thread.updated)
                {
                    return Err(invalid_history());
                }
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
            if kind == "rank" {
                // A purge erases all rank history at either endpoint. Check the
                // note partitions even when this rank belongs to another one.
                let mut parts = owner.split(':');
                let (Some(view), Some(_), Some(target), None) =
                    (parts.next(), parts.next(), parts.next(), parts.next())
                else {
                    return Err(invalid_history());
                };
                for note in [view, target] {
                    let id = key(&[space, "note", note]);
                    if self.includes(&id) {
                        self.history
                            .entities
                            .entry(id)
                            .or_default()
                            .requires_note_head = true;
                    }
                }
            }
            if kind == "note" {
                // A rollback may restore a tombstone. Use event order within
                // the command, since multiple events share a visibility cut.
                // The earliest incoming link suffices regardless of spool order.
                let seq = int(&row[5])?;
                let source = key(&[space, owner, rev]);
                if self.includes(&source) {
                    self.history
                        .note_revisions
                        .entry(source)
                        .or_default()
                        .sequence = Some(seq);
                }
                for target in [optional(&row[7])?, optional(&row[9])?]
                    .into_iter()
                    .flatten()
                {
                    let id = key(&[space, owner, target]);
                    if self.includes(&id) {
                        let revision = self.history.note_revisions.entry(id).or_default();
                        revision.first_reference =
                            Some(revision.first_reference.unwrap_or(seq).min(seq));
                    }
                }
            }
            let id = key(&[space, kind, owner]);
            let included = self.includes(&id);
            let change = if kind == "thread" && row[5] == row[6] {
                let sequence = sequence_key(space, int(&row[5])?);
                self.includes(&sequence).then_some(sequence)
            } else {
                None
            };
            let carrier = if kind == "note" && !self.history.schemas.is_empty() {
                self.history
                    .schemas
                    .get_mut(&sequence_key(space, int(&row[5])?))
            } else {
                None
            };
            if included || carrier.is_some() || change.is_some() {
                timestamp(int(&row[17])?, int(&row[18])?)?;
                stored_ids(
                    rev,
                    string(&row[13])?,
                    optional(&row[15])?,
                    optional(&row[9])?,
                )?;
                let value = metadata(kind, owner, bytes(&row[11])?)?;
                if let Some(sequence) = change
                    && let RevisionMetadataPayload::Thread(t) = &value
                {
                    let change = ThreadChange {
                        revision: key(&[owner, rev]),
                        leaf: t.head_leaf_seq.get() as i64,
                        keeper: t.kind == ChatThreadKind::KeeperLog,
                        consume: false,
                        event: ChatEvent::RevisionOnly,
                    };
                    if self
                        .history
                        .thread_changes
                        .insert(sequence, change)
                        .is_some()
                    {
                        return Err(invalid_history());
                    }
                }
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
                    // Historical revisions use the same inheritance policy
                    // as the live thread, whose kind is part of the head key.
                    if thread
                        .kind
                        .replace(t.kind)
                        .is_some_and(|kind| kind != t.kind)
                    {
                        return Err(invalid_history());
                    }
                    thread.required_mask |= t.taint_mask;
                    thread.tainted |= t.tainted;
                }
                let state = self.history.entities.entry(id).or_default();
                state.requires_note_head |=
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
                match state.latest {
                    Some((old, _)) if old == order => state.tie = true,
                    Some((old, _)) if old > order => {}
                    _ => {
                        state.latest = Some((order, head_witness(rev, order.0, &value)?));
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
                timestamp(int(&row[14])?, int(&row[15])?)?;
                timestamp(int(&row[16])?, int(&row[17])?)?;
                stored_ids(rev, string(&row[4])?, None, None)?;
                let thread = self
                    .history
                    .threads
                    .get_mut(&id)
                    .ok_or_else(invalid_history)?;
                thread.live_mask = int(&row[11])?;
                check_taint(thread.live_mask, thread.required_mask, thread.tainted)?;
                thread.created = int(&row[12])?;
                thread.updated = int(&row[13])?;
                thread.missing_tip = int(&row[7])?;
                thread.next = int(&row[9])?;
            }
            let state = self.history.entities.entry(id).or_default();
            if table == "note_heads" {
                note_head(
                    &owner,
                    string(&row[2])?,
                    rev,
                    string(&row[20])?,
                    optional(&row[13])?,
                    (int(&row[16])?, int(&row[17])?),
                    (int(&row[18])?, int(&row[19])?),
                )?;
                let purged = string(&row[11])? == "purged";
                note_lookup_keys(
                    &owner,
                    string(&row[3])?,
                    string(&row[4])?,
                    string(&row[5])?,
                    string(&row[6])?,
                    purged,
                )?;
                // A purge tombstone can outlive all of its revisions.
                if purged {
                    state.purged = true;
                    return Ok(None);
                }
            }
            let parent = link.unwrap_or("");
            state.head = Some(match table {
                "folder_heads" => {
                    timestamp(int(&row[18])?, int(&row[19])?)?;
                    let fields = FolderFields {
                        lifecycle: string(&row[13])?,
                        slug: string(&row[4])?,
                        slug_fold: string(&row[5])?,
                        display_name: string(&row[6])?,
                        project_slug: optional(&row[8])?,
                        description: optional(&row[10])?,
                        cover: optional(&row[11])?,
                        write_locked: optional(&row[12])?.is_some(),
                    };
                    fields.check_paths(optional(&row[9])?)?;
                    fields.witness(rev, parent, int(&row[17])?)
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
                    string(&row[5])?,
                    &int(&row[15])?.to_string(),
                ]),
                "chat_threads" => key(&[
                    rev,
                    parent,
                    string(&row[3])?,
                    string(&row[4])?,
                    &int(&row[7])?.to_string(),
                    string(&row[6])?,
                    &int(&row[13])?.to_string(),
                ]),
                "view_rank_overlays" => ranks::postgres(row)?,
                "agent_run_heads" => key(&[rev, parent, &int(&row[4])?.to_string()]),
                _ => return Err(invalid_history()),
            });
            state.root = kind == "folder" && link.is_none();
        }
        Ok(None)
    }

    pub(super) fn check_histories(&self) -> Result<(), PortError> {
        if self.history.cuts.values().any(|cut| !cut.valid())
            || self.history.note_revisions.values().any(|r| {
                r.sequence
                    .is_none_or(|seq| r.first_reference.is_some_and(|first| seq >= first))
            })
            || !self.history.effects.is_empty()
            || !self.history.effect_owners.is_empty()
            || !self.history.schemas.is_empty()
            || self.history.input_targets.values().any(|&consume| consume)
            || self
                .history
                .thread_changes
                .values()
                .any(|change| !matches!(change.event, ChatEvent::RevisionOnly))
            || self.history.threads.values().any(|thread| {
                thread.missing_tip != 0 || thread.largest.checked_add(1) != Some(thread.next)
            })
            || self.history.collab.values().any(|bounds| {
                bounds.session.is_none_or(|(lease, snapshot)| {
                    bounds.wal_or_snapshot_lease > lease || bounds.has_coverage && !snapshot
                })
            })
            || self.history.entities.values().any(|e| {
                if e.purged {
                    return e.requires_note_head;
                }
                e.tie
                    || e.latest.is_none_or(|(_, expected)| e.head != expected)
                    || e.root && !e.at_zero
            })
        {
            return Err(invalid_history());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chat_depths_follow_branch_links_in_sqlite_and_partitioned_spools() {
        use PostgresSpoolValue::{Int, Null};

        let db = trusted(true).unwrap();
        db.pragma_update(None, "foreign_keys", false).unwrap();
        // Two branches of depth 256, and a fork at depth 15.
        db.execute_batch(
            "INSERT INTO chat_threads
                (space_id,history_incarnation,thread_id,kind,owner_id,title,head_leaf_seq,
                 head_rev_id,next_entry_seq,ext_space_tainted_mask,created_seq,updated_seq,
                 created_at_sec,created_at_nsec,updated_at_sec,updated_at_nsec)
             VALUES ('s',zeroblob(16),'t','personal','a','Chat',515,'r515',516,0,1,516,0,0,0,0);
             WITH RECURSIVE seq(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM seq WHERE i<257)
             INSERT INTO chat_entries
                (space_id,thread_id,entry_seq,parent_seq,revision_id,kind,author_id,inline_text,
                 referenced_notes_json,ext_space_tainted,is_chain_node,branch_depth,
                 anc_16_seq,anc_256_seq,created_space_seq)
             SELECT 's','t',i,nullif(i-1,0),'legacyEntry1','human','legacyActor1','text','[]',0,1,
                    i-1,CASE WHEN i>16 THEN i-16 END,CASE WHEN i>256 THEN i-256 END,i+1 FROM seq
             UNION ALL SELECT 's','t',258,16,'legacyEntry1','human','legacyActor1','text','[]',0,1,16,1,NULL,259
             UNION ALL SELECT 's','t',258+i,nullif(257+i,258),'legacyEntry1','human','legacyActor1','text','[]',0,1,
                    i-1,CASE WHEN i>16 THEN 258+i-16 END,CASE WHEN i>256 THEN 258+i-256 END,259+i FROM seq;
             INSERT INTO revisions
                (space_id,history_incarnation,rev_id,entity_type,entity_key,space_seq,visibility_seq,
                 metadata_msgpack,actor_id,created_at_sec,created_at_nsec)
             SELECT 's',zeroblob(16),'r'||entry_seq,'thread','t',created_space_seq,created_space_seq,
                    x'00','a',0,0 FROM chat_entries;
             INSERT INTO change_commands
             SELECT 's',zeroblob(16),'c'||space_seq,space_seq,space_seq,'append_chat',NULL,0 FROM revisions;
             INSERT INTO change_log
             SELECT 's',space_seq,zeroblob(16),'c'||space_seq,space_seq,space_seq,'thread','t','edit',
                    rev_id,'active',NULL,NULL,0 FROM revisions;",
        )
        .unwrap();
        let check = |valid, case: &str| {
            let cancellation = Cancellation::default();
            let local = check_sqlite_chat_entries(&db, &cancellation);
            assert_eq!(local.is_ok(), valid, "SQLite {case}: {local:?}");
            let spool = Relations(BTreeMap::new()).verify(&cancellation, |keys| {
                if keys.bits == 0 {
                    keys.full = true;
                    return Ok(());
                }
                // The spool reader requires strictly increasing primary keys.
                let mut entries = db
                    .prepare("SELECT * FROM chat_entries ORDER BY entry_seq")
                    .unwrap();
                let mut rows = entries.query([]).unwrap();
                while let Some(entry) = rows.next().unwrap() {
                    let mut row = vec![Null; 25];
                    row[0] = PostgresSpoolValue::Text("s".into());
                    row[1] = PostgresSpoolValue::Text("t".into());
                    for index in [2, 3, 14, 15, 16, 17, 22] {
                        row[index] = entry
                            .get::<_, Option<i64>>(index)
                            .unwrap()
                            .map_or(Null, Int);
                    }
                    keys.chat_branch(&row)?;
                }
                Ok(())
            });
            assert_eq!(spool.is_ok(), valid, "PostgreSQL {case}");
        };
        check(true, "valid branches");
        db.execute_batch(
            "SAVEPOINT compact;
            UPDATE chat_entries SET kind='compaction',compacts_through=259 WHERE entry_seq=515;",
        )
        .unwrap();
        check(true, "checkpoint at the root of this branch");
        for (cut, valid) in [(514, true), (260, true), (258, false), (1, false)] {
            db.execute(
                "UPDATE chat_entries SET compacts_through=?1 WHERE entry_seq=515",
                [cut],
            )
            .unwrap();
            check(valid, "checkpoint must cover an ancestor");
        }
        db.execute_batch("ROLLBACK TO compact; RELEASE compact")
            .unwrap();
        db.execute_batch("SAVEPOINT lose_fork; DELETE FROM chat_entries WHERE entry_seq=258")
            .unwrap();
        check(false, "missing entry outside the selected branch");
        db.execute_batch("ROLLBACK TO lose_fork; RELEASE lose_fork")
            .unwrap();
        for change in [
            "anc_16_seq=1 WHERE entry_seq=275",
            "anc_256_seq=1 WHERE entry_seq=515",
            "branch_depth=15 WHERE entry_seq=1",
            "branch_depth=15 WHERE entry_seq=259",
            "parent_seq=1 WHERE entry_seq=259",
            "branch_depth=17 WHERE entry_seq=258",
            "parent_seq=15 WHERE entry_seq=258",
            "anc_16_seq=1 WHERE entry_seq=16",
            "anc_16_seq=NULL WHERE entry_seq=258",
            "anc_16_seq=2 WHERE entry_seq=258",
            "anc_256_seq=NULL WHERE entry_seq=257",
            "anc_256_seq=2 WHERE entry_seq=257",
        ] {
            db.execute_batch("SAVEPOINT change_link").unwrap();
            assert_eq!(
                db.execute(&format!("UPDATE chat_entries SET {change}"), [])
                    .unwrap(),
                1
            );
            check(false, change);
            db.execute_batch("ROLLBACK TO change_link; RELEASE change_link")
                .unwrap();
        }
    }

    #[test]
    fn chat_spool_resumes_forks_older_than_the_recent_window() {
        use PostgresSpoolValue::{Int, Null, Text};
        // Link a new entry to an old branch whose last entry has already
        // fallen out of the window. Only one extra pass is needed.
        for (target, anchor, valid) in [(1, Some(16), true), (2, Some(16), false), (1, None, false)]
        {
            let mut passes = 0;
            let result = Relations(BTreeMap::new()).verify(&Cancellation::default(), |keys| {
                passes += 1;
                let mut row = vec![Null; 25];
                row[0] = Text("legacySpace1".into());
                row[1] = Text("t".into());
                row[8] = Text("legacyRun001".into());
                let last = branches::WINDOW as i64 + 17;
                for seq in 1..=last {
                    row[2] = Int(seq);
                    row[17] = Int(seq + 1);
                    row[3] = if seq == last {
                        Int(16)
                    } else if seq > 1 && seq <= 16 {
                        Int(seq - 1)
                    } else {
                        Null
                    };
                    row[14] = Int(if seq == last {
                        16
                    } else if seq <= 16 {
                        seq - 1
                    } else {
                        0
                    });
                    if seq == last {
                        row[15] = Int(target);
                    }
                    row[24] = if seq == last {
                        anchor.map_or(Null, Int)
                    } else if seq == 16 {
                        Int(16)
                    } else {
                        Null
                    };
                    keys.chat_branch(&row)?;
                    if !keys.replay {
                        let scope = (seq == 16).then_some("{}");
                        keys.branches
                            .check_scope("legacySpace1", scope, false, true)?;
                    }
                }
                Ok(())
            });
            assert_eq!(passes, 2);
            assert_eq!(result.is_ok(), valid);
        }
    }

    #[test]
    fn compaction_follows_the_branch_across_distant_spool_windows() {
        let window = branches::WINDOW as i64;
        // The branch has four entries. Unrelated roots separate each pair.
        // A cut on the second root has the right depth but is unreachable.
        let last = 3 * window + 1;
        for target in [1, 2] {
            let mut passes = 0;
            let checked = Relations(BTreeMap::new()).verify(&Cancellation::default(), |keys| {
                passes += 1;
                for seq in 1..=last {
                    let parent = (seq > 1 && (seq - 1) % window == 0).then_some(seq - window);
                    keys.branches.push(
                        [1; 32],
                        seq,
                        ([parent, None, None], egress::Anchor::default()),
                        (seq == last).then_some(target),
                        !keys.replay,
                        |_| Ok(None),
                    )?;
                }
                Ok(())
            });
            assert_eq!(passes, 3);
            assert_eq!(checked.is_ok(), target == 1);
        }
    }

    #[test]
    fn a_recorded_append_requires_its_entry_even_after_a_fork() {
        for event in [ChatEvent::RevisionOnly, ChatEvent::LoggedThread([3; 32])] {
            let expected = matches!(event, ChatEvent::RevisionOnly);
            let mut change = Some(ThreadChange {
                revision: [1; 32],
                leaf: 1,
                keeper: false,
                consume: false,
                event,
            });
            let result = Relations(BTreeMap::new()).verify(&Cancellation::default(), |keys| {
                keys.history
                    .thread_changes
                    .insert([2; 32], change.take().unwrap());
                Ok(())
            });
            assert_eq!(result.is_ok(), expected);
        }
    }

    #[test]
    fn note_lookup_keys_follow_the_writer_for_historical_titles() {
        let note = NoteId::from_bytes([1; 16]);
        let check = |title: &str, folded: &str| {
            note_lookup_keys(note.as_str(), "Straße", "strasse", title, folded, false)
        };
        check("Cafe\u{301}", "café").unwrap();
        assert!(check("Report", "invoice").is_err());
        assert!(
            note_lookup_keys(note.as_str(), "Doc", "other", "Report", "report", false).is_err()
        );

        // Check the entire key beyond the indexed prefix, including case-fold expansion.
        let count = notarium_canonical::codec::MAX_MSGPACK_DECODE_BYTES / 2 + 1;
        let title = "İ".repeat(count);
        let folded = "i\u{307}".repeat(count);
        check(&title, &folded).unwrap();
        assert!(check(&"İ".repeat(257), &"i\u{307}".repeat(256)).is_err());
    }

    #[test]
    fn purged_note_keeps_only_the_literal_tombstone_key() {
        let note = "AbCd01234567";
        let slug = "purged-AbCd01234567";
        note_lookup_keys(note, slug, slug, "", "", true).unwrap();
        assert!(note_lookup_keys(note, slug, slug, "", "invoice", true).is_err());
        assert!(note_lookup_keys(note, slug, slug, "Report", "report", true).is_err());
        assert!(note_lookup_keys(note, "old", "old", "", "", true).is_err());
    }

    #[test]
    fn thread_revision_keeps_large_titles_and_rejects_invalid_text() {
        use notarium_canonical::codec::ThreadRevisionMetadata;
        use notarium_core::{
            ids::{ChatThreadId, ThreadEntrySeq},
            ports::ChatThreadKind,
        };

        let thread_id = ChatThreadId::from_bytes([1; 16]);
        let check = |title| {
            let revision = ThreadRevisionMetadata {
                thread_id: thread_id.clone(),
                kind: ChatThreadKind::Personal,
                owner_id: PrincipalId::from_bytes([2; 16]),
                project_folder_id: None,
                title,
                head_leaf_seq: ThreadEntrySeq::ZERO,
                tainted: false,
                taint_mask: 0,
            };
            let raw = RevisionMetadataEnvelope::v1(RevisionMetadataPayload::Thread(revision))
                .encode()
                .unwrap();
            metadata("thread", thread_id.as_str(), &raw)
        };
        check("x".repeat(1024 * 1024 + 1)).unwrap();
        assert!(check("  \t".into()).is_err());
        assert!(check("visible\0suffix".into()).is_err());
    }

    #[test]
    fn project_and_folder_names_have_independent_lookup_keys() {
        let revision = FolderRevisionMetadata {
            confirmation: None,
            folder_id: FolderId::from_bytes([1; 16]),
            parent_folder_id: Some(FolderId::from_bytes([2; 16])),
            is_root: false,
            slug: "Research".into(),
            slug_fold: "research".into(),
            display_name: "Internal research".into(),
            is_project: true,
            project_slug: Some("Lab".into()),
            description: None,
            cover_note_id: None,
            write_locked: true,
            lifecycle: Lifecycle::Trashed,
        };
        let mut fields = FolderFields::from(&revision);
        fields.check_paths(Some("lab")).unwrap();
        assert!(fields.check_paths(Some("research")).is_err());
        let original = fields.witness("revision", "parent", 7);
        assert_ne!(original, fields.witness("revision", "parent", 6));
        fields.description = Some("");
        assert_ne!(original, fields.witness("revision", "parent", 7));
        fields.description = None;
        fields.write_locked = false;
        assert_ne!(original, fields.witness("revision", "parent", 7));
    }
}
