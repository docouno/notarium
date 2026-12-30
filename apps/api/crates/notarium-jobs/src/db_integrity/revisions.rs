//! The immutable revision selected by the reader must belong to the retained head.
mod changes;
mod projects;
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
    document::MAX_NOTE_TITLE_BYTES,
    ids::{AgentRunId, CommandKey, NoteId, PrincipalId, RevisionId},
    model::{Lifecycle, MAX_FOLDER_DEPTH},
    ports::ChatThreadKind,
};
use notarium_syntax::{
    ability::{
        is_reserved_folder, project_slug_key, validate_project_display_name,
        validate_root_project_display_name,
    },
    unicode::PortableFilename,
};
use projects::{FolderTree, SlotColumns, check_folder_revision, check_note_revision};
use rusqlite::OptionalExtension;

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
                && validate_project_display_name(&f.display_name).is_ok()
                && (!f.project_archived || f.is_project)
                && f.root_project_display_name.as_deref().is_none_or(|name| {
                    f.is_root && f.is_project && validate_root_project_display_name(name).is_ok()
                })
                && (!f.is_root
                    || (f.lifecycle == Lifecycle::Active
                        && f.slug == "root"
                        && f.display_name == "/"))
                && normalize_slug_key(&f.slug).is_ok_and(|key| key == f.slug_fold)
                && f.project_slug.as_deref().is_none_or(|slug| {
                    !is_reserved_folder(&f.slug_fold) && project_slug_key(slug).is_ok()
                })
                && f.parent_folder_id.as_ref() != Some(&f.folder_id)
        }
        (Note(n), "note") => {
            let keys_ok = if n.lifecycle == Lifecycle::Purged {
                n.slug.strip_prefix("purged-") == Some(n.note_id.as_str())
                    && n.slug_fold == n.slug
                    && n.title.is_empty()
            } else {
                n.title.len() <= MAX_NOTE_TITLE_BYTES
                    && normalize_slug_key(&n.slug).is_ok_and(|key| key == n.slug_fold)
                    && PortableFilename::note_slug(&n.slug).is_ok()
            };
            n.note_id.as_str() == owner
                && keys_ok
                && (!n.folder_page
                    || (n.doc_class == DocClass::UserDoc
                        && n.lifecycle != Lifecycle::Purged
                        && n.slug == "index"
                        && n.slug_fold == "index"))
                && (n.folder_page || n.slug_fold != "index")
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
    project_archived: bool,
    root_project_display_name: Option<&'a str>,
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
            project_archived: f.project_archived,
            root_project_display_name: f.root_project_display_name.as_deref(),
            description: f.description.as_deref(),
            cover: f.cover_note_id.as_ref().map(NoteId::as_str),
            write_locked: f.write_locked,
        }
    }
}

impl FolderFields<'_> {
    fn check_paths(&self, project_fold: Option<&str>) -> Result<(), PortError> {
        validate_project_display_name(self.display_name).map_err(|_| invalid_history())?;
        if let Some(name) = self.root_project_display_name {
            validate_root_project_display_name(name).map_err(|_| invalid_history())?;
        }
        // A logical project handle can be a reserved device name on disk.
        let project_key = self
            .project_slug
            .map(project_slug_key)
            .transpose()
            .map_err(|_| invalid_history())?;
        if normalize_slug_key(self.slug).map_err(|_| invalid_history())? != self.slug_fold
            || project_key.as_deref() != project_fold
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
        for field in [
            self.project_slug,
            self.root_project_display_name,
            self.description,
            self.cover,
        ] {
            match field {
                Some(text) => scalar(&mut hash, b't', text.as_bytes()),
                None => scalar(&mut hash, b'n', &[]),
            };
        }
        hash.update(&[u8::from(self.write_locked), u8::from(self.project_archived)]);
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
        RevisionMetadataPayload::Note(n) => SlotColumns::from_binding(n.memory_slot.as_ref())
            .witness(&[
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
    human_origin: i64,
) -> Result<(), PortError> {
    if !matches!(human_origin, 0 | 1) {
        return Err(invalid_history());
    }
    if kind != "redacted" && human_origin != i64::from(kind == "human") {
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
        slug.strip_prefix("purged-") == Some(note)
            && slug_fold == slug
            && title.is_empty()
            && title_fold.is_empty()
    } else {
        title.len() <= MAX_NOTE_TITLE_BYTES
            && normalize_slug_key(slug).map_err(|_| invalid_history())? == slug_fold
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
        "space_schema_clears" => (
            const { col("space_schema_clears", "history_incarnation") },
            Some(const { col("space_schema_clears", "clear_seq") }),
        ),
        "revisions" => (
            const { col("revisions", "history_incarnation") },
            Some(const { col("revisions", "visibility_seq") }),
        ),
        "revision_purge_fences" => (
            const { col("revision_purge_fences", "history_incarnation") },
            Some(const { col("revision_purge_fences", "purge_seq") }),
        ),
        "blob_retirements" => (
            const { col("blob_retirements", "history_incarnation") },
            None,
        ),
        "change_commands" => (
            const { col("change_commands", "history_incarnation") },
            Some(const { col("change_commands", "last_seq") }),
        ),
        "change_log" => (
            const { col("change_log", "history_incarnation") },
            Some(const { col("change_log", "command_last_seq") }),
        ),
        "agent_run_heads" => (
            const { col("agent_run_heads", "history_incarnation") },
            Some(const { col("agent_run_heads", "last_seq") }),
        ),
        "chat_threads" => (
            const { col("chat_threads", "history_incarnation") },
            Some(const { col("chat_threads", "updated_seq") }),
        ),
        "pending_purges" => (
            const { col("pending_purges", "history_incarnation") },
            Some(const { col("pending_purges", "canonical_seq") }),
        ),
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
             SELECT 1 FROM note_heads n WHERE n.space_id=p.space_id AND n.note_id=p.note_id AND n.lifecycle_state='purged'
              AND (p.was_project_memory=0 OR (p.was_project_memory=1 AND n.doc_class='agent-memory'))))",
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
                  WHERE p.space_id=n.space_id AND p.note_id=n.note_id),
                CASE WHEN n.memory_slot_kind='project' THEN EXISTS(
                  SELECT 1 FROM folder_heads f
                  WHERE f.space_id=n.space_id AND f.folder_id=n.parent_folder_id
                    AND f.is_project=1 AND f.lifecycle_state<>'purged')
                ELSE 1 END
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
        if purged != row.get::<_, bool>(15).map_err(sql_error)?
            || !row.get::<_, bool>(16).map_err(sql_error)?
        {
            return Err(invalid_history());
        }
        note_lookup_keys(text(0)?, text(10)?, text(11)?, text(12)?, text(13)?, purged)?;
    }
    Ok(())
}

pub(super) fn sqlite_folder_tree_and_covers(
    db: &Connection,
    cancellation: &Cancellation,
) -> Result<(), PortError> {
    check_cancelled(cancellation)?;
    projects::sqlite(db, cancellation)?;
    check_cancelled(cancellation)?;
    // Bidirectional folder cover binding:
    // - every folder_heads.cover_note_id points to an active UserDoc 'index' note in that folder;
    // - every active note with slug_fold='index' is a UserDoc 'index' bound as its folder's cover;
    // - every trashed note with slug_fold='index' is still a UserDoc with literal slug='index'.
    let bad_cover: bool = db
        .query_row(
            "SELECT EXISTS (
                SELECT 1 FROM folder_heads f
                LEFT JOIN note_heads n ON n.space_id = f.space_id AND n.note_id = f.cover_note_id
                WHERE f.cover_note_id IS NOT NULL
                  AND (n.note_id IS NULL OR n.parent_folder_id <> f.folder_id
                       OR n.lifecycle_state <> 'active' OR n.doc_class <> 'user-doc'
                       OR n.slug <> 'index' OR n.slug_fold <> 'index')
            ) OR EXISTS (
                SELECT 1 FROM note_heads n
                LEFT JOIN folder_heads f ON f.space_id = n.space_id AND f.folder_id = n.parent_folder_id
                WHERE n.slug_fold = 'index' AND n.lifecycle_state <> 'purged'
                  AND (n.doc_class <> 'user-doc' OR n.slug <> 'index'
                       OR (n.lifecycle_state = 'active' AND f.cover_note_id IS NOT n.note_id))
            )",
            [],
            |row| row.get(0),
        )
        .map_err(sql_error)?;
    if bad_cover {
        return Err(invalid_history());
    }
    // Portable physical namespace: an active folder `<base>.md` cannot coexist
    // with an active note `<base>` in the same parent.
    let bad_portable_sibling: bool = db
        .query_row(
            "SELECT EXISTS (
                SELECT 1 FROM folder_heads f
                WHERE f.lifecycle_state = 'active' AND f.is_root = 0
                  AND length(f.slug_fold) > 3
                  AND substr(f.slug_fold, length(f.slug_fold) - 2) = '.md'
                  AND EXISTS (
                      SELECT 1 FROM note_heads n
                      WHERE n.space_id = f.space_id
                        AND n.parent_folder_id = f.parent_folder_id
                        AND n.slug_fold = substr(f.slug_fold, 1, length(f.slug_fold) - 3)
                        AND n.lifecycle_state = 'active'
                  )
            )",
            [],
            |row| row.get(0),
        )
        .map_err(sql_error)?;
    if bad_portable_sibling {
        return Err(invalid_history());
    }
    Ok(())
}

pub(super) fn sqlite(db: &Connection, cancellation: &Cancellation) -> Result<u64, PortError> {
    sqlite_rebound(db, cancellation)?;
    changes::sqlite(db, cancellation)?;
    // A folder event or thread creation must retain its placement revision. A
    // no-op rollback uses the root to publish the run revision without editing
    // a folder.
    if db
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM change_log l
          LEFT JOIN revisions r ON r.space_id=l.space_id AND r.rev_id=l.rev_id
          WHERE (l.entity_type='folder' OR (l.entity_type='thread' AND l.op_kind='create'))
            AND (r.rev_id IS NULL OR NOT (
             r.space_seq=l.space_seq AND r.visibility_seq=l.command_last_seq AND
             ((r.entity_type=l.entity_type AND r.entity_key=l.entity_id) OR
              (l.entity_type='folder' AND r.entity_type='agent_run' AND l.op_kind='edit'
               AND l.command_first_seq=l.command_last_seq AND EXISTS (
                 SELECT 1 FROM spaces s
                 JOIN change_commands c INDEXED BY uq_change_commands_last_seq
                   ON c.space_id=s.space_id
                 WHERE s.space_id=l.space_id AND s.root_folder_id=l.entity_id
                   AND c.history_incarnation=l.history_incarnation
                   AND c.last_seq=l.space_seq AND c.first_seq=l.space_seq
                   AND c.command_id=l.command_id AND c.command_kind='rollback_agent_run'))))))",
            [],
            |row| row.get::<_, bool>(0),
        )
        .map_err(sql_error)?
    {
        return Err(invalid_history());
    }
    sqlite_schemas(db, cancellation)?;
    sqlite_note_heads(db, cancellation)?;
    sqlite_folder_tree_and_covers(db, cancellation)?;
    let mut all = db.prepare(
        "SELECT r.entity_type,r.entity_key,r.rev_id,r.metadata_msgpack,r.actor_id,r.agent_run_id,r.restored_from_rev_id,
                typeof(r.space_seq)='integer' AND typeof(r.visibility_seq)='integer'
                  AND s.last_seq>=r.visibility_seq AND s.history_incarnation=r.history_incarnation,
                r.space_id,r.content_blake3,c.raw_size,s.root_folder_id,
                CASE r.entity_type
                 WHEN 'folder' THEN EXISTS(SELECT 1 FROM folder_heads f WHERE f.space_id=r.space_id AND f.folder_id=r.entity_key)
                   AND (r.parent_rev_id IS NULL OR EXISTS(
                     SELECT 1 FROM revisions p WHERE p.space_id=r.space_id AND p.rev_id=r.parent_rev_id
                       AND p.entity_type='folder' AND p.entity_key=r.entity_key AND p.space_seq<r.space_seq))
                 WHEN 'note' THEN n.note_id IS NOT NULL AND (n.lifecycle_state<>'purged' OR r.content_blake3 IS NULL)
                   AND EXISTS(SELECT 1 FROM change_log l WHERE l.space_id=r.space_id
                      AND l.space_seq=r.space_seq AND l.command_last_seq=r.visibility_seq
                      AND l.entity_type='note' AND l.entity_id=r.entity_key AND l.rev_id=r.rev_id)
                   AND (r.parent_rev_id IS NULL OR EXISTS(
                     SELECT 1 FROM revisions p WHERE p.space_id=r.space_id AND p.rev_id=r.parent_rev_id
                       AND p.entity_type='note' AND p.entity_key=r.entity_key AND p.space_seq<r.space_seq))
                   AND (r.restored_from_rev_id IS NULL OR EXISTS(
                     SELECT 1 FROM revisions p WHERE p.space_id=r.space_id AND p.rev_id=r.restored_from_rev_id
                       AND p.entity_type='note' AND p.entity_key=r.entity_key AND p.space_seq<r.space_seq))
                 WHEN 'thread' THEN EXISTS(SELECT 1 FROM change_log l WHERE l.space_id=r.space_id
                      AND l.space_seq=r.space_seq AND l.command_last_seq=r.visibility_seq
                      AND l.entity_type='thread' AND l.entity_id=r.entity_key AND l.rev_id=r.rev_id)
                   AND (r.parent_rev_id IS NULL OR EXISTS(
                     SELECT 1 FROM revisions p WHERE p.space_id=r.space_id AND p.rev_id=r.parent_rev_id
                       AND p.entity_type='thread' AND p.entity_key=r.entity_key AND p.space_seq<r.space_seq))
                 WHEN 'agent_run' THEN EXISTS(SELECT 1 FROM agent_run_heads a WHERE a.space_id=r.space_id AND a.run_id=r.entity_key)
                 ELSE 1 END,
                t.ext_space_tainted_mask,
                r.created_at_sec,r.created_at_nsec,e.entry_seq,
                CASE WHEN r.entity_type='thread' AND e.entry_seq IS NULL THEN EXISTS(
                  SELECT 1 FROM change_commands c INDEXED BY uq_change_commands_last_seq
                  WHERE c.space_id=r.space_id AND c.history_incarnation=r.history_incarnation
                    AND c.last_seq=r.space_seq AND c.first_seq=r.space_seq
                    AND c.command_kind IN ('append_chat','consume_chat_input')) ELSE 0 END,t.kind,
                r.visibility_seq,r.space_seq,r.parent_rev_id IS NOT NULL,s.space_kind,s.owner_id,
                n.memory_slot_kind IS NOT NULL,
                CASE WHEN r.entity_type='folder' AND r.space_seq>0 THEN (
                  SELECT cmd.command_kind FROM change_log l
                  JOIN change_commands cmd INDEXED BY uq_change_commands_last_seq
                    ON cmd.space_id=l.space_id AND cmd.last_seq=l.command_last_seq
                   AND cmd.command_id=l.command_id AND cmd.history_incarnation=r.history_incarnation
                  WHERE l.space_id=r.space_id AND l.space_seq=r.space_seq
                    AND l.command_last_seq=r.visibility_seq
                    AND l.entity_type='folder' AND l.entity_id=r.entity_key AND l.rev_id=r.rev_id
                    AND (cmd.command_kind NOT IN ('mark_project','create_folder')
                         OR cmd.first_seq=cmd.last_seq)
                ) END, t.project_folder_id, t.owner_id
         FROM revisions r LEFT JOIN spaces s ON s.space_id=r.space_id
         LEFT JOIN note_heads n ON r.entity_type='note' AND n.space_id=r.space_id AND n.note_id=r.entity_key
         LEFT JOIN blob_catalog c ON r.entity_type='note' AND c.space_id=r.space_id AND c.content_blake3=r.content_blake3
         LEFT JOIN chat_threads t ON t.space_id=r.space_id AND t.thread_id=CASE WHEN r.entity_type='thread' THEN r.entity_key END
         LEFT JOIN chat_entries e INDEXED BY idx_chat_entries_created_change
           ON e.space_id=r.space_id AND e.created_space_seq=r.space_seq
             AND e.thread_id=CASE WHEN r.entity_type='thread' THEN r.entity_key END
         ORDER BY r.space_id DESC, r.entity_type DESC, r.entity_key DESC, r.visibility_seq, r.space_seq",
    ).map_err(sql_error)?;
    // A historical placement must resolve on its own visibility cut, even
    // when the head has since moved to a different project.
    let mut parent_at = db
        .prepare(
            "SELECT metadata_msgpack, visibility_seq, (SELECT min(visibility_seq) FROM revisions
           WHERE space_id=?1 AND entity_type='folder' AND entity_key=?2 AND visibility_seq>?3)
         FROM revisions WHERE space_id=?1 AND entity_type='folder' AND entity_key=?2 AND visibility_seq<=?3
         ORDER BY visibility_seq DESC, space_seq DESC LIMIT 1",
        )
        .map_err(sql_error)?;
    // Stream idx_revisions_entity_vis_seq. Keep one folder's history at a time.
    let mut folder_marked_seq = db
        .prepare("SELECT project_marked_seq FROM folder_heads WHERE space_id=?1 AND folder_id=?2")
        .map_err(sql_error)?;
    let mut coverage = projects::Coverage::default();
    let mut previous_folder: Option<(Key, String, String)> = None;
    let mut history = ProjectHistory::default();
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
        let text = |index: usize| {
            row.get_ref(index)
                .map_err(sql_error)?
                .as_str()
                .map_err(|_| invalid_history())
        };
        timestamp(
            row.get(14).map_err(sql_error)?,
            row.get(15).map_err(sql_error)?,
        )?;
        stored_ids(
            text(2)?,
            text(4)?,
            sqlite_optional_text(row.get_ref(5).map_err(sql_error)?)?,
            sqlite_optional_text(row.get_ref(6).map_err(sql_error)?)?,
        )?;
        let raw = row
            .get_ref(3)
            .map_err(sql_error)?
            .as_blob()
            .map_err(|_| invalid_history())?;
        let value = metadata(text(0)?, text(1)?, raw)?;
        if let Some(parent) = head_link(&value) {
            let folder = text(0)? == "folder";
            projects::check_parent_chain(
                &mut parent_at,
                text(8)?,
                if folder { text(1)? } else { parent },
                row.get(19).map_err(sql_error)?,
                projects::Placement::of(&value),
                &mut coverage,
                cancellation,
            )?;
        }
        match value {
            RevisionMetadataPayload::Thread(t) => {
                check_taint(row.get(13).map_err(sql_error)?, t.taint_mask, false)?;
                // A fork can later select another leaf. At creation the new
                // entry itself was the leaf, even if it has since been erased.
                if text(18)? != chat_thread_kind_to_db(t.kind)
                    || text(27)? != t.owner_id.as_str()
                    || sqlite_optional_text(row.get_ref(26).map_err(sql_error)?)?
                        != t.project_folder_id.as_ref().map(FolderId::as_str)
                    || row.get::<_, bool>(17).map_err(sql_error)?
                    || row
                        .get::<_, Option<i64>>(16)
                        .map_err(sql_error)?
                        .is_some_and(|seq| u64::try_from(seq).ok() != Some(t.head_leaf_seq.get()))
                {
                    return Err(invalid_history());
                }
            }
            RevisionMetadataPayload::Note(ref note) => {
                if row.get::<_, bool>(24).map_err(sql_error)? != note.memory_slot.is_some() {
                    return Err(invalid_history());
                }
                check_note_revision(
                    note,
                    text(8)?,
                    note.parent_folder_id.as_str() == text(11)?,
                    SpaceIdentity::canonical(text(22)?, text(23)?)?,
                )?;
                let digest: Option<Vec<u8>> = row.get(9).map_err(sql_error)?;
                if note_size(&value, digest.as_deref())?
                    != row.get::<_, Option<i64>>(10).map_err(sql_error)?
                {
                    return Err(invalid(ValidationReason::InvalidDigest));
                }
            }
            RevisionMetadataPayload::Folder(folder) => {
                let order = (
                    row.get(19).map_err(sql_error)?,
                    row.get(20).map_err(sql_error)?,
                );
                check_folder_revision(
                    &folder,
                    folder.folder_id.as_str() == text(11)?,
                    text(22)? == "instance",
                    order.0,
                    order.1,
                    row.get(21).map_err(sql_error)?,
                )?;
                let space_text = text(8)?;
                let folder_text = text(1)?;
                let id = key(&[space_text, folder_text]);
                if previous_folder.as_ref().map(|(k, _, _)| *k) != Some(id) {
                    if let Some((_, prev_space, prev_folder)) =
                        previous_folder.replace((id, space_text.to_owned(), folder_text.to_owned()))
                    {
                        let actual_marked: Option<i64> = folder_marked_seq
                            .query_row(params![prev_space, prev_folder], |r| r.get(0))
                            .optional()
                            .map_err(sql_error)?
                            .ok_or_else(invalid_history)?;
                        if actual_marked != history.first_project.map(|(_, seq)| seq) {
                            return Err(invalid_history());
                        }
                    }
                    history = ProjectHistory::default();
                }
                let first = history.observe(folder.is_project, order)?;
                if order.1 > 0 {
                    let kind = row
                        .get::<_, Option<String>>(25)
                        .map_err(sql_error)?
                        .ok_or_else(invalid_history)?;
                    FolderCommand::from_kind(&kind)
                        .check(first, row.get(21).map_err(sql_error)?)?;
                }
            }
            _ => {}
        }
    }
    if let Some((_, prev_space, prev_folder)) = previous_folder.take() {
        let actual_marked: Option<i64> = folder_marked_seq
            .query_row(params![prev_space, prev_folder], |r| r.get(0))
            .optional()
            .map_err(sql_error)?
            .ok_or_else(invalid_history)?;
        if actual_marked != history.first_project.map(|(_, seq)| seq) {
            return Err(invalid_history());
        }
    }
    ranks::sqlite(db, cancellation)?;
    let mut heads = db.prepare(
        "SELECT space_id,'folder',folder_id,head_rev_id,parent_folder_id,cover_note_id,f.lifecycle_state,display_name,project_slug,f.slug,f.slug_fold,
                created_seq,updated_seq,last_seq,project_slug_fold,description,write_lock_json,
                f.updated_at_sec,f.updated_at_nsec,NULL,NULL,f.project_archived,f.root_project_display_name,NULL
                FROM folder_heads f JOIN spaces USING(space_id)
         UNION ALL SELECT space_id,'note',note_id,head_rev_id,parent_folder_id,doc_class,n.lifecycle_state,byte_size,visibility_mask,n.slug,n.slug_fold,
                created_seq,updated_seq,last_seq,n.title,NULL,NULL,NULL,NULL,NULL,NULL,
                n.memory_slot_kind,n.memory_slot_owner,n.memory_slot_category FROM note_heads n JOIN spaces USING(space_id)
         UNION ALL SELECT space_id,'thread',thread_id,head_rev_id,project_folder_id,kind,t.owner_id,head_leaf_seq,active_run_id,t.title,NULL,
                created_seq,updated_seq,last_seq,active_run_epoch,active_run_generation,active_epoch,
                t.updated_at_sec,t.updated_at_nsec,t.created_at_sec,t.created_at_nsec,NULL,NULL,NULL
                FROM chat_threads t JOIN spaces USING(space_id)
         UNION ALL SELECT space_id,'agent_run',run_id,run_revision,NULL,NULL,NULL,NULL,NULL,NULL,NULL,
                NULL,last_seq,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL,NULL FROM agent_run_heads",
    ).map_err(sql_error)?;
    let mut latest = db
        .prepare(
            "SELECT rev_id,metadata_msgpack,visibility_seq,space_seq FROM revisions
         WHERE space_id=?1 AND entity_type=?2 AND entity_key=?3
         ORDER BY visibility_seq DESC,space_seq DESC LIMIT 2",
        )
        .map_err(sql_error)?;
    let mut first_thread = db
        .prepare(
            "SELECT space_seq, parent_rev_id IS NULL, metadata_msgpack,
                (SELECT count(*) FROM revisions
                 WHERE space_id=?1 AND entity_type='thread' AND entity_key=?2 AND parent_rev_id IS NULL)
             FROM revisions WHERE space_id=?1 AND entity_type='thread' AND entity_key=?2
             ORDER BY visibility_seq, space_seq LIMIT 1",
        )
        .map_err(sql_error)?;
    let mut folder_roots = db
        .prepare(
            "SELECT count(*), min(space_seq) FROM revisions
             WHERE space_id=?1 AND entity_type='folder' AND entity_key=?2 AND parent_rev_id IS NULL",
        )
        .map_err(sql_error)?;
    let mut roots = db.prepare(
        "SELECT count(*)=1 FROM revisions WHERE space_id=?1 AND entity_type='folder' AND entity_key=?2 AND visibility_seq=0 AND space_seq=0",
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
            if (21..=23).any(|column| !matches!(row.get_ref(column), Ok(ValueRef::Null))) {
                return Err(invalid_history());
            }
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
            let (first_seq, first_is_root, first_meta, root_count): (i64, bool, Vec<u8>, i64) =
                first_thread
                    .query_row(params![space, owner], |r| {
                        Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
                    })
                    .map_err(sql_error)?;
            let RevisionMetadataPayload::Thread(first_payload) =
                metadata("thread", &owner, &first_meta)?
            else {
                return Err(invalid_history());
            };
            if first_seq != row.get::<_, i64>(11).map_err(sql_error)?
                || !first_is_root
                || root_count != 1
                || first_payload.head_leaf_seq.get() != 0
            {
                return Err(invalid_history());
            }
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
                    project_archived: row.get(21).map_err(sql_error)?,
                    root_project_display_name: optional(22)?,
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
                    || SlotColumns([optional(21)?, optional(22)?, optional(23)?])
                        != SlotColumns::from_binding(n.memory_slot.as_ref())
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
        if kind == "folder" {
            let (root_count, root_seq): (i64, Option<i64>) = folder_roots
                .query_row(params![space, owner], |r| Ok((r.get(0)?, r.get(1)?)))
                .map_err(sql_error)?;
            if root_count != 1 || root_seq != Some(row.get::<_, i64>(11).map_err(sql_error)?) {
                return Err(invalid_history());
            }
        }
        if kind == "folder"
            && link.is_none()
            && !roots
                .query_row(params![space, owner], |r| r.get::<_, bool>(0))
                .map_err(sql_error)?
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

// A folder can be marked once and can never become ordinary again.
// Cloud spool rows can arrive in any order, including across replay passes.
#[derive(Default)]
struct ProjectHistory {
    first_project: Option<(i64, i64)>,
    last_ordinary: Option<(i64, i64)>,
}

impl ProjectHistory {
    /// Only the earliest project revision must witness creation or mark.
    fn observe(&mut self, project: bool, order: (i64, i64)) -> Result<bool, PortError> {
        let earlier = project && self.first_project.is_none_or(|old| order < old);
        if project {
            if earlier {
                self.first_project = Some(order);
            }
        } else {
            self.last_ordinary = Some(self.last_ordinary.map_or(order, |old| old.max(order)));
        }
        if let (Some(first), Some(last)) = (self.first_project, self.last_ordinary)
            && first <= last
        {
            return Err(invalid_history());
        }
        Ok(earlier)
    }
}

// A mark and the first project revision must witness one another. Only
// creation can skip the ordinary state.
#[derive(Clone, Copy)]
enum FolderCommand {
    Create,
    Mark,
    Other,
}

impl FolderCommand {
    fn from_kind(kind: &str) -> Self {
        match kind {
            "create_folder" => Self::Create,
            "mark_project" => Self::Mark,
            _ => Self::Other,
        }
    }

    fn check(self, first: bool, has_parent: bool) -> Result<(), PortError> {
        match self {
            Self::Create if !has_parent => Ok(()),
            Self::Mark if first && has_parent => Ok(()),
            Self::Other if !first => Ok(()),
            _ => Err(invalid_history()),
        }
    }
}

/// Map whose entries are inserted under an owner's partition key and probed
/// unconditionally from another table's partition key on every pass, so a
/// probe can never accidentally be gated behind `if self.includes(&other_key)`.
struct CrossPartitionProbe<V>(BTreeMap<Key, V>);

impl<V> Default for CrossPartitionProbe<V> {
    fn default() -> Self {
        Self(BTreeMap::new())
    }
}

impl<V> CrossPartitionProbe<V> {
    fn insert_owned(&mut self, key: Key, value: V) -> Option<V> {
        self.0.insert(key, value)
    }

    fn remove_owned(&mut self, key: &Key) -> Option<V> {
        self.0.remove(key)
    }

    fn probe_unconditional_mut(&mut self, key: &Key) -> Option<&mut V> {
        self.0.get_mut(key)
    }

    fn take_unconditional(&mut self, key: &Key) -> Option<V> {
        self.0.remove(key)
    }

    fn len(&self) -> usize {
        self.0.len()
    }

    fn values(&self) -> std::collections::btree_map::Values<'_, Key, V> {
        self.0.values()
    }
}

// Keep only the first transition per folder in the entity partition.
// The event witnesses below partition independently by Space and sequence.
struct ProjectStart {
    has_parent: bool,
    command: Option<FolderCommand>,
}

struct PlacementChange {
    revision: Key,
    visibility: i64,
    has_parent: bool,
    is_folder: bool,
    is_project: bool,
}

#[derive(Default)]
struct Entity {
    project: Option<Box<ProjectHistory>>,
    head_project_marked_seq: Option<i64>,
    folder_created_seq: Option<i64>,
    head_created_seq: Option<i64>,
    head: Option<Key>,
    // A rollback revision witnesses the absence of a rank overlay.
    latest: Option<((i64, i64), Option<Key>)>,
    tie: bool,
    at_zero: bool,
    root: bool,
    is_folder: bool,
    folder_roots: u32,
    purged: bool,
    requires_note_head: bool,
    has_memory_slot: Option<bool>,
}

#[derive(Default)]
struct ParentRevision {
    sequence: Option<i64>,
    first_reference: Option<i64>,
}

#[derive(Default)]
pub(super) struct Histories {
    entities: BTreeMap<Key, Entity>,
    project_starts: CrossPartitionProbe<ProjectStart>,
    placements: BTreeMap<Key, PlacementChange>,
    rollback_runs: BTreeMap<Key, (Key, bool)>,
    parent_revisions: BTreeMap<Key, ParentRevision>,
    effects: BTreeMap<Key, changes::EffectSource>,
    effect_owners: BTreeSet<(Key, Key)>,
    schemas: BTreeMap<Key, SchemaWitness>,
    threads: BTreeMap<Key, ThreadEntries>,
    thread_changes: BTreeMap<Key, ThreadChange>,
    input_targets: CrossPartitionProbe<bool>,
    // Each Space and its room and revision sequence bounds meet in one
    // partition. Room rows have a Space ID but no incarnation of their own.
    cuts: BTreeMap<Key, SpaceCut>,
    collab: BTreeMap<Key, CollabBounds>,
    pub(super) folders: FolderTree,
    pub(super) ancestry: projects::HistoricalParents,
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
    identity: Option<Key>,
    pending: u8,
    missing_tip: i64,
    next: i64,
    largest: i64,
    required_mask: u32,
    live_mask: i64,
    created: i64,
    created_has_parent: bool,
    created_leaf_seq: u64,
    root_revs: u32,
    updated: i64,
}

impl ThreadEntries {
    fn observe_revision(
        &mut self,
        t: &notarium_canonical::codec::ThreadRevisionMetadata,
    ) -> Result<(), PortError> {
        let identity = key(&[
            chat_thread_kind_to_db(t.kind),
            t.owner_id.as_str(),
            t.project_folder_id.as_ref().map_or("", FolderId::as_str),
        ]);
        if self
            .identity
            .replace(identity)
            .is_some_and(|old| old != identity)
        {
            return Err(invalid_history());
        }
        self.required_mask |= t.taint_mask;
        Ok(())
    }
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
    run: Option<Key>,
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
    projects: i64,
    project_starts: i64,
}

impl SpaceCut {
    fn valid(&self) -> bool {
        let expected = if self.latest_schema > self.last_clear {
            self.latest_schema
        } else {
            0
        };
        // Each project has one verified creation or mark. There cannot
        // be an extra mark on an already marked or ordinary folder.
        self.logged == self.last_seq
            && self.current_schema == expected
            && self.projects == self.project_starts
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
            + self.project_starts.len()
            + self.placements.len()
            + self.rollback_runs.len()
            + self.parent_revisions.len()
            + self.effects.len()
            + self.effect_owners.len()
            + self.schemas.len()
            + self.threads.len()
            + self.thread_changes.len()
            + self.input_targets.len()
            + self.cuts.len()
            + self.collab.len()
            + self.folders.partition_keys()
            + self.ancestry.pending()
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
        let r = SpoolRow(row);
        let (history, upper) = match table {
            "spaces" => {
                let space = r.text(const { col("spaces", "space_id") })?;
                let scope = key(&[space]);
                self.history.folders.register_space(
                    space,
                    r.text(const { col("spaces", "root_folder_id") })?,
                    SpaceIdentity::canonical(
                        r.text(const { col("spaces", "space_kind") })?,
                        r.text(const { col("spaces", "owner_id") })?,
                    )?,
                );
                if self.includes(&scope) {
                    self.history.cuts.insert(
                        scope,
                        SpaceCut {
                            incarnation: r
                                .bytes(const { col("spaces", "history_incarnation") })?
                                .try_into()
                                .map_err(|_| invalid_history())?,
                            active_epoch: r.int(const { col("spaces", "active_epoch") })?,
                            last_seq: r.int(const { col("spaces", "last_seq") })?,
                            ..SpaceCut::default()
                        },
                    );
                }
                return Ok(());
            }
            "folder_heads" => (None, Some(const { col("folder_heads", "updated_seq") })),
            "project_aliases" => (None, Some(const { col("project_aliases", "created_seq") })),
            "note_heads" => (None, Some(const { col("note_heads", "updated_seq") })),
            "space_field_schemas" => (
                None,
                Some(const { col("space_field_schemas", "visibility_seq") }),
            ),
            "collab_sessions" => (None, Some(const { col("collab_sessions", "updated_seq") })),
            "chat_proposals" => (
                None,
                Some(const { col("chat_proposals", "created_space_seq") }),
            ),
            _ => {
                let Some((history, upper)) = rebound_columns(table) else {
                    return Ok(());
                };
                (Some(history), upper)
            }
        };
        let scope = key(&[r.text(0)?]);
        if !self.includes(&scope) {
            return Ok(());
        }
        let cut = self
            .history
            .cuts
            .get_mut(&scope)
            .ok_or_else(invalid_history)?;
        if let Some(column) = history
            && r.bytes(column)? != cut.incarnation
        {
            return Err(invalid_history());
        }
        let Some(column) = upper else {
            return Ok(());
        };
        let sequence = r.int(column)?;
        if sequence > cut.last_seq {
            return Err(invalid_history());
        }
        match table {
            "folder_heads" | "note_heads" | "chat_threads" => {
                head_sequence(r.int(column - 1)?, sequence)?;
                if table == "folder_heads" {
                    cut.projects += r.int(const { col("folder_heads", "is_project") })?;
                }
                if table == "chat_threads" {
                    chat::active_run(
                        r.opt_text(const { col("chat_threads", "active_run_id") })?,
                        r.opt_int(const { col("chat_threads", "active_run_epoch") })?,
                        r.opt_text(const { col("chat_threads", "active_run_generation") })?,
                        cut.active_epoch,
                    )?;
                }
            }
            "change_log" => {
                changes::check_event(row)?;
                cut.event(
                    r.int(const { col("change_log", "space_seq") })?,
                    r.int(const { col("change_log", "command_first_seq") })?,
                    sequence,
                )?;
            }
            "change_commands"
                if r.text(const { col("change_commands", "command_kind") })? == "mark_project" =>
            {
                cut.project_starts += 1;
            }
            "space_schema_clears" => cut.last_clear = cut.last_clear.max(sequence),
            "space_field_schemas" => {
                cut.latest_schema = cut.latest_schema.max(sequence);
                if r.int(const { col("space_field_schemas", "is_current") })? == 1 {
                    cut.current_schema = sequence;
                }
            }
            _ => {}
        }
        Ok(())
    }

    pub(super) fn chat_branch(&mut self, row: &[PostgresSpoolValue]) -> Result<(), PortError> {
        let r = SpoolRow(row);
        let space = r.text(const { col("chat_entries", "space_id") })?;
        let thread = r.text(const { col("chat_entries", "thread_id") })?;
        let seq = r.int(const { col("chat_entries", "entry_seq") })?;
        let links = [
            r.opt_int(const { col("chat_entries", "parent_seq") })?,
            r.opt_int(const { col("chat_entries", "anc_16_seq") })?,
            r.opt_int(const { col("chat_entries", "anc_256_seq") })?,
        ];
        let depth = r.int(const { col("chat_entries", "branch_depth") })?;
        let parent_depth = parent_depth(depth, links)?;
        // Compare depths in the parent's partition. Check each longer
        // jump exactly once, in the partition of the originating entry.
        if self.replay == ReplayMode::None {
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
        let check = self.replay == ReplayMode::None
            && self.includes(&sequence_key(
                space,
                r.int(const { col("chat_entries", "created_space_seq") })?,
            ));
        let anchor = egress::Anchor::new(
            r.opt_text(const { col("chat_entries", "agent_run_id") })?,
            r.opt_int(const { col("chat_entries", "egress_anchor_seq") })?,
        );
        let own_scope_raw = r
            .opt_text(const { col("chat_entries", "branch_egress_json") })?
            .map(|raw| (space, raw));
        self.branches.push(
            key(&[space, thread]),
            seq,
            (links, anchor),
            own_scope_raw,
            r.opt_int(const { col("chat_entries", "compacts_through") })?,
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
        let r = SpoolRow(row);
        self.check_cut(table, row)?;
        self.check_change(table, row)?;
        self.project_references(table, row)?;
        if table == "chat_pending_inputs" {
            let space = r.text(const { col("chat_pending_inputs", "space_id") })?;
            let owner = r.text(const { col("chat_pending_inputs", "thread_id") })?;
            let id = key(&[space, "thread", owner]);
            let consumed = r.opt_int(const { col("chat_pending_inputs", "consumed_entry_seq") })?;
            if self.includes(&id) {
                let thread = self
                    .history
                    .threads
                    .get_mut(&id)
                    .ok_or_else(invalid_history)?;
                let input = chat::QueuedInput {
                    id: r.text(const { col("chat_pending_inputs", "input_id") })?,
                    ordinal: r.int(const { col("chat_pending_inputs", "ordinal") })?,
                    author: r.text(const { col("chat_pending_inputs", "author_id") })?,
                    inline: r.opt_text(const { col("chat_pending_inputs", "inline_text") })?,
                    base: r.int(const { col("chat_pending_inputs", "queued_base_leaf_seq") })?,
                    run: r.text(const { col("chat_pending_inputs", "in_flight_run_id") })?,
                    status: r.text(const { col("chat_pending_inputs", "status") })?,
                    enqueued: r.int(const { col("chat_pending_inputs", "enqueued_seq") })?,
                    consumed,
                    cancelled_by: r
                        .opt_text(const { col("chat_pending_inputs", "cancelled_by_run_id") })?,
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
                if self.history.input_targets.take_unconditional(&target) == Some(false) {
                    return Err(invalid_history());
                }
                self.domain_key(
                    "consumed_input",
                    &[
                        space,
                        owner,
                        r.text(const { col("chat_pending_inputs", "author_id") })?,
                    ],
                    &seq.to_be_bytes(),
                    REQUIRED | UNIQUE,
                );
            }
            return Ok(None);
        }
        if table == "space_field_schemas" {
            let created_seq = r.int(const { col("space_field_schemas", "created_seq") })?;
            let visibility_seq = r.int(const { col("space_field_schemas", "visibility_seq") })?;
            let id = sequence_key(
                r.text(const { col("space_field_schemas", "space_id") })?,
                created_seq,
            );
            if self.includes(&id) {
                let schema = schema_descriptor(
                    r.text(const { col("space_field_schemas", "schema_rev_id") })?,
                    r.text(const { col("space_field_schemas", "schema_note_id") })?,
                    r.bytes(const { col("space_field_schemas", "descriptor_msgpack") })?,
                    r.bytes(const { col("space_field_schemas", "descriptor_fingerprint") })?,
                )?;
                if created_seq != visibility_seq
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
        if table == "change_commands" {
            let first_seq = r.int(const { col("change_commands", "first_seq") })?;
            let last_seq = r.int(const { col("change_commands", "last_seq") })?;
            let kind = r.text(const { col("change_commands", "command_kind") })?;
            if matches!(kind, "mark_project" | "create_folder") {
                if first_seq != last_seq {
                    return Err(invalid_history());
                }
                let space = r.text(const { col("change_commands", "space_id") })?;
                let seq = sequence_key(space, last_seq);
                // Always probe `project_starts` unconditionally across partitions:
                // its owner lives in the folder-entity partition, not the seq partition.
                if let Some(start) = self.history.project_starts.probe_unconditional_mut(&seq) {
                    start.command = Some(FolderCommand::from_kind(kind));
                }
                if self.includes(&seq) {
                    let Some(placement) = self.history.placements.get(&seq) else {
                        return Err(invalid_history());
                    };
                    if !placement.is_folder
                        || placement.has_parent != (kind == "mark_project")
                        || (kind == "mark_project" && !placement.is_project)
                    {
                        return Err(invalid_history());
                    }
                }
                return Ok(None);
            }
            if first_seq == last_seq
                && (!self.history.schemas.is_empty()
                    || !self.history.thread_changes.is_empty()
                    || !self.history.rollback_runs.is_empty())
            {
                let space = r.text(const { col("change_commands", "space_id") })?;
                match kind {
                    "rollback_agent_run" => {
                        if let Some((_, noop)) = self
                            .history
                            .rollback_runs
                            .get_mut(&sequence_key(space, last_seq))
                        {
                            *noop = true;
                        }
                    }
                    "update_space_schema" => {
                        let id = sequence_key(space, last_seq);
                        if let Some(SchemaWitness::Command(history)) = self.history.schemas.get(&id)
                            && history.as_slice()
                                == r.bytes(const { col("change_commands", "history_incarnation") })?
                        {
                            self.history.schemas.remove(&id);
                        }
                    }
                    kind @ ("append_chat" | "consume_chat_input") => {
                        let id = sequence_key(space, last_seq);
                        if let Some(change) = self.history.thread_changes.get_mut(&id) {
                            change.consume = kind == "consume_chat_input";
                            change.event = ChatEvent::AppendCommand(key(&[
                                r.text(const { col("change_commands", "command_id") })?
                            ]));
                        }
                    }
                    _ => {}
                }
            }
        }
        if table == "change_log" {
            let space = r.text(const { col("change_log", "space_id") })?;
            let seq = sequence_key(space, r.int(const { col("change_log", "space_seq") })?);
            let kind = r.text(const { col("change_log", "entity_type") })?;
            if self.includes(&seq) && matches!(kind, "note" | "folder" | "thread") {
                let owner = r.text(const { col("change_log", "entity_id") })?;
                let revision = r.text(const { col("change_log", "rev_id") })?;
                if let Some(change) = self.history.placements.remove(&seq) {
                    if change.visibility
                        != r.int(const { col("change_log", "command_last_seq") })?
                        || change.revision != key(&[kind, owner, revision])
                    {
                        return Err(invalid_history());
                    }
                } else if (kind == "folder"
                    && !(self.history.rollback_runs.remove(&seq) == Some((key(&[revision]), true))
                        && r.text(const { col("change_log", "op_kind") })? == "edit"
                        && self.history.folders.is_root(space, owner)?))
                    || (kind == "thread"
                        && r.text(const { col("change_log", "op_kind") })? == "create")
                {
                    return Err(invalid_history());
                }
            }
        }
        if table == "change_log"
            && r.int(const { col("change_log", "command_first_seq") })?
                == r.int(const { col("change_log", "command_last_seq") })?
            && r.text(const { col("change_log", "entity_type") })? == "thread"
            && r.text(const { col("change_log", "op_kind") })? == "edit"
        {
            let space = r.text(const { col("change_log", "space_id") })?;
            let thread = r.text(const { col("change_log", "entity_id") })?;
            let id = sequence_key(space, r.int(const { col("change_log", "space_seq") })?);
            if let Some(change) = self.history.thread_changes.get_mut(&id)
                && let ChatEvent::AppendCommand(command) = &change.event
                && *command == key(&[r.text(const { col("change_log", "command_id") })?])
                && change.revision == key(&[thread, r.text(const { col("change_log", "rev_id") })?])
            {
                change.event = ChatEvent::LoggedThread(key(&[space, "thread", thread]));
            }
        }
        if matches!(
            table,
            "collab_sessions" | "collab_checkpoints" | "collab_update_log"
        ) {
            let id = key(&[r.text(0)?, "collab", r.text(1)?]);
            if self.includes(&id) {
                let bounds = self.history.collab.entry(id).or_default();
                let lease = r.int(2)?;
                if table == "collab_sessions" {
                    let has_snapshot = matches!(
                        r.value(const { col("collab_sessions", "yrs_snapshot_blake3") })?,
                        PostgresSpoolValue::Bytes(_)
                    );
                    bounds.session = Some((lease, has_snapshot));
                } else {
                    bounds.wal_or_snapshot_lease = bounds.wal_or_snapshot_lease.max(lease);
                    if table == "collab_checkpoints" {
                        let snap_seq =
                            r.int(const { col("collab_checkpoints", "snapshot_update_seq") })?;
                        if lease == 0 && snap_seq != 0 {
                            return Err(invalid_history());
                        }
                        bounds.has_coverage |= lease > 0 || snap_seq != 0;
                    }
                }
            }
        }
        // The spool orders thread revisions, heads and entries. Accumulate
        // taint first, then check the tip and allocation boundary.
        if table == "chat_entries" {
            let space = r.text(const { col("chat_entries", "space_id") })?;
            let owner = r.text(const { col("chat_entries", "thread_id") })?;
            let rev = r.text(const { col("chat_entries", "revision_id") })?;
            let id = key(&[space, "thread", owner]);
            let seq = r.int(const { col("chat_entries", "entry_seq") })?;
            self.chat_branch(row)?;
            let created = r.int(const { col("chat_entries", "created_space_seq") })?;
            // Handoff reads the consumed human entry under the run that
            // processed it, which can differ from the run at enqueue.
            let kind = r.text(const { col("chat_entries", "kind") })?;
            let human_origin = r.int(const { col("chat_entries", "human_origin") })?;
            let agent_run = r.opt_text(const { col("chat_entries", "agent_run_id") })?;
            let author = r.text(const { col("chat_entries", "author_id") })?;
            let handoff = agent_run.is_some()
                && (kind == "human" || (kind == "redacted" && human_origin == 1));
            if handoff {
                self.domain_key(
                    "consumed_input",
                    &[space, owner, author],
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
                let entry_run = agent_run.map(|id| key(&[id]));
                if !matches!(change.event, ChatEvent::LoggedThread(thread) if thread == id)
                    || change.leaf != seq
                    || change.revision == key(&[owner, rev])
                    || (change.consume && !handoff)
                    || change.run != entry_run
                    || (change.keeper && !change.consume && agent_run.is_none())
                {
                    return Err(invalid_history());
                }
                self.branches.check_scope(
                    space,
                    r.opt_text(const { col("chat_entries", "branch_egress_json") })?,
                    change.consume,
                    change.keeper,
                    human_origin,
                )?;
                // The queue follows entries in the spool. Keep the command
                // requirement in this partition until its input arrives.
                if handoff {
                    let target = key(&[space, owner, &seq.to_string()]);
                    self.history
                        .input_targets
                        .insert_owned(target, change.consume);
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
                    author,
                    agent_run,
                    r.opt_text(const { col("chat_entries", "tool_call_id") })?,
                    r.int(const { col("chat_entries", "ext_space_tainted") })? != 0,
                    thread.live_mask,
                )?;
                chat_content(
                    kind,
                    r.int(const { col("chat_entries", "body_format") })?,
                    r.opt_text(const { col("chat_entries", "inline_text") })?,
                    human_origin,
                )?;
                if created <= thread.created
                    || created > thread.updated
                    || r.opt_int(const { col("chat_entries", "redacted_at_seq") })?
                        .is_some_and(|redacted| redacted <= created || redacted > thread.updated)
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
            let space = r.text(const { col("revisions", "space_id") })?;
            let rev = r.text(const { col("revisions", "rev_id") })?;
            let kind = r.text(const { col("revisions", "entity_type") })?;
            let owner = r.text(const { col("revisions", "entity_key") })?;
            let space_seq = r.int(const { col("revisions", "space_seq") })?;
            let visibility_seq = r.int(const { col("revisions", "visibility_seq") })?;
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
            if matches!(kind, "note" | "folder" | "thread") {
                // A rollback may restore a tombstone. Use event order within
                // the command, since multiple events share a visibility cut.
                // The earliest incoming link suffices regardless of spool order.
                let source = key(&[space, kind, owner, rev]);
                if self.includes(&source) {
                    self.history
                        .parent_revisions
                        .entry(source)
                        .or_default()
                        .sequence = Some(space_seq);
                }
                let restored = if kind == "note" {
                    r.opt_text(const { col("revisions", "restored_from_rev_id") })?
                } else {
                    None
                };
                for target in [
                    r.opt_text(const { col("revisions", "parent_rev_id") })?,
                    restored,
                ]
                .into_iter()
                .flatten()
                {
                    let id = key(&[space, kind, owner, target]);
                    if self.includes(&id) {
                        let revision = self.history.parent_revisions.entry(id).or_default();
                        revision.first_reference =
                            Some(revision.first_reference.unwrap_or(space_seq).min(space_seq));
                    }
                }
            }
            let has_parent = !r.is_null(const { col("revisions", "parent_rev_id") })?;
            if matches!(kind, "note" | "thread") && space_seq == 0 {
                return Err(invalid_history());
            }
            let seq = sequence_key(space, space_seq);
            if space_seq > 0
                && self.includes(&seq)
                && kind == "agent_run"
                && visibility_seq == space_seq
            {
                self.history.rollback_runs.insert(seq, (key(&[rev]), false));
            }
            let creation = kind == "folder" && !has_parent && self.includes(&key(&[space]));
            let id = key(&[space, kind, owner]);
            let included = self.includes(&id);
            let change = if kind == "thread" && space_seq == visibility_seq {
                let sequence = sequence_key(space, space_seq);
                self.includes(&sequence).then_some(sequence)
            } else {
                None
            };
            // Decode only when this partition owns the entity, its event cut,
            // a schema/thread/creation witness, or is still populating the
            // reusable folder edge index.
            let need_ancestry_edge = kind == "folder" && !self.history.ancestry.is_complete();
            let need_placement =
                self.includes(&seq) && matches!(kind, "note" | "folder" | "thread");
            let carrier = if kind == "note" && !self.history.schemas.is_empty() {
                self.history
                    .schemas
                    .get_mut(&sequence_key(space, space_seq))
            } else {
                None
            };
            if included
                || creation
                || carrier.is_some()
                || change.is_some()
                || need_ancestry_edge
                || need_placement
            {
                timestamp(
                    r.int(const { col("revisions", "created_at_sec") })?,
                    r.int(const { col("revisions", "created_at_nsec") })?,
                )?;
                stored_ids(
                    rev,
                    r.text(const { col("revisions", "actor_id") })?,
                    r.opt_text(const { col("revisions", "agent_run_id") })?,
                    r.opt_text(const { col("revisions", "restored_from_rev_id") })?,
                )?;
                let value = metadata(
                    kind,
                    owner,
                    r.bytes(const { col("revisions", "metadata_msgpack") })?,
                )?;
                if space_seq > 0 && need_placement {
                    let change = PlacementChange {
                        revision: key(&[kind, owner, rev]),
                        visibility: visibility_seq,
                        has_parent,
                        is_folder: kind == "folder",
                        is_project: matches!(&value, RevisionMetadataPayload::Folder(f) if f.is_project),
                    };
                    if self.history.placements.insert(seq, change).is_some() {
                        return Err(invalid_history());
                    }
                }
                self.history.folders.check_revision(
                    space,
                    &value,
                    visibility_seq,
                    space_seq,
                    has_parent,
                )?;
                if let Some(sequence) = change
                    && let RevisionMetadataPayload::Thread(t) = &value
                {
                    let rev_run = r
                        .opt_text(const { col("revisions", "agent_run_id") })?
                        .map(|id| key(&[id]));
                    let change = ThreadChange {
                        revision: key(&[owner, rev]),
                        leaf: t.head_leaf_seq.get() as i64,
                        keeper: t.kind == ChatThreadKind::KeeperLog,
                        consume: false,
                        run: rev_run,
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
                    if space_seq != visibility_seq {
                        return Err(invalid_history());
                    }
                    schema_carrier(&value, schema)?;
                    *carrier = SchemaWitness::Command(
                        r.bytes(const { col("revisions", "history_incarnation") })?
                            .try_into()
                            .map_err(|_| invalid_history())?,
                    );
                }
                let parent = head_link(&value);
                if let RevisionMetadataPayload::Folder(folder) = &value {
                    self.history
                        .ancestry
                        .observe(space, (visibility_seq, space_seq), folder)?;
                }
                if let Some(parent) = parent
                    && self.includes(&seq)
                {
                    let folder = kind == "folder";
                    self.history.ancestry.require(
                        space,
                        if folder { owner } else { parent },
                        visibility_seq,
                        projects::Placement::of(&value),
                    );
                }
                if creation && matches!(&value, RevisionMetadataPayload::Folder(f) if f.is_project)
                {
                    self.history
                        .cuts
                        .get_mut(&key(&[space]))
                        .ok_or_else(invalid_history)?
                        .project_starts += 1;
                }
                if !included {
                    return Ok(Some(value));
                }
                if let RevisionMetadataPayload::Thread(t) = &value {
                    let thread = self.history.threads.entry(id).or_default();
                    // The latest revision is checked against the head. All
                    // earlier entries inherit that same immutable audience.
                    thread.observe_revision(t)?;
                    if !has_parent {
                        thread.root_revs = thread.root_revs.saturating_add(1);
                    }
                    if thread.created == 0 || space_seq < thread.created {
                        thread.created = space_seq;
                        thread.created_has_parent = has_parent;
                        thread.created_leaf_seq = t.head_leaf_seq.get();
                    }
                }
                let state = self.history.entities.entry(id).or_default();
                // Fixed slots derive their note ID from the binding. All
                // revisions of the same note must carry it or all omit it.
                if let RevisionMetadataPayload::Note(note) = &value
                    && state
                        .has_memory_slot
                        .replace(note.memory_slot.is_some())
                        .is_some_and(|present| present != note.memory_slot.is_some())
                {
                    return Err(invalid_history());
                }
                state.requires_note_head |= kind == "note"
                    && !matches!(
                        r.value(const { col("revisions", "content_blake3") })?,
                        PostgresSpoolValue::Null
                    );
                let order = (visibility_seq, space_seq);
                if let RevisionMetadataPayload::Folder(folder) = &value {
                    state.is_folder = true;
                    if !has_parent {
                        state.folder_roots = state.folder_roots.saturating_add(1);
                        state.folder_created_seq = Some(space_seq);
                    }
                    let history = state.project.get_or_insert_default();
                    let previous = history.first_project;
                    if history.observe(folder.is_project, order)? {
                        if let Some((_, prev)) = previous {
                            self.history
                                .project_starts
                                .remove_owned(&sequence_key(space, prev));
                        }
                        self.history.project_starts.insert_owned(
                            seq,
                            ProjectStart {
                                has_parent,
                                command: None,
                            },
                        );
                    }
                }
                if order == (0, 0)
                    && matches!(value, RevisionMetadataPayload::Folder(ref f) if f.is_root)
                {
                    if state.at_zero {
                        return Err(invalid_history());
                    }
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
                    r.text(const { col("folder_heads", "folder_id") })?.into(),
                    r.text(const { col("folder_heads", "head_rev_id") })?,
                    r.opt_text(const { col("folder_heads", "parent_folder_id") })?,
                ),
                "note_heads" => (
                    "note",
                    r.text(const { col("note_heads", "note_id") })?.into(),
                    r.text(const { col("note_heads", "head_rev_id") })?,
                    Some(r.text(const { col("note_heads", "parent_folder_id") })?),
                ),
                "chat_threads" => (
                    "thread",
                    r.text(const { col("chat_threads", "thread_id") })?.into(),
                    r.text(const { col("chat_threads", "head_rev_id") })?,
                    r.opt_text(const { col("chat_threads", "project_folder_id") })?,
                ),
                "view_rank_overlays" => (
                    "rank",
                    format!(
                        "{}:{}:{}",
                        r.text(const { col("view_rank_overlays", "view_note_id") })?,
                        r.text(const { col("view_rank_overlays", "view_key") })?,
                        r.text(const { col("view_rank_overlays", "target_note_id") })?
                    )
                    .into(),
                    r.text(const { col("view_rank_overlays", "rank_rev_id") })?,
                    None,
                ),
                "agent_run_heads" => (
                    "agent_run",
                    r.text(const { col("agent_run_heads", "run_id") })?.into(),
                    r.text(const { col("agent_run_heads", "run_revision") })?,
                    None,
                ),
                _ => return Ok(None),
            };
        let space = r.text(0)?;
        let id = key(&[space, kind, &owner]);
        if self.includes(&id) {
            if table == "chat_threads" {
                timestamp(
                    r.int(const { col("chat_threads", "created_at_sec") })?,
                    r.int(const { col("chat_threads", "created_at_nsec") })?,
                )?;
                timestamp(
                    r.int(const { col("chat_threads", "updated_at_sec") })?,
                    r.int(const { col("chat_threads", "updated_at_nsec") })?,
                )?;
                stored_ids(
                    rev,
                    r.text(const { col("chat_threads", "owner_id") })?,
                    None,
                    None,
                )?;
                let thread = self
                    .history
                    .threads
                    .get_mut(&id)
                    .ok_or_else(invalid_history)?;
                thread.live_mask =
                    r.int(const { col("chat_threads", "ext_space_tainted_mask") })?;
                check_taint(thread.live_mask, thread.required_mask, false)?;
                if thread.created != r.int(const { col("chat_threads", "created_seq") })?
                    || thread.created_has_parent
                    || thread.created_leaf_seq != 0
                    || thread.root_revs != 1
                {
                    return Err(invalid_history());
                }
                thread.updated = r.int(const { col("chat_threads", "updated_seq") })?;
                thread.missing_tip = r.int(const { col("chat_threads", "head_leaf_seq") })?;
                thread.next = r.int(const { col("chat_threads", "next_entry_seq") })?;
            }
            let state = self.history.entities.entry(id).or_default();
            if table == "note_heads" {
                note_head(
                    &owner,
                    r.text(const { col("note_heads", "parent_folder_id") })?,
                    rev,
                    r.text(const { col("note_heads", "last_actor_id") })?,
                    r.opt_text(const { col("note_heads", "settlement_successor_id") })?,
                    (
                        r.int(const { col("note_heads", "created_at_sec") })?,
                        r.int(const { col("note_heads", "created_at_nsec") })?,
                    ),
                    (
                        r.int(const { col("note_heads", "updated_at_sec") })?,
                        r.int(const { col("note_heads", "updated_at_nsec") })?,
                    ),
                )?;
                let purged = r.text(const { col("note_heads", "lifecycle_state") })? == "purged";
                note_lookup_keys(
                    &owner,
                    r.text(const { col("note_heads", "slug") })?,
                    r.text(const { col("note_heads", "slug_fold") })?,
                    r.text(const { col("note_heads", "title") })?,
                    r.text(const { col("note_heads", "title_fold") })?,
                    purged,
                )?;
                // A purge tombstone can outlive all of its revisions.
                if purged {
                    if SlotColumns::from_spool(r)? != SlotColumns::default() {
                        return Err(invalid_history());
                    }
                    state.purged = true;
                    return Ok(None);
                }
            }
            let parent = link.unwrap_or("");
            state.head = Some(match table {
                "folder_heads" => {
                    timestamp(
                        r.int(const { col("folder_heads", "updated_at_sec") })?,
                        r.int(const { col("folder_heads", "updated_at_nsec") })?,
                    )?;
                    state.head_project_marked_seq =
                        r.opt_int(const { col("folder_heads", "project_marked_seq") })?;
                    state.head_created_seq =
                        Some(r.int(const { col("folder_heads", "created_seq") })?);
                    let fields = FolderFields {
                        lifecycle: r.text(const { col("folder_heads", "lifecycle_state") })?,
                        slug: r.text(const { col("folder_heads", "slug") })?,
                        slug_fold: r.text(const { col("folder_heads", "slug_fold") })?,
                        display_name: r.text(const { col("folder_heads", "display_name") })?,
                        project_slug: r.opt_text(const { col("folder_heads", "project_slug") })?,
                        project_archived: r
                            .int(const { col("folder_heads", "project_archived") })?
                            == 1,
                        root_project_display_name: r
                            .opt_text(const { col("folder_heads", "root_project_display_name") })?,
                        description: r.opt_text(const { col("folder_heads", "description") })?,
                        cover: r.opt_text(const { col("folder_heads", "cover_note_id") })?,
                        write_locked: r
                            .opt_text(const { col("folder_heads", "write_lock_json") })?
                            .is_some(),
                    };
                    fields.check_paths(
                        r.opt_text(const { col("folder_heads", "project_slug_fold") })?,
                    )?;
                    fields.witness(
                        rev,
                        parent,
                        r.int(const { col("folder_heads", "updated_seq") })?,
                    )
                }
                "note_heads" => SlotColumns::from_spool(r)?.witness(&[
                    rev,
                    parent,
                    r.text(const { col("note_heads", "doc_class") })?,
                    r.text(const { col("note_heads", "lifecycle_state") })?,
                    &r.int(const { col("note_heads", "byte_size") })?.to_string(),
                    &r.int(const { col("note_heads", "visibility_mask") })?
                        .to_string(),
                    r.text(const { col("note_heads", "slug") })?,
                    r.text(const { col("note_heads", "slug_fold") })?,
                    r.text(const { col("note_heads", "title") })?,
                    &r.int(const { col("note_heads", "updated_seq") })?
                        .to_string(),
                ]),
                "chat_threads" => key(&[
                    rev,
                    parent,
                    r.text(const { col("chat_threads", "kind") })?,
                    r.text(const { col("chat_threads", "owner_id") })?,
                    &r.int(const { col("chat_threads", "head_leaf_seq") })?
                        .to_string(),
                    r.text(const { col("chat_threads", "title") })?,
                    &r.int(const { col("chat_threads", "updated_seq") })?
                        .to_string(),
                ]),
                "view_rank_overlays" => ranks::postgres(row)?,
                "agent_run_heads" => key(&[
                    rev,
                    parent,
                    &r.int(const { col("agent_run_heads", "last_seq") })?
                        .to_string(),
                ]),
                _ => return Err(invalid_history()),
            });
            state.root = kind == "folder" && link.is_none();
            state.is_folder |= kind == "folder";
        }
        Ok(None)
    }

    pub(super) fn check_histories(&mut self) -> Result<(), PortError> {
        self.history.folders.resolve_in_memory()?;
        if self.history.cuts.values().any(|cut| !cut.valid())
            || self.history.parent_revisions.values().any(|r| {
                r.sequence
                    .is_none_or(|seq| r.first_reference.is_some_and(|first| seq >= first))
            })
            || !self.history.effects.is_empty()
            || !self.history.effect_owners.is_empty()
            || !self.history.schemas.is_empty()
            || !self.history.placements.is_empty()
            || self.history.project_starts.values().any(|start| {
                start
                    .command
                    .is_none_or(|command| command.check(true, start.has_parent).is_err())
            })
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
                    || e.is_folder
                        && (e.folder_roots != 1
                            || e.folder_created_seq != e.head_created_seq
                            || e.project
                                .as_deref()
                                .and_then(|p| p.first_project)
                                .map(|(_, seq)| seq)
                                != e.head_project_marked_seq)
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
                 anc_16_seq,anc_256_seq,created_space_seq,human_origin)
             SELECT 's','t',i,nullif(i-1,0),'rev_00000000000000000000000000000001','human','principal_00000000000000000000000000000001','text','[]',0,1,
                    i-1,CASE WHEN i>16 THEN i-16 END,CASE WHEN i>256 THEN i-256 END,i+1,1 FROM seq
             UNION ALL SELECT 's','t',258,16,'rev_00000000000000000000000000000001','human','principal_00000000000000000000000000000001','text','[]',0,1,16,1,NULL,259,1
             UNION ALL SELECT 's','t',258+i,nullif(257+i,258),'rev_00000000000000000000000000000001','human','principal_00000000000000000000000000000001','text','[]',0,1,
                    i-1,CASE WHEN i>16 THEN 258+i-16 END,CASE WHEN i>256 THEN 258+i-256 END,259+i,1 FROM seq;
             INSERT INTO revisions
                (space_id,history_incarnation,rev_id,entity_type,entity_key,space_seq,visibility_seq,
                 metadata_msgpack,actor_id,created_at_sec,created_at_nsec)
             SELECT 's',zeroblob(16),'r'||entry_seq,'thread','t',created_space_seq,created_space_seq,
                    x'00','a',0,0 FROM chat_entries;
             INSERT INTO change_commands
             SELECT 's',zeroblob(16),'c'||space_seq,space_seq,space_seq,'append_chat',NULL,0 FROM revisions;
             INSERT INTO change_log
             SELECT 's',space_seq,zeroblob(16),'c'||space_seq,space_seq,space_seq,'thread','t','edit',
                    rev_id,'active',NULL,NULL,0,0 FROM revisions;",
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
            UPDATE chat_entries SET kind='compaction',compacts_through=259,human_origin=0 WHERE entry_seq=515;",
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
        let empty_scope =
            serde_json::to_string(&notarium_core::ports::BranchEgressScope::default()).unwrap();
        for (target, anchor, valid) in [(1, Some(16), true), (2, Some(16), false), (1, None, false)]
        {
            let mut passes = 0;
            let result = Relations(BTreeMap::new()).verify(&Cancellation::default(), |keys| {
                passes += 1;
                let mut row = vec![Null; 25];
                row[0] = Text("sp_00000000000000000000000000000001".into());
                row[1] = Text("t".into());
                row[8] = Text("run_00000000000000000000000000000001".into());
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
                    if keys.replay == ReplayMode::None {
                        let scope = (seq == 16).then_some(empty_scope.as_str());
                        keys.branches.check_scope(
                            "sp_00000000000000000000000000000001",
                            scope,
                            false,
                            true,
                            0,
                        )?;
                    }
                }
                Ok(())
            });
            assert_eq!(passes, 2);
            assert_eq!(result.is_ok(), valid);
        }

        // Distant fork beyond WINDOW where child writes its OWN branch_egress_json
        // dropping a witness from an old ancestor anchor (both direct parent=16 and
        // indirect parent=17 -> anchor=16) must fail closed on replay passes.
        let parent_scope = notarium_core::ports::BranchEgressScope {
            system_ability: true,
            ..Default::default()
        };
        let parent_json = serde_json::to_string(&parent_scope).unwrap();
        for (parent_seq, child_json, expected_ok) in [
            (16_i64, empty_scope.as_str(), false),
            (17_i64, empty_scope.as_str(), false),
            (17_i64, parent_json.as_str(), true),
        ] {
            let result = Relations(BTreeMap::new()).verify(&Cancellation::default(), |keys| {
                let mut row = vec![Null; 25];
                row[0] = Text("sp_00000000000000000000000000000001".into());
                row[1] = Text("t".into());
                row[8] = Text("run_00000000000000000000000000000001".into());
                row[20] = Int(0);
                let last = branches::WINDOW as i64 + 20;
                for seq in 1..=last {
                    row[2] = Int(seq);
                    row[17] = Int(seq + 1);
                    row[3] = if seq == last {
                        Int(parent_seq)
                    } else if seq > 1 && seq <= 17 {
                        Int(seq - 1)
                    } else {
                        Null
                    };
                    row[14] = Int(if seq == last {
                        parent_seq
                    } else if seq <= 17 {
                        seq - 1
                    } else {
                        0
                    });
                    row[15] = if seq == last && parent_seq == 16 {
                        Int(1)
                    } else if seq == last && parent_seq == 17 {
                        Int(2)
                    } else if seq == 17 {
                        Int(1)
                    } else {
                        Null
                    };
                    row[23] = if seq == 16 {
                        Text(parent_json.clone())
                    } else if seq == last {
                        Text(child_json.to_owned())
                    } else {
                        Null
                    };
                    row[24] = if seq == 16 || seq == 17 {
                        Int(16)
                    } else if seq == last {
                        Int(last)
                    } else {
                        Null
                    };
                    keys.chat_branch(&row)?;
                    if keys.replay == ReplayMode::None {
                        let scope = if seq == 16 {
                            Some(parent_json.as_str())
                        } else if seq == last {
                            Some(child_json)
                        } else {
                            None
                        };
                        keys.branches.check_scope(
                            "sp_00000000000000000000000000000001",
                            scope,
                            false,
                            false,
                            0,
                        )?;
                    }
                }
                Ok(())
            });
            let ok = result.is_ok();
            let err = result.err();
            assert_eq!(
                ok, expected_ok,
                "distant own-scope parent={parent_seq} expected_ok={expected_ok}: {err:?}"
            );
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
                        None,
                        (seq == last).then_some(target),
                        keys.replay == ReplayMode::None,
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
                run: None,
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
    fn note_lookup_keys_enforce_title_limit_and_canonical_folding() {
        let note = NoteId::from_bytes([1; 16]);
        let check = |title: &str, folded: &str| {
            note_lookup_keys(note.as_str(), "Straße", "strasse", title, folded, false)
        };
        check("Cafe\u{301}", "café").unwrap();
        assert!(check("Report", "invoice").is_err());
        assert!(
            note_lookup_keys(note.as_str(), "Doc", "other", "Report", "report", false).is_err()
        );

        // Enforce MAX_NOTE_TITLE_BYTES strictly, including case-fold expansion within the limit.
        let max_chars = MAX_NOTE_TITLE_BYTES / "İ".len();
        let title = "İ".repeat(max_chars);
        let folded = "i\u{307}".repeat(max_chars);
        check(&title, &folded).unwrap();
        let oversized = "x".repeat(MAX_NOTE_TITLE_BYTES + 1);
        assert!(check(&oversized, &oversized).is_err());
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
    fn thread_revision_keeps_the_same_project_and_owner() {
        let mut revision = notarium_canonical::codec::ThreadRevisionMetadata {
            thread_id: notarium_core::ids::ChatThreadId::from_bytes([1; 16]),
            kind: ChatThreadKind::SpaceGroup,
            owner_id: PrincipalId::from_bytes([2; 16]),
            project_folder_id: Some(FolderId::from_bytes([3; 16])),
            title: "Group".into(),
            head_leaf_seq: notarium_core::ids::ThreadEntrySeq::ZERO,
            taint_mask: 0,
        };
        let mut entries = ThreadEntries::default();
        entries.observe_revision(&revision).unwrap();
        revision.title = "Renamed".into();
        entries.observe_revision(&revision).unwrap();
        revision.project_folder_id = Some(FolderId::from_bytes([4; 16]));
        assert!(entries.observe_revision(&revision).is_err());
        let mut entries = ThreadEntries::default();
        entries.observe_revision(&revision).unwrap();
        revision.owner_id = PrincipalId::from_bytes([5; 16]);
        assert!(entries.observe_revision(&revision).is_err());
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
    fn project_display_names_keep_the_same_limits_in_heads_and_history() {
        for (is_root, max_bytes) in [(false, 4096), (true, 256)] {
            for (name, valid) in [
                ("🗂".repeat(max_bytes / 4), true),
                ("x".repeat(max_bytes), true),
                (format!("{}x", "🗂".repeat(max_bytes / 4)), false),
                ("x".repeat(max_bytes + 1), false),
                ("  ".into(), false),
                ("Visible\nname".into(), false),
            ] {
                let revision = FolderRevisionMetadata {
                    confirmation: None,
                    folder_id: FolderId::from_bytes([1; 16]),
                    parent_folder_id: (!is_root).then(|| FolderId::from_bytes([2; 16])),
                    is_root,
                    slug: "root".into(),
                    slug_fold: "root".into(),
                    display_name: if is_root { "/".into() } else { name.clone() },
                    is_project: true,
                    project_slug: Some("con".into()),
                    project_archived: false,
                    root_project_display_name: is_root.then_some(name),
                    description: None,
                    cover_note_id: None,
                    write_locked: false,
                    lifecycle: Lifecycle::Active,
                };
                let fields = FolderFields::from(&revision);
                assert_eq!(fields.check_paths(Some("con")).is_ok(), valid);
                let owner = revision.folder_id.clone();
                let raw = RevisionMetadataEnvelope::v1(RevisionMetadataPayload::Folder(revision))
                    .encode()
                    .unwrap();
                assert_eq!(metadata("folder", owner.as_str(), &raw).is_ok(), valid);
            }
        }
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
            project_archived: false,
            root_project_display_name: None,
            description: None,
            cover_note_id: None,
            write_locked: true,
            lifecycle: Lifecycle::Trashed,
        };
        let mut fields = FolderFields::from(&revision);
        fields.check_paths(Some("lab")).unwrap();
        assert!(fields.check_paths(Some("research")).is_err());
        fields.project_slug = Some("CON");
        fields.check_paths(Some("con")).unwrap();
        fields.slug = "CON";
        fields.slug_fold = "con";
        assert!(fields.check_paths(Some("con")).is_err());
        let mut fields = FolderFields::from(&revision);
        let original = fields.witness("revision", "parent", 7);
        assert_ne!(original, fields.witness("revision", "parent", 6));
        fields.project_archived = true;
        assert_ne!(original, fields.witness("revision", "parent", 7));
        fields.project_archived = false;
        fields.description = Some("");
        assert_ne!(original, fields.witness("revision", "parent", 7));
        fields.description = None;
        fields.write_locked = false;
        assert_ne!(original, fields.witness("revision", "parent", 7));
    }

    #[test]
    fn cross_partition_project_start_and_tampered_mark_project_are_enforced() {
        use notarium_canonical::backup::PostgresSpoolValue::{Bytes, Int, Null, Text};
        use notarium_canonical::codec::{NoteRevisionMetadata, RevisionMetadataEnvelope};
        use notarium_canonical::schema::manifest::CANONICAL_TABLES;
        use notarium_core::ids::SpaceId;

        let spec_len = |name: &str| {
            CANONICAL_TABLES
                .iter()
                .find(|t| t.name == name)
                .unwrap()
                .columns
                .len()
        };
        let space = SpaceId::from_bytes([0x41; 16]);
        let root = FolderId::from_bytes([0x42; 16]);
        let folder = FolderId::from_bytes([0x43; 16]);
        let note = NoteId::from_bytes([0x44; 16]);
        let actor = PrincipalId::from_bytes([0x45; 16]);
        let rev_root = RevisionId::from_bytes([0x50; 16]);
        let rev_create = RevisionId::from_bytes([0x51; 16]);
        let rev_mark = RevisionId::from_bytes([0x52; 16]);
        let rev_note = RevisionId::from_bytes([0x53; 16]);
        let inc = vec![0x77_u8; 16];

        let root_meta =
            RevisionMetadataEnvelope::v1(RevisionMetadataPayload::Folder(FolderRevisionMetadata {
                confirmation: None,
                folder_id: root.clone(),
                parent_folder_id: None,
                is_root: true,
                slug: "root".into(),
                slug_fold: "root".into(),
                display_name: "/".into(),
                is_project: false,
                project_slug: None,
                project_archived: false,
                root_project_display_name: None,
                description: None,
                cover_note_id: None,
                write_locked: false,
                lifecycle: Lifecycle::Active,
            }))
            .encode()
            .unwrap();
        let create_meta =
            RevisionMetadataEnvelope::v1(RevisionMetadataPayload::Folder(FolderRevisionMetadata {
                confirmation: None,
                folder_id: folder.clone(),
                parent_folder_id: Some(root.clone()),
                is_root: false,
                slug: "alpha".into(),
                slug_fold: "alpha".into(),
                display_name: "Alpha".into(),
                is_project: false,
                project_slug: None,
                project_archived: false,
                root_project_display_name: None,
                description: None,
                cover_note_id: None,
                write_locked: false,
                lifecycle: Lifecycle::Active,
            }))
            .encode()
            .unwrap();
        let make_mark_meta = |is_project: bool| {
            RevisionMetadataEnvelope::v1(RevisionMetadataPayload::Folder(FolderRevisionMetadata {
                confirmation: None,
                folder_id: folder.clone(),
                parent_folder_id: Some(root.clone()),
                is_root: false,
                slug: "alpha".into(),
                slug_fold: "alpha".into(),
                display_name: "Alpha".into(),
                is_project,
                project_slug: is_project.then(|| "alpha".into()),
                project_archived: false,
                root_project_display_name: None,
                description: None,
                cover_note_id: None,
                write_locked: false,
                lifecycle: Lifecycle::Active,
            }))
            .encode()
            .unwrap()
        };
        let note_meta =
            RevisionMetadataEnvelope::v1(RevisionMetadataPayload::Note(NoteRevisionMetadata {
                folder_page: false,
                note_id: note.clone(),
                parent_folder_id: root.clone(),
                is_root_child: true,
                slug: "hello".into(),
                slug_fold: "hello".into(),
                title: "Hello".into(),
                doc_class: notarium_core::classes::DocClass::UserDoc,
                memory_slot: None,
                lifecycle: Lifecycle::Active,
                visibility_mask: 0,
                byte_size: 0,
                content_digest: None,
                schema_revision: None,
                raw_fields: None,
                evaluated_fields: BTreeMap::new(),
                diagnostics: Vec::new(),
                logical_updated_at: None,
            }))
            .encode()
            .unwrap();

        let make_rev = |entity_type: &str,
                        entity_key: &str,
                        rev_id: &RevisionId,
                        parent_rev: Option<&RevisionId>,
                        seq: i64,
                        meta: Vec<u8>| {
            let mut row = vec![Null; spec_len("revisions")];
            row[const { col("revisions", "space_id") }] = Text(space.as_str().into());
            row[const { col("revisions", "history_incarnation") }] = Bytes(inc.clone());
            row[const { col("revisions", "rev_id") }] = Text(rev_id.as_str().into());
            row[const { col("revisions", "entity_type") }] = Text(entity_type.into());
            row[const { col("revisions", "entity_key") }] = Text(entity_key.into());
            row[const { col("revisions", "space_seq") }] = Int(seq);
            row[const { col("revisions", "visibility_seq") }] = Int(seq);
            row[const { col("revisions", "parent_rev_id") }] =
                parent_rev.map_or(Null, |p| Text(p.as_str().into()));
            row[const { col("revisions", "metadata_msgpack") }] = Bytes(meta);
            row[const { col("revisions", "actor_id") }] = Text(actor.as_str().into());
            row[const { col("revisions", "created_at_sec") }] = Int(1);
            row[const { col("revisions", "created_at_nsec") }] = Int(0);
            row
        };
        let make_space = || {
            let mut row = vec![Null; spec_len("spaces")];
            row[const { col("spaces", "space_id") }] = Text(space.as_str().into());
            row[const { col("spaces", "history_incarnation") }] = Bytes(inc.clone());
            row[const { col("spaces", "root_folder_id") }] = Text(root.as_str().into());
            row[const { col("spaces", "slug") }] = Text("shared".into());
            row[const { col("spaces", "slug_fold") }] = Text("shared".into());
            row[const { col("spaces", "space_kind") }] = Text("shared".into());
            row[const { col("spaces", "owner_id") }] = Text(actor.as_str().into());
            row[const { col("spaces", "lifecycle_state") }] = Text("active".into());
            row[const { col("spaces", "active_epoch") }] = Int(0);
            row[const { col("spaces", "last_seq") }] = Int(2);
            row[const { col("spaces", "erasure_batch_seq") }] = Int(0);
            row[const { col("spaces", "settings_json") }] = Text("{}".into());
            row[const { col("spaces", "created_at_sec") }] = Int(1);
            row[const { col("spaces", "created_at_nsec") }] = Int(0);
            row
        };
        let make_cmd = |cmd_id: &str, first: i64, last: i64, kind: &str| {
            let mut row = vec![Null; spec_len("change_commands")];
            row[const { col("change_commands", "space_id") }] = Text(space.as_str().into());
            row[const { col("change_commands", "history_incarnation") }] = Bytes(inc.clone());
            row[const { col("change_commands", "command_id") }] = Text(cmd_id.into());
            row[const { col("change_commands", "first_seq") }] = Int(first);
            row[const { col("change_commands", "last_seq") }] = Int(last);
            row[const { col("change_commands", "command_kind") }] = Text(kind.into());
            row[const { col("change_commands", "committed_at_ms") }] = Int(1);
            row
        };
        let make_log =
            |seq: i64, cmd_id: &str, etype: &str, eid: &str, op: &str, rev: &RevisionId| {
                let mut row = vec![Null; spec_len("change_log")];
                row[const { col("change_log", "space_id") }] = Text(space.as_str().into());
                row[const { col("change_log", "space_seq") }] = Int(seq);
                row[const { col("change_log", "history_incarnation") }] = Bytes(inc.clone());
                row[const { col("change_log", "command_id") }] = Text(cmd_id.into());
                row[const { col("change_log", "command_first_seq") }] = Int(seq);
                row[const { col("change_log", "command_last_seq") }] = Int(seq);
                row[const { col("change_log", "entity_type") }] = Text(etype.into());
                row[const { col("change_log", "entity_id") }] = Text(eid.into());
                row[const { col("change_log", "op_kind") }] = Text(op.into());
                row[const { col("change_log", "rev_id") }] = Text(rev.as_str().into());
                row[const { col("change_log", "lifecycle_state") }] = Text("active".into());
                row[const { col("change_log", "committed_at_ms") }] = Int(1);
                let effects = if cmd_id == "c2" && etype == "folder" && op == "edit" {
                    2
                } else {
                    0
                };
                row[const { col("change_log", "folder_effects") }] = Int(effects);
                if etype == "note" {
                    row[const { col("change_log", "doc_class") }] = Text("user-doc".into());
                }
                row
            };
        let make_folder_head = |fid: &FolderId,
                                parent: Option<&FolderId>,
                                is_root: bool,
                                slug: &str,
                                display: &str,
                                is_project: bool,
                                rev: &RevisionId,
                                seq: i64| {
            let mut row = vec![Null; spec_len("folder_heads")];
            row[const { col("folder_heads", "space_id") }] = Text(space.as_str().into());
            row[const { col("folder_heads", "folder_id") }] = Text(fid.as_str().into());
            row[const { col("folder_heads", "parent_folder_id") }] =
                parent.map_or(Null, |p| Text(p.as_str().into()));
            row[const { col("folder_heads", "is_root") }] = Int(i64::from(is_root));
            row[const { col("folder_heads", "slug") }] = Text(slug.into());
            row[const { col("folder_heads", "slug_fold") }] = Text(slug.into());
            row[const { col("folder_heads", "display_name") }] = Text(display.into());
            row[const { col("folder_heads", "is_project") }] = Int(i64::from(is_project));
            row[const { col("folder_heads", "project_slug") }] =
                if is_project { Text(slug.into()) } else { Null };
            row[const { col("folder_heads", "project_slug_fold") }] =
                if is_project { Text(slug.into()) } else { Null };
            row[const { col("folder_heads", "project_archived") }] = Int(0);
            row[const { col("folder_heads", "project_marked_seq") }] =
                if is_project { Int(seq) } else { Null };
            row[const { col("folder_heads", "lifecycle_state") }] = Text("active".into());
            row[const { col("folder_heads", "rev_seq") }] = Int(seq);
            row[const { col("folder_heads", "head_rev_id") }] = Text(rev.as_str().into());
            row[const { col("folder_heads", "created_seq") }] = Int(if is_root { 0 } else { 1 });
            row[const { col("folder_heads", "updated_seq") }] = Int(seq);
            row[const { col("folder_heads", "updated_at_sec") }] = Int(1);
            row[const { col("folder_heads", "updated_at_nsec") }] = Int(0);
            row
        };
        let make_note_head = |seq: i64| {
            let mut row = vec![Null; spec_len("note_heads")];
            row[const { col("note_heads", "space_id") }] = Text(space.as_str().into());
            row[const { col("note_heads", "note_id") }] = Text(note.as_str().into());
            row[const { col("note_heads", "parent_folder_id") }] = Text(root.as_str().into());
            row[const { col("note_heads", "slug") }] = Text("hello".into());
            row[const { col("note_heads", "slug_fold") }] = Text("hello".into());
            row[const { col("note_heads", "title") }] = Text("Hello".into());
            row[const { col("note_heads", "title_fold") }] = Text("hello".into());
            row[const { col("note_heads", "doc_class") }] = Text("user-doc".into());
            row[const { col("note_heads", "head_rev_id") }] = Text(rev_note.as_str().into());
            row[const { col("note_heads", "byte_size") }] = Int(0);
            row[const { col("note_heads", "lifecycle_state") }] = Text("active".into());
            row[const { col("note_heads", "visibility_mask") }] = Int(0);
            row[const { col("note_heads", "created_seq") }] = Int(seq);
            row[const { col("note_heads", "updated_seq") }] = Int(seq);
            row[const { col("note_heads", "created_at_sec") }] = Int(1);
            row[const { col("note_heads", "created_at_nsec") }] = Int(0);
            row[const { col("note_heads", "updated_at_sec") }] = Int(1);
            row[const { col("note_heads", "updated_at_nsec") }] = Int(0);
            row[const { col("note_heads", "last_actor_id") }] = Text(actor.as_str().into());
            row
        };

        #[derive(Clone, Copy)]
        enum Case {
            ValidMark,
            MarkOnNonFolder,
            MarkOnNonProjectFolder,
            WrongProjectMarkedSeq,
            WrongCreatedSeq,
        }
        let run_pg = |target_bits: u8, case: Case| -> Result<(), PortError> {
            let cancellation = Cancellation::default();
            Relations(BTreeMap::new())
                .verify(&cancellation, |keys| {
                    if keys.bits < target_bits {
                        keys.full = true;
                        return Ok(());
                    }
                    keys.history_row("spaces", &make_space())?;
                    keys.history_row(
                        "revisions",
                        &make_rev(
                            "folder",
                            root.as_str(),
                            &rev_root,
                            None,
                            0,
                            root_meta.clone(),
                        ),
                    )?;
                    keys.history_row(
                        "revisions",
                        &make_rev(
                            "folder",
                            folder.as_str(),
                            &rev_create,
                            None,
                            1,
                            create_meta.clone(),
                        ),
                    )?;
                    match case {
                        Case::ValidMark | Case::WrongProjectMarkedSeq | Case::WrongCreatedSeq => {
                            keys.history_row(
                                "revisions",
                                &make_rev(
                                    "folder",
                                    folder.as_str(),
                                    &rev_mark,
                                    Some(&rev_create),
                                    2,
                                    make_mark_meta(true),
                                ),
                            )?;
                            keys.history_row(
                                "folder_heads",
                                &make_folder_head(
                                    &root, None, true, "root", "/", false, &rev_root, 0,
                                ),
                            )?;
                            let mut head_row = make_folder_head(
                                &folder,
                                Some(&root),
                                false,
                                "alpha",
                                "Alpha",
                                true,
                                &rev_mark,
                                2,
                            );
                            if matches!(case, Case::WrongProjectMarkedSeq) {
                                head_row[const { col("folder_heads", "project_marked_seq") }] =
                                    Int(1);
                            }
                            if matches!(case, Case::WrongCreatedSeq) {
                                head_row[const { col("folder_heads", "created_seq") }] = Int(2);
                            }
                            keys.history_row("folder_heads", &head_row)?;
                            keys.history_row(
                                "change_commands",
                                &make_cmd("c1", 1, 1, "create_folder"),
                            )?;
                            keys.history_row(
                                "change_commands",
                                &make_cmd("c2", 2, 2, "mark_project"),
                            )?;
                            keys.history_row(
                                "change_log",
                                &make_log(
                                    1,
                                    "c1",
                                    "folder",
                                    folder.as_str(),
                                    "create",
                                    &rev_create,
                                ),
                            )?;
                            keys.history_row(
                                "change_log",
                                &make_log(2, "c2", "folder", folder.as_str(), "edit", &rev_mark),
                            )?;
                        }
                        Case::MarkOnNonFolder => {
                            keys.history_row(
                                "revisions",
                                &make_rev(
                                    "note",
                                    note.as_str(),
                                    &rev_note,
                                    None,
                                    2,
                                    note_meta.clone(),
                                ),
                            )?;
                            keys.history_row(
                                "folder_heads",
                                &make_folder_head(
                                    &root, None, true, "root", "/", false, &rev_root, 0,
                                ),
                            )?;
                            keys.history_row(
                                "folder_heads",
                                &make_folder_head(
                                    &folder,
                                    Some(&root),
                                    false,
                                    "alpha",
                                    "Alpha",
                                    false,
                                    &rev_create,
                                    1,
                                ),
                            )?;
                            keys.history_row("note_heads", &make_note_head(2))?;
                            keys.history_row(
                                "change_commands",
                                &make_cmd("c1", 1, 1, "create_folder"),
                            )?;
                            keys.history_row(
                                "change_commands",
                                &make_cmd("c2", 2, 2, "mark_project"),
                            )?;
                            keys.history_row(
                                "change_log",
                                &make_log(
                                    1,
                                    "c1",
                                    "folder",
                                    folder.as_str(),
                                    "create",
                                    &rev_create,
                                ),
                            )?;
                            keys.history_row(
                                "change_log",
                                &make_log(2, "c2", "note", note.as_str(), "create", &rev_note),
                            )?;
                        }
                        Case::MarkOnNonProjectFolder => {
                            keys.history_row(
                                "revisions",
                                &make_rev(
                                    "folder",
                                    folder.as_str(),
                                    &rev_mark,
                                    Some(&rev_create),
                                    2,
                                    make_mark_meta(false),
                                ),
                            )?;
                            keys.history_row(
                                "folder_heads",
                                &make_folder_head(
                                    &root, None, true, "root", "/", false, &rev_root, 0,
                                ),
                            )?;
                            keys.history_row(
                                "folder_heads",
                                &make_folder_head(
                                    &folder,
                                    Some(&root),
                                    false,
                                    "alpha",
                                    "Alpha",
                                    false,
                                    &rev_mark,
                                    2,
                                ),
                            )?;
                            keys.history_row(
                                "change_commands",
                                &make_cmd("c1", 1, 1, "create_folder"),
                            )?;
                            keys.history_row(
                                "change_commands",
                                &make_cmd("c2", 2, 2, "mark_project"),
                            )?;
                            keys.history_row(
                                "change_log",
                                &make_log(
                                    1,
                                    "c1",
                                    "folder",
                                    folder.as_str(),
                                    "create",
                                    &rev_create,
                                ),
                            )?;
                            keys.history_row(
                                "change_log",
                                &make_log(2, "c2", "folder", folder.as_str(), "edit", &rev_mark),
                            )?;
                        }
                    }
                    Ok(())
                })
                .map(|_| ())
        };

        for bits in [0_u8, 3_u8] {
            run_pg(bits, Case::ValidMark)
                .unwrap_or_else(|e| panic!("valid mark_project must pass at bits={bits}: {e:?}"));
            assert!(
                run_pg(bits, Case::MarkOnNonFolder).is_err(),
                "mark_project pointing to a note revision must fail at bits={bits}"
            );
            assert!(
                run_pg(bits, Case::MarkOnNonProjectFolder).is_err(),
                "mark_project pointing to a non-project folder revision must fail at bits={bits}"
            );
            assert!(
                run_pg(bits, Case::WrongProjectMarkedSeq).is_err(),
                "folder_heads.project_marked_seq differing from first_project must fail at bits={bits}"
            );
            assert!(
                run_pg(bits, Case::WrongCreatedSeq).is_err(),
                "folder_heads.created_seq differing from root revision space_seq must fail at bits={bits}"
            );
        }

        // SQLite parity check: a `mark_project` command with `first_seq <> last_seq`
        // or pointing to a non-folder `change_log` row must be rejected by `changes::sqlite`.
        let db = trusted(true).unwrap();
        db.pragma_update(None, "foreign_keys", false).unwrap();
        db.execute(
            "INSERT INTO spaces
                (space_id, history_incarnation, root_folder_id, slug, slug_fold, space_kind,
                 owner_id, lifecycle_state, active_epoch, last_seq, erasure_batch_seq,
                 settings_json, created_at_sec, created_at_nsec)
             VALUES (?1, ?2, ?3, 'shared', 'shared', 'shared', ?4, 'active', 0, 2, 0, '{}', 1, 0)",
            params![space.as_str(), &inc, root.as_str(), actor.as_str()],
        )
        .unwrap();
        db.execute(
            "INSERT INTO change_log
                (space_id, space_seq, history_incarnation, command_id, command_first_seq,
                 command_last_seq, entity_type, entity_id, op_kind, rev_id, lifecycle_state,
                 committed_at_ms)
             VALUES (?1, 1, ?2, 'c2', 1, 2, 'folder', ?3, 'create', ?4, 'active', 1),
                    (?1, 2, ?2, 'c2', 1, 2, 'folder', ?3, 'edit', ?5, 'active', 1)",
            params![
                space.as_str(),
                &inc,
                folder.as_str(),
                rev_create.as_str(),
                rev_mark.as_str()
            ],
        )
        .unwrap();
        db.execute(
            "INSERT INTO change_commands
                (space_id, history_incarnation, command_id, first_seq, last_seq, command_kind, payload_id, committed_at_ms)
             VALUES (?1, ?2, 'c2', 1, 2, 'batch_write', NULL, 1)",
            params![space.as_str(), &inc],
        )
        .unwrap();
        changes::sqlite(&db, &Cancellation::default())
            .expect("baseline multi-seq batch_write must pass changes::sqlite");
        db.execute(
            "UPDATE change_commands SET command_kind = 'mark_project' WHERE command_id = 'c2'",
            [],
        )
        .unwrap();
        assert!(
            changes::sqlite(&db, &Cancellation::default()).is_err(),
            "SQLite integrity check must reject mark_project with first_seq <> last_seq"
        );
        db.execute(
            "INSERT INTO change_commands
                (space_id, history_incarnation, command_id, first_seq, last_seq, command_kind, payload_id, committed_at_ms)
             VALUES (?1, ?2, 'c1', 1, 1, 'create_folder', NULL, 1)",
            params![space.as_str(), &inc],
        )
        .unwrap();
        db.execute(
            "UPDATE change_log SET command_id = 'c1', command_last_seq = 1 WHERE space_seq = 1",
            [],
        )
        .unwrap();
        db.execute(
            "UPDATE change_commands SET first_seq = 2 WHERE command_id = 'c2'",
            [],
        )
        .unwrap();
        db.execute(
            "UPDATE change_log SET command_first_seq = 2, entity_type = 'note', entity_id = ?1, doc_class = 'user-doc' WHERE space_seq = 2",
            params![note.as_str()],
        )
        .unwrap();
        assert!(
            changes::sqlite(&db, &Cancellation::default()).is_err(),
            "SQLite integrity check must reject mark_project pointing to a non-folder change_log row"
        );

        // SQLite parity check for `folder_heads.project_marked_seq` and
        // `folder_heads.created_seq` tampering against `revisions::sqlite`.
        let rev_db = trusted(true).unwrap();
        rev_db.pragma_update(None, "foreign_keys", false).unwrap();
        rev_db
            .execute(
                "INSERT INTO spaces
                    (space_id, history_incarnation, root_folder_id, slug, slug_fold, space_kind,
                     owner_id, lifecycle_state, active_epoch, last_seq, erasure_batch_seq,
                     settings_json, created_at_sec, created_at_nsec)
                 VALUES (?1, ?2, ?3, 'shared', 'shared', 'shared', ?4, 'active', 0, 2, 0, '{}', 1, 0)",
                params![space.as_str(), &inc, root.as_str(), actor.as_str()],
            )
            .unwrap();
        rev_db
            .execute(
                "INSERT INTO folder_heads
                    (space_id, folder_id, parent_folder_id, is_root, slug, slug_fold, display_name,
                     is_project, project_slug, project_slug_fold, project_archived, project_marked_seq,
                     lifecycle_state, rev_seq, head_rev_id, created_seq, updated_seq,
                     updated_at_sec, updated_at_nsec)
                 VALUES (?1, ?2, NULL, 1, 'root', 'root', '/', 0, NULL, NULL, 0, NULL, 'active', 0, ?3, 0, 0, 1, 0),
                        (?1, ?4, ?2, 0, 'alpha', 'alpha', 'Alpha', 1, 'alpha', 'alpha', 0, 2, 'active', 2, ?5, 1, 2, 1, 0)",
                params![
                    space.as_str(),
                    root.as_str(),
                    rev_root.as_str(),
                    folder.as_str(),
                    rev_mark.as_str()
                ],
            )
            .unwrap();
        rev_db
            .execute(
                "INSERT INTO revisions
                    (space_id, history_incarnation, rev_id, entity_type, entity_key, space_seq,
                     visibility_seq, parent_rev_id, metadata_msgpack, actor_id, created_at_sec, created_at_nsec)
                 VALUES (?1, ?2, ?3, 'folder', ?4, 0, 0, NULL, ?5, ?6, 1, 0),
                        (?1, ?2, ?7, 'folder', ?8, 1, 1, NULL, ?9, ?6, 1, 0),
                        (?1, ?2, ?10, 'folder', ?8, 2, 2, ?7, ?11, ?6, 1, 0)",
                params![
                    space.as_str(),
                    &inc,
                    rev_root.as_str(),
                    root.as_str(),
                    &root_meta,
                    actor.as_str(),
                    rev_create.as_str(),
                    folder.as_str(),
                    &create_meta,
                    rev_mark.as_str(),
                    make_mark_meta(true),
                ],
            )
            .unwrap();
        rev_db
            .execute(
                "INSERT INTO change_commands
                    (space_id, history_incarnation, command_id, first_seq, last_seq, command_kind, payload_id, committed_at_ms)
                 VALUES (?1, ?2, 'c1', 1, 1, 'create_folder', NULL, 1),
                        (?1, ?2, 'c2', 2, 2, 'mark_project', NULL, 1)",
                params![space.as_str(), &inc],
            )
            .unwrap();
        rev_db
            .execute(
                "INSERT INTO change_log
                    (space_id, space_seq, history_incarnation, command_id, command_first_seq,
                     command_last_seq, entity_type, entity_id, op_kind, rev_id, lifecycle_state,
                     folder_effects, committed_at_ms)
                 VALUES (?1, 1, ?2, 'c1', 1, 1, 'folder', ?3, 'create', ?4, 'active', 0, 1),
                        (?1, 2, ?2, 'c2', 2, 2, 'folder', ?3, 'edit', ?5, 'active', 2, 1)",
                params![
                    space.as_str(),
                    &inc,
                    folder.as_str(),
                    rev_create.as_str(),
                    rev_mark.as_str()
                ],
            )
            .unwrap();
        sqlite(&rev_db, &Cancellation::default()).expect(
            "baseline folder with project_marked_seq=2 and created_seq=1 must pass SQLite check",
        );
        rev_db
            .execute(
                "UPDATE folder_heads SET project_marked_seq = 1 WHERE folder_id = ?1",
                params![folder.as_str()],
            )
            .unwrap();
        assert!(
            sqlite(&rev_db, &Cancellation::default()).is_err(),
            "SQLite integrity check must reject valid-CHECK project_marked_seq != first_project"
        );
        rev_db
            .execute(
                "UPDATE folder_heads SET project_marked_seq = 2, created_seq = 2 WHERE folder_id = ?1",
                params![folder.as_str()],
            )
            .unwrap();
        assert!(
            sqlite(&rev_db, &Cancellation::default()).is_err(),
            "SQLite integrity check must reject folder_heads.created_seq != root revision space_seq"
        );
    }

    #[test]
    fn historical_note_revision_rejects_mismatched_slug_fold_and_invalid_slug() {
        use notarium_canonical::codec::{NoteRevisionMetadata, RevisionMetadataEnvelope};
        use notarium_core::ids::SpaceId;

        let space = SpaceId::from_bytes([0x61; 16]);
        let inc = vec![0x62u8; 16];
        let root = FolderId::from_bytes([0x63; 16]);
        let note = NoteId::from_bytes([0x64; 16]);
        let actor = PrincipalId::from_bytes([0x65; 16]);
        let rev_root = RevisionId::from_bytes([0x66; 16]);
        let rev_note_1 = RevisionId::from_bytes([0x67; 16]);
        let rev_note_2 = RevisionId::from_bytes([0x68; 16]);

        let make_note_meta = |slug: &str, slug_fold: &str, title: &str, lifecycle: Lifecycle| {
            RevisionMetadataEnvelope::v1(RevisionMetadataPayload::Note(NoteRevisionMetadata {
                folder_page: false,
                note_id: note.clone(),
                parent_folder_id: root.clone(),
                is_root_child: true,
                slug: slug.into(),
                slug_fold: slug_fold.into(),
                title: title.into(),
                doc_class: notarium_core::classes::DocClass::UserDoc,
                memory_slot: None,
                lifecycle,
                visibility_mask: 0,
                byte_size: 0,
                content_digest: (lifecycle != Lifecycle::Purged)
                    .then(|| notarium_core::ids::ContentDigest::from_bytes([0u8; 32])),
                schema_revision: None,
                raw_fields: None,
                evaluated_fields: BTreeMap::new(),
                diagnostics: Vec::new(),
                logical_updated_at: None,
            }))
            .encode()
            .unwrap()
        };

        // Direct metadata decoder parity (shared by both SQLite and PostgreSQL spool).
        assert!(
            metadata(
                "note",
                note.as_str(),
                &make_note_meta("Guide", "guide", "Guide", Lifecycle::Active)
            )
            .is_ok()
        );
        assert!(
            metadata(
                "note",
                note.as_str(),
                &make_note_meta("guide", "spare", "Guide", Lifecycle::Active)
            )
            .is_err(),
            "historical NoteRevisionMetadata with mismatched slug_fold must be rejected"
        );
        assert!(
            metadata(
                "note",
                note.as_str(),
                &make_note_meta("bad/name", "bad/name", "Bad", Lifecycle::Active)
            )
            .is_err(),
            "historical NoteRevisionMetadata with non-portable slug must be rejected"
        );
        let purged_slug = format!("purged-{note}");
        assert!(
            metadata(
                "note",
                note.as_str(),
                &make_note_meta(&purged_slug, &purged_slug, "", Lifecycle::Purged)
            )
            .is_ok()
        );
        assert!(
            metadata(
                "note",
                note.as_str(),
                &make_note_meta(&purged_slug, "other", "", Lifecycle::Purged)
            )
            .is_err()
        );
        assert!(
            metadata(
                "note",
                note.as_str(),
                &make_note_meta(&purged_slug, &purged_slug, "NonEmpty", Lifecycle::Purged)
            )
            .is_err()
        );

        // End-to-end SQLite check: valid current head `other`, forged historical
        // revision 1 (`slug = "guide"`, `slug_fold = "spare"`).
        let root_meta =
            RevisionMetadataEnvelope::v1(RevisionMetadataPayload::Folder(FolderRevisionMetadata {
                confirmation: None,
                folder_id: root.clone(),
                parent_folder_id: None,
                is_root: true,
                slug: "root".into(),
                slug_fold: "root".into(),
                display_name: "/".into(),
                is_project: false,
                project_slug: None,
                project_archived: false,
                root_project_display_name: None,
                description: None,
                cover_note_id: None,
                write_locked: false,
                lifecycle: Lifecycle::Active,
            }))
            .encode()
            .unwrap();
        let valid_rev1 = make_note_meta("guide", "guide", "Guide", Lifecycle::Active);
        let forged_rev1 = make_note_meta("guide", "spare", "Guide", Lifecycle::Active);
        let valid_rev2 = make_note_meta("other", "other", "Other", Lifecycle::Active);

        let rev_db = trusted(true).unwrap();
        rev_db.pragma_update(None, "foreign_keys", false).unwrap();
        rev_db
            .execute(
                "INSERT INTO spaces VALUES (?1, ?2, ?3, 'shared', 'shared', 'shared', ?4, 'active', 0, 2, 0, '{}', 1, 0)",
                params![space.as_str(), &inc, root.as_str(), actor.as_str()],
            )
            .unwrap();
        rev_db
            .execute(
                "INSERT INTO folder_heads
                    (space_id, folder_id, parent_folder_id, is_root, slug, slug_fold, display_name,
                     is_project, project_slug, project_slug_fold, project_archived, project_marked_seq,
                     lifecycle_state, rev_seq, head_rev_id, created_seq, updated_seq,
                     updated_at_sec, updated_at_nsec)
                 VALUES (?1, ?2, NULL, 1, 'root', 'root', '/', 0, NULL, NULL, 0, NULL, 'active', 0, ?3, 0, 0, 1, 0)",
                params![space.as_str(), root.as_str(), rev_root.as_str()],
            )
            .unwrap();
        rev_db
            .execute(
                "INSERT INTO note_heads
                    (space_id, note_id, parent_folder_id, slug, slug_fold, title, title_fold,
                     doc_class, head_rev_id, content_blake3, byte_size, lifecycle_state, visibility_mask,
                     created_seq, updated_seq, created_at_sec, created_at_nsec,
                     updated_at_sec, updated_at_nsec, last_actor_id)
                 VALUES (?1, ?2, ?3, 'other', 'other', 'Other', 'other', 'user-doc', ?4, zeroblob(32), 0, 'active', 0, 1, 2, 1, 0, 1, 0, ?5)",
                params![
                    space.as_str(),
                    note.as_str(),
                    root.as_str(),
                    rev_note_2.as_str(),
                    actor.as_str(),
                ],
            )
            .unwrap();
        rev_db
            .execute(
                "INSERT INTO blob_catalog
                    (space_id, content_blake3, raw_size, compressed_size, ref_count,
                     current_publication_id, admission_state, blob_state, touched_at_ms, quarantined_at_ms)
                 VALUES (?1, zeroblob(32), 0, 0, 2, NULL, 'open', 'active', 1, NULL)",
                params![space.as_str()],
            )
            .unwrap();
        rev_db
            .execute(
                "INSERT INTO revisions
                    (space_id, history_incarnation, rev_id, entity_type, entity_key, space_seq,
                     visibility_seq, parent_rev_id, content_blake3, metadata_msgpack,
                     actor_id, created_at_sec, created_at_nsec)
                 VALUES (?1, ?2, ?3, 'folder', ?4, 0, 0, NULL, NULL, ?5, ?6, 1, 0),
                        (?1, ?2, ?7, 'note', ?8, 1, 1, NULL, zeroblob(32), ?9, ?6, 1, 0),
                        (?1, ?2, ?10, 'note', ?8, 2, 2, ?7, zeroblob(32), ?11, ?6, 1, 0)",
                params![
                    space.as_str(),
                    &inc,
                    rev_root.as_str(),
                    root.as_str(),
                    &root_meta,
                    actor.as_str(),
                    rev_note_1.as_str(),
                    note.as_str(),
                    &valid_rev1,
                    rev_note_2.as_str(),
                    &valid_rev2,
                ],
            )
            .unwrap();
        rev_db
            .execute(
                "INSERT INTO change_commands
                    (space_id, history_incarnation, command_id, first_seq, last_seq, command_kind, payload_id, committed_at_ms)
                 VALUES (?1, ?2, 'c1', 1, 1, 'create_note', NULL, 1),
                        (?1, ?2, 'c2', 2, 2, 'rename_note', NULL, 1)",
                params![space.as_str(), &inc],
            )
            .unwrap();
        rev_db
            .execute(
                "INSERT INTO change_log
                    (space_id, space_seq, history_incarnation, command_id, command_first_seq,
                     command_last_seq, entity_type, entity_id, op_kind, rev_id, doc_class,
                     lifecycle_state, folder_effects, committed_at_ms)
                 VALUES (?1, 1, ?2, 'c1', 1, 1, 'note', ?3, 'create', ?4, 'user-doc', 'active', 0, 1),
                        (?1, 2, ?2, 'c2', 2, 2, 'note', ?3, 'edit', ?5, 'user-doc', 'active', 0, 1)",
                params![
                    space.as_str(),
                    &inc,
                    note.as_str(),
                    rev_note_1.as_str(),
                    rev_note_2.as_str(),
                ],
            )
            .unwrap();
        sqlite(&rev_db, &Cancellation::default())
            .expect("baseline note history with valid historical slug_fold must pass");
        rev_db
            .execute(
                "UPDATE revisions SET metadata_msgpack = ?1 WHERE rev_id = ?2",
                params![&forged_rev1, rev_note_1.as_str()],
            )
            .unwrap();
        assert!(
            sqlite(&rev_db, &Cancellation::default()).is_err(),
            "SQLite integrity check must reject forged historical NoteRevisionMetadata slug_fold"
        );
    }
}
