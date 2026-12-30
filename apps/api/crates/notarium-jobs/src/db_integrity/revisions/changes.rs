//! Every command occupies its whole range in the journal and owns at most one effect.
use super::*;
use notarium_canonical::{
    EFFECT_CODEC_V1, EffectBodyV1, EffectEnvelopeV1,
    changes::{decode_change_event, decode_folder_effects},
    codec::{MAX_MSGPACK_DECODE_BYTES, decode_msgpack_bounded},
    peers::{archive_import::PinnedImportPlan, verify_retained_job_payload},
};
use notarium_core::ids::JobId;

pub(super) struct EffectSource {
    first: i64,
    last: i64,
    kind: Key,
}

impl EffectSource {
    fn required_owners(
        &self,
        space: &str,
        body: &[u8],
    ) -> Result<impl Iterator<Item = NoteId>, PortError> {
        shape::check(EFFECT_CODEC_V1, body)?;
        let effect = EffectEnvelopeV1::decode(body).map_err(|_| invalid_history())?;
        // Rotation rebinds commands and events but preserves the original
        // incarnation inside the immutable effect, just as on change reads.
        if effect.scope.space_id.as_str() != space
            || effect.command_range.first_seq.get() != self.first as u64
            || effect.command_range.last_seq.get() != self.last as u64
            || key(&[&effect.command_kind]) != self.kind
        {
            return Err(invalid_history());
        }
        // A board can also own the effect through its view note.
        let notes = match effect.body {
            EffectBodyV1::Notes { notes } => notes,
            _ => Vec::new(),
        };
        Ok(notes.into_iter().map(|note| note.note_id))
    }
}

fn sqlite_text<'r>(row: &'r rusqlite::Row<'_>, column: usize) -> Result<&'r str, PortError> {
    row.get_ref(column)
        .map_err(sql_error)?
        .as_str()
        .map_err(|_| invalid_history())
}

// Job visibility resolves the retained input even for terminal jobs. Restore
// clears artifact pointers, import plans, results and claim ownership before publication.
#[allow(clippy::too_many_arguments)]
fn check_job(
    id: &str,
    kind: &str,
    erased: bool,
    mask: i64,
    payload: Option<&[u8]>,
    delegation: Option<&[u8]>,
    import_plan_digest: Option<&[u8]>,
    import_plan_msgpack: Option<&[u8]>,
    state: &str,
    claim_space_epoch: Option<i64>,
) -> Result<Vec<NoteId>, PortError> {
    JobId::parse(id).map_err(|_| invalid_history())?;
    if (state == "running") != claim_space_epoch.is_some() {
        return Err(invalid_history());
    }
    match (import_plan_digest, import_plan_msgpack) {
        (None, None) => {}
        (Some(digest), Some(encoded)) => {
            if kind != "import" || digest.len() != 32 || encoded.len() > MAX_MSGPACK_DECODE_BYTES {
                return Err(invalid_history());
            }
            shape::check("content_job", encoded)?;
            let plan: PinnedImportPlan = decode_msgpack_bounded(encoded, MAX_MSGPACK_DECODE_BYTES)
                .map_err(|_| invalid_history())?;
            if digest != plan.object.digest.as_bytes() {
                return Err(invalid_history());
            }
        }
        _ => return Err(invalid_history()),
    }
    verify_retained_job_payload(kind, erased, mask, payload, delegation, |body| {
        shape::check("content_job", body)
    })
}

fn sqlite_optional_blob<'r>(value: ValueRef<'r>) -> Result<Option<&'r [u8]>, PortError> {
    match value {
        ValueRef::Null => Ok(None),
        ValueRef::Blob(bytes) => Ok(Some(bytes)),
        _ => Err(invalid_history()),
    }
}

fn sqlite_jobs(db: &Connection, cancellation: &Cancellation) -> Result<(), PortError> {
    let mut owner = db
        .prepare(
            "SELECT 1 FROM payload_owners WHERE space_id=?1 AND payload_kind='content_job'
             AND payload_id=?2 AND note_id=?3",
        )
        .map_err(sql_error)?;
    // Check typeof and byte bounds before reading blob values out of SQLite.
    let mut jobs = db
        .prepare(
            "SELECT space_id,job_id,job_kind,
            CASE WHEN payload_erased_by_purge=0 AND typeof(payload_msgpack)='blob'
              AND length(payload_msgpack)<=?1 THEN payload_msgpack END,
            CASE WHEN payload_erased_by_purge=0 AND typeof(delegation_msgpack)='blob'
              AND length(delegation_msgpack)<=65536 THEN delegation_msgpack END,
            import_plan_digest,
            CASE WHEN typeof(import_plan_msgpack)='blob'
              AND length(import_plan_msgpack)<=?1 THEN import_plan_msgpack END,
            payload_erased_by_purge,required_classes_mask,state,claim_space_epoch,
            typeof(payload_msgpack)<>CASE payload_erased_by_purge WHEN 0 THEN 'blob' ELSE 'null' END
            OR (payload_msgpack IS NOT NULL AND length(payload_msgpack)>?1)
            OR typeof(delegation_msgpack)<>CASE WHEN payload_erased_by_purge=0 AND job_kind IN ('import','export') THEN 'blob' ELSE 'null' END
            OR (delegation_msgpack IS NOT NULL AND length(delegation_msgpack)>65536)
            OR typeof(import_plan_digest) NOT IN ('blob','null')
            OR typeof(import_plan_msgpack) NOT IN ('blob','null')
            OR (import_plan_msgpack IS NOT NULL AND length(import_plan_msgpack)>?1)
            OR typeof(payload_erased_by_purge)<>'integer'
            OR typeof(required_classes_mask)<>'integer'
            OR typeof(lease_epoch)<>'integer' OR typeof(attempts)<>'integer'
            OR typeof(completed_units)<>'integer' OR typeof(total_units) NOT IN ('integer','null')
            OR typeof(created_seq)<>'integer' OR typeof(updated_seq)<>'integer'
            OR typeof(claim_space_epoch)<>CASE WHEN state='running' THEN 'integer' ELSE 'null' END
         FROM content_jobs",
        )
        .map_err(sql_error)?;
    let mut rows = jobs
        .query([MAX_MSGPACK_DECODE_BYTES as i64])
        .map_err(sql_error)?;
    while let Some(row) = rows.next().map_err(sql_error)? {
        check_cancelled(cancellation)?;
        if row.get::<_, bool>(11).map_err(sql_error)? {
            return Err(invalid_history());
        }
        let payload = sqlite_optional_blob(row.get_ref(3).map_err(sql_error)?)?;
        let delegation = sqlite_optional_blob(row.get_ref(4).map_err(sql_error)?)?;
        let plan_digest = sqlite_optional_blob(row.get_ref(5).map_err(sql_error)?)?;
        let plan_msgpack = sqlite_optional_blob(row.get_ref(6).map_err(sql_error)?)?;
        let space = sqlite_text(row, 0)?;
        let id = sqlite_text(row, 1)?;
        let mut notes = check_job(
            id,
            sqlite_text(row, 2)?,
            row.get::<_, i64>(7).map_err(sql_error)? != 0,
            row.get(8).map_err(sql_error)?,
            payload,
            delegation,
            plan_digest,
            plan_msgpack,
            sqlite_text(row, 9)?,
            row.get(10).map_err(sql_error)?,
        )?;
        // The writer stores one owner per distinct selection. Reuse the
        // decoder's bounded vector for ordered point lookups.
        notes.sort_unstable();
        notes.dedup();
        for note in notes {
            check_cancelled(cancellation)?;
            if !owner
                .exists([space, id, note.as_str()])
                .map_err(sql_error)?
            {
                return Err(invalid_history());
            }
        }
    }
    Ok(())
}

pub(super) fn sqlite(db: &Connection, cancellation: &Cancellation) -> Result<(), PortError> {
    sqlite_jobs(db, cancellation)?;
    // Walk back from every nonzero Space tip. The predecessor is either in
    // this command or exactly the end of the preceding one. Both lookups
    // use unique keys, even for large or overlapping command ranges.
    let mut missing_tip = db
        .prepare(
            "SELECT 1 FROM spaces s WHERE s.last_seq>0 AND NOT EXISTS (
             SELECT 1 FROM change_log l WHERE l.space_id=s.space_id AND l.space_seq=s.last_seq)",
        )
        .map_err(sql_error)?;
    if missing_tip.exists([]).map_err(sql_error)? {
        return Err(invalid_history());
    }

    let mut events = db.prepare(
        "SELECT l.entity_type,l.entity_id,l.op_kind,l.rev_id,l.lifecycle_state,l.doc_class,
            l.folder_effects,
            typeof(l.space_seq)<>'integer' OR typeof(l.command_first_seq)<>'integer'
            OR typeof(l.command_last_seq)<>'integer' OR typeof(l.folder_effects)<>'integer'
            OR c.command_id IS NOT l.command_id
            OR c.first_seq IS NOT l.command_first_seq OR c.payload_id IS NOT l.payload_id
            OR (l.space_seq>1 AND p.command_last_seq IS NOT
                CASE WHEN l.space_seq=l.command_first_seq THEN l.space_seq-1 ELSE l.command_last_seq END),
            c.command_kind,l.command_first_seq,l.command_last_seq
         FROM change_log l
         LEFT JOIN change_commands c INDEXED BY uq_change_commands_last_seq
           ON c.space_id=l.space_id AND c.history_incarnation=l.history_incarnation
             AND c.last_seq=l.command_last_seq
         LEFT JOIN change_log p ON p.space_id=l.space_id AND p.space_seq=l.space_seq-1",
    ).map_err(sql_error)?;
    let mut rows = events.query([]).map_err(sql_error)?;
    while let Some(row) = rows.next().map_err(sql_error)? {
        check_cancelled(cancellation)?;
        if row.get::<_, bool>(7).map_err(sql_error)? {
            return Err(invalid_history());
        }
        let entity_type = sqlite_text(row, 0)?;
        let op_kind = sqlite_text(row, 2)?;
        let raw_effects = row.get::<_, i64>(6).map_err(sql_error)?;
        decode_change_event(
            entity_type,
            sqlite_text(row, 1)?,
            op_kind,
            sqlite_text(row, 3)?,
            sqlite_text(row, 4)?,
            sqlite_optional_text(row.get_ref(5).map_err(sql_error)?)?,
        )
        .map_err(|_| invalid_history())?;
        validate_folder_effects_for_op(entity_type, op_kind, raw_effects)?;
        validate_folder_command_effects(
            sqlite_text(row, 8)?,
            row.get::<_, i64>(9).map_err(sql_error)?,
            row.get::<_, i64>(10).map_err(sql_error)?,
            entity_type,
            op_kind,
            raw_effects,
        )?;
    }

    // Check the reverse link and decode each referenced effect once per
    // command. An erased effect still has its original row and sequence.
    let mut owner = db
        .prepare(
            "SELECT 1 FROM payload_owners WHERE space_id=?1 AND note_id=?2
            AND payload_kind='change_payload' AND payload_id=?3",
        )
        .map_err(sql_error)?;
    let mut referenced = 0_i64;
    let mut commands = db
        .prepare(
            "SELECT s.space_id,c.first_seq,c.last_seq,c.command_kind,c.payload_id,
                l.space_seq IS NOT NULL,p.codec,p.created_seq,p.erased_by_purge,p.effect_msgpack,
                c.command_id,l.entity_type,l.op_kind,l.folder_effects
         FROM change_commands c
         LEFT JOIN spaces s ON s.space_id=c.space_id AND s.history_incarnation=c.history_incarnation
             AND c.last_seq<=s.last_seq
         LEFT JOIN change_log l ON l.space_id=c.space_id AND l.space_seq=c.last_seq
             AND l.command_last_seq=c.last_seq AND l.history_incarnation=c.history_incarnation
             AND l.command_id=c.command_id
         LEFT JOIN change_payloads p ON p.space_id=c.space_id AND p.payload_id=c.payload_id",
        )
        .map_err(sql_error)?;
    let mut rows = commands.query([]).map_err(sql_error)?;
    while let Some(row) = rows.next().map_err(sql_error)? {
        check_cancelled(cancellation)?;
        let int = |i: usize| row.get::<_, i64>(i).map_err(sql_error);
        let space = sqlite_text(row, 0)?;
        let first = int(1)?;
        let last = int(2)?;
        let kind = sqlite_text(row, 3)?;
        sqlite_text(row, 10)?;
        if !row.get::<_, bool>(5).map_err(sql_error)? {
            return Err(invalid_history());
        }
        validate_folder_command_effects(
            kind,
            first,
            last,
            sqlite_text(row, 11)?,
            sqlite_text(row, 12)?,
            int(13)?,
        )?;
        if let Some(payload) = sqlite_optional_text(row.get_ref(4).map_err(sql_error)?)? {
            if sqlite_text(row, 6)? != EFFECT_CODEC_V1 || int(7)? != last {
                return Err(invalid_history());
            }
            referenced += 1;
            if int(8)? == 0 {
                let body = row
                    .get_ref(9)
                    .map_err(sql_error)?
                    .as_blob()
                    .map_err(|_| invalid_history())?;
                let source = EffectSource {
                    first,
                    last,
                    kind: key(&[kind]),
                };
                for note in source.required_owners(space, body)? {
                    if !owner
                        .exists([space, note.as_str(), payload])
                        .map_err(sql_error)?
                    {
                        return Err(invalid_history());
                    }
                }
            }
        }
    }
    // The Space and creation sequence fix exactly one command. A larger
    // count means an effect lost its command link and escaped owner checks.
    let stored: i64 = db
        .query_row(
            "SELECT count(*) FROM change_payloads WHERE codec=?1",
            [EFFECT_CODEC_V1],
            |row| row.get(0),
        )
        .map_err(sql_error)?;
    if stored != referenced {
        return Err(invalid_history());
    }
    Ok(())
}

fn validate_folder_effects_for_op(
    entity_type: &str,
    op_kind: &str,
    raw_effects: i64,
) -> Result<notarium_core::ports::FolderChangeEffects, PortError> {
    let effects = decode_folder_effects(entity_type, raw_effects).map_err(|_| invalid_history())?;
    if entity_type != "folder" {
        return Ok(effects);
    }
    let valid = match op_kind {
        "create" => effects == notarium_core::ports::FolderChangeEffects::none(),
        "move" | "trash" | "restore" => {
            effects.physical_path_changed && !effects.project_metadata_changed
        }
        "rename" => !effects.project_boundary_changed,
        "edit" => {
            !effects.physical_path_changed
                && !(effects.project_boundary_changed && effects.project_metadata_changed)
        }
        _ => false,
    };
    if !valid {
        return Err(invalid_history());
    }
    Ok(effects)
}

fn folder_command_effect_tag(command_kind: &str) -> Option<&'static [u8]> {
    match command_kind {
        "create_folder" => Some(b"create0"),
        "move_folder" => Some(b"move_phys"),
        "rename_folder" => Some(b"rename"),
        "rename_project" => Some(b"rename_meta"),
        "mark_project" => Some(b"edit_boundary"),
        "set_project_archived" => Some(b"edit_meta"),
        "set_folder_write_lock" => Some(b"edit0"),
        "set_folder_lifecycle" => Some(b"lifecycle_phys"),
        _ => None,
    }
}

fn folder_command_allows_nonzero_effects(command_kind: &str) -> bool {
    matches!(
        command_kind,
        "move_folder"
            | "rename_folder"
            | "rename_project"
            | "mark_project"
            | "set_project_archived"
            | "set_folder_lifecycle"
    )
}

fn validate_folder_command_effects(
    command_kind: &str,
    first: i64,
    last: i64,
    entity_type: &str,
    op_kind: &str,
    raw_effects: i64,
) -> Result<(), PortError> {
    if folder_command_effect_tag(command_kind).is_none() {
        return if raw_effects == 0 {
            Ok(())
        } else {
            Err(invalid_history())
        };
    }
    if first != last || entity_type != "folder" {
        return Err(invalid_history());
    }
    let effects = validate_folder_effects_for_op(entity_type, op_kind, raw_effects)?;
    let valid = match command_kind {
        "create_folder" => {
            op_kind == "create" && effects == notarium_core::ports::FolderChangeEffects::none()
        }
        "move_folder" => {
            op_kind == "move" && effects.physical_path_changed && !effects.project_metadata_changed
        }
        "rename_folder" => {
            op_kind == "rename"
                && !effects.project_boundary_changed
                && (!effects.project_metadata_changed || effects.physical_path_changed)
        }
        "rename_project" => {
            op_kind == "rename"
                && effects.project_metadata_changed
                && !effects.project_boundary_changed
        }
        "mark_project" => {
            op_kind == "edit"
                && !effects.physical_path_changed
                && effects.project_boundary_changed
                && !effects.project_metadata_changed
        }
        "set_project_archived" => {
            op_kind == "edit"
                && !effects.physical_path_changed
                && !effects.project_boundary_changed
                && effects.project_metadata_changed
        }
        "set_folder_write_lock" => {
            op_kind == "edit" && effects == notarium_core::ports::FolderChangeEffects::none()
        }
        "set_folder_lifecycle" => {
            matches!(op_kind, "trash" | "restore")
                && effects.physical_path_changed
                && !effects.project_metadata_changed
        }
        _ => true,
    };
    if !valid {
        return Err(invalid_history());
    }
    Ok(())
}

pub(super) fn check_event(row: &[PostgresSpoolValue]) -> Result<(), PortError> {
    let row = SpoolRow(row);
    let entity_type = row.text(const { col("change_log", "entity_type") })?;
    let op_kind = row.text(const { col("change_log", "op_kind") })?;
    decode_change_event(
        entity_type,
        row.text(const { col("change_log", "entity_id") })?,
        op_kind,
        row.text(const { col("change_log", "rev_id") })?,
        row.text(const { col("change_log", "lifecycle_state") })?,
        row.opt_text(const { col("change_log", "doc_class") })?,
    )
    .map_err(|_| invalid_history())?;
    validate_folder_effects_for_op(
        entity_type,
        op_kind,
        row.int(const { col("change_log", "folder_effects") })?,
    )?;
    Ok(())
}

impl SpaceCut {
    // The spool orders events by Space and sequence. A unique command
    // end fixes its start and identity for all events within the range.
    pub(super) fn event(&mut self, seq: i64, first: i64, last: i64) -> Result<(), PortError> {
        if self.logged.checked_add(1) != Some(seq)
            || (self.logged == self.command_end && first != seq)
            || (self.logged != self.command_end && self.command_end != last)
        {
            return Err(invalid_history());
        }
        self.logged = seq;
        self.command_end = last;
        Ok(())
    }
}

impl Partition<'_> {
    pub(super) fn check_change(
        &mut self,
        table: &str,
        row: &[PostgresSpoolValue],
    ) -> Result<(), PortError> {
        let r = SpoolRow(row);
        let (command, first, last, payload, flags) = match table {
            "change_commands" => (
                const { col("change_commands", "command_id") },
                const { col("change_commands", "first_seq") },
                const { col("change_commands", "last_seq") },
                const { col("change_commands", "payload_id") },
                PRESENT | EXACT,
            ),
            "change_log" => (
                const { col("change_log", "command_id") },
                const { col("change_log", "command_first_seq") },
                const { col("change_log", "command_last_seq") },
                const { col("change_log", "payload_id") },
                REQUIRED,
            ),
            "content_jobs" => {
                let space = r.text(const { col("content_jobs", "space_id") })?;
                let id = r.text(const { col("content_jobs", "job_id") })?;
                let job = key(&[space, id]);
                let kind = r.text(const { col("content_jobs", "job_kind") })?;
                let erased = r.int(const { col("content_jobs", "payload_erased_by_purge") })? != 0;
                // Owners precede jobs in the spool. Partition by individual
                // links because one selection can exceed the key budget.
                if self.includes(&job) || (kind == "export" && !erased) {
                    let payload = r.opt_bytes(const { col("content_jobs", "payload_msgpack") })?;
                    let delegation =
                        r.opt_bytes(const { col("content_jobs", "delegation_msgpack") })?;
                    let plan_digest =
                        r.opt_bytes(const { col("content_jobs", "import_plan_digest") })?;
                    let plan_msgpack =
                        r.opt_bytes(const { col("content_jobs", "import_plan_msgpack") })?;
                    let mask = r.int(const { col("content_jobs", "required_classes_mask") })?;
                    let state = r.text(const { col("content_jobs", "state") })?;
                    let claim_epoch =
                        r.opt_int(const { col("content_jobs", "claim_space_epoch") })?;
                    for note in check_job(
                        id,
                        kind,
                        erased,
                        mask,
                        payload,
                        delegation,
                        plan_digest,
                        plan_msgpack,
                        state,
                        claim_epoch,
                    )? {
                        self.domain_key("job_owner", &[note.as_str()], &job, REQUIRED);
                        if self.full {
                            break;
                        }
                    }
                }
                return Ok(());
            }
            "change_payloads" => {
                let space = r.text(const { col("change_payloads", "space_id") })?;
                let id = key(&[
                    space,
                    r.text(const { col("change_payloads", "payload_id") })?,
                ]);
                if !self.includes(&id) {
                    return Ok(());
                }
                let codec = r.text(const { col("change_payloads", "codec") })?;
                if let Some(source) = self.history.effects.remove(&id) {
                    if codec != EFFECT_CODEC_V1
                        || r.int(const { col("change_payloads", "created_seq") })? != source.last
                    {
                        return Err(invalid_history());
                    }
                    if r.int(const { col("change_payloads", "erased_by_purge") })? == 0 {
                        let effect = r.bytes(const { col("change_payloads", "effect_msgpack") })?;
                        for note in source.required_owners(space, effect)? {
                            self.history
                                .effect_owners
                                .insert((id, key(&[note.as_str()])));
                            if self.key_count() > MAX_KEYS_PER_PARTITION {
                                self.full = true;
                                break;
                            }
                        }
                    }
                } else if codec == EFFECT_CODEC_V1 {
                    return Err(invalid_history());
                }
                return Ok(());
            }
            "payload_owners" => {
                let space = r.text(const { col("payload_owners", "space_id") })?;
                let kind = r.text(const { col("payload_owners", "payload_kind") })?;
                let payload_id = r.text(const { col("payload_owners", "payload_id") })?;
                let note_id = r.text(const { col("payload_owners", "note_id") })?;
                if kind == "content_job" {
                    let job = key(&[space, payload_id]);
                    self.domain_key("job_owner", &[note_id], &job, PRESENT);
                }
                // Owners follow payloads in the spool. Keep requirements in
                // the payload partition even if the note hashes elsewhere.
                if !self.history.effect_owners.is_empty() && kind == "change_payload" {
                    let id = key(&[space, payload_id]);
                    if self.includes(&id) {
                        self.history.effect_owners.remove(&(id, key(&[note_id])));
                    }
                }
                return Ok(());
            }
            _ => return Ok(()),
        };
        let space = r.text(0)?;
        let first = r.int(first)?;
        let last = r.int(last)?;
        let payload = r.opt_text(payload)?;
        // History was checked against the Space in check_cut. Keep one
        // relation key for the command and all its events, including NULL.
        self.domain_key(
            "change_command",
            &[
                space,
                r.text(command)?,
                &first.to_string(),
                &last.to_string(),
            ],
            &key(payload.as_slice()),
            flags,
        );
        if table == "change_commands" {
            let kind = r.text(const { col("change_commands", "command_kind") })?;
            if let Some(tag) = folder_command_effect_tag(kind) {
                if first != last {
                    return Err(invalid_history());
                }
                let seq_str = last.to_string();
                let cmd_id = r.text(command)?;
                self.domain_key(
                    "folder_command_effect",
                    &[space, &seq_str, cmd_id],
                    tag,
                    REQUIRED,
                );
                if folder_command_allows_nonzero_effects(kind) {
                    self.domain_key(
                        "folder_nonzero_effect",
                        &[space, &seq_str, cmd_id],
                        b"",
                        PRESENT,
                    );
                }
            }
            if let Some(payload) = payload {
                let id = key(&[space, payload]);
                if self.includes(&id) {
                    let source = EffectSource {
                        first,
                        last,
                        kind: key(&[kind]),
                    };
                    if self.history.effects.insert(id, source).is_some() {
                        return Err(invalid_history());
                    }
                }
            }
        } else if table == "change_log" {
            let entity_type = r.text(const { col("change_log", "entity_type") })?;
            if entity_type == "folder" {
                let op_kind = r.text(const { col("change_log", "op_kind") })?;
                let raw_effects = r.int(const { col("change_log", "folder_effects") })?;
                let effects = validate_folder_effects_for_op(entity_type, op_kind, raw_effects)?;
                if raw_effects != 0 {
                    if first != last {
                        return Err(invalid_history());
                    }
                    let seq_str = last.to_string();
                    let cmd_id = r.text(command)?;
                    self.domain_key(
                        "folder_nonzero_effect",
                        &[space, &seq_str, cmd_id],
                        b"",
                        REQUIRED,
                    );
                }
                if first == last {
                    let seq_str = last.to_string();
                    let cmd_id = r.text(command)?;
                    let mut record_tag = |tag: &'static [u8]| {
                        self.domain_key(
                            "folder_command_effect",
                            &[space, &seq_str, cmd_id],
                            tag,
                            PRESENT,
                        );
                    };
                    match op_kind {
                        "create"
                            if effects == notarium_core::ports::FolderChangeEffects::none() =>
                        {
                            record_tag(b"create0");
                        }
                        "move"
                            if effects.physical_path_changed
                                && !effects.project_metadata_changed =>
                        {
                            record_tag(b"move_phys");
                        }
                        "rename" if !effects.project_boundary_changed => {
                            if !effects.project_metadata_changed || effects.physical_path_changed {
                                record_tag(b"rename");
                            }
                            if effects.project_metadata_changed {
                                record_tag(b"rename_meta");
                            }
                        }
                        "edit"
                            if !effects.physical_path_changed
                                && effects.project_boundary_changed
                                && !effects.project_metadata_changed =>
                        {
                            record_tag(b"edit_boundary");
                        }
                        "edit"
                            if !effects.physical_path_changed
                                && !effects.project_boundary_changed
                                && effects.project_metadata_changed =>
                        {
                            record_tag(b"edit_meta");
                        }
                        "edit" if effects == notarium_core::ports::FolderChangeEffects::none() => {
                            record_tag(b"edit0");
                        }
                        "trash" | "restore"
                            if effects.physical_path_changed
                                && !effects.project_metadata_changed =>
                        {
                            record_tag(b"lifecycle_phys");
                        }
                        _ => {}
                    }
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use notarium_canonical::{
        ChangedNoteSummaryV1, build_effect_payload_draft, writer::ChangePayloadDraft,
    };
    use notarium_core::{
        ids::{ContentDigest, HistoryIncarnation, SpaceId, SpaceSeq},
        model::HistoryScope,
        ports::CommandSeqRange,
    };

    fn board_effect(space: &SpaceId) -> ChangePayloadDraft {
        let notes = [3, 4]
            .into_iter()
            .map(|seed| ChangedNoteSummaryV1 {
                note_id: NoteId::from_bytes([seed; 16]),
                revision: RevisionId::from_bytes([seed; 16]),
                rank_version: ContentDigest::from_bytes([seed; 32]),
                lifecycle: Lifecycle::Active,
                doc_class: DocClass::UserDoc,
                changed_fields: BTreeMap::new(),
            })
            .collect();
        build_effect_payload_draft(
            "p".into(),
            HistoryScope {
                space_id: space.clone(),
                incarnation: HistoryIncarnation::from_bytes([2; 16]),
            },
            CommandSeqRange::new(SpaceSeq::new(1).unwrap(), SpaceSeq::new(2).unwrap()).unwrap(),
            "move_board_card",
            EffectBodyV1::Notes { notes },
            vec![NoteId::from_bytes([5; 16])],
        )
        .unwrap()
    }

    #[test]
    fn sqlite_complete_ranges_survive_rotation_and_effect_erasure() {
        let db = trusted(true).unwrap();
        let space = SpaceId::from_bytes([1; 16]);
        let payload = board_effect(&space);
        db.execute(
            "INSERT INTO spaces VALUES (?1,zeroblob(16),'root','s','s','shared','owner','active',1,4,0,'{}',0,0)",
            [space.as_str()],
        ).unwrap();
        db.execute(
            "INSERT INTO change_payloads VALUES (?1,'p','effect_v1',0,?2,2)",
            params![space.as_str(), payload.effect_msgpack],
        )
        .unwrap();
        for id in &payload.owner_note_ids {
            db.execute(
                "INSERT INTO payload_owners VALUES (?1,'change_payload','p',?2)",
                [space.as_str(), id.as_str()],
            )
            .unwrap();
        }
        db.execute_batch(
            "INSERT INTO change_commands SELECT space_id,history_incarnation,'a',1,2,'move_board_card','p',0 FROM spaces;
             INSERT INTO change_commands SELECT space_id,history_incarnation,'b',3,4,'bulk',NULL,0 FROM spaces;
             WITH seq(i) AS (VALUES(1),(2),(3),(4))
             INSERT INTO change_log SELECT space_id,i,history_incarnation,command_id,first_seq,last_seq,
                CASE i WHEN 3 THEN 'folder' WHEN 4 THEN 'job' ELSE 'note' END,
                CASE i WHEN 3 THEN 'fld_00000000000000000000000000000001'
                       WHEN 4 THEN 'job_00000000000000000000000000000001'
                       ELSE 'nt_00000000000000000000000000000001' END,
                'edit','rev_00000000000000000000000000000001','active',NULL,payload_id,0,0 FROM change_commands
                JOIN seq ON i BETWEEN first_seq AND last_seq;",
        ).unwrap();
        let check = || sqlite(&db, &Cancellation::default());
        check().unwrap();
        for change in [
            "UPDATE change_commands SET first_seq=2 WHERE command_id='b';
             UPDATE change_log SET command_first_seq=2 WHERE command_id='b'",
            "INSERT INTO change_commands SELECT space_id,history_incarnation,'extra',1,1,'bulk',NULL,0 FROM spaces",
            "UPDATE change_log SET entity_id='' WHERE space_seq=1",
            "UPDATE change_log SET rev_id='' WHERE space_seq=4",
            "UPDATE change_log SET entity_id=CAST(entity_id AS BLOB) WHERE space_seq=3",
            "UPDATE change_log SET rev_id=CAST(x'FF' AS TEXT) WHERE space_seq=2",
            "UPDATE change_log SET payload_id=NULL WHERE space_seq=1",
            "UPDATE change_log SET payload_id=NULL; UPDATE change_commands SET payload_id=NULL",
            "UPDATE change_commands SET command_kind='different' WHERE command_id='a'",
            "UPDATE change_payloads SET codec='receipt_detail_v1'",
            "UPDATE change_payloads SET created_seq=1",
            "UPDATE change_payloads SET effect_msgpack=x'C1'",
            "UPDATE payload_owners SET payload_kind='command_receipt'
             WHERE note_id=(SELECT min(note_id) FROM payload_owners)",
            "DELETE FROM payload_owners WHERE note_id=(SELECT min(note_id) FROM payload_owners)",
            "PRAGMA ignore_check_constraints = ON; UPDATE change_log SET folder_effects=1 WHERE space_seq=1; PRAGMA ignore_check_constraints = OFF",
            "PRAGMA ignore_check_constraints = ON; UPDATE change_log SET folder_effects=8 WHERE space_seq=3; PRAGMA ignore_check_constraints = OFF",
            "PRAGMA ignore_check_constraints = ON; UPDATE change_log SET folder_effects=-1 WHERE space_seq=3; PRAGMA ignore_check_constraints = OFF",
            "UPDATE change_log SET op_kind='move', folder_effects=0 WHERE space_seq=3",
            "UPDATE change_log SET op_kind='move', folder_effects=5 WHERE space_seq=3",
            "UPDATE change_log SET op_kind='trash', folder_effects=0 WHERE space_seq=3",
            "UPDATE change_log SET op_kind='create', folder_effects=1 WHERE space_seq=3",
            "UPDATE change_log SET op_kind='rename', folder_effects=2 WHERE space_seq=3",
            "UPDATE change_log SET op_kind='edit', folder_effects=1 WHERE space_seq=3",
            "UPDATE change_log SET op_kind='edit', folder_effects=6 WHERE space_seq=3",
            "UPDATE change_commands SET first_seq=3, last_seq=3, command_kind='rename_folder' WHERE command_id='b';
             DELETE FROM change_log WHERE space_seq=4;
             UPDATE spaces SET last_seq=3;
             UPDATE change_log SET command_last_seq=3, op_kind='rename', folder_effects=4 WHERE space_seq=3",
            // Composite `create_note` (folder cover) and single-seq `rollback_agent_run`
            // may only emit folder `edit` with `folder_effects = 0`.
            "UPDATE change_commands SET command_kind='create_note' WHERE command_id='b';
             UPDATE change_log SET op_kind='edit', folder_effects=2 WHERE space_seq=3",
            "UPDATE change_commands SET command_kind='create_note' WHERE command_id='b';
             UPDATE change_log SET op_kind='edit', folder_effects=4 WHERE space_seq=3",
            "UPDATE change_commands SET first_seq=3, last_seq=3, command_kind='rollback_agent_run' WHERE command_id='b';
             DELETE FROM change_log WHERE space_seq=4;
             UPDATE spaces SET last_seq=3;
             UPDATE change_log SET command_last_seq=3, op_kind='edit', folder_effects=2 WHERE space_seq=3",
            "UPDATE change_commands SET first_seq=3, last_seq=3, command_kind='rollback_agent_run' WHERE command_id='b';
             DELETE FROM change_log WHERE space_seq=4;
             UPDATE spaces SET last_seq=3;
             UPDATE change_log SET command_last_seq=3, op_kind='edit', folder_effects=4 WHERE space_seq=3",
        ] {
            db.execute_batch("SAVEPOINT change").unwrap();
            db.execute_batch(change).unwrap();
            assert!(check().is_err(), "{change}");
            db.execute_batch("ROLLBACK TO change; RELEASE change")
                .unwrap();
        }
        // Positive controls: `create_note` cover edit and empty `rollback_agent_run`
        // with `folder_effects = 0` must remain valid.
        for valid_change in [
            "UPDATE change_commands SET command_kind='create_note' WHERE command_id='b';
             UPDATE change_log SET op_kind='edit', folder_effects=0 WHERE space_seq=3",
            "UPDATE change_commands SET first_seq=3, last_seq=3, command_kind='rollback_agent_run' WHERE command_id='b';
             DELETE FROM change_log WHERE space_seq=4;
             UPDATE spaces SET last_seq=3;
             UPDATE change_log SET command_last_seq=3, op_kind='edit', folder_effects=0 WHERE space_seq=3",
        ] {
            db.execute_batch("SAVEPOINT change").unwrap();
            db.execute_batch(valid_change).unwrap();
            check().unwrap_or_else(|e| panic!("valid non-folder cover/rollback failed: {valid_change}: {e:?}"));
            db.execute_batch("ROLLBACK TO change; RELEASE change")
                .unwrap();
        }
        db.execute_batch(
            "UPDATE change_payloads SET erased_by_purge=1,effect_msgpack=NULL;
            DELETE FROM payload_owners",
        )
        .unwrap();
        check().unwrap();
    }

    #[test]
    fn sqlite_and_spool_check_retained_job_inputs_before_restore() {
        use PostgresSpoolValue::{Bytes, Int, Null, Text};
        use notarium_canonical::{
            codec::{MAX_MSGPACK_DECODE_BYTES, encode_msgpack},
            peers::archive_import::{ArchiveObject, ArchiveObjectKind, PinnedImportPlan},
        };
        use notarium_core::ids::{ArtifactId, InstallationId};
        use serde_json::json;

        let db = trusted(true).unwrap();
        db.execute_batch(
            "INSERT INTO spaces VALUES ('sp_00000000000000000000000000000001',zeroblob(16),'root','s','s','shared','owner','active',1,1,0,'{}',0,0);
             INSERT INTO change_commands SELECT space_id,history_incarnation,'a',1,1,'create_job',NULL,0 FROM spaces;
             INSERT INTO change_log SELECT space_id,1,history_incarnation,'a',1,1,'job','job_00000000000000000000000000000001',
               'create','rev_00000000000000000000000000000001','active',NULL,NULL,0,0 FROM spaces;",
        )
        .unwrap();
        const USER: i64 = 1;
        const ENCRYPTED: i64 = 2;
        const ALL: i64 = 31;
        let valid_delegation = encode_msgpack(&json!({
            "scope": {"space_id":"sp_00000000000000000000000000000001","incarnation":HistoryIncarnation::from_bytes([0;16])},
            "principal":"principal_00000000000000000000000000000001","grant":"grant_00000000000000000000000000000001","role":"Owner",
            "credential":{"kind":"trusted_none"},"read_classes":DocClass::all(),"write_classes":[]
        }))
        .unwrap();
        let verify_full = |kind: &str,
                           erased: bool,
                           mask: i64,
                           wire: Option<&[u8]>,
                           delegation: Option<&[u8]>,
                           plan: Option<(&[u8], &[u8])>,
                           state: &str,
                           claim_epoch: Option<i64>,
                           owners: &[[&str; 4]],
                           valid: bool| {
            db.execute("DELETE FROM payload_owners", []).unwrap();
            for &owner in owners {
                db.execute("INSERT INTO payload_owners VALUES (?1,?2,?3,?4)", owner)
                    .unwrap();
            }
            let (plan_digest, plan_msgpack) = match plan {
                Some((d, m)) => (Some(d), Some(m)),
                None => (None, None),
            };
            // Bypass DDL CHECK constraints when seeding tampered archive rows.
            db.execute("DELETE FROM content_jobs", []).unwrap();
            db.execute_batch("PRAGMA ignore_check_constraints = ON;")
                .unwrap();
            db.execute(
                "INSERT INTO content_jobs
                 (space_id,job_id,job_kind,payload_msgpack,delegation_msgpack,import_plan_digest,
                  import_plan_msgpack,payload_erased_by_purge,required_classes_mask,state,
                  lease_epoch,artifacts_json,result_msgpack,created_seq,updated_seq,claim_space_epoch)
                 VALUES ('sp_00000000000000000000000000000001','job_00000000000000000000000000000001',?1,?2,?3,?4,?5,?6,?7,?8,1,'stale',x'C1',1,1,?9)",
                params![
                    kind,
                    wire,
                    delegation,
                    plan_digest,
                    plan_msgpack,
                    erased,
                    mask,
                    state,
                    claim_epoch
                ],
            )
            .unwrap();
            db.execute_batch("PRAGMA ignore_check_constraints = OFF;")
                .unwrap();
            let cancellation = Cancellation::default();
            db.pragma_update(None, "query_only", true).unwrap();
            assert_eq!(
                sqlite(&db, &cancellation).is_ok(),
                valid,
                "SQLite {kind} erased={erased} mask={mask} state={state}"
            );
            db.pragma_update(None, "query_only", false).unwrap();
            let row = [
                Text("sp_00000000000000000000000000000001".into()),
                Text("job_00000000000000000000000000000001".into()),
                Text(kind.into()),
                wire.map_or(Null, |v| Bytes(v.to_vec())),
                delegation.map_or(Null, |v| Bytes(v.to_vec())),
                plan_digest.map_or(Null, |v| Bytes(v.to_vec())),
                plan_msgpack.map_or(Null, |v| Bytes(v.to_vec())),
                Int(i64::from(erased)),
                Int(mask),
                Text(state.into()),
                Null,
                Int(1),
                Null,
                Int(1),
                Int(0),
                Null,
                Text("stale".into()),
                Bytes(vec![0xc1]),
                Null,
                Int(1),
                Int(1),
                claim_epoch.map_or(Null, Int),
            ];
            let checked = Relations(BTreeMap::new()).verify(&cancellation, |keys| {
                if owners.len() > 1 && keys.bits < 2 {
                    keys.full = true;
                    return Ok(());
                }
                for &owner in owners {
                    keys.check_change("payload_owners", &owner.map(|s| Text(s.into())))?;
                }
                keys.check_change("content_jobs", &row)
            });
            assert_eq!(
                checked.is_ok(),
                valid,
                "spool {kind} erased={erased} mask={mask} state={state}"
            );
        };
        let verify = |kind: &str,
                      erased: bool,
                      mask: i64,
                      wire: Option<&[u8]>,
                      delegation: Option<&[u8]>,
                      owners: &[[&str; 4]],
                      valid: bool| {
            verify_full(
                kind,
                erased,
                mask,
                wire,
                delegation,
                None,
                "succeeded",
                None,
                owners,
                valid,
            );
        };
        let del = Some(valid_delegation.as_slice());
        let input = json!({"kind":"import","data":{"artifact":"artifact_00000000000000000000000000000001"}});
        let plain = encode_msgpack(&input).unwrap();
        let invalid_id = encode_msgpack(&json!({"kind":"import","data":{"artifact":"?"}})).unwrap();
        verify("import", false, 0, Some(&plain), del, &[], true);
        verify("import", false, 0, Some(&plain), None, &[], false);
        verify("import", false, 0, None, del, &[], false);
        verify("import", false, 0, Some(&[0xc1]), del, &[], false);
        verify("import", false, 0, Some(&invalid_id), del, &[], false);
        verify("import", true, 0, None, None, &[], false);
        verify("backup", true, 0, None, None, &[], true);
        verify("backup", true, 0, None, del, &[], false);
        verify("reindex", true, 0, None, None, &[], true);
        verify("export", false, ALL, Some(&plain), del, &[], false);
        verify("export", false, ALL, None, del, &[], false);
        verify("export", true, 0, None, None, &[], false);
        verify("export", true, USER, None, None, &[], false);
        verify("export", true, ENCRYPTED, None, None, &[], true);
        verify("export", true, ENCRYPTED, None, del, &[], false);

        // claim_space_epoch must be present iff state == 'running'.
        verify_full(
            "import",
            false,
            0,
            Some(&plain),
            del,
            None,
            "running",
            Some(1),
            &[],
            true,
        );
        verify_full(
            "import",
            false,
            0,
            Some(&plain),
            del,
            None,
            "running",
            None,
            &[],
            false,
        );
        verify_full(
            "import",
            false,
            0,
            Some(&plain),
            del,
            None,
            "succeeded",
            Some(1),
            &[],
            false,
        );

        // PinnedImportPlan must match import_plan_digest and only appear on import jobs.
        let plan_digest = ContentDigest::from_bytes([7; 32]);
        let pinned = PinnedImportPlan {
            source: ArtifactId::from_bytes([1; 16]),
            source_digest: ContentDigest::from_bytes([2; 32]),
            object: ArchiveObject {
                id: ArtifactId::from_bytes([3; 16]),
                kind: ArchiveObjectKind::ImportPlan,
                installation: InstallationId::from_bytes([4; 16]),
                scope: HistoryScope {
                    space_id: SpaceId::from_bytes([5; 16]),
                    incarnation: HistoryIncarnation::from_bytes([6; 16]),
                },
                namespace: ContentDigest::from_bytes([8; 32]),
                bytes: 64,
                digest: plan_digest,
                segments: Vec::new(),
            },
            entries: 3,
        };
        let pinned_bytes = encode_msgpack(&pinned).unwrap();
        verify_full(
            "import",
            false,
            0,
            Some(&plain),
            del,
            Some((plan_digest.as_bytes(), &pinned_bytes)),
            "running",
            Some(1),
            &[],
            true,
        );
        verify_full(
            "import",
            false,
            0,
            Some(&plain),
            del,
            Some((&[9; 32], &pinned_bytes)),
            "running",
            Some(1),
            &[],
            false,
        );
        verify_full(
            "backup",
            true,
            0,
            None,
            None,
            Some((plan_digest.as_bytes(), &pinned_bytes)),
            "succeeded",
            None,
            &[],
            false,
        );

        db.execute_batch("PRAGMA ignore_check_constraints = ON;")
            .unwrap();
        db.execute("UPDATE content_jobs SET required_classes_mask=2.5", [])
            .unwrap();
        assert!(sqlite(&db, &Cancellation::default()).is_err());
        db.execute(
            "UPDATE content_jobs SET required_classes_mask=?1,payload_msgpack=0.1",
            [ENCRYPTED],
        )
        .unwrap();
        assert!(sqlite(&db, &Cancellation::default()).is_err());
        db.execute_batch("PRAGMA ignore_check_constraints = OFF;")
            .unwrap();
        verify("export", true, ENCRYPTED, Some(&[]), None, &[], false);

        let mut bad_delegation = valid_delegation.clone();
        bad_delegation.pop();
        verify(
            "import",
            false,
            0,
            Some(&plain),
            Some(&bad_delegation),
            &[],
            false,
        );

        for encrypted in [false, true] {
            let whole = json!({"kind":"export_space","data":{"encrypted":encrypted}});
            let wire = encode_msgpack(&whole).unwrap();
            verify("export", false, ALL, Some(&wire), del, &[], true);
            verify("export", false, 0, Some(&wire), del, &[], false);
            verify("export", false, ALL ^ USER, Some(&wire), del, &[], false);
            let empty = encode_msgpack(
                &json!({"kind":"export","data":{"notes":[], "encrypted":encrypted}}),
            )
            .unwrap();
            verify("export", false, 0, Some(&empty), del, &[], !encrypted);
            verify("export", false, USER, Some(&empty), del, &[], !encrypted);
            verify("export", false, ENCRYPTED, Some(&empty), del, &[], true);
        }
        let selected = json!({"kind":"export","data":{
            "notes":["nt_00000000000000000000000000000001","nt_00000000000000000000000000000002","nt_00000000000000000000000000000001"], "encrypted":false
        }});
        let wire = encode_msgpack(&selected).unwrap();
        let first = [
            "sp_00000000000000000000000000000001",
            "content_job",
            "job_00000000000000000000000000000001",
            "nt_00000000000000000000000000000001",
        ];
        let second = [
            "sp_00000000000000000000000000000001",
            "content_job",
            "job_00000000000000000000000000000001",
            "nt_00000000000000000000000000000002",
        ];
        verify(
            "export",
            false,
            USER,
            Some(&wire),
            del,
            &[first, second],
            true,
        );
        verify(
            "export",
            false,
            0,
            Some(&wire),
            del,
            &[first, second],
            false,
        );
        verify("export", false, USER, Some(&wire), del, &[first], false);
        for (index, wrong) in [
            (0, "sp_00000000000000000000000000000002"),
            (1, "change_payload"),
            (2, "job_00000000000000000000000000000002"),
        ] {
            let mut other = second;
            other[index] = wrong;
            verify(
                "export",
                false,
                USER,
                Some(&wire),
                del,
                &[first, other],
                false,
            );
        }
        let mut encrypted = selected;
        encrypted["data"]["encrypted"] = json!(true);
        let encrypted_wire = encode_msgpack(&encrypted).unwrap();
        verify(
            "export",
            false,
            USER,
            Some(&encrypted_wire),
            del,
            &[first, second],
            false,
        );
        verify(
            "export",
            false,
            USER | ENCRYPTED,
            Some(&encrypted_wire),
            del,
            &[first, second],
            true,
        );
        // A purge removes the triggering owner. Other links can remain.
        verify("export", true, USER | ENCRYPTED, None, None, &[first], true);

        // Oversized payloads (> 4 MiB) are rejected unconditionally under clean-slate v1.
        #[derive(serde::Serialize)]
        #[serde(tag = "kind", content = "data", rename_all = "snake_case")]
        enum LargeJob {
            Export {
                notes: Vec<&'static str>,
                encrypted: bool,
            },
        }
        let selection = |len| {
            encode_msgpack(&LargeJob::Export {
                notes: vec!["nt_00000000000000000000000000000001"; len],
                encrypted: false,
            })
            .unwrap()
        };
        let count = MAX_MSGPACK_DECODE_BYTES / 37;
        let large = selection(count - 10);
        assert!(large.len() <= MAX_MSGPACK_DECODE_BYTES);
        verify("export", false, USER, Some(&large), del, &[first], true);
        let oversized = selection(count);
        assert!(oversized.len() > MAX_MSGPACK_DECODE_BYTES);
        verify(
            "export",
            false,
            USER,
            Some(&oversized),
            del,
            &[first],
            false,
        );
        verify("export", false, 0, Some(&oversized), del, &[], false);
        verify("import", false, 0, Some(&oversized), del, &[], false);
    }

    #[test]
    fn spool_events_decode_the_page_fields_without_a_retained_revision() {
        use PostgresSpoolValue::{Bytes, Int, Null, Text};

        let mut row = vec![Null; 15];
        row[6] = Text("job".into());
        row[7] = Text(JobId::from_bytes([1; 16]).into());
        row[8] = Text("edit".into());
        row[9] = Text(RevisionId::from_bytes([2; 16]).into());
        row[10] = Text("active".into());
        row[14] = Int(0);
        check_event(&row).unwrap();
        for (index, bad) in [
            (6, Text("note".into())),
            (7, Text(String::new())),
            (8, Text("complete_job".into())),
            (9, Text(JobId::from_bytes([1; 16]).into())),
            (10, Null),
            (11, Bytes(b"user-doc".to_vec())),
            (14, Int(1)),
            (14, Int(8)),
            (14, Int(-1)),
            (14, Null),
        ] {
            let mut changed = row.clone();
            changed[index] = bad;
            assert!(check_event(&changed).is_err(), "column {index}");
        }
        let mut folder_row = row.clone();
        folder_row[6] = Text("folder".into());
        folder_row[7] = Text(notarium_core::ids::FolderId::from_bytes([1; 16]).into());
        // Valid folder (op_kind, folder_effects) combinations:
        for (op, effects) in [
            ("create", 0),
            ("move", 1),
            ("move", 3),
            ("trash", 1),
            ("restore", 3),
            ("rename", 0),
            ("rename", 1),
            ("rename", 4),
            ("rename", 5),
            ("edit", 0),
            ("edit", 2),
            ("edit", 4),
        ] {
            folder_row[8] = Text(op.into());
            folder_row[14] = Int(effects);
            check_event(&folder_row)
                .unwrap_or_else(|e| panic!("valid ({op}, {effects}) failed: {e:?}"));
        }
        // Semantically forged folder (op_kind, folder_effects) combinations must fail:
        for (op, effects) in [
            ("create", 1),
            ("move", 0),
            ("move", 2),
            ("move", 4),
            ("move", 5),
            ("trash", 0),
            ("restore", 2),
            ("rename", 2),
            ("rename", 7),
            ("edit", 1),
            ("edit", 6),
            ("edit", 7),
            ("edit", 8),
        ] {
            folder_row[8] = Text(op.into());
            folder_row[14] = Int(effects);
            assert!(
                check_event(&folder_row).is_err(),
                "forged ({op}, {effects}) must be rejected"
            );
        }

        // PG spool parity: folder commands (`mark_project`, `set_project_archived`,
        // `rename_project`, `move_folder`) must match their semantic `folder_effects`.
        let space = Text(SpaceId::from_bytes([9; 16]).into());
        let folder_id = Text(notarium_core::ids::FolderId::from_bytes([8; 16]).into());
        let rev_id = Text(RevisionId::from_bytes([7; 16]).into());
        let check_pair = |cmd_kind: &str, op: &str, effects: i64| {
            Relations(BTreeMap::new()).verify(&Cancellation::default(), |keys| {
                let mut cmd = vec![Null; 8];
                cmd[0] = space.clone();
                cmd[2] = Text("c1".into());
                cmd[3] = Int(1);
                cmd[4] = Int(1);
                cmd[5] = Text(cmd_kind.into());
                keys.check_change("change_commands", &cmd)?;
                let mut log = vec![Null; 15];
                log[0] = space.clone();
                log[1] = Int(1);
                log[3] = Text("c1".into());
                log[4] = Int(1);
                log[5] = Int(1);
                log[6] = Text("folder".into());
                log[7] = folder_id.clone();
                log[8] = Text(op.into());
                log[9] = rev_id.clone();
                log[10] = Text("active".into());
                log[14] = Int(effects);
                keys.check_change("change_log", &log)
            })
        };
        check_pair("mark_project", "edit", 2).unwrap();
        check_pair("set_project_archived", "edit", 4).unwrap();
        check_pair("move_folder", "move", 1).unwrap();
        check_pair("move_folder", "move", 3).unwrap();
        check_pair("rename_folder", "rename", 0).unwrap();
        check_pair("rename_folder", "rename", 1).unwrap();
        check_pair("rename_folder", "rename", 5).unwrap();
        check_pair("rename_project", "rename", 4).unwrap();
        check_pair("rename_project", "rename", 5).unwrap();
        check_pair("set_folder_write_lock", "edit", 0).unwrap();
        check_pair("rollback_agent_run", "edit", 0).unwrap();
        for (cmd_kind, op, bad_effects) in [
            ("mark_project", "edit", 0),
            ("mark_project", "edit", 4),
            ("set_project_archived", "edit", 0),
            ("set_project_archived", "edit", 2),
            ("rename_folder", "rename", 4),
            ("rename_project", "rename", 0),
            ("rename_project", "rename", 1),
            ("set_folder_write_lock", "edit", 2),
            ("rollback_agent_run", "edit", 2),
            ("rollback_agent_run", "edit", 4),
        ] {
            assert!(
                check_pair(cmd_kind, op, bad_effects).is_err(),
                "PG spool must reject forged ({cmd_kind}, {op}, {bad_effects})"
            );
        }
        // Composite `create_note(folder_page=true)` (first=1, last=2): folder cover
        // `edit` must allow `0` and reject non-zero masks `2` and `4`.
        let check_cover_create = |effects: i64| {
            Relations(BTreeMap::new()).verify(&Cancellation::default(), |keys| {
                let mut cmd = vec![Null; 8];
                cmd[0] = space.clone();
                cmd[2] = Text("c_cover".into());
                cmd[3] = Int(1);
                cmd[4] = Int(2);
                cmd[5] = Text("create_note".into());
                keys.check_change("change_commands", &cmd)?;
                let mut note_log = vec![Null; 15];
                note_log[0] = space.clone();
                note_log[1] = Int(1);
                note_log[3] = Text("c_cover".into());
                note_log[4] = Int(1);
                note_log[5] = Int(2);
                note_log[6] = Text("note".into());
                note_log[7] = Text(NoteId::from_bytes([6; 16]).into());
                note_log[8] = Text("create".into());
                note_log[9] = rev_id.clone();
                note_log[10] = Text("active".into());
                note_log[14] = Int(0);
                keys.check_change("change_log", &note_log)?;
                let mut folder_log = vec![Null; 15];
                folder_log[0] = space.clone();
                folder_log[1] = Int(2);
                folder_log[3] = Text("c_cover".into());
                folder_log[4] = Int(1);
                folder_log[5] = Int(2);
                folder_log[6] = Text("folder".into());
                folder_log[7] = folder_id.clone();
                folder_log[8] = Text("edit".into());
                folder_log[9] = rev_id.clone();
                folder_log[10] = Text("active".into());
                folder_log[14] = Int(effects);
                keys.check_change("change_log", &folder_log)
            })
        };
        check_cover_create(0).unwrap();
        assert!(
            check_cover_create(2).is_err(),
            "PG spool must reject forged folder_effects=2 on composite create_note cover"
        );
        assert!(
            check_cover_create(4).is_err(),
            "PG spool must reject forged folder_effects=4 on composite create_note cover"
        );
    }

    #[test]
    fn spool_owners_are_required_in_the_effect_partition_only_until_erasure() {
        use PostgresSpoolValue::{Bytes, Int, Null, Text};

        let space = SpaceId::from_bytes([1; 16]);
        let payload = board_effect(&space);
        let space = Text(space.into());
        let id = Text("p".into());
        let verify = |erased, owner_payload: &str| {
            Relations(BTreeMap::new()).verify(&Cancellation::default(), |keys| {
                // Force the normal partition retry with a small fixture.
                if keys.bits < 2 {
                    keys.full = true;
                    return Ok(());
                }
                keys.check_change(
                    "change_commands",
                    &[
                        space.clone(),
                        Bytes(vec![0; 16]),
                        Text("cmd".into()),
                        Int(1),
                        Int(2),
                        Text("move_board_card".into()),
                        id.clone(),
                        Int(0),
                    ],
                )?;
                for seq in 1..=2 {
                    keys.check_change(
                        "change_log",
                        &[
                            space.clone(),
                            Int(seq),
                            Bytes(vec![0; 16]),
                            Text("cmd".into()),
                            Int(1),
                            Int(2),
                            Text("note".into()),
                            Text("nt_00000000000000000000000000000001".into()),
                            Text("move".into()),
                            Text("rev_00000000000000000000000000000001".into()),
                            Text("active".into()),
                            Null,
                            id.clone(),
                            Int(0),
                            Int(0),
                        ],
                    )?;
                }
                keys.check_change(
                    "change_payloads",
                    &[
                        space.clone(),
                        id.clone(),
                        Text(EFFECT_CODEC_V1.into()),
                        Int(i64::from(erased)),
                        if erased {
                            Null
                        } else {
                            Bytes(payload.effect_msgpack.clone())
                        },
                        Int(2),
                    ],
                )?;
                for note in &payload.owner_note_ids {
                    let owner = if *note == NoteId::from_bytes([4; 16]) {
                        Text(owner_payload.into())
                    } else {
                        id.clone()
                    };
                    keys.check_change(
                        "payload_owners",
                        &[
                            space.clone(),
                            Text("change_payload".into()),
                            owner,
                            Text(note.to_string()),
                        ],
                    )?;
                }
                Ok(())
            })
        };
        verify(false, "p").unwrap();
        assert!(verify(false, "other").is_err());
        verify(true, "other").unwrap();
    }

    #[test]
    fn spool_commands_cannot_overlap_or_skip_events() {
        let mut cut = SpaceCut {
            last_seq: 4,
            ..SpaceCut::default()
        };
        cut.event(1, 1, 2).unwrap();
        assert!(cut.event(2, 2, 4).is_err());
        assert!(cut.event(3, 3, 4).is_err());
        cut.event(2, 1, 2).unwrap();
        assert!(cut.event(3, 2, 4).is_err());
        cut.event(3, 3, 4).unwrap();
        assert!(!cut.valid());
        cut.event(4, 3, 4).unwrap();
        assert!(cut.valid());
    }
}
