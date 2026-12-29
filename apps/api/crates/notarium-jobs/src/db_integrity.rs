//! Check the schema and references using trusted storage definitions. Logical
//! spools cannot prove a foreign key by presenting only a self-authored header.

mod branches;
pub(crate) mod chat;
mod control;
pub(crate) use control::{SpaceIdentities, SpaceIdentity};
mod control_agents;
mod egress;
mod revisions;

use std::collections::{BTreeMap, BTreeSet};

use notarium_canonical::{
    backup::{PostgresSpoolValue, chat_reference_occurrences},
    chats::PENDING_CHAT_QUEUE_LIMIT,
    codec::{RevisionMetadataEnvelope, RevisionMetadataPayload, decode_timestamp_parts},
    schema::{
        SQLITE_BASELINE_DDL,
        manifest::{CANONICAL_TABLES, TableSpec},
    },
};
use notarium_control::store::{
    TargetRecord, TargetValue, sqlite_migrations_applied, sqlite_target_ddl,
};
use notarium_core::{
    error::{PortError, ValidationReason},
    ids::{FolderId, LeaseEpoch, PrincipalId, RevisionId},
    model::{MAX_FOLDER_DEPTH, NoteRef},
    ports::{AppendChat, Cancellation, ChatInputBody},
};
use rusqlite::{
    Connection, OptionalExtension, params, params_from_iter,
    types::{ToSqlOutput, ValueRef},
};

use self::chat::{ChatCheck, SpoolChatChecks};
use crate::{backup_format::invalid, import::check_cancelled, sqlite_range::sql_error};

const MAX_KEYS_PER_PARTITION: usize = 128 * 1024;
const MAX_PARTITION_BITS: u8 = 16;
const REQUIRED: u8 = 1;
const PRESENT: u8 = 2;
const EXACT: u8 = 4;
const UNIQUE: u8 = 8;
const DUPLICATE: u8 = 16;
const FORBIDDEN: u8 = 32;

const fn str_eq(a: &str, b: &str) -> bool {
    let a = a.as_bytes();
    let b = b.as_bytes();
    if a.len() != b.len() {
        return false;
    }
    let mut i = 0;
    while i < a.len() {
        if a[i] != b[i] {
            return false;
        }
        i += 1;
    }
    true
}

/// Resolve a canonical table column index at compile time against `CANONICAL_TABLES`.
pub(crate) const fn col(table: &str, column: &str) -> usize {
    let mut t = 0;
    while t < CANONICAL_TABLES.len() {
        if str_eq(CANONICAL_TABLES[t].name, table) {
            let cols = CANONICAL_TABLES[t].columns;
            let mut c = 0;
            while c < cols.len() {
                if str_eq(cols[c].name, column) {
                    return c;
                }
                c += 1;
            }
            panic!("unknown column in CANONICAL_TABLES");
        }
        t += 1;
    }
    panic!("unknown table in CANONICAL_TABLES");
}

#[derive(Clone, Copy)]
pub(crate) struct SpoolRow<'a>(pub(crate) &'a [PostgresSpoolValue]);

impl<'a> SpoolRow<'a> {
    #[inline]
    pub(crate) fn value(&self, index: usize) -> Result<&'a PostgresSpoolValue, PortError> {
        self.0
            .get(index)
            .ok_or_else(|| invalid(ValidationReason::InvalidArchive))
    }

    #[inline]
    pub(crate) fn text(&self, index: usize) -> Result<&'a str, PortError> {
        match self.value(index)? {
            PostgresSpoolValue::Text(s) => Ok(s),
            _ => Err(invalid(ValidationReason::InvalidArchive)),
        }
    }

    #[inline]
    pub(crate) fn opt_text(&self, index: usize) -> Result<Option<&'a str>, PortError> {
        match self.value(index)? {
            PostgresSpoolValue::Null => Ok(None),
            PostgresSpoolValue::Text(s) => Ok(Some(s)),
            _ => Err(invalid(ValidationReason::InvalidArchive)),
        }
    }

    #[inline]
    pub(crate) fn int(&self, index: usize) -> Result<i64, PortError> {
        match self.value(index)? {
            PostgresSpoolValue::Int(n) => Ok(*n),
            _ => Err(invalid(ValidationReason::InvalidArchive)),
        }
    }

    #[inline]
    pub(crate) fn opt_int(&self, index: usize) -> Result<Option<i64>, PortError> {
        match self.value(index)? {
            PostgresSpoolValue::Null => Ok(None),
            PostgresSpoolValue::Int(n) => Ok(Some(*n)),
            _ => Err(invalid(ValidationReason::InvalidArchive)),
        }
    }

    #[inline]
    pub(crate) fn bytes(&self, index: usize) -> Result<&'a [u8], PortError> {
        match self.value(index)? {
            PostgresSpoolValue::Bytes(b) => Ok(b),
            _ => Err(invalid(ValidationReason::InvalidArchive)),
        }
    }

    #[inline]
    pub(crate) fn opt_bytes(&self, index: usize) -> Result<Option<&'a [u8]>, PortError> {
        match self.value(index)? {
            PostgresSpoolValue::Null => Ok(None),
            PostgresSpoolValue::Bytes(b) => Ok(Some(b)),
            _ => Err(invalid(ValidationReason::InvalidArchive)),
        }
    }

    #[inline]
    pub(crate) fn is_null(&self, index: usize) -> Result<bool, PortError> {
        Ok(matches!(self.value(index)?, PostgresSpoolValue::Null))
    }
}

#[derive(Debug, Eq, PartialEq, Ord, PartialOrd)]
struct ForeignKey {
    target: String,
    columns: Vec<String>,
    target_columns: Vec<String>,
}

fn foreign_keys(db: &Connection, table: &str) -> Result<Vec<ForeignKey>, PortError> {
    let mut query = db.prepare(
        "SELECT id, \"table\", \"from\", \"to\" FROM pragma_foreign_key_list(?1) ORDER BY id,seq",
    ).map_err(sql_error)?;
    let mut rows = query.query([table]).map_err(sql_error)?;
    let mut keys: BTreeMap<i64, ForeignKey> = BTreeMap::new();
    while let Some(row) = rows.next().map_err(sql_error)? {
        let key = keys
            .entry(row.get(0).map_err(sql_error)?)
            .or_insert(ForeignKey {
                target: row.get(1).map_err(sql_error)?,
                columns: Vec::new(),
                target_columns: Vec::new(),
            });
        key.columns.push(row.get(2).map_err(sql_error)?);
        key.target_columns.push(row.get(3).map_err(sql_error)?);
    }
    let mut result = keys.into_values().collect::<Vec<_>>();
    result.sort_unstable();
    Ok(result)
}

fn trusted(canonical: bool) -> Result<Connection, PortError> {
    let db = Connection::open_in_memory().map_err(sql_error)?;
    if canonical {
        db.execute_batch(SQLITE_BASELINE_DDL).map_err(sql_error)?;
    } else {
        for ddl in sqlite_target_ddl() {
            db.execute_batch(ddl).map_err(sql_error)?;
        }
    }
    Ok(db)
}

fn tables(db: &Connection) -> Result<BTreeSet<String>, PortError> {
    let mut names = db.prepare(
        "SELECT name FROM sqlite_schema WHERE type='table' AND name NOT GLOB 'sqlite_*' LIMIT 257",
    ).map_err(sql_error)?;
    names
        .query_map([], |row| row.get(0))
        .map_err(sql_error)?
        .collect::<Result<_, _>>()
        .map_err(sql_error)
}

fn definitions(db: &Connection, kind: &str) -> Result<BTreeMap<String, String>, PortError> {
    let mut schema = db
        .prepare("SELECT name,sql FROM sqlite_schema WHERE type=?1 AND sql IS NOT NULL LIMIT 1025")
        .map_err(sql_error)?;
    let mut rows = schema.query([kind]).map_err(sql_error)?;
    let mut result = BTreeMap::new();
    let mut bytes = 0;
    while let Some(row) = rows.next().map_err(sql_error)? {
        let name: String = row.get(0).map_err(sql_error)?;
        let ddl = row
            .get_ref(1)
            .map_err(sql_error)?
            .as_str()
            .map_err(|_| invalid(ValidationReason::InvalidArchive))?;
        bytes += name.len() + ddl.len();
        if bytes > 512 * 1024 || result.len() >= 1024 {
            return Err(invalid(ValidationReason::BudgetExceeded));
        }
        if result.insert(name, ddl.to_owned()).is_some() {
            return Err(invalid(ValidationReason::InvalidArchive));
        }
    }
    Ok(result)
}

pub(crate) fn check_sqlite_control(db: &Connection) -> Result<(), PortError> {
    let expected = trusted(false)?;
    if !sqlite_migrations_applied(db)? {
        return Err(invalid(ValidationReason::InvalidArchive));
    }
    check_catalog(db, &expected, true)
}

pub(crate) fn check_sqlite_canonical(db: &Connection) -> Result<(), PortError> {
    let expected = trusted(true)?;
    check_catalog(db, &expected, false)
}

// The schema checks the kind and lifecycle enums. Rotation also loads these
// typed fields before it can advance the epoch, even for an empty Space.
pub(crate) fn check_space_record(
    root: &str,
    owner: &str,
    epoch: i64,
    sec: i64,
    nsec: i64,
    require_rotation: bool,
) -> Result<(), PortError> {
    let malformed = |_| invalid(ValidationReason::InvalidArchive);
    FolderId::parse(root).map_err(malformed)?;
    PrincipalId::parse(owner).map_err(malformed)?;
    let nsec = i32::try_from(nsec).map_err(|_| invalid(ValidationReason::InvalidArchive))?;
    decode_timestamp_parts(sec, nsec).map_err(malformed)?;
    let raw = u64::try_from(epoch).map_err(|_| invalid(ValidationReason::InvalidArchive))?;
    let active = LeaseEpoch::new(raw).map_err(malformed)?;
    // Live verification also runs after a committed rotation on crash recovery.
    if require_rotation {
        active.checked_next().map_err(malformed)?;
    }
    Ok(())
}

// Restore fences active rooms and the history update fires the Space privacy
// trigger. Live checks can see the final value after either increment.
pub(crate) fn check_rotation_counter(value: i64, increment: bool) -> Result<(), PortError> {
    if increment && value == i64::MAX {
        return Err(invalid(ValidationReason::InvalidArchive));
    }
    Ok(())
}

// Both stores use a single clean baseline. Compare the SQLite-normalized
// definitions byte-for-byte, including CHECK constraints and partial indexes.
// In particular, never execute a trigger supplied by the archive.
fn check_catalog(db: &Connection, expected: &Connection, control: bool) -> Result<(), PortError> {
    for kind in ["table", "index", "trigger", "view"] {
        let mut actual = definitions(db, kind)?;
        if kind == "table" {
            // ANALYZE may have populated the engine's own statistics.
            actual.remove("sqlite_stat1");
            actual.remove("sqlite_stat4");
            if control {
                // Already checked against the pinned SQLx migrations above.
                actual.remove("_sqlx_migrations");
            }
        }
        if actual != definitions(expected, kind)? {
            return Err(invalid(ValidationReason::InvalidArchive));
        }
    }
    Ok(())
}

fn matching_paren(sql: &str) -> Result<usize, PortError> {
    let mut depth = 0;
    let mut quoted = false;
    for (index, ch) in sql.char_indices() {
        match ch {
            '\'' => quoted = !quoted,
            '(' if !quoted => depth += 1,
            ')' if !quoted => {
                depth -= 1;
                if depth == 0 {
                    return Ok(index);
                }
            }
            _ => {}
        }
    }
    Err(invalid(ValidationReason::InvalidArchive))
}

/// Evaluate the repository's trusted row constraints against typed spool
/// values. The in-memory connection evaluates expressions only.
pub(crate) struct PgRowChecks {
    db: Connection,
    sqlite: BTreeMap<String, String>,
    rules: BTreeMap<&'static str, RowRule>,
}

struct RowRule {
    columns: Vec<String>,
    statement: String,
    partial_unique_statement: Option<String>,
    narrow_integers: BTreeSet<usize>,
    indexes: Vec<IndexRule>,
}

struct IndexRule {
    name: String,
    columns: Vec<usize>,
    unique: bool,
    partial: bool,
}

// The Control schema explicitly bounds its uncompressed index fields. In
// canonical storage, PostgreSQL applies its own physical index limits.
const MAX_CONTROL_INDEX_KEY_BYTES: usize = 2048;

impl PgRowChecks {
    pub(crate) fn new(canonical: bool) -> Result<Self, PortError> {
        let db = trusted(canonical)?;
        let sqlite = definitions(&db, "table")?;
        Ok(Self {
            db,
            sqlite,
            rules: BTreeMap::new(),
        })
    }

    pub(crate) fn check(
        &mut self,
        table: TableSpec,
        row: &[PostgresSpoolValue],
        partition: Option<&mut Partition<'_>>,
    ) -> Result<(), PortError> {
        if !self.rules.contains_key(table.name) {
            let columns = table
                .columns
                .iter()
                .map(|column| column.name.to_owned())
                .collect();
            let integers = notarium_canonical::schema::manifest::NARROW_PG_INTEGERS
                .iter()
                .filter_map(|&(t, c)| (t == table.name).then_some(c))
                .collect::<BTreeSet<_>>();
            let rule = self.rule(table.name, columns, &integers, false)?;
            self.rules.insert(table.name, rule);
        }
        let rule = &self.rules[table.name];
        const STACK_COLS: usize = 32;
        if row.len() <= STACK_COLS {
            let mut stack = [ValueRef::Null; STACK_COLS];
            for (slot, value) in stack.iter_mut().zip(row.iter()) {
                *slot = spool_value_ref(value);
            }
            self.evaluate(rule, &stack[..row.len()], partition, false)
        } else {
            let values = row.iter().map(spool_value_ref).collect::<Vec<_>>();
            self.evaluate(rule, &values, partition, false)
        }
    }

    pub(crate) fn check_control(
        &mut self,
        row: &TargetRecord,
        partition: Option<&mut Partition<'_>>,
    ) -> Result<(), PortError> {
        let table = row.table().name();
        if !self.rules.contains_key(table) {
            let columns = self
                .db
                .prepare("SELECT name FROM pragma_table_info(?1) ORDER BY cid")
                .map_err(sql_error)?
                .query_map([table], |row| row.get(0))
                .map_err(sql_error)?
                .collect::<Result<Vec<String>, _>>()
                .map_err(sql_error)?;
            let rule = self.rule(table, columns, &BTreeSet::new(), true)?;
            self.rules.insert(table, rule);
        }
        let rule = &self.rules[table];
        const STACK_COLS: usize = 32;
        if rule.columns.len() <= STACK_COLS {
            let mut stack = [ValueRef::Null; STACK_COLS];
            for (slot, column) in stack.iter_mut().zip(rule.columns.iter()) {
                *slot = target_value(row.relational_value(column)?);
            }
            self.evaluate(rule, &stack[..rule.columns.len()], partition, true)
        } else {
            let values = rule
                .columns
                .iter()
                .map(|column| row.relational_value(column).map(target_value))
                .collect::<Result<Vec<_>, _>>()?;
            self.evaluate(rule, &values, partition, true)
        }
    }

    fn rule(
        &self,
        table: &str,
        columns: Vec<String>,
        integers: &BTreeSet<&str>,
        control: bool,
    ) -> Result<RowRule, PortError> {
        let mut input = self
            .sqlite
            .get(table)
            .ok_or_else(|| invalid(ValidationReason::InvalidState))?
            .as_str();
        let mut checks = vec!["1".to_owned()];
        while let Some(start) = input.find("CHECK") {
            let expression = input[start + "CHECK".len()..].trim_start();
            let tail = matching_paren(expression)?;
            checks.push(format!("COALESCE({},1)", &expression[..=tail]));
            input = &expression[tail + 1..];
        }
        let narrow_integers = columns
            .iter()
            .enumerate()
            .filter_map(|(index, column)| integers.contains(column.as_str()).then_some(index))
            .collect();
        let parameters = columns
            .iter()
            .enumerate()
            .map(|(index, name)| format!("?{} AS \"{name}\"", index + 1))
            .collect::<Vec<_>>();
        let indexed = self.indexes(table, &columns, control)?;
        let mut selected = vec![checks.join(" AND ")];
        let mut partial_unique_selected = Vec::new();
        let mut indexes = Vec::with_capacity(indexed.len());
        for (index, predicate) in indexed {
            if control {
                selected.push(format!("COALESCE(({predicate}),0)"));
            }
            if index.unique && index.partial {
                partial_unique_selected.push(format!("COALESCE(({predicate}),0)"));
            }
            indexes.push(index);
        }
        let partial_unique_statement = (!partial_unique_selected.is_empty()).then(|| {
            format!(
                "SELECT {} FROM (SELECT {})",
                partial_unique_selected.join(","),
                parameters.join(",")
            )
        });
        Ok(RowRule {
            columns,
            statement: format!(
                "SELECT {} FROM (SELECT {})",
                selected.join(","),
                parameters.join(",")
            ),
            partial_unique_statement,
            narrow_integers,
            indexes,
        })
    }

    fn indexes(
        &self,
        table: &str,
        columns: &[String],
        control: bool,
    ) -> Result<Vec<(IndexRule, String)>, PortError> {
        let mut indexes = self
            .db
            .prepare(
                "SELECT l.name,l.\"unique\",l.partial,s.sql FROM pragma_index_list(?1) l
             LEFT JOIN sqlite_schema s ON s.name=l.name AND s.type='index' ORDER BY l.name",
            )
            .map_err(sql_error)?;
        let mut keys = self
            .db
            .prepare("SELECT name FROM pragma_index_info(?1) ORDER BY seqno")
            .map_err(sql_error)?;
        let mut rules = Vec::new();
        let mut entries = indexes.query([table]).map_err(sql_error)?;
        while let Some(index) = entries.next().map_err(sql_error)? {
            let name: String = index.get(0).map_err(sql_error)?;
            let unique: bool = index.get(1).map_err(sql_error)?;
            // Canonical projection indexes can contain expressions. They do
            // not enforce uniqueness or the Control index byte limit.
            if !control && !unique {
                continue;
            }
            let partial: bool = index.get(2).map_err(sql_error)?;
            let definition: Option<String> = index.get(3).map_err(sql_error)?;
            let predicate = if partial {
                definition
                    .as_deref()
                    .and_then(|sql| sql.split_once("WHERE ").map(|(_, predicate)| predicate))
                    .ok_or_else(|| invalid(ValidationReason::InvalidState))?
            } else {
                "1"
            };
            let indexed = keys
                .query_map([&name], |row| row.get::<_, String>(0))
                .map_err(sql_error)?
                .collect::<Result<Vec<_>, _>>()
                .map_err(sql_error)?;
            let columns = indexed
                .iter()
                .map(|name| columns.iter().position(|column| column == name))
                .collect::<Option<Vec<_>>>()
                .ok_or_else(|| invalid(ValidationReason::InvalidState))?;
            rules.push((
                IndexRule {
                    name,
                    columns,
                    unique,
                    partial,
                },
                predicate.to_owned(),
            ));
        }
        Ok(rules)
    }

    fn evaluate(
        &self,
        rule: &RowRule,
        values: &[ValueRef<'_>],
        partition: Option<&mut Partition<'_>>,
        control: bool,
    ) -> Result<(), PortError> {
        // Pass 2 (`partition.is_some()`): Pass 1 already verified NUL bytes,
        // narrow integers, CHECK constraints, and Control index byte limits.
        // Record unconditional unique keys directly in Rust and only step SQLite
        // for tables that actually have partial unique indexes.
        if let Some(partition) = partition {
            if partition.full {
                return Ok(());
            }
            for index in &rule.indexes {
                if index.unique && !index.partial {
                    partition.note_unique(index, values);
                    if partition.full {
                        return Ok(());
                    }
                }
            }
            let Some(partial_sql) = &rule.partial_unique_statement else {
                return Ok(());
            };
            let mut query = self.db.prepare_cached(partial_sql).map_err(sql_error)?;
            let mut evaluated = query
                .query(params_from_iter(
                    values.iter().copied().map(ToSqlOutput::Borrowed),
                ))
                .map_err(sql_error)?;
            let fields = evaluated
                .next()
                .map_err(sql_error)?
                .ok_or_else(|| invalid(ValidationReason::InvalidState))?;
            let mut col = 0;
            for index in &rule.indexes {
                if index.unique && index.partial {
                    if fields.get::<_, bool>(col).map_err(sql_error)? {
                        partition.note_unique(index, values);
                        if partition.full {
                            return Ok(());
                        }
                    }
                    col += 1;
                }
            }
            return Ok(());
        }
        if values.iter().enumerate().any(|(index, value)| {
            matches!(value, ValueRef::Text(value) if value.contains(&0))
                || (rule.narrow_integers.contains(&index)
                    && matches!(value, ValueRef::Integer(value) if i32::try_from(*value).is_err()))
        }) {
            return Err(invalid(ValidationReason::InvalidArchive));
        }
        let mut query = self.db.prepare_cached(&rule.statement).map_err(sql_error)?;
        let mut evaluated = query
            .query(params_from_iter(
                values.iter().copied().map(ToSqlOutput::Borrowed),
            ))
            .map_err(sql_error)?;
        let fields = evaluated
            .next()
            .map_err(sql_error)?
            .ok_or_else(|| invalid(ValidationReason::InvalidState))?;
        if !fields.get::<_, bool>(0).map_err(sql_error)? {
            return Err(invalid(ValidationReason::InvalidArchive));
        }
        if control {
            for (offset, index) in rule.indexes.iter().enumerate() {
                if !fields.get::<_, bool>(offset + 1).map_err(sql_error)? {
                    continue;
                }
                let bytes: usize = index
                    .columns
                    .iter()
                    .map(|position| match values[*position] {
                        ValueRef::Null => 0,
                        ValueRef::Integer(_) | ValueRef::Real(_) => 8,
                        ValueRef::Text(bytes) | ValueRef::Blob(bytes) => bytes.len(),
                    })
                    .sum();
                if bytes > MAX_CONTROL_INDEX_KEY_BYTES {
                    return Err(invalid(ValidationReason::InvalidArchive));
                }
            }
        }
        Ok(())
    }
}

fn spool_value_ref(value: &PostgresSpoolValue) -> ValueRef<'_> {
    match value {
        PostgresSpoolValue::Null => ValueRef::Null,
        PostgresSpoolValue::Int(value) => ValueRef::Integer(*value),
        PostgresSpoolValue::Text(value) => ValueRef::Text(value.as_bytes()),
        PostgresSpoolValue::Bytes(value) => ValueRef::Blob(value),
        // The scanner already verified the streamed Yrs bytes. The
        // column has no contents-based rules or key participation.
        PostgresSpoolValue::StreamedSnapshot(digest) => ValueRef::Blob(digest.as_bytes()),
    }
}

fn target_value(value: TargetValue<'_>) -> ValueRef<'_> {
    match value {
        TargetValue::Null => ValueRef::Null,
        TargetValue::Integer(value) => ValueRef::Integer(value),
        TargetValue::Real(value) => ValueRef::Real(value),
        TargetValue::Text(value) => ValueRef::Text(value.as_bytes()),
        TargetValue::Bytes(value) => ValueRef::Blob(value),
    }
}

fn parse_chat_note_refs(stored: &str, hidden: bool) -> Result<Vec<NoteRef>, PortError> {
    if stored == "[]" {
        return Ok(Vec::new());
    }
    // Each persisted reference contains only the two bounded ASCII IDs and
    // JSON field names. Cap the input before deserializing an untrusted array.
    const MAX_JSON_BYTES: usize = 128 * AppendChat::MAX_REFERENCED_NOTES;
    if stored.len() > MAX_JSON_BYTES {
        return Err(invalid(ValidationReason::InvalidArchive));
    }
    let refs: Vec<NoteRef> =
        serde_json::from_str(stored).map_err(|_| invalid(ValidationReason::InvalidArchive))?;
    if refs.len() > AppendChat::MAX_REFERENCED_NOTES || (hidden && !refs.is_empty()) {
        return Err(invalid(ValidationReason::InvalidArchive));
    }
    Ok(refs)
}

fn check_sqlite_chat_entries(
    db: &Connection,
    cancellation: &Cancellation,
) -> Result<(), PortError> {
    // Forks can move the tip back to any entry (or zero). Allocation still
    // advances past the largest entry on any branch of this thread.
    let bad: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM chat_threads t WHERE
           (t.head_leaf_seq<>0 AND NOT EXISTS(SELECT 1 FROM chat_entries e
             WHERE e.space_id=t.space_id AND e.thread_id=t.thread_id AND e.entry_seq=t.head_leaf_seq))
           OR typeof(t.next_entry_seq)<>'integer'
           OR t.next_entry_seq-1<>COALESCE((SELECT max(e.entry_seq) FROM chat_entries e
             WHERE e.space_id=t.space_id AND e.thread_id=t.thread_id),0))",
        [], |row| row.get(0),
    ).map_err(sql_error)?;
    if bad {
        return Err(invalid(ValidationReason::InvalidArchive));
    }
    // Both direct and queued appends commit one thread edit. Its revision
    // supplies the export timestamp. The revision scan checks the leaf and
    // the Space cutoff. Keep missing witnesses visible through the joins.
    let mut entries = db
        .prepare(
            "SELECT e.space_id,e.thread_id,e.entry_seq,e.created_space_seq,
            e.referenced_notes_json,e.kind='redacted' OR e.checkpoint_stale<>0,
            e.revision_id,e.author_id,e.agent_run_id,e.tool_call_id,e.branch_depth,
            e.ext_space_tainted,t.ext_space_tainted_mask,e.inline_text,
            r.rev_id IS NOT NULL AND c.command_id IS NOT NULL
              AND (c.command_kind='consume_chat_input')=EXISTS (
                SELECT 1 FROM chat_pending_inputs q INDEXED BY idx_chat_pending_inputs_consumed
                WHERE q.space_id=e.space_id AND q.thread_id=e.thread_id
                  AND q.consumed_entry_seq=e.entry_seq AND q.status='consumed')
              AND e.parent_seq IS p.entry_seq
              AND e.agent_run_id IS r.agent_run_id
              AND (t.kind<>'keeper_log' OR c.command_kind='consume_chat_input' OR e.agent_run_id IS NOT NULL)
              AND e.revision_id<>r.rev_id AND e.created_space_seq>t.created_seq
              AND e.created_space_seq<=t.updated_seq AND (e.redacted_at_seq IS NULL OR
                (typeof(e.redacted_at_seq)='integer' AND e.redacted_at_seq>e.created_space_seq
                 AND e.redacted_at_seq<=t.updated_seq)),
            e.kind,e.body_format,p.branch_depth,e.parent_seq,e.anc_16_seq,e.anc_256_seq,e.compacts_through,
            e.branch_egress_json,e.egress_anchor_seq,p.egress_anchor_seq,e.human_origin,
            c.command_kind='consume_chat_input',
            t.kind='keeper_log' AND e.agent_run_id IS NOT p.agent_run_id,
            t.kind='keeper_log'
         FROM chat_entries e
         LEFT JOIN chat_entries p ON p.space_id=e.space_id AND p.thread_id=e.thread_id
           AND p.entry_seq=e.parent_seq
         LEFT JOIN chat_threads t ON t.space_id=e.space_id AND t.thread_id=e.thread_id
         LEFT JOIN change_log l ON l.space_id=e.space_id AND l.space_seq=e.created_space_seq
           AND l.entity_type='thread' AND l.entity_id=e.thread_id AND l.op_kind='edit'
           AND l.command_first_seq=l.command_last_seq
         LEFT JOIN change_commands c INDEXED BY uq_change_commands_last_seq
           ON c.space_id=l.space_id AND c.history_incarnation=l.history_incarnation
           AND c.command_id=l.command_id AND c.first_seq=l.space_seq AND c.last_seq=l.space_seq
           AND c.command_kind IN ('append_chat','consume_chat_input')
         LEFT JOIN revisions r ON r.space_id=l.space_id AND r.rev_id=l.rev_id
           AND r.entity_type='thread' AND r.entity_key=e.thread_id AND r.space_seq=e.created_space_seq
           AND r.visibility_seq=e.created_space_seq
         ORDER BY e.space_id,e.thread_id,e.entry_seq",
        )
        .map_err(sql_error)?;
    let mut occurrences = db
        .prepare(
            "SELECT ref_ordinal,target_space_id,target_note_id,created_space_seq
             FROM chat_entry_note_refs WHERE space_id=?1 AND thread_id=?2 AND entry_seq=?3
             ORDER BY ref_ordinal",
        )
        .map_err(sql_error)?;
    let mut branches = branches::Branches::default();
    let mut earlier = db
        .prepare(
            "SELECT parent_seq,anc_16_seq,anc_256_seq FROM chat_entries
         WHERE space_id=?1 AND thread_id=?2 AND entry_seq=?3",
        )
        .map_err(sql_error)?;
    let mut anchor_lookup = db
        .prepare(
            "SELECT branch_egress_json FROM chat_entries
         WHERE space_id=?1 AND thread_id=?2 AND entry_seq=?3",
        )
        .map_err(sql_error)?;
    let mut entries = entries.query([]).map_err(sql_error)?;
    while let Some(entry) = entries.next().map_err(sql_error)? {
        check_cancelled(cancellation)?;
        if !entry.get::<_, bool>(14).map_err(sql_error)? {
            return Err(invalid(ValidationReason::InvalidArchive));
        }
        let text = |index: usize| {
            entry
                .get_ref(index)
                .map_err(sql_error)?
                .as_str()
                .map_err(|_| invalid(ValidationReason::InvalidArchive))
        };
        let optional = |index: usize| {
            revisions::sqlite_optional_text(entry.get_ref(index).map_err(sql_error)?)
        };
        let links = [
            entry.get(18).map_err(sql_error)?,
            entry.get(19).map_err(sql_error)?,
            entry.get(20).map_err(sql_error)?,
        ];
        let parent_depth = revisions::parent_depth(entry.get(10).map_err(sql_error)?, links)?;
        if entry.get::<_, Option<i64>>(17).map_err(sql_error)? != parent_depth {
            return Err(invalid(ValidationReason::InvalidArchive));
        }
        revisions::chat_entry(
            text(6)?,
            text(7)?,
            optional(8)?,
            optional(9)?,
            entry.get(11).map_err(sql_error)?,
            entry.get(12).map_err(sql_error)?,
        )?;
        let inline = optional(13)?;
        check_inline_size(inline)?;
        revisions::chat_content(
            text(15)?,
            entry.get(16).map_err(sql_error)?,
            inline,
            entry.get(25).map_err(sql_error)?,
        )?;
        let space = text(0)?;
        let thread = text(1)?;
        let entry_seq: i64 = entry.get(2).map_err(sql_error)?;
        let json = optional(22)?;
        let anchor = entry.get(23).map_err(sql_error)?;
        let parent_anchor: Option<i64> = entry.get(24).map_err(sql_error)?;
        let human_origin: i64 = entry.get(25).map_err(sql_error)?;
        let consume: bool = entry.get(26).map_err(sql_error)?;
        let reset = !consume && entry.get::<_, bool>(27).map_err(sql_error)?;
        let keeper: bool = entry.get(28).map_err(sql_error)?;
        if let Some(child_scope) = egress::scope(
            space,
            entry_seq,
            json,
            anchor,
            consume,
            human_origin,
            keeper,
        )? {
            if !reset && let Some(parent_anchor_seq) = parent_anchor {
                let parent_raw: Option<String> = anchor_lookup
                    .query_row(params![space, thread, parent_anchor_seq], |row| {
                        row.get::<_, Option<String>>(0)
                    })
                    .optional()
                    .map_err(sql_error)?
                    .flatten();
                let Some(parent_raw) = parent_raw else {
                    return Err(invalid(ValidationReason::InvalidArchive));
                };
                let parent_scope = egress::decode_anchor_scope(space, &parent_raw)?;
                egress::check_monotone(&child_scope, &parent_scope)?;
            }
        } else {
            egress::inherited(anchor, parent_anchor, reset)?;
        }
        branches.push(
            revisions::key(&[space, thread]),
            entry_seq,
            (links, egress::Anchor::default()),
            None,
            entry.get(21).map_err(sql_error)?,
            true,
            |seq| {
                check_cancelled(cancellation)?;
                earlier
                    .query_row(params![space, thread, seq], |row| {
                        Ok(Some([row.get(0)?, row.get(1)?, row.get(2)?]))
                    })
                    .map_err(sql_error)
            },
        )?;
        let created: i64 = entry.get(3).map_err(sql_error)?;
        let refs = parse_chat_note_refs(text(4)?, entry.get(5).map_err(sql_error)?)?;
        let mut rows = occurrences
            .query(params![space, thread, entry_seq])
            .map_err(sql_error)?;
        for (ordinal, note) in chat_reference_occurrences(&refs) {
            let row = rows
                .next()
                .map_err(sql_error)?
                .ok_or_else(|| invalid(ValidationReason::InvalidArchive))?;
            if row.get::<_, i64>(0).map_err(sql_error)? != ordinal as i64
                || row.get::<_, String>(1).map_err(sql_error)? != note.space_id.as_str()
                || row.get::<_, String>(2).map_err(sql_error)? != note.note_id.as_str()
                || row.get::<_, i64>(3).map_err(sql_error)? != created
            {
                return Err(invalid(ValidationReason::InvalidArchive));
            }
        }
        if rows.next().map_err(sql_error)?.is_some() {
            return Err(invalid(ValidationReason::InvalidArchive));
        }
    }
    // Recovery reads at most one bounded queue per thread. A consumed entry
    // can supply only one set of handoff metadata. Each scan uses its own
    // partial index, skipping cancelled inputs.
    if db
        .prepare(
            "SELECT 1 FROM chat_pending_inputs INDEXED BY idx_chat_pending_inputs_active
             WHERE status='pending' GROUP BY space_id,thread_id HAVING count(*)>?1
             UNION ALL
             SELECT 1 FROM chat_pending_inputs INDEXED BY idx_chat_pending_inputs_consumed
             WHERE status='consumed' GROUP BY space_id,thread_id,consumed_entry_seq HAVING count(*)>1",
        )
        .map_err(sql_error)?
        .exists([i64::from(PENDING_CHAT_QUEUE_LIMIT)])
        .map_err(sql_error)?
    {
        return Err(invalid(ValidationReason::InvalidArchive));
    }
    // Consuming appends a human entry under the then-active run. Redaction
    // preserves its author, run and human origin.
    let mut pending = db
        .prepare(
            "SELECT p.input_id,p.ordinal,p.author_id,p.inline_text,p.queued_base_leaf_seq,
                    p.in_flight_run_id,p.status,p.enqueued_seq,p.consumed_entry_seq,p.cancelled_by_run_id,
                    t.next_entry_seq,
                    CASE WHEN p.status='consumed' THEN EXISTS (
                      SELECT 1 FROM chat_entries e WHERE e.space_id=p.space_id
                        AND e.thread_id=p.thread_id AND e.entry_seq=p.consumed_entry_seq
                        AND e.author_id=p.author_id AND e.agent_run_id IS NOT NULL
                        AND (e.kind='human' OR (e.kind='redacted' AND e.human_origin=1))
                    ) ELSE 1 END
             FROM chat_pending_inputs p LEFT JOIN chat_threads t
               ON t.space_id=p.space_id AND t.thread_id=p.thread_id",
        )
        .map_err(sql_error)?;
    let mut rows = pending.query([]).map_err(sql_error)?;
    while let Some(row) = rows.next().map_err(sql_error)? {
        check_cancelled(cancellation)?;
        if !row.get::<_, bool>(11).map_err(sql_error)? {
            return Err(invalid(ValidationReason::InvalidArchive));
        }
        let text = |index: usize| {
            row.get_ref(index)
                .map_err(sql_error)?
                .as_str()
                .map_err(|_| invalid(ValidationReason::InvalidArchive))
        };
        let input = chat::QueuedInput {
            id: text(0)?,
            ordinal: row.get(1).map_err(sql_error)?,
            author: text(2)?,
            inline: revisions::sqlite_optional_text(row.get_ref(3).map_err(sql_error)?)?,
            base: row.get(4).map_err(sql_error)?,
            run: text(5)?,
            status: text(6)?,
            enqueued: row.get(7).map_err(sql_error)?,
            consumed: row.get(8).map_err(sql_error)?,
            cancelled_by: revisions::sqlite_optional_text(row.get_ref(9).map_err(sql_error)?)?,
        };
        check_inline_size(input.inline)?;
        input.check(row.get(10).map_err(sql_error)?)?;
    }
    Ok(())
}

fn check_inline_size(inline: Option<&str>) -> Result<(), PortError> {
    if inline.is_some_and(|text| text.len() as u64 > ChatInputBody::INLINE_MAX_BYTES) {
        return Err(invalid(ValidationReason::BudgetExceeded));
    }
    Ok(())
}

fn check_vault_path_row(
    relative: &str,
    key: &str,
    key_blake3: &[u8],
    note_id: &str,
    observed_revision: &str,
    ancestors_json: &str,
) -> Result<(), PortError> {
    let malformed = |_| invalid(ValidationReason::InvalidArchive);
    notarium_core::ids::NoteId::parse(note_id).map_err(malformed)?;
    RevisionId::parse(observed_revision).map_err(malformed)?;
    notarium_canonical::vault::validate_vault_path(relative, key)
        .map_err(|_| invalid(ValidationReason::InvalidArchive))?;
    notarium_canonical::vault::parse_vault_ancestors_json(relative, ancestors_json)
        .map_err(|_| invalid(ValidationReason::InvalidArchive))?;
    if blake3::hash(key.as_bytes()).as_bytes() != key_blake3 {
        return Err(invalid(ValidationReason::InvalidDigest));
    }
    Ok(())
}

fn check_sqlite_vault_state(db: &Connection, cancellation: &Cancellation) -> Result<(), PortError> {
    // Vault bindings keep their recorded history_incarnation across restore
    // (`PreserveOnRestore`); validate types, identifiers, path digests, and
    // live-observation status without binding them to the rotated incarnation.
    let bad_types: bool = db
        .query_row(
            "SELECT EXISTS (
                SELECT 1 FROM vault_bindings
                WHERE typeof(actor_id)<>'text'
                   OR typeof(acknowledged_seq)<>'integer'
                   OR typeof(active)<>'integer'
             ) OR EXISTS (
                SELECT 1 FROM vault_observations o
                JOIN note_heads n ON n.space_id=o.space_id AND n.note_id=o.note_id
                WHERE n.lifecycle_state='purged'
                   OR typeof(o.rel_path)<>'text'
                   OR typeof(o.path_key)<>'text'
                   OR typeof(o.observed_revision)<>'text'
                   OR typeof(o.ancestors_json)<>'text'
                   OR typeof(o.byte_size)<>'integer'
                   OR typeof(o.mtime_seconds)<>'integer'
                   OR typeof(o.mtime_nanos)<>'integer'
             ) OR EXISTS (
                SELECT 1 FROM vault_handoffs
                WHERE typeof(rel_path)<>'text'
                   OR typeof(path_key)<>'text'
                   OR typeof(observed_revision)<>'text'
                   OR typeof(ancestors_json)<>'text'
                   OR typeof(byte_size)<>'integer'
                   OR typeof(mtime_seconds)<>'integer'
                   OR typeof(mtime_nanos)<>'integer'
                   OR typeof(purge_seq)<>'integer'
                   OR (successor_note_id IS NOT NULL
                       AND (typeof(successor_note_id)<>'text' OR typeof(successor_revision)<>'text'))
             )",
            [],
            |row| row.get(0),
        )
        .map_err(sql_error)?;
    if bad_types {
        return Err(invalid(ValidationReason::InvalidArchive));
    }
    let mut bindings = db
        .prepare("SELECT actor_id FROM vault_bindings")
        .map_err(sql_error)?;
    let mut rows = bindings.query([]).map_err(sql_error)?;
    while let Some(row) = rows.next().map_err(sql_error)? {
        check_cancelled(cancellation)?;
        let actor = row
            .get_ref(0)
            .map_err(sql_error)?
            .as_str()
            .map_err(|_| invalid(ValidationReason::InvalidArchive))?;
        PrincipalId::parse(actor).map_err(|_| invalid(ValidationReason::InvalidArchive))?;
    }
    let mut observations = db
        .prepare(
            "SELECT note_id, rel_path, path_key, path_key_blake3, observed_revision, ancestors_json
             FROM vault_observations",
        )
        .map_err(sql_error)?;
    let mut rows = observations.query([]).map_err(sql_error)?;
    while let Some(row) = rows.next().map_err(sql_error)? {
        check_cancelled(cancellation)?;
        let text = |idx: usize| {
            row.get_ref(idx)
                .map_err(sql_error)?
                .as_str()
                .map_err(|_| invalid(ValidationReason::InvalidArchive))
        };
        let digest = row
            .get_ref(3)
            .map_err(sql_error)?
            .as_blob()
            .map_err(|_| invalid(ValidationReason::InvalidArchive))?;
        check_vault_path_row(text(1)?, text(2)?, digest, text(0)?, text(4)?, text(5)?)?;
    }
    let mut handoffs = db
        .prepare(
            "SELECT note_id, rel_path, path_key, path_key_blake3, observed_revision,
                    ancestors_json, successor_note_id, successor_revision
             FROM vault_handoffs",
        )
        .map_err(sql_error)?;
    let mut rows = handoffs.query([]).map_err(sql_error)?;
    while let Some(row) = rows.next().map_err(sql_error)? {
        check_cancelled(cancellation)?;
        let text = |idx: usize| {
            row.get_ref(idx)
                .map_err(sql_error)?
                .as_str()
                .map_err(|_| invalid(ValidationReason::InvalidArchive))
        };
        let digest = row
            .get_ref(3)
            .map_err(sql_error)?
            .as_blob()
            .map_err(|_| invalid(ValidationReason::InvalidArchive))?;
        check_vault_path_row(text(1)?, text(2)?, digest, text(0)?, text(4)?, text(5)?)?;
        if let Some(succ_note) =
            revisions::sqlite_optional_text(row.get_ref(6).map_err(sql_error)?)?
        {
            notarium_core::ids::NoteId::parse(succ_note)
                .map_err(|_| invalid(ValidationReason::InvalidArchive))?;
        }
        if let Some(succ_rev) = revisions::sqlite_optional_text(row.get_ref(7).map_err(sql_error)?)?
        {
            RevisionId::parse(succ_rev).map_err(|_| invalid(ValidationReason::InvalidArchive))?;
        }
    }
    Ok(())
}

fn check_sqlite_collab_lineage(db: &Connection) -> Result<(), PortError> {
    let bad: bool = db
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM collab_sessions c JOIN spaces s ON s.space_id=c.space_id
               WHERE typeof(c.lease_epoch)<>'integer' OR typeof(c.lineage_epoch)<>'integer'
                 OR typeof(c.updated_seq)<>'integer' OR typeof(c.carrier_rev_id)<>'text'
                 OR typeof(c.room_state)<>'text'
                 OR (c.owner_id IS NOT NULL AND typeof(c.owner_id)<>'text')
                 OR c.updated_seq>s.last_seq
                 OR ((c.room_state='active')<>(c.owner_id IS NOT NULL))
                 OR NOT EXISTS(
                   SELECT 1 FROM note_heads h WHERE h.space_id=c.space_id AND h.note_id=c.note_id
                     AND h.doc_class='user-doc' AND h.lifecycle_state<>'purged'
                     AND (c.room_state='closed' OR h.head_rev_id=c.carrier_rev_id)))
             OR EXISTS (SELECT 1 FROM collab_update_log w JOIN collab_sessions c
               ON c.space_id=w.space_id AND c.note_id=w.note_id
               WHERE typeof(w.lease_epoch)<>'integer' OR typeof(w.update_seq)<>'integer'
                 OR typeof(w.update_bytes)<>'blob' OR typeof(w.created_at_ms)<>'integer'
                 OR w.lease_epoch>c.lease_epoch)
             OR EXISTS (SELECT 1 FROM collab_checkpoints p JOIN collab_sessions c
               ON c.space_id=p.space_id AND c.note_id=p.note_id
               WHERE typeof(p.snapshot_lease_epoch)<>'integer'
                 OR typeof(p.snapshot_update_seq)<>'integer'
                 OR typeof(p.carrier_dirty)<>'integer'
                 OR p.snapshot_lease_epoch>c.lease_epoch
                 OR NOT ((p.snapshot_lease_epoch=0 AND p.snapshot_update_seq=0)
                      OR (p.snapshot_lease_epoch>0 AND c.yrs_snapshot_blake3 IS NOT NULL)))",
            [],
            |row| row.get(0),
        )
        .map_err(sql_error)?;
    if bad {
        return Err(invalid(ValidationReason::InvalidArchive));
    }
    Ok(())
}

// Pending inputs retain the enqueue sequence instead of the event revision.
// Check them separately so every immutable revision uses the full reference
// primary key even when thousands of versions share one owner and digest.
const MISSING_BLOB_REFERENCE_SQL: &str = "
    WITH owners(space_id,kind,owner,rev,resource,digest) AS NOT MATERIALIZED (
        SELECT space_id,'note_revision',entity_key,rev_id,'carrier',content_blake3
          FROM revisions WHERE entity_type='note' AND content_blake3 IS NOT NULL
        UNION ALL
        SELECT space_id,'chat_entry',thread_id||':'||entry_seq,revision_id,'body',payload_blake3
          FROM chat_entries WHERE payload_blake3 IS NOT NULL
    )
    SELECT EXISTS(SELECT 1 FROM owners o WHERE NOT EXISTS (
        SELECT 1 FROM blob_references r WHERE r.space_id=o.space_id AND r.owner_kind=o.kind
          AND r.owner_rev_id=o.rev AND r.owner_id=o.owner AND r.resource_key=o.resource
          AND r.content_blake3=o.digest
    )) OR EXISTS(SELECT 1 FROM chat_pending_inputs p
        WHERE p.status='pending' AND p.payload_blake3 IS NOT NULL AND NOT EXISTS (
          SELECT 1 FROM blob_references r WHERE r.space_id=p.space_id AND r.owner_kind='chat_pending_input'
            AND r.owner_id=p.thread_id||':'||p.input_id AND r.resource_key='body'
            AND r.created_seq=p.enqueued_seq AND r.content_blake3=p.payload_blake3
    ))";

pub(crate) fn check_sqlite_blob_owners(
    db: &Connection,
    require_rotation: bool,
    cancellation: &Cancellation,
) -> Result<u64, PortError> {
    let bad: bool = db
        .query_row(MISSING_BLOB_REFERENCE_SQL, [], |row| row.get(0))
        .map_err(sql_error)?;
    if bad || db.query_row(
        "SELECT EXISTS(SELECT 1 FROM note_heads h WHERE h.content_blake3 IS NOT NULL
            AND NOT EXISTS(SELECT 1 FROM revisions r WHERE r.space_id=h.space_id AND r.rev_id=h.head_rev_id
                 AND r.entity_type='note' AND r.entity_key=h.note_id AND r.content_blake3=h.content_blake3))",
        [], |row| row.get::<_, bool>(0),
    ).map_err(sql_error)? {
        return Err(invalid(ValidationReason::InvalidDigest));
    }
    if db.query_row(
        "SELECT EXISTS(SELECT 1 FROM blob_references r WHERE
            (r.owner_kind='note_revision' AND (r.resource_key<>'carrier' OR NOT EXISTS(
                SELECT 1 FROM revisions n WHERE n.space_id=r.space_id AND n.rev_id=r.owner_rev_id
                    AND n.entity_type='note' AND n.entity_key=r.owner_id AND n.content_blake3=r.content_blake3)))
            OR (r.owner_kind='collab_snapshot' AND (r.resource_key<>'snapshot' OR NOT EXISTS(
                SELECT 1 FROM collab_sessions c WHERE c.space_id=r.space_id AND c.note_id=r.owner_id
                    AND c.yrs_snapshot_blake3=r.content_blake3) OR NOT EXISTS(
                SELECT 1 FROM revisions n WHERE n.space_id=r.space_id AND n.rev_id=r.owner_rev_id
                    AND n.entity_type='note' AND n.entity_key=r.owner_id AND n.content_blake3 IS NOT NULL)))
            OR (r.owner_kind='chat_entry' AND (r.resource_key<>'body' OR NOT EXISTS(
                SELECT 1 FROM chat_entries c WHERE c.space_id=r.space_id
                    AND c.thread_id=substr(r.owner_id,1,instr(r.owner_id,':')-1)
                    AND c.entry_seq=CAST(substr(r.owner_id,instr(r.owner_id,':')+1) AS INTEGER)
                    AND c.thread_id||':'||c.entry_seq=r.owner_id
                    AND c.revision_id=r.owner_rev_id AND c.payload_blake3=r.content_blake3)))
            OR (r.owner_kind='chat_pending_input' AND (r.resource_key<>'body' OR NOT EXISTS(
                SELECT 1 FROM chat_pending_inputs c WHERE c.space_id=r.space_id
                    AND c.thread_id=substr(r.owner_id,1,instr(r.owner_id,':')-1)
                    AND c.input_id=substr(r.owner_id,instr(r.owner_id,':')+1)
                    AND c.status='pending' AND c.enqueued_seq=r.created_seq
                    AND c.payload_blake3=r.content_blake3))))",
        [], |row| row.get::<_, bool>(0),
    ).map_err(sql_error)? {
        return Err(invalid(ValidationReason::InvalidDigest));
    }
    let revisions = revisions::sqlite(db, cancellation)?;
    check_sqlite_chat_entries(db, cancellation)?;
    check_sqlite_collab_lineage(db)?;
    check_sqlite_vault_state(db, cancellation)?;
    let bad_proposals: bool = db
        .query_row(
            "SELECT EXISTS (
                SELECT 1 FROM chat_proposals p
                JOIN spaces s ON s.space_id = p.space_id
                LEFT JOIN chat_entries te ON te.space_id = p.space_id
                  AND te.thread_id = p.thread_id AND te.entry_seq = p.entry_seq
                LEFT JOIN chat_entries me ON me.space_id = p.space_id
                  AND me.thread_id = p.thread_id AND me.entry_seq = p.model_entry_seq
                WHERE typeof(p.entry_seq) <> 'integer'
                   OR typeof(p.model_entry_seq) <> 'integer'
                   OR typeof(p.created_space_seq) <> 'integer'
                   OR typeof(p.call_id) <> 'text'
                   OR typeof(p.effect_kind) <> 'text'
                   OR typeof(p.envelope_json) <> 'text'
                   OR typeof(p.envelope_blake3) <> 'blob'
                   OR p.created_space_seq > s.last_seq
                   OR te.entry_seq IS NULL OR te.kind <> 'tool' OR te.tool_call_id IS NOT p.call_id
                   OR me.entry_seq IS NULL OR me.kind <> 'model'
            )",
            [],
            |row| row.get(0),
        )
        .map_err(sql_error)?;
    if bad_proposals {
        return Err(invalid(ValidationReason::InvalidArchive));
    }
    let mut proposals = db
        .prepare("SELECT call_id, envelope_json, envelope_blake3 FROM chat_proposals")
        .map_err(sql_error)?;
    let mut rows = proposals.query([]).map_err(sql_error)?;
    while let Some(row) = rows.next().map_err(sql_error)? {
        check_cancelled(cancellation)?;
        row.get_ref(0)
            .map_err(sql_error)?
            .as_str()
            .map_err(|_| invalid(ValidationReason::InvalidArchive))?;
        let envelope = row
            .get_ref(1)
            .map_err(sql_error)?
            .as_str()
            .map_err(|_| invalid(ValidationReason::InvalidArchive))?;
        let hash = row
            .get_ref(2)
            .map_err(sql_error)?
            .as_blob()
            .map_err(|_| invalid(ValidationReason::InvalidArchive))?;
        check_proposal(envelope, hash)?;
    }
    // typeof reads the record header. Selecting the value itself would exceed
    // SQLite's per-value limit for otherwise valid large room checkpoints.
    let mut snapshots = db
        .prepare(
            "SELECT rowid,yrs_snapshot_blake3,typeof(yrs_snapshot_blob),lease_epoch,room_state='active',carrier_rev_id,owner_id
             FROM collab_sessions",
        )
        .map_err(sql_error)?;
    let mut rows = snapshots.query([]).map_err(sql_error)?;
    let mut buffer = vec![0; 64 * 1024];
    while let Some(row) = rows.next().map_err(sql_error)? {
        check_rotation_counter(
            row.get(3).map_err(sql_error)?,
            require_rotation && row.get(4).map_err(sql_error)?,
        )?;
        let carrier_rev = row
            .get_ref(5)
            .map_err(sql_error)?
            .as_str()
            .map_err(|_| invalid(ValidationReason::InvalidArchive))?;
        RevisionId::parse(carrier_rev).map_err(|_| invalid(ValidationReason::InvalidArchive))?;
        // Validate owner_id UTF-8 encoding when present.
        revisions::sqlite_optional_text(row.get_ref(6).map_err(sql_error)?)?;
        let hash: Option<Vec<u8>> = row.get(1).map_err(sql_error)?;
        let kind: String = row.get(2).map_err(sql_error)?;
        let expected = match (hash, kind.as_str()) {
            (None, "null") => continue,
            (Some(hash), "blob") if hash.len() == 32 => hash,
            _ => return Err(invalid(ValidationReason::InvalidDigest)),
        };
        let snapshot = db
            .blob_open(
                "main",
                "collab_sessions",
                "yrs_snapshot_blob",
                row.get(0).map_err(sql_error)?,
                true,
            )
            .map_err(sql_error)?;
        let mut digest = blake3::Hasher::new();
        for offset in (0..snapshot.len()).step_by(buffer.len()) {
            check_cancelled(cancellation)?;
            let len = buffer.len().min(snapshot.len() - offset);
            snapshot
                .read_at_exact(&mut buffer[..len], offset)
                .map_err(sql_error)?;
            digest.update(&buffer[..len]);
        }
        if expected.as_slice() != digest.finalize().as_bytes() {
            return Err(invalid(ValidationReason::InvalidDigest));
        }
    }
    Ok(revisions)
}

fn note_carrier_size(
    owner: &str,
    digest: Option<&[u8]>,
    metadata: &[u8],
) -> Result<Option<i64>, PortError> {
    let value = revisions::metadata("note", owner, metadata)?;
    note_size(&value, digest)
}

fn note_size(
    value: &RevisionMetadataPayload,
    digest: Option<&[u8]>,
) -> Result<Option<i64>, PortError> {
    use notarium_core::model::Lifecycle;
    let RevisionMetadataPayload::Note(note) = value else {
        return Err(invalid(ValidationReason::InvalidArchive));
    };
    match (note.lifecycle, note.content_digest, digest) {
        (Lifecycle::Purged, None, None) => Ok(None),
        (Lifecycle::Active | Lifecycle::Trashed, Some(actual), Some(expected))
            if actual.as_bytes() == expected =>
        {
            i64::try_from(note.byte_size)
                .map(Some)
                .map_err(|_| invalid(ValidationReason::InvalidDigest))
        }
        _ => Err(invalid(ValidationReason::InvalidDigest)),
    }
}

fn check_proposal(envelope: &str, digest: &[u8]) -> Result<(), PortError> {
    if blake3::hash(envelope.as_bytes()).as_bytes() != digest {
        return Err(invalid(ValidationReason::InvalidDigest));
    }
    Ok(())
}

type ProjectionList<K> = Vec<(usize, Vec<K>)>;

enum ProjectionSet {
    Named {
        candidates: ProjectionList<String>,
        references: ProjectionList<String>,
    },
    Indexed {
        candidates: ProjectionList<usize>,
        references: ProjectionList<usize>,
    },
}

#[derive(Default)]
pub(crate) struct Relations(BTreeMap<String, ProjectionSet>);

impl Relations {
    pub(crate) fn new(canonical: bool) -> Result<Self, PortError> {
        let db = trusted(canonical)?;
        let mut targets = BTreeMap::new();
        let mut named: BTreeMap<String, (ProjectionList<String>, ProjectionList<String>)> =
            BTreeMap::new();
        let mut add = |table: &String, key: ForeignKey| {
            let next = targets.len();
            let index = *targets
                .entry((key.target.clone(), key.target_columns.clone()))
                .or_insert(next);
            if next == index {
                named
                    .entry(key.target)
                    .or_default()
                    .0
                    .push((index, key.target_columns));
            }
            named
                .entry(table.clone())
                .or_default()
                .1
                .push((index, key.columns));
        };
        for table in tables(&db)? {
            for key in foreign_keys(&db, &table)? {
                add(&table, key);
            }
        }
        let projections = if canonical {
            // Logical CAS references use owner checks in place of a SQL constraint.
            for (table, target, columns, target_columns) in [
                (
                    "blob_references",
                    "blob_publications",
                    ["space_id", "publication_id"],
                    ["space_id", "publication_id"],
                ),
                (
                    "blob_catalog",
                    "blob_publications",
                    ["space_id", "current_publication_id"],
                    ["space_id", "publication_id"],
                ),
            ] {
                add(
                    &table.to_owned(),
                    ForeignKey {
                        target: target.to_owned(),
                        columns: columns.map(str::to_owned).into(),
                        target_columns: target_columns.map(str::to_owned).into(),
                    },
                );
            }
            // Precompute canonical FK column indices against CANONICAL_TABLES.
            named
                .into_iter()
                .map(|(table_name, (raw_candidates, raw_references))| {
                    let spec = CANONICAL_TABLES
                        .iter()
                        .find(|t| t.name == table_name.as_str())
                        .ok_or_else(|| invalid(ValidationReason::InvalidState))?;
                    let resolve = |names: &[String]| -> Result<Vec<usize>, PortError> {
                        names
                            .iter()
                            .map(|name| {
                                spec.columns
                                    .iter()
                                    .position(|c| c.name == name.as_str())
                                    .ok_or_else(|| invalid(ValidationReason::InvalidState))
                            })
                            .collect()
                    };
                    let candidates = raw_candidates
                        .into_iter()
                        .map(|(target, names)| Ok((target, resolve(&names)?)))
                        .collect::<Result<Vec<_>, PortError>>()?;
                    let references = raw_references
                        .into_iter()
                        .map(|(target, names)| Ok((target, resolve(&names)?)))
                        .collect::<Result<Vec<_>, PortError>>()?;
                    Ok((
                        table_name,
                        ProjectionSet::Indexed {
                            candidates,
                            references,
                        },
                    ))
                })
                .collect::<Result<BTreeMap<_, _>, PortError>>()?
        } else {
            named
                .into_iter()
                .map(|(table_name, (candidates, references))| {
                    (
                        table_name,
                        ProjectionSet::Named {
                            candidates,
                            references,
                        },
                    )
                })
                .collect()
        };
        Ok(Self(projections))
    }

    pub(crate) fn verify(
        &self,
        cancellation: &Cancellation,
        mut scan: impl FnMut(&mut Partition<'_>) -> Result<(), PortError>,
    ) -> Result<SpoolChatChecks, PortError> {
        let mut chats = SpoolChatChecks::default();
        let mut history_index = None;
        let mut pending = vec![(0, 0)];
        while let Some((bits, prefix)) = pending.pop() {
            check_cancelled(cancellation)?;
            let mut partition = Partition {
                relations: self,
                bits,
                prefix,
                keys: BTreeMap::new(),
                references: BTreeMap::new(),
                retained: 0,
                history: revisions::Histories::default(),
                agents: control_agents::AgentLinks::default(),
                branches: branches::Branches::default(),
                replay: ReplayMode::None,
                full: false,
                revisions_seen: false,
                parts: None,
            };
            partition.history.ancestry.reuse(history_index.take());
            scan(&mut partition)?;
            partition.finish_parts();
            if partition.full {
                if bits >= MAX_PARTITION_BITS {
                    return Err(invalid(ValidationReason::BudgetExceeded));
                }
                pending.extend([(bits + 1, prefix * 2), (bits + 1, prefix * 2 + 1)]);
            } else if partition.keys.values().any(|flags| {
                flags & DUPLICATE != 0
                    || (flags & FORBIDDEN != 0 && flags & PRESENT != 0)
                    || (flags & REQUIRED != 0 && flags & PRESENT == 0)
                    || (flags & EXACT != 0 && flags & REQUIRED == 0)
            }) {
                return Err(invalid(ValidationReason::InvalidArchive));
            }
            if !partition.full {
                partition.check_histories()?;
                for _ in 0..partition.branches.replay_limit() {
                    if partition.branches.pending() == 0 {
                        break;
                    }
                    check_cancelled(cancellation)?;
                    partition.replay = ReplayMode::ChatBranches;
                    partition.branches.rewind();
                    scan(&mut partition)?;
                }
                partition.replay = ReplayMode::None;
                if partition.branches.pending() != 0 {
                    return Err(invalid(ValidationReason::InvalidArchive));
                }
                for _ in 0..MAX_FOLDER_DEPTH {
                    if partition.history.folders.pending() == 0 {
                        break;
                    }
                    check_cancelled(cancellation)?;
                    partition.replay = ReplayMode::FolderTree;
                    scan(&mut partition)?;
                    partition.history.folders.finish_replay_pass()?;
                }
                partition.replay = ReplayMode::None;
                if partition.history.folders.pending() != 0 {
                    return Err(invalid(ValidationReason::InvalidArchive));
                }
                partition.history.ancestry.verify(cancellation)?;
                for blob in partition.references.values() {
                    if blob.count != 0 {
                        return Err(invalid(ValidationReason::InvalidArchive));
                    }
                    if blob.chat != ChatCheck::Skip {
                        let ordinal = blob
                            .ordinal
                            .ok_or_else(|| invalid(ValidationReason::InvalidDigest))?;
                        chats.record(partition.retained, ordinal, blob.chat)?;
                    }
                }
            }
            history_index = partition.history.ancestry.verified_index();
        }
        Ok(chats)
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
enum ReplayMode {
    #[default]
    None,
    ChatBranches,
    FolderTree,
}

pub(crate) struct Partition<'a> {
    relations: &'a Relations,
    bits: u8,
    prefix: u16,
    keys: BTreeMap<[u8; 32], u8>,
    references: BTreeMap<[u8; 32], BlobReferences>,
    retained: usize,
    history: revisions::Histories,
    agents: control_agents::AgentLinks,
    branches: branches::Branches,
    replay: ReplayMode,
    full: bool,
    revisions_seen: bool,
    parts: Option<PublicationParts>,
}

#[derive(Default)]
struct BlobReferences {
    count: i64,
    raw_size: Option<i64>,
    ordinal: Option<usize>,
    chat: ChatCheck,
}

impl BlobReferences {
    fn check_size(&mut self, size: i64) -> Result<(), PortError> {
        if self
            .raw_size
            .replace(size)
            .is_some_and(|previous| previous != size)
        {
            return Err(invalid(ValidationReason::InvalidDigest));
        }
        Ok(())
    }
}

#[derive(Default)]
struct PublicationParts {
    space: String,
    publication: String,
    count: i64,
    raw: i64,
    compressed: i64,
    invalid: bool,
}

impl Partition<'_> {
    pub(crate) fn is_full(&self) -> bool {
        self.full
    }

    pub(crate) fn replay_target_table(&self) -> Option<&'static str> {
        match self.replay {
            ReplayMode::ChatBranches => Some("chat_entries"),
            ReplayMode::FolderTree => Some("folder_heads"),
            ReplayMode::None => None,
        }
    }

    pub(crate) fn replay_pass_done(&self) -> bool {
        match self.replay {
            ReplayMode::ChatBranches => self.branches.pending() == 0,
            ReplayMode::FolderTree => self.history.folders.frontier_empty(),
            ReplayMode::None => false,
        }
    }

    fn key_count(&self) -> usize {
        self.keys.len()
            + self.references.len()
            + self.history.len()
            + self.branches.pending()
            + self.agents.len()
    }

    fn note_unique(&mut self, index: &IndexRule, values: &[ValueRef<'_>]) {
        if self.full {
            return;
        }
        let mut hasher = blake3::Hasher::new();
        scalar(&mut hasher, b'u', index.name.as_bytes());
        for &position in &index.columns {
            if !value_key(values[position], &mut hasher) {
                return;
            }
        }
        self.full = Self::record_key(
            &mut self.keys,
            self.bits,
            self.prefix,
            *hasher.finalize().as_bytes(),
            UNIQUE,
        ) || self.key_count() > MAX_KEYS_PER_PARTITION;
    }

    pub(crate) fn canonical(
        &mut self,
        checks: &mut PgRowChecks,
        table: TableSpec,
        row: &[PostgresSpoolValue],
    ) -> Result<(), PortError> {
        match self.replay {
            ReplayMode::ChatBranches => {
                if table.name == "chat_entries" && self.branches.pending() != 0 {
                    self.chat_branch(row)?;
                }
                return Ok(());
            }
            ReplayMode::FolderTree => {
                if table.name == "folder_heads" && self.history.folders.pending() != 0 {
                    self.folder_replay_row(row)?;
                }
                return Ok(());
            }
            ReplayMode::None => {}
        }
        if self.full {
            return Ok(());
        }
        if table.name == "revisions" {
            self.revisions_seen = true;
        } else if self.revisions_seen {
            self.history.ancestry.mark_complete();
            self.revisions_seen = false;
        }
        checks.check(table, row, Some(self))?;
        let metadata = self.history_row(table.name, row)?;
        self.full |= self.key_count() > MAX_KEYS_PER_PARTITION;
        self.record_canonical(table.name, row)?;
        if table.name != "blob_parts" {
            self.finish_parts();
        }
        self.record_blob_owners(table.name, row, metadata)
    }

    fn record_canonical(
        &mut self,
        table: &str,
        row: &[PostgresSpoolValue],
    ) -> Result<(), PortError> {
        let (references, candidates) = match self.relations.0.get(table) {
            None => return Ok(()),
            Some(ProjectionSet::Indexed {
                references,
                candidates,
            }) => (references, candidates),
            Some(ProjectionSet::Named { .. }) => {
                return Err(invalid(ValidationReason::InvalidState));
            }
        };
        self.record_projections(references, candidates, |&idx, hasher| {
            let value = row
                .get(idx)
                .ok_or_else(|| invalid(ValidationReason::InvalidArchive))?;
            Ok(canonical_scalar(value, hasher))
        })
    }

    fn note_chat_occurrence(
        &mut self,
        (space, thread, entry): (&str, &str, i64),
        ordinal: i64,
        (target_space, target_note): (&str, &str),
        sequence: i64,
        flags: u8,
    ) {
        self.domain_key(
            "chat_occurrence",
            &[
                space,
                thread,
                target_space,
                target_note,
                &entry.to_string(),
                &ordinal.to_string(),
            ],
            &sequence.to_be_bytes(),
            flags,
        );
    }

    fn record_blob_owners(
        &mut self,
        table: &str,
        row: &[PostgresSpoolValue],
        decoded: Option<RevisionMetadataPayload>,
    ) -> Result<(), PortError> {
        use PostgresSpoolValue::{Bytes, Null};
        let r = SpoolRow(row);
        match table {
            "spaces" => {
                let space = r.text(const { col("spaces", "space_id") })?;
                let root = r.text(const { col("spaces", "root_folder_id") })?;
                self.domain_key("space_root", &[space, root], &[], REQUIRED);
            }
            "folder_heads" => {
                let space = r.text(const { col("folder_heads", "space_id") })?;
                let folder = r.text(const { col("folder_heads", "folder_id") })?;
                let parent = r.opt_text(const { col("folder_heads", "parent_folder_id") })?;
                let is_root = r.int(const { col("folder_heads", "is_root") })?;
                let lifecycle = r.text(const { col("folder_heads", "lifecycle_state") })?;
                if parent.is_none() && is_root == 1 && lifecycle == "active" {
                    self.domain_key("space_root", &[space, folder], &[], PRESENT);
                }
                if let Some(cover) = r.opt_text(const { col("folder_heads", "cover_note_id") })? {
                    self.domain_key("folder_cover", &[space, folder, cover], &[], REQUIRED);
                }
            }
            "revisions" => {
                let kind = r.text(const { col("revisions", "entity_type") })?;
                if kind == "note" {
                    let space = r.text(const { col("revisions", "space_id") })?;
                    let rev = r.text(const { col("revisions", "rev_id") })?;
                    let owner = r.text(const { col("revisions", "entity_key") })?;
                    let metadata = r.bytes(const { col("revisions", "metadata_msgpack") })?;
                    match r.value(const { col("revisions", "content_blake3") })? {
                        Bytes(hash) => {
                            // Decode the reader's payload only in the partition for this carrier.
                            if let Some(blob) = self.blob_references(space, hash) {
                                let size = match decoded {
                                    Some(value) => note_size(&value, Some(hash))?,
                                    None => note_carrier_size(owner, Some(hash), metadata)?,
                                }
                                .ok_or_else(|| invalid(ValidationReason::InvalidDigest))?;
                                blob.check_size(size)?;
                            }
                            self.domain_key(
                                "note_revision",
                                &[space, owner, rev, "carrier"],
                                hash,
                                5,
                            );
                            self.domain_key("head_revision", &[space, owner, rev], hash, 2);
                            self.domain_key(
                                "snapshot_revision",
                                &[space, owner, rev],
                                &[],
                                PRESENT,
                            );
                        }
                        Null => {
                            if let Some(value) = decoded {
                                note_size(&value, None)?;
                            }
                        }
                        _ => return Err(invalid(ValidationReason::InvalidDigest)),
                    }
                }
            }
            "revision_purge_fences" => {
                let space = r.text(const { col("revision_purge_fences", "space_id") })?;
                let note = r.text(const { col("revision_purge_fences", "note_id") })?;
                self.domain_key("note_purge", &[space, note], &[], PRESENT | EXACT);
                match r.int(const { col("revision_purge_fences", "was_project_memory") })? {
                    0 => {}
                    1 => self.domain_key("purged_memory", &[space, note], &[], REQUIRED),
                    _ => return Err(invalid(ValidationReason::InvalidArchive)),
                }
            }
            "note_heads" => {
                let space = r.text(const { col("note_heads", "space_id") })?;
                let note = r.text(const { col("note_heads", "note_id") })?;
                let parent = r.text(const { col("note_heads", "parent_folder_id") })?;
                let slug = r.text(const { col("note_heads", "slug") })?;
                let slug_fold = r.text(const { col("note_heads", "slug_fold") })?;
                let doc_class = r.text(const { col("note_heads", "doc_class") })?;
                let rev = r.text(const { col("note_heads", "head_rev_id") })?;
                let lifecycle = r.text(const { col("note_heads", "lifecycle_state") })?;
                if lifecycle == "purged" {
                    self.domain_key("note_purge", &[space, note], &[], REQUIRED);
                    self.domain_key("vault_obs_note", &[space, note], &[], FORBIDDEN);
                    if doc_class == "agent-memory" {
                        self.domain_key("purged_memory", &[space, note], &[], PRESENT);
                    }
                } else {
                    if doc_class == "user-doc" {
                        self.domain_key("collab_note", &[space, note], &[], PRESENT);
                    }
                    if slug_fold == "index" {
                        if doc_class != "user-doc" || slug != "index" {
                            return Err(invalid(ValidationReason::InvalidArchive));
                        }
                        if lifecycle == "active" {
                            self.domain_key(
                                "folder_cover",
                                &[space, parent, note],
                                &[],
                                PRESENT | EXACT,
                            );
                        }
                    }
                }
                if let Some(hash) = r.opt_bytes(const { col("note_heads", "content_blake3") })? {
                    self.domain_key("head_revision", &[space, note, rev], hash, 1);
                    if doc_class == "user-doc" && lifecycle != "purged" {
                        self.domain_key("room_carrier", &[space, note, rev], &[], PRESENT);
                    }
                }
            }
            "collab_sessions" => {
                let space = r.text(const { col("collab_sessions", "space_id") })?;
                let note = r.text(const { col("collab_sessions", "note_id") })?;
                let rev = r.text(const { col("collab_sessions", "carrier_rev_id") })?;
                let state = r.text(const { col("collab_sessions", "room_state") })?;
                let owner = r.opt_text(const { col("collab_sessions", "owner_id") })?;
                RevisionId::parse(rev).map_err(|_| invalid(ValidationReason::InvalidArchive))?;
                if (state == "active") != owner.is_some() {
                    return Err(invalid(ValidationReason::InvalidArchive));
                }
                self.domain_key("collab_note", &[space, note], &[], REQUIRED);
                if state != "closed" {
                    self.domain_key("room_carrier", &[space, note, rev], &[], REQUIRED);
                }
                if let Some(hash) =
                    r.opt_bytes(const { col("collab_sessions", "yrs_snapshot_blake3") })?
                {
                    self.domain_key("collab_snapshot", &[space, note, "snapshot"], hash, PRESENT);
                }
            }
            "chat_entries" => {
                let space = r.text(const { col("chat_entries", "space_id") })?;
                let thread = r.text(const { col("chat_entries", "thread_id") })?;
                let entry_seq = r.int(const { col("chat_entries", "entry_seq") })?;
                let rev = r.text(const { col("chat_entries", "revision_id") })?;
                if let Some(hash) = r.opt_bytes(const { col("chat_entries", "payload_blake3") })? {
                    if let Some(blob) = self.blob_references(space, hash) {
                        let format = r.int(const { col("chat_entries", "body_format") })?;
                        blob.chat = blob.chat.max(ChatCheck::from_format(format)?);
                    }
                    let owner = format!("{thread}:{entry_seq}");
                    self.domain_key("chat_entry", &[space, &owner, rev, "body"], hash, 5);
                }
                if let Ok(kind) = r.text(const { col("chat_entries", "kind") }) {
                    if kind == "tool"
                        && let Some(call_id) =
                            r.opt_text(const { col("chat_entries", "tool_call_id") })?
                    {
                        self.domain_key(
                            "proposal_tool_entry",
                            &[space, thread, &entry_seq.to_string(), call_id],
                            &[],
                            PRESENT,
                        );
                    } else if kind == "model" {
                        self.domain_key(
                            "proposal_model_entry",
                            &[space, thread, &entry_seq.to_string()],
                            &[],
                            PRESENT,
                        );
                    }
                }
                if let Ok(refs) = r.text(const { col("chat_entries", "referenced_notes_json") })
                    && refs != "[]"
                {
                    let kind = r.text(const { col("chat_entries", "kind") })?;
                    let sequence = r.int(const { col("chat_entries", "created_space_seq") })?;
                    let stale = r.int(const { col("chat_entries", "checkpoint_stale") })?;
                    let refs = parse_chat_note_refs(refs, kind == "redacted" || stale != 0)?;
                    for (ordinal, target) in chat_reference_occurrences(&refs) {
                        self.note_chat_occurrence(
                            (space, thread, entry_seq),
                            ordinal as i64,
                            (target.space_id.as_str(), target.note_id.as_str()),
                            sequence,
                            REQUIRED,
                        );
                    }
                }
            }
            "chat_entry_note_refs" => {
                self.note_chat_occurrence(
                    (
                        r.text(const { col("chat_entry_note_refs", "space_id") })?,
                        r.text(const { col("chat_entry_note_refs", "thread_id") })?,
                        r.int(const { col("chat_entry_note_refs", "entry_seq") })?,
                    ),
                    r.int(const { col("chat_entry_note_refs", "ref_ordinal") })?,
                    (
                        r.text(const { col("chat_entry_note_refs", "target_space_id") })?,
                        r.text(const { col("chat_entry_note_refs", "target_note_id") })?,
                    ),
                    r.int(const { col("chat_entry_note_refs", "created_space_seq") })?,
                    PRESENT | EXACT,
                );
            }
            "chat_pending_inputs" => {
                let space = r.text(const { col("chat_pending_inputs", "space_id") })?;
                let thread = r.text(const { col("chat_pending_inputs", "thread_id") })?;
                let id = r.text(const { col("chat_pending_inputs", "input_id") })?;
                if let Some(hash) =
                    r.opt_bytes(const { col("chat_pending_inputs", "payload_blake3") })?
                {
                    let status = r.text(const { col("chat_pending_inputs", "status") })?;
                    let seq = r.int(const { col("chat_pending_inputs", "enqueued_seq") })?;
                    if status != "pending" {
                        return Err(invalid(ValidationReason::InvalidArchive));
                    }
                    if let Some(blob) = self.blob_references(space, hash) {
                        blob.chat = blob.chat.max(ChatCheck::Text);
                    }
                    let owner = format!("{thread}:{id}");
                    self.domain_key(
                        "chat_pending_input",
                        &[space, &owner, &seq.to_string(), "body"],
                        hash,
                        5,
                    );
                }
            }
            "chat_proposals" => {
                let space = r.text(const { col("chat_proposals", "space_id") })?;
                let thread = r.text(const { col("chat_proposals", "thread_id") })?;
                let entry_seq = r.int(const { col("chat_proposals", "entry_seq") })?;
                let model_seq = r.int(const { col("chat_proposals", "model_entry_seq") })?;
                let call_id = r.text(const { col("chat_proposals", "call_id") })?;
                let envelope = r.text(const { col("chat_proposals", "envelope_json") })?;
                let hash = r.bytes(const { col("chat_proposals", "envelope_blake3") })?;
                check_proposal(envelope, hash)?;
                self.domain_key(
                    "proposal_tool_entry",
                    &[space, thread, &entry_seq.to_string(), call_id],
                    &[],
                    REQUIRED,
                );
                self.domain_key(
                    "proposal_model_entry",
                    &[space, thread, &model_seq.to_string()],
                    &[],
                    REQUIRED,
                );
            }
            "blob_references" => {
                let space = r.text(const { col("blob_references", "space_id") })?;
                let kind = r.text(const { col("blob_references", "owner_kind") })?;
                let owner = r.text(const { col("blob_references", "owner_id") })?;
                let rev = r.text(const { col("blob_references", "owner_rev_id") })?;
                let resource = r.text(const { col("blob_references", "resource_key") })?;
                let hash = r.bytes(const { col("blob_references", "content_blake3") })?;
                let publication = r.text(const { col("blob_references", "publication_id") })?;
                let seq = r.int(const { col("blob_references", "created_seq") })?;
                if let Some(blob) = self.blob_references(space, hash) {
                    blob.count = blob
                        .count
                        .checked_sub(1)
                        .ok_or_else(|| invalid(ValidationReason::InvalidState))?;
                }
                match kind {
                    "note_revision" | "chat_entry" => {
                        self.domain_key(kind, &[space, owner, rev, resource], hash, 6);
                    }
                    "chat_pending_input" => {
                        self.domain_key(kind, &[space, owner, &seq.to_string(), resource], hash, 6);
                    }
                    // Inline checkpoints need no CAS claim. A stored claim may
                    // belong to an earlier revision of the same note.
                    "collab_snapshot" => {
                        self.domain_key(kind, &[space, owner, resource], hash, REQUIRED);
                        self.domain_key("snapshot_revision", &[space, owner, rev], &[], REQUIRED);
                    }
                    _ => return Err(invalid(ValidationReason::InvalidArchive)),
                }
                self.domain_key("active_publication", &[space, publication], hash, 1);
                self.domain_key("current_publication", &[space, publication], hash, 1);
            }
            "blob_publications" => {
                let state = r.text(const { col("blob_publications", "state") })?;
                let sealed = r.int(const { col("blob_publications", "manifest_sealed") })?;
                if state == "active" && sealed == 1 {
                    let space = r.text(const { col("blob_publications", "space_id") })?;
                    let publication =
                        r.text(const { col("blob_publications", "publication_id") })?;
                    let hash = r.bytes(const { col("blob_publications", "content_blake3") })?;
                    let storage = r.text(const { col("blob_publications", "codec") })?;
                    let count = r.int(const { col("blob_publications", "part_count") })?;
                    let raw = r.int(const { col("blob_publications", "raw_size") })?;
                    let compressed =
                        r.int(const { col("blob_publications", "compressed_size") })?;
                    self.domain_key("active_publication", &[space, publication], hash, 2);
                    self.domain_key(
                        "publication_size",
                        &[space, publication, &raw.to_string()],
                        hash,
                        2,
                    );
                    if !notarium_canonical::blobs::valid_publication(publication)
                        || storage != "s3_chunked_v1"
                        || u64::try_from(raw).ok().map(|raw| {
                            raw.div_ceil(notarium_canonical::blobs::S3_MAX_RAW_CHUNK_BYTES as u64)
                                .max(1)
                        }) != u64::try_from(count).ok()
                    {
                        return Err(invalid(ValidationReason::InvalidDigest));
                    }
                    self.part_witness(space, publication, count, raw, compressed, REQUIRED);
                }
            }
            "blob_parts" => {
                let space = r.text(const { col("blob_parts", "space_id") })?;
                let publication = r.text(const { col("blob_parts", "publication_id") })?;
                let index = r.int(const { col("blob_parts", "part_index") })?;
                let raw = r.int(const { col("blob_parts", "raw_size") })?;
                let compressed = r.int(const { col("blob_parts", "compressed_size") })?;
                let hash = r.bytes(const { col("blob_parts", "part_blake3") })?;
                let key = r.text(const { col("blob_parts", "physical_key") })?;
                let confirmed = r.int(const { col("blob_parts", "upload_confirmed") })?;
                self.note_part_digest(space, publication, index, raw, hash, false);
                if self
                    .parts
                    .as_ref()
                    .is_some_and(|group| group.space != space || group.publication != publication)
                {
                    self.finish_parts();
                }
                let group = self.parts.get_or_insert_with(|| PublicationParts {
                    space: space.to_owned(),
                    publication: publication.to_owned(),
                    ..Default::default()
                });
                group.invalid |= index != group.count
                    || confirmed != 1
                    || !key.ends_with(&crate::backup_format::cas_s3_part_suffix(
                        space,
                        publication,
                        index,
                    ));
                group.count += 1;
                group.raw = group
                    .raw
                    .checked_add(raw)
                    .ok_or_else(|| invalid(ValidationReason::InvalidDigest))?;
                group.compressed = group
                    .compressed
                    .checked_add(compressed)
                    .ok_or_else(|| invalid(ValidationReason::InvalidDigest))?;
            }
            "blob_catalog" => {
                let count = r.int(const { col("blob_catalog", "ref_count") })?;
                if count > 0 {
                    let space = r.text(const { col("blob_catalog", "space_id") })?;
                    let hash = r.bytes(const { col("blob_catalog", "content_blake3") })?;
                    let raw = r.int(const { col("blob_catalog", "raw_size") })?;
                    let admission = r.text(const { col("blob_catalog", "admission_state") })?;
                    let state = r.text(const { col("blob_catalog", "blob_state") })?;
                    let quarantined =
                        r.opt_int(const { col("blob_catalog", "quarantined_at_ms") })?;
                    if admission != "open" || state != "active" || quarantined.is_some() {
                        return Err(invalid(ValidationReason::InvalidState));
                    }
                    // Every partition scans the same catalog in spool order.
                    // Count even digests outside this partition to preserve CAS ordinals.
                    let ordinal = self.retained;
                    self.retained += 1;
                    if let Some(blob) = self.blob_references(space, hash) {
                        blob.ordinal = Some(ordinal);
                        blob.count = blob
                            .count
                            .checked_add(count)
                            .ok_or_else(|| invalid(ValidationReason::InvalidState))?;
                        blob.check_size(raw)?;
                    }
                    let publication = r
                        .opt_text(const { col("blob_catalog", "current_publication_id") })?
                        .ok_or_else(|| invalid(ValidationReason::InvalidDigest))?;
                    self.domain_key(
                        "publication_size",
                        &[space, publication, &raw.to_string()],
                        hash,
                        1,
                    );
                    self.domain_key("current_publication", &[space, publication], hash, 2);
                }
            }
            "vault_bindings" => {
                PrincipalId::parse(r.text(const { col("vault_bindings", "actor_id") })?)
                    .map_err(|_| invalid(ValidationReason::InvalidArchive))?;
            }
            "vault_observations" => {
                let space = r.text(const { col("vault_observations", "space_id") })?;
                let generation =
                    r.bytes(const { col("vault_observations", "binding_generation") })?;
                let note = r.text(const { col("vault_observations", "note_id") })?;
                let rel_path = r.text(const { col("vault_observations", "rel_path") })?;
                let path_key = r.text(const { col("vault_observations", "path_key") })?;
                let path_key_blake3 =
                    r.bytes(const { col("vault_observations", "path_key_blake3") })?;
                let observed_revision =
                    r.text(const { col("vault_observations", "observed_revision") })?;
                let ancestors_json =
                    r.text(const { col("vault_observations", "ancestors_json") })?;
                check_vault_path_row(
                    rel_path,
                    path_key,
                    path_key_blake3,
                    note,
                    observed_revision,
                    ancestors_json,
                )?;
                self.domain_key("vault_obs_note", &[space, note], &[], PRESENT);
                // Enforce PostgreSQL's expression unique index
                // `uq_vault_observations_path(space_id, binding_generation, substr(path_key, 1, 512), path_key_blake3)`.
                if generation.len() != 32 || path_key_blake3.len() != 32 {
                    return Err(invalid(ValidationReason::InvalidArchive));
                }
                let prefix = match path_key.char_indices().nth(512) {
                    Some((idx, _)) => &path_key[..idx],
                    None => path_key,
                };
                let mut combined = [0u8; 64];
                combined[..32].copy_from_slice(generation);
                combined[32..].copy_from_slice(path_key_blake3);
                self.domain_key("vault_obs_pg_path", &[space, prefix], &combined, UNIQUE);
            }
            "vault_handoffs" => {
                let note = r.text(const { col("vault_handoffs", "note_id") })?;
                let rel_path = r.text(const { col("vault_handoffs", "rel_path") })?;
                let path_key = r.text(const { col("vault_handoffs", "path_key") })?;
                let path_key_blake3 =
                    r.bytes(const { col("vault_handoffs", "path_key_blake3") })?;
                let observed_revision =
                    r.text(const { col("vault_handoffs", "observed_revision") })?;
                let ancestors_json = r.text(const { col("vault_handoffs", "ancestors_json") })?;
                check_vault_path_row(
                    rel_path,
                    path_key,
                    path_key_blake3,
                    note,
                    observed_revision,
                    ancestors_json,
                )?;
                if let Some(succ_note) =
                    r.opt_text(const { col("vault_handoffs", "successor_note_id") })?
                {
                    notarium_core::ids::NoteId::parse(succ_note)
                        .map_err(|_| invalid(ValidationReason::InvalidArchive))?;
                }
                if let Some(succ_rev) =
                    r.opt_text(const { col("vault_handoffs", "successor_revision") })?
                {
                    RevisionId::parse(succ_rev)
                        .map_err(|_| invalid(ValidationReason::InvalidArchive))?;
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn blob_references(&mut self, space: &str, hash: &[u8]) -> Option<&mut BlobReferences> {
        if self.full {
            return None;
        }
        let mut key = blake3::Hasher::new();
        scalar(&mut key, b's', space.as_bytes());
        scalar(&mut key, b'b', hash);
        let key = *key.finalize().as_bytes();
        let top = u16::from_be_bytes([key[0], key[1]]);
        if self.bits != 0 && top >> (16 - self.bits) != self.prefix {
            return None;
        }
        let at_capacity = self.key_count() >= MAX_KEYS_PER_PARTITION;
        let entry = self.references.entry(key);
        self.full = at_capacity && matches!(entry, std::collections::btree_map::Entry::Vacant(_));
        Some(entry.or_default())
    }

    pub(crate) fn includes_publication(&self, space: &str, publication: &str) -> bool {
        if self.full || self.replay != ReplayMode::None {
            return false;
        }
        let mut key = blake3::Hasher::new();
        scalar(&mut key, b's', space.as_bytes());
        scalar(&mut key, b'p', publication.as_bytes());
        let hash = key.finalize();
        let prefix = u16::from_be_bytes([hash.as_bytes()[0], hash.as_bytes()[1]]);
        self.bits == 0 || prefix >> (16 - self.bits) == self.prefix
    }

    pub(crate) fn note_part_digest(
        &mut self,
        space: &str,
        publication: &str,
        index: i64,
        size: i64,
        digest: &[u8],
        required: bool,
    ) {
        if !self.includes_publication(space, publication) {
            return;
        }
        let mut key = blake3::Hasher::new();
        scalar(&mut key, b'p', space.as_bytes());
        scalar(&mut key, b't', publication.as_bytes());
        scalar(&mut key, b'i', &index.to_be_bytes());
        scalar(&mut key, b'i', &size.to_be_bytes());
        scalar(&mut key, b'b', digest);
        self.full = Self::record_key(
            &mut self.keys,
            0,
            0,
            *key.finalize().as_bytes(),
            if required { REQUIRED } else { PRESENT },
        ) || self.key_count() > MAX_KEYS_PER_PARTITION;
    }

    fn finish_parts(&mut self) {
        if let Some(parts) = self.parts.take()
            && !parts.invalid
        {
            self.part_witness(
                &parts.space,
                &parts.publication,
                parts.count,
                parts.raw,
                parts.compressed,
                PRESENT,
            );
        }
    }

    fn part_witness(
        &mut self,
        space: &str,
        publication: &str,
        count: i64,
        raw: i64,
        compressed: i64,
        flag: u8,
    ) {
        self.domain_key(
            "sealed_parts",
            &[
                space,
                publication,
                &count.to_string(),
                &raw.to_string(),
                &compressed.to_string(),
            ],
            &[],
            flag,
        );
    }

    fn domain_key(&mut self, relation: &str, values: &[&str], hash: &[u8], flag: u8) {
        if self.full {
            return;
        }
        let mut hasher = blake3::Hasher::new();
        scalar(&mut hasher, b'd', relation.as_bytes());
        for value in values {
            scalar(&mut hasher, b't', value.as_bytes());
        }
        scalar(&mut hasher, b'b', hash);
        self.full = Self::record_key(
            &mut self.keys,
            self.bits,
            self.prefix,
            *hasher.finalize().as_bytes(),
            flag,
        ) || self.key_count() > MAX_KEYS_PER_PARTITION;
    }

    pub(crate) fn control(&mut self, row: &TargetRecord) -> Result<(), PortError> {
        let (references, candidates) = match self.relations.0.get(row.table().name()) {
            None => return Ok(()),
            Some(ProjectionSet::Named {
                references,
                candidates,
            }) => (references, candidates),
            Some(ProjectionSet::Indexed { .. }) => {
                return Err(invalid(ValidationReason::InvalidState));
            }
        };
        self.record_projections(references, candidates, |name, digest| {
            Ok(value_key(target_value(row.relational_value(name)?), digest))
        })
    }

    fn record_projections<K>(
        &mut self,
        references: &[(usize, Vec<K>)],
        candidates: &[(usize, Vec<K>)],
        mut column: impl FnMut(&K, &mut blake3::Hasher) -> Result<bool, PortError>,
    ) -> Result<(), PortError> {
        for (projections, flag) in [(references, 1), (candidates, 2)] {
            for (target, keys) in projections {
                if self.full {
                    return Ok(());
                }
                let mut hasher = blake3::Hasher::new();
                hasher.update(&(*target as u64).to_be_bytes());
                let mut nonnull = true;
                for key in keys {
                    if !column(key, &mut hasher)? {
                        nonnull = false;
                        break;
                    }
                }
                if !nonnull {
                    continue;
                }
                self.full = Self::record_key(
                    &mut self.keys,
                    self.bits,
                    self.prefix,
                    *hasher.finalize().as_bytes(),
                    flag,
                ) || self.key_count() > MAX_KEYS_PER_PARTITION;
            }
        }
        Ok(())
    }

    fn record_key(
        keys: &mut BTreeMap<[u8; 32], u8>,
        bits: u8,
        prefix: u16,
        digest: [u8; 32],
        flag: u8,
    ) -> bool {
        let top = u16::from_be_bytes([digest[0], digest[1]]);
        if bits == 0 || top >> (16 - bits) == prefix {
            let previous = keys.entry(digest).or_insert(0);
            if *previous & flag & UNIQUE != 0 {
                *previous |= DUPLICATE;
            }
            *previous |= flag;
        }
        keys.len() > MAX_KEYS_PER_PARTITION
    }
}

fn scalar(digest: &mut blake3::Hasher, kind: u8, bytes: &[u8]) -> bool {
    digest.update(&[kind]);
    digest.update(&(bytes.len() as u64).to_be_bytes());
    digest.update(bytes);
    true
}

fn value_key(value: ValueRef<'_>, digest: &mut blake3::Hasher) -> bool {
    match value {
        ValueRef::Null => false,
        ValueRef::Text(value) => scalar(digest, b't', value),
        ValueRef::Blob(value) => scalar(digest, b'b', value),
        ValueRef::Integer(value) => scalar(digest, b'i', &value.to_be_bytes()),
        ValueRef::Real(value) => {
            let value = if value == 0.0 { 0.0 } else { value };
            scalar(digest, b'r', &value.to_bits().to_be_bytes())
        }
    }
}

fn canonical_scalar(value: &PostgresSpoolValue, digest: &mut blake3::Hasher) -> bool {
    match value {
        PostgresSpoolValue::Null => false,
        PostgresSpoolValue::Text(value) => scalar(digest, b't', value.as_bytes()),
        PostgresSpoolValue::Bytes(value) => scalar(digest, b'b', value),
        PostgresSpoolValue::StreamedSnapshot(hash) => scalar(digest, b'b', hash.as_bytes()),
        PostgresSpoolValue::Int(value) => scalar(digest, b'i', &value.to_be_bytes()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn archived_counters_must_have_room_for_one_rotation() {
        let root = FolderId::from_bytes([1; 16]);
        let owner = PrincipalId::from_bytes([2; 16]);
        for (value, rotate, valid) in [
            (i64::MAX - 1, true, true),
            (i64::MAX, true, false),
            (i64::MAX, false, true),
        ] {
            let space = check_space_record(root.as_str(), owner.as_str(), value, 0, 0, rotate);
            assert_eq!(space.is_ok(), valid);
            assert_eq!(check_rotation_counter(value, rotate).is_ok(), valid);
        }
    }

    #[test]
    fn sqlite_reference_checks_scale_with_retained_revisions() {
        let db = trusted(true).unwrap();
        db.pragma_update(None, "foreign_keys", false).unwrap();
        db.execute_batch(
            "WITH RECURSIVE seq(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM seq WHERE i<2000)
             INSERT INTO revisions
               (space_id,history_incarnation,rev_id,entity_type,entity_key,space_seq,visibility_seq,
                content_blake3,metadata_msgpack,actor_id,created_at_sec,created_at_nsec)
             SELECT 's',zeroblob(16),'r'||i,'note','n',i,i,zeroblob(32),x'00','actor',0,0 FROM seq;
             INSERT INTO blob_references
             SELECT space_id,'note_revision',entity_key,rev_id,'carrier',content_blake3,'pub',space_seq
             FROM revisions;
             INSERT INTO chat_entries
               (space_id,thread_id,entry_seq,revision_id,kind,author_id,payload_blake3,
                referenced_notes_json,ext_space_tainted,is_chain_node,branch_depth,created_space_seq,human_origin)
             VALUES ('s','t',1,'message','human','actor',zeroblob(32),'[]',0,1,0,2001,1);
             INSERT INTO chat_pending_inputs
               (space_id,thread_id,input_id,ordinal,author_id,payload_blake3,queued_base_leaf_seq,
                in_flight_run_id,mentions_agent,status,enqueued_seq)
             VALUES ('s','t','input',1,'actor',zeroblob(32),1,'run',0,'pending',2002);
             INSERT INTO blob_references VALUES
               ('s','chat_entry','t:1','message','body',zeroblob(32),'pub',2001),
               ('s','chat_pending_input','t:input','event','body',zeroblob(32),'pub',2002);",
        )
        .unwrap();
        let mut query = db.prepare(MISSING_BLOB_REFERENCE_SQL).unwrap();
        assert!(!query.query_row([], |row| row.get::<_, bool>(0)).unwrap());
        let steps = query.get_status(rusqlite::StatementStatus::VmStep);
        assert!(steps < 200_000, "reference check used {steps} VM steps");
        for change in [
            "UPDATE blob_references SET created_seq=2001 WHERE owner_kind='chat_pending_input'",
            "UPDATE blob_references SET owner_rev_id='other' WHERE owner_kind='chat_entry'",
            "DELETE FROM blob_references WHERE owner_rev_id='r1000'",
        ] {
            db.execute_batch("SAVEPOINT change_reference").unwrap();
            assert_eq!(db.execute(change, []).unwrap(), 1);
            assert!(query.query_row([], |row| row.get::<_, bool>(0)).unwrap());
            db.execute_batch("ROLLBACK TO change_reference; RELEASE change_reference")
                .unwrap();
        }
        let mut chats = chat::SqliteChatChecks::new(&db).unwrap();
        let mut strongest = || chats.get("s", &[0; 32]).unwrap();
        assert_eq!(strongest(), ChatCheck::Text);
        db.execute_batch("UPDATE chat_entries SET kind='model',body_format=1")
            .unwrap();
        assert_eq!(strongest(), ChatCheck::Model);
        db.execute_batch("DELETE FROM blob_references WHERE owner_kind='chat_entry'")
            .unwrap();
        assert_eq!(strongest(), ChatCheck::Text);
        db.execute_batch("DELETE FROM blob_references WHERE owner_kind='chat_pending_input'")
            .unwrap();
        assert_eq!(strongest(), ChatCheck::Skip);
    }

    #[test]
    fn sqlite_queued_inline_bodies_require_utf8_text() {
        let db = trusted(true).unwrap();
        db.pragma_update(None, "foreign_keys", false).unwrap();
        db.execute_batch(
            "INSERT INTO chat_threads VALUES
               ('s',zeroblob(16),'t','personal','principal_00000000000000000000000000000001',NULL,'Chat',0,'rev_00000000000000000000000000000001',
                1,'run_00000000000000000000000000000001',0,1,1,0,0,0,0,2,'generation');
             INSERT INTO chat_pending_inputs
               (space_id,thread_id,input_id,ordinal,author_id,inline_text,queued_base_leaf_seq,
                in_flight_run_id,mentions_agent,status,enqueued_seq)
             VALUES ('s','t','pending_00000000000000000000000000000001',1,'principal_00000000000000000000000000000001','queued',0,'run_00000000000000000000000000000001',0,'pending',2002);",
        )
        .unwrap();
        let check = || check_sqlite_chat_entries(&db, &Cancellation::default());
        check().unwrap();
        for value in ["CAST(x'ff' AS TEXT)", "x'61'"] {
            db.execute(
                &format!("UPDATE chat_pending_inputs SET inline_text={value}"),
                [],
            )
            .unwrap();
            assert!(check().is_err());
        }
    }

    pub(super) fn check_chat_spool(
        db: &Connection,
        cancellation: &Cancellation,
    ) -> Result<(), PortError> {
        use PostgresSpoolValue::{Bytes, Int, Null, Text};

        // Force separate partitions for thread, command and queue witnesses.
        Relations(BTreeMap::new()).verify(cancellation, |keys| {
            if keys.bits < 3 {
                keys.full = true;
                return Ok(());
            }
            for table in [
                "spaces",
                "revisions",
                "change_commands",
                "change_log",
                "chat_threads",
                "chat_entries",
                "chat_pending_inputs",
            ] {
                if keys.replay != ReplayMode::None && table != "chat_entries" {
                    continue;
                }
                let order = match table {
                    "chat_entries" => " ORDER BY space_id,thread_id,entry_seq",
                    "change_log" => " ORDER BY space_id,space_seq",
                    _ => "",
                };
                let mut query = db
                    .prepare(&format!("SELECT * FROM {table}{order}"))
                    .unwrap();
                let columns = query.column_count();
                let mut rows = query.query([]).unwrap();
                while let Some(row) = rows.next().unwrap() {
                    let values = (0..columns)
                        .map(|i| match row.get_ref(i).unwrap() {
                            ValueRef::Null => Null,
                            ValueRef::Integer(n) => Int(n),
                            ValueRef::Text(s) => Text(std::str::from_utf8(s).unwrap().to_owned()),
                            ValueRef::Blob(b) => Bytes(b.to_vec()),
                            ValueRef::Real(_) => unreachable!(),
                        })
                        .collect::<Vec<_>>();
                    if keys.replay != ReplayMode::None {
                        keys.chat_branch(&values)?;
                    } else {
                        keys.history_row(table, &values)?;
                    }
                }
            }
            Ok(())
        })?;
        Ok(())
    }

    #[test]
    fn sqlite_and_spooled_chat_queues_require_recoverable_claims_and_inputs() {
        use notarium_canonical::codec::ThreadRevisionMetadata;
        use notarium_core::{
            ids::{ChatThreadId, ThreadEntrySeq},
            ports::ChatThreadKind,
        };

        let db = trusted(true).unwrap();
        let metadata = |leaf| {
            RevisionMetadataEnvelope::v1(RevisionMetadataPayload::Thread(ThreadRevisionMetadata {
                thread_id: ChatThreadId::parse("thr_00000000000000000000000000000001").unwrap(),
                kind: ChatThreadKind::Personal,
                owner_id: PrincipalId::parse("principal_00000000000000000000000000000001").unwrap(),
                project_folder_id: None,
                title: "Chat".into(),
                head_leaf_seq: ThreadEntrySeq::new(leaf).unwrap(),
                taint_mask: 0,
            }))
            .encode()
            .unwrap()
        };
        db.execute_batch(
            "INSERT INTO spaces VALUES
               ('s',zeroblob(16),'root','space','space','personal','principal_00000000000000000000000000000001','active',3,4,0,'{}',0,0);
             INSERT INTO change_commands VALUES
               ('s',zeroblob(16),'c',1,1,'create_chat',NULL,0),
               ('s',zeroblob(16),'q',2,2,'consume_chat_input',NULL,0),
               ('s',zeroblob(16),'a',3,3,'append_chat',NULL,0),
               ('s',zeroblob(16),'retry',4,4,'consume_chat_input',NULL,0);
             INSERT INTO change_log VALUES
               ('s',1,zeroblob(16),'c',1,1,'thread','thr_00000000000000000000000000000001','create','rev_00000000000000000000000000000001','active',NULL,NULL,0,0),
               ('s',2,zeroblob(16),'q',2,2,'thread','thr_00000000000000000000000000000001','edit','rev_00000000000000000000000000000002','active',NULL,NULL,0,0),
               ('s',3,zeroblob(16),'a',3,3,'thread','thr_00000000000000000000000000000001','edit','rev_00000000000000000000000000000003','active',NULL,NULL,0,0),
               ('s',4,zeroblob(16),'retry',4,4,'thread','thr_00000000000000000000000000000001','edit','rev_00000000000000000000000000000004','active',NULL,NULL,0,0);
             INSERT INTO chat_threads VALUES
               ('s',zeroblob(16),'thr_00000000000000000000000000000001','personal','principal_00000000000000000000000000000001',NULL,'Chat',2,'rev_00000000000000000000000000000003',
                3,'run_00000000000000000000000000000002',0,1,3,0,0,0,0,2,'generation');
             INSERT INTO chat_entries
               (space_id,thread_id,entry_seq,revision_id,kind,author_id,agent_run_id,inline_text,
                referenced_notes_json,ext_space_tainted,is_chain_node,branch_depth,created_space_seq,human_origin)
             VALUES ('s','thr_00000000000000000000000000000001',1,'rev_00000000000000000000000000000011','human','principal_00000000000000000000000000000001','run_00000000000000000000000000000002','reply','[]',0,1,0,2,1),
                    ('s','thr_00000000000000000000000000000001',2,'rev_00000000000000000000000000000012','human','principal_00000000000000000000000000000001',NULL,'fork','[]',0,1,0,3,1);",
        ).unwrap();
        db.execute(
            "INSERT INTO revisions
               (space_id,history_incarnation,rev_id,entity_type,entity_key,space_seq,visibility_seq,
                parent_rev_id,metadata_msgpack,actor_id,agent_run_id,created_at_sec,created_at_nsec)
             VALUES ('s',zeroblob(16),'rev_00000000000000000000000000000001','thread','thr_00000000000000000000000000000001',1,1,NULL,?1,'principal_00000000000000000000000000000001',NULL,0,0),
                    ('s',zeroblob(16),'rev_00000000000000000000000000000002','thread','thr_00000000000000000000000000000001',2,2,'rev_00000000000000000000000000000001',?2,'principal_00000000000000000000000000000001','run_00000000000000000000000000000002',0,0),
                    ('s',zeroblob(16),'rev_00000000000000000000000000000003','thread','thr_00000000000000000000000000000001',3,3,'rev_00000000000000000000000000000002',?3,'principal_00000000000000000000000000000001',NULL,0,0)",
            [metadata(0), metadata(1), metadata(2)],
        ).unwrap();
        // A full queue from a previous run can coexist with a dismissal
        // and a consumed input on a sibling branch.
        db.execute(
            "WITH RECURSIVE seq(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM seq WHERE i<=?1)
             INSERT INTO chat_pending_inputs
             SELECT 's','thr_00000000000000000000000000000001',printf('pending_%032x', 100 + i),i,'principal_00000000000000000000000000000001',
                    CASE WHEN i>?1 THEN '' ELSE 'queued' END,NULL,0,
                    'run_00000000000000000000000000000001',0,CASE WHEN i>?1 THEN 'cancelled' ELSE 'pending' END,1,NULL,NULL FROM seq
             UNION ALL SELECT 's','thr_00000000000000000000000000000001','pending_00000000000000000000000000000001',?1+2,'principal_00000000000000000000000000000001','',NULL,0,
                    'run_00000000000000000000000000000001',0,'consumed',1,1,NULL",
            [i64::from(PENDING_CHAT_QUEUE_LIMIT)],
        ).unwrap();

        let cancellation = Cancellation::default();
        let check = |valid, change: &str| {
            let sqlite = revisions::sqlite(&db, &cancellation)
                .and_then(|_| check_sqlite_chat_entries(&db, &cancellation));
            assert_eq!(sqlite.is_ok(), valid, "SQLite {change}: {sqlite:?}");
            let spool = check_chat_spool(&db, &cancellation);
            assert_eq!(spool.is_ok(), valid, "PostgreSQL {change}: {spool:?}");
        };
        check(true, "old epoch and a repeated consume without a revision");
        let mutate = |change: &str, valid| {
            db.execute_batch("SAVEPOINT change_queue").unwrap();
            assert_eq!(db.execute(change, []).unwrap(), 1);
            check(valid, change);
            db.execute_batch("ROLLBACK TO change_queue; RELEASE change_queue")
                .unwrap();
        };
        for (change, valid) in [
            (
                "DELETE FROM chat_pending_inputs WHERE status='consumed'",
                false,
            ),
            (
                "UPDATE change_commands SET command_kind='append_chat' WHERE command_id='q'",
                false,
            ),
            ("UPDATE chat_threads SET active_run_epoch=3", true),
            ("UPDATE chat_threads SET active_run_epoch=4", false),
            ("UPDATE chat_threads SET active_run_epoch=NULL", false),
            ("UPDATE chat_threads SET active_run_generation=NULL", false),
            ("UPDATE chat_threads SET active_run_id=''", false),
            (
                "UPDATE chat_entries SET agent_run_id='run_00000000000000000000000000000002' WHERE entry_seq=2",
                false,
            ),
            (
                "UPDATE chat_entries SET human_origin=0 WHERE entry_seq=2",
                false,
            ),
            (
                "UPDATE chat_entries SET kind='model' WHERE entry_seq=2",
                false,
            ),
            (
                "UPDATE chat_entries SET kind='model',human_origin=0 WHERE entry_seq=1",
                false,
            ),
            (
                "UPDATE chat_entries SET kind='redacted',inline_text=NULL,redacted_at_seq=3 WHERE entry_seq=1",
                true,
            ),
            (
                "UPDATE chat_entries SET kind='redacted',inline_text=NULL,redacted_at_seq=3,human_origin=0 WHERE entry_seq=1",
                false,
            ),
        ] {
            mutate(change, valid);
        }
        for (row, fields, valid) in [
            ("ordinal=1", "input_id=''", false),
            ("ordinal=1", "author_id=''", false),
            ("ordinal=1", "in_flight_run_id=''", false),
            ("status='cancelled'", "status='pending'", false),
            ("ordinal=1", "queued_base_leaf_seq=1", true),
            ("ordinal=1", "queued_base_leaf_seq=2", true),
            ("ordinal=1", "queued_base_leaf_seq=3", false),
            (
                "ordinal=1",
                "queued_base_leaf_seq=3,in_flight_run_id='run_00000000000000000000000000000002'",
                false,
            ),
            ("ordinal=1", "ordinal=9223372036854775807", false),
            ("ordinal=1", "enqueued_seq=x'01'", false),
            ("ordinal=1", "consumed_entry_seq=2", false),
            (
                "ordinal=1",
                "cancelled_by_run_id='run_00000000000000000000000000000002'",
                false,
            ),
            (
                "status='cancelled'",
                "cancelled_by_run_id='run_00000000000000000000000000000002'",
                true,
            ),
            (
                "status='cancelled'",
                "input_id='',cancelled_by_run_id='run_00000000000000000000000000000002'",
                false,
            ),
            ("status='cancelled'", "cancelled_by_run_id=''", false),
            ("status='cancelled'", "inline_text='retained'", false),
            (
                "status='cancelled'",
                "inline_text=NULL,payload_blake3=zeroblob(32)",
                false,
            ),
            ("status='cancelled'", "queued_base_leaf_seq=3", false),
            ("status='cancelled'", "consumed_entry_seq=2", false),
            (
                "status='cancelled'",
                "status='consumed',consumed_entry_seq=1",
                false,
            ),
            ("status='consumed'", "consumed_entry_seq=NULL", false),
            (
                "status='consumed'",
                "status='cancelled',cancelled_by_run_id='run_00000000000000000000000000000001',consumed_entry_seq=NULL",
                false,
            ),
            ("status='consumed'", "consumed_entry_seq=2", false),
            ("status='consumed'", "consumed_entry_seq=3", false),
            ("status='consumed'", "queued_base_leaf_seq=1", false),
            (
                "status='consumed'",
                "author_id='principal_00000000000000000000000000000002'",
                false,
            ),
            ("status='consumed'", "inline_text='retained'", false),
            (
                "status='consumed'",
                "inline_text=NULL,payload_blake3=zeroblob(32)",
                false,
            ),
            (
                "status='consumed'",
                "cancelled_by_run_id='run_00000000000000000000000000000002'",
                false,
            ),
        ] {
            mutate(
                &format!("UPDATE chat_pending_inputs SET {fields} WHERE {row}"),
                valid,
            );
        }
        db.execute(
            "UPDATE chat_entries SET agent_run_id='run_00000000000000000000000000000002' WHERE entry_seq=2",
            [],
        )
        .unwrap();
        db.execute(
            "UPDATE revisions SET agent_run_id='run_00000000000000000000000000000002' WHERE space_seq=3",
            [],
        )
        .unwrap();
        mutate(
            "UPDATE chat_pending_inputs SET status='consumed',consumed_entry_seq=2 WHERE status='cancelled'",
            false,
        );
    }

    #[test]
    fn chat_checks_keep_retained_ordinals_across_partition_splits() {
        use PostgresSpoolValue::{Bytes, Int, Null, Text};

        let checks = Relations(BTreeMap::new())
            .verify(&Cancellation::default(), |keys| {
                if keys.bits == 0 {
                    keys.full = true;
                    return Ok(());
                }
                // The model check must survive later plain and queued references
                // to the same digest, even when the catalog spans partitions.
                let space = Text("s".to_owned());
                let thread = Text("t".to_owned());
                keys.retained = 12;
                for ordinal in 0..keys.retained {
                    if let Some(blob) = keys.blob_references("s", &[ordinal as u8; 32]) {
                        blob.ordinal = Some(ordinal);
                    }
                }
                for (seq, format) in [(1, 0), (2, 1), (3, 0)] {
                    let mut row = vec![Null; 22];
                    row[..5].clone_from_slice(&[
                        space.clone(),
                        thread.clone(),
                        Int(seq),
                        Null,
                        Text("rev".into()),
                    ]);
                    row[10] = Bytes(vec![7; 32]);
                    row[21] = Int(format);
                    keys.record_blob_owners("chat_entries", &row, None)?;
                    keys.domain_key(
                        "chat_entry",
                        &["s", &format!("t:{seq}"), "rev", "body"],
                        &[7; 32],
                        PRESENT | EXACT,
                    );
                }
                for ordinal in [0_u8, 3, 4, 7, 11] {
                    let mut row = vec![Null; 12];
                    let id = ordinal.to_string();
                    row[..3].clone_from_slice(&[space.clone(), thread.clone(), Text(id.clone())]);
                    row[6] = Bytes(vec![ordinal; 32]);
                    row[10] = Text("pending".into());
                    row[11] = Int(1);
                    keys.record_blob_owners("chat_pending_inputs", &row, None)?;
                    keys.domain_key(
                        "chat_pending_input",
                        &["s", &format!("t:{id}"), "1", "body"],
                        &[ordinal; 32],
                        PRESENT | EXACT,
                    );
                }
                Ok(())
            })
            .unwrap();
        assert_eq!(
            checks.bodies().collect::<Vec<_>>(),
            vec![
                (0, ChatCheck::Text),
                (3, ChatCheck::Text),
                (4, ChatCheck::Text),
                (7, ChatCheck::Model),
                (11, ChatCheck::Text)
            ]
        );
    }

    #[test]
    fn note_carriers_require_content_unless_purged() {
        use notarium_canonical::codec::encode_msgpack;
        let owner = "nt_00000000000000000000000000000001";
        let digest = notarium_core::ids::ContentDigest::from_bytes([42; 32]);
        let mut stored = serde_json::json!({
            "version": 1, "payload": { "kind": "note", "data": {
                "folder_page": false,
                "note_id": owner, "parent_folder_id": "fld_00000000000000000000000000000001", "is_root_child": true,
                "slug": "history", "slug_fold": "history", "title": "History",
                "doc_class": "user-doc", "memory_slot": null, "lifecycle": "Trashed",
                "visibility_mask": 0, "byte_size": 23, "content_digest": digest,
                "schema_revision": null, "raw_fields": null, "evaluated_fields": {},
                "diagnostics": [], "logical_updated_at": null
            }}
        });
        assert_eq!(
            note_carrier_size(
                owner,
                Some(digest.as_bytes()),
                &encode_msgpack(&stored).unwrap()
            )
            .unwrap(),
            Some(23)
        );
        let purged_slug = format!("purged-{owner}");
        stored["payload"]["data"]["lifecycle"] = "Purged".into();
        stored["payload"]["data"]["slug"] = purged_slug.clone().into();
        stored["payload"]["data"]["slug_fold"] = purged_slug.into();
        stored["payload"]["data"]["title"] = "".into();
        assert!(
            note_carrier_size(
                owner,
                Some(digest.as_bytes()),
                &encode_msgpack(&stored).unwrap()
            )
            .is_err()
        );
        stored["payload"]["data"]["content_digest"] = serde_json::Value::Null;
        assert_eq!(
            note_carrier_size(owner, None, &encode_msgpack(&stored).unwrap()).unwrap(),
            None
        );
        stored["payload"]["data"]["lifecycle"] = "Trashed".into();
        stored["payload"]["data"]["slug"] = "history".into();
        stored["payload"]["data"]["slug_fold"] = "history".into();
        stored["payload"]["data"]["title"] = "History".into();
        assert!(note_carrier_size(owner, None, &encode_msgpack(&stored).unwrap()).is_err());
    }

    #[test]
    fn canonical_catalog_requires_the_exact_unique_index_and_triggers() {
        let db = trusted(true).unwrap();
        db.execute_batch("ANALYZE").unwrap();
        check_sqlite_canonical(&db).unwrap();
        db.execute_batch("SAVEPOINT drop_trig; DROP TRIGGER archive_privacy_note_heads;")
            .unwrap();
        assert!(check_sqlite_canonical(&db).is_err());
        db.execute_batch("ROLLBACK TO drop_trig; RELEASE drop_trig")
            .unwrap();
        db.execute_batch(
            "DROP INDEX uq_spaces_slug_fold;
             CREATE INDEX uq_spaces_slug_fold ON spaces (slug_fold);",
        )
        .unwrap();
        assert!(check_sqlite_canonical(&db).is_err());
    }

    #[test]
    fn rebound_columns_cover_every_rotated_history() {
        use notarium_canonical::schema::manifest::{CANONICAL_TABLES, HistoryIncarnationPolicy};

        for table in CANONICAL_TABLES {
            let columns = revisions::rebound_columns(table.name);
            assert_eq!(
                columns.is_some(),
                table.history_incarnation == HistoryIncarnationPolicy::RebindOnRestore,
                "{}",
                table.name
            );
            if let Some((history, upper)) = columns {
                assert_eq!(table.columns[0].name, "space_id");
                assert_eq!(table.columns[history].name, "history_incarnation");
                // In the current manifest the final sequence column bounds
                // earlier ones through row checks or head_sequence.
                assert_eq!(
                    upper,
                    table.columns.iter().rposition(|c| c.name.ends_with("_seq")),
                    "{}",
                    table.name
                );
            }
        }
    }

    #[test]
    fn canonical_row_checks_accept_projection_expression_indexes() {
        use notarium_canonical::schema::manifest::CANONICAL_TABLES;
        let checks = PgRowChecks::new(true).unwrap();
        // Exercise all schema-derived rules, even if an integration fixture
        // does not contain any rows of a particular type.
        for table in CANONICAL_TABLES {
            let columns = table
                .columns
                .iter()
                .map(|column| column.name.to_owned())
                .collect();
            let rule = checks
                .rule(table.name, columns, &BTreeSet::new(), false)
                .unwrap();
            checks.db.prepare(&rule.statement).unwrap();
        }
    }

    #[test]
    fn chat_occurrences_preserve_original_ordinals_and_creation_sequence() {
        use notarium_core::ids::{NoteId, SpaceId};

        let db = trusted(true).unwrap();
        db.pragma_update(None, "foreign_keys", false).unwrap();
        let target = |id| NoteRef {
            space_id: SpaceId::from_bytes([1; 16]),
            note_id: NoteId::from_bytes([id; 16]),
        };
        let refs = [target(2), target(2), target(3)];
        db.execute_batch(
            "INSERT INTO chat_threads
                (space_id,history_incarnation,thread_id,kind,owner_id,title,head_leaf_seq,
                 head_rev_id,next_entry_seq,ext_space_tainted_mask,created_seq,updated_seq,
                 created_at_sec,created_at_nsec,updated_at_sec,updated_at_nsec)
             VALUES ('s',zeroblob(16),'t','personal','a','',1,'r',2,0,1,4,0,0,0,0);
             INSERT INTO revisions
                (space_id,history_incarnation,rev_id,entity_type,entity_key,space_seq,visibility_seq,
                 metadata_msgpack,actor_id,created_at_sec,created_at_nsec)
             VALUES ('s',zeroblob(16),'r','thread','t',4,4,x'00','a',0,0);
             INSERT INTO change_commands VALUES ('s',zeroblob(16),'c',4,4,'append_chat',NULL,0);
             INSERT INTO change_log VALUES
                ('s',4,zeroblob(16),'c',4,4,'thread','t','edit','r','active',NULL,NULL,0,0);",
        )
        .unwrap();
        db.execute(
            "INSERT INTO chat_entries
                (space_id,thread_id,entry_seq,revision_id,kind,author_id,inline_text,
                 referenced_notes_json,ext_space_tainted,is_chain_node,branch_depth,created_space_seq,human_origin)
             VALUES ('s','t',1,'rev_00000000000000000000000000000011','human','principal_00000000000000000000000000000001','text',?1,0,1,0,4,1)",
            [serde_json::to_string(&refs).unwrap()],
        ).unwrap();
        let check = || check_sqlite_chat_entries(&db, &Cancellation::default());
        assert!(check().is_err());
        for ordinal in [0, 2] {
            db.execute(
                "INSERT INTO chat_entry_note_refs VALUES ('s','t',1,?1,?2,?3,4)",
                params![
                    ordinal as i64,
                    refs[ordinal].space_id.as_str(),
                    refs[ordinal].note_id.as_str()
                ],
            )
            .unwrap();
        }
        check().unwrap();
        db.execute_batch("UPDATE chat_entry_note_refs SET ref_ordinal=1 WHERE ref_ordinal=2")
            .unwrap();
        assert!(check().is_err());
        db.execute_batch(
            "UPDATE chat_entry_note_refs SET ref_ordinal=2,created_space_seq=3 WHERE ref_ordinal=1",
        )
        .unwrap();
        assert!(check().is_err());
    }

    #[test]
    fn spool_room_rejects_future_sequences_leases_and_missing_checkpoints() {
        use PostgresSpoolValue::{Bytes, Int, Null, Text};

        let check = |updated, wal_lease, snapshot_lease, digest: PostgresSpoolValue| {
            let space = Text("space".to_owned());
            let note = Text("nt_00000000000000000000000000000001".to_owned());
            Relations(BTreeMap::new()).verify(&Cancellation::default(), |keys| {
                keys.history_row(
                    "spaces",
                    &[
                        space.clone(),
                        Bytes(vec![1; 16]),
                        Text("root".into()),
                        Null,
                        Null,
                        Text("shared".into()),
                        Text("owner".into()),
                        Null,
                        Int(1),
                        Int(7),
                    ],
                )?;
                keys.history_row(
                    "change_commands",
                    &[
                        space.clone(),
                        Bytes(vec![1; 16]),
                        Text("cmd".into()),
                        Int(1),
                        Int(7),
                        Text("bulk".into()),
                        Null,
                        Int(0),
                    ],
                )?;
                for seq in 1..=7 {
                    keys.history_row(
                        "change_log",
                        &[
                            space.clone(),
                            Int(seq),
                            Bytes(vec![1; 16]),
                            Text("cmd".into()),
                            Int(1),
                            Int(7),
                            Text("note".into()),
                            note.clone(),
                            Text("edit".into()),
                            Text("rev_00000000000000000000000000000001".into()),
                            Text("active".into()),
                            Null,
                            Null,
                            Int(0),
                            Int(0),
                        ],
                    )?;
                }
                keys.history_row(
                    "collab_sessions",
                    &[
                        space.clone(),
                        note.clone(),
                        Int(3),
                        Int(2),
                        Null,
                        digest.clone(),
                        Null,
                        Null,
                        Int(updated),
                    ],
                )?;
                keys.history_row(
                    "collab_update_log",
                    &[space.clone(), note.clone(), Int(wal_lease)],
                )?;
                keys.history_row(
                    "collab_checkpoints",
                    &[space.clone(), note.clone(), Int(snapshot_lease), Int(1)],
                )?;
                Ok(())
            })
        };
        let digest = Bytes(vec![0; 32]);
        check(7, 3, 2, digest.clone()).unwrap();
        assert!(check(8, 3, 2, digest.clone()).is_err());
        assert!(check(7, 4, 2, digest.clone()).is_err());
        assert!(check(7, 3, 4, digest).is_err());
        assert!(check(7, 3, 2, Null).is_err());
    }

    #[test]
    fn proposal_payload_is_bound_to_its_digest() {
        let envelope = r#"{"note":"original"}"#;
        let hash = blake3::hash(envelope.as_bytes());
        check_proposal(envelope, hash.as_bytes()).unwrap();
        assert!(check_proposal(r#"{"note":"changed"}"#, hash.as_bytes()).is_err());
    }

    #[test]
    fn control_preflight_checks_row_values_and_secondary_uniqueness() {
        let provider = |id: &str, revision| TargetRecord::ProviderResources {
            id: id.into(),
            owner_id: notarium_core::ids::PrincipalId::from_bytes([3; 16]).to_string(),
            name: "shared name".into(),
            wire: "openai".into(),
            base_url: "https://provider.example".into(),
            headers: "{}".into(),
            credential_id: None,
            consent_epoch: 0,
            runtime_epoch: 0,
            default_model: None,
            timeouts: "{}".into(),
            rpm: None,
            tpm: None,
            disabled_at: None,
            revision,
        };
        let mut checks = PgRowChecks::new(false).unwrap();
        checks.check_control(&provider("one", 0), None).unwrap();
        assert!(checks.check_control(&provider("one", -1), None).is_err());
        let uniqueness = |keys: &mut Partition<'_>| {
            checks.check_control(&provider("one", 0), Some(keys))?;
            checks.check_control(&provider("two", 0), Some(keys))
        };
        assert!(
            Relations::new(false)
                .unwrap()
                .verify(&Cancellation::default(), uniqueness)
                .is_err()
        );
    }

    #[test]
    fn folder_replay_runs_after_chat_branch_replay_without_skipping_cycles() {
        use notarium_canonical::backup::PostgresSpoolValue::{Int, Null, Text};
        use notarium_canonical::schema::manifest::CANONICAL_TABLES;
        use notarium_core::DomainError;

        // Seed a partition where BOTH a chat branch replay (branches.pending() > 0)
        // and multi-pass folder tree replay (known_complete = false) are pending.
        // The chat-branch replay pass must not drain FolderTree::frontier without
        // finish_replay_pass() and skip validating the 2-node cycle A <-> B.
        let folder_spec = *CANONICAL_TABLES
            .iter()
            .find(|t| t.name == "folder_heads")
            .unwrap();
        let chat_spec = *CANONICAL_TABLES
            .iter()
            .find(|t| t.name == "chat_entries")
            .unwrap();
        let space = Text("spc_coreplay".into());
        let thread = Text("thr_coreplay".into());
        let folder_row =
            |id: &str, parent: Option<&str>, is_root: i64| -> Vec<PostgresSpoolValue> {
                let mut row = vec![Null; folder_spec.columns.len()];
                row[const { col("folder_heads", "space_id") }] = space.clone();
                row[const { col("folder_heads", "folder_id") }] = Text(id.into());
                row[const { col("folder_heads", "parent_folder_id") }] =
                    parent.map_or(Null, |p| Text(p.into()));
                row[const { col("folder_heads", "is_root") }] = Int(is_root);
                row[const { col("folder_heads", "is_project") }] = Int(0);
                row[const { col("folder_heads", "slug_fold") }] = Text(id.into());
                row[const { col("folder_heads", "lifecycle_state") }] = Text("active".into());
                row
            };
        let chat_entry_row = |seq: i64,
                              parent: Option<i64>,
                              anc_16: Option<i64>,
                              depth: i64|
         -> Vec<PostgresSpoolValue> {
            let mut row = vec![Null; chat_spec.columns.len()];
            row[const { col("chat_entries", "space_id") }] = space.clone();
            row[const { col("chat_entries", "thread_id") }] = thread.clone();
            row[const { col("chat_entries", "entry_seq") }] = Int(seq);
            row[const { col("chat_entries", "parent_seq") }] = parent.map_or(Null, Int);
            row[const { col("chat_entries", "anc_16_seq") }] = anc_16.map_or(Null, Int);
            row[const { col("chat_entries", "branch_depth") }] = Int(depth);
            row[const { col("chat_entries", "created_space_seq") }] = Int(seq);
            row
        };
        let chat_rows = || {
            let mut rows = Vec::with_capacity(4114);
            for seq in 1..=16_i64 {
                rows.push(chat_entry_row(
                    seq,
                    (seq > 1).then_some(seq - 1),
                    None,
                    seq - 1,
                ));
            }
            for seq in 17..=4113_i64 {
                rows.push(chat_entry_row(seq, Some(1), None, 1));
            }
            // Entry 4114 jumps back 16 hops through entry 16 (outside the 4096
            // recent window), forcing a chat-branch replay pass.
            rows.push(chat_entry_row(4114, Some(16), Some(1), 16));
            rows
        };
        let all_chat_rows = chat_rows();
        let mut checks = PgRowChecks::new(false).unwrap();
        let mut run = |with_cycle: bool| {
            Relations::new(false)
                .unwrap()
                .verify(&Cancellation::default(), |partition| {
                    if partition.replay == ReplayMode::None {
                        // Force multi-pass folder tree replay (simulating >128K folders).
                        partition.history.folders.known_complete = false;
                        partition.history.folders.register_space(
                            "spc_coreplay",
                            "root",
                            SpaceIdentity::Shared,
                        );
                        partition.observe_folder_tree(&folder_row("root", None, 1))?;
                        partition.observe_folder_tree(&folder_row("f1", Some("root"), 0))?;
                        partition.observe_folder_tree(&folder_row("f2", Some("f1"), 0))?;
                        if with_cycle {
                            partition.observe_folder_tree(&folder_row(
                                "cyc_a",
                                Some("cyc_b"),
                                0,
                            ))?;
                            partition.observe_folder_tree(&folder_row(
                                "cyc_b",
                                Some("cyc_a"),
                                0,
                            ))?;
                        }
                        for row in &all_chat_rows {
                            partition.chat_branch(row)?;
                        }
                        assert!(partition.branches.pending() > 0);
                        assert!(partition.history.folders.pending() > 0);
                        return Ok(());
                    }
                    // Replay scans emit `folder_heads` BEFORE `chat_entries`, matching CANONICAL_TABLES.
                    for row in [
                        folder_row("root", None, 1),
                        folder_row("f1", Some("root"), 0),
                        folder_row("f2", Some("f1"), 0),
                    ] {
                        partition.canonical(&mut checks, folder_spec, &row)?;
                    }
                    if with_cycle {
                        for row in [
                            folder_row("cyc_a", Some("cyc_b"), 0),
                            folder_row("cyc_b", Some("cyc_a"), 0),
                        ] {
                            partition.canonical(&mut checks, folder_spec, &row)?;
                        }
                    }
                    for row in &all_chat_rows {
                        partition.canonical(&mut checks, chat_spec, row)?;
                    }
                    Ok(())
                })
        };
        if let Err(err) = run(false) {
            panic!("valid tree with pending chat branch replay must pass, got {err:?}");
        }
        let Err(err) = run(true) else {
            panic!("2-node cycle must be rejected even with chat branch replay");
        };
        assert!(matches!(
            err,
            PortError::Domain(DomainError::ValidationFailed { diagnostic })
                if diagnostic.reason == ValidationReason::InvalidArchive
        ));
    }

    #[test]
    fn sqlite_migrations_applied_maps_truncation_and_too_big_in_verifier() {
        use notarium_core::DomainError;

        let dir = std::env::temp_dir().join(format!(
            "notarium-mig-err-{}",
            notarium_canonical::codec::new_prefixed_hex_id("t").unwrap()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("ctrl.sqlite");
        let db = rusqlite::Connection::open(&db_path).unwrap();
        for sql in notarium_control::store::sqlite_target_ddl() {
            db.execute_batch(sql).unwrap();
        }
        db.execute_batch(
            "CREATE TABLE _sqlx_migrations (
    version BIGINT PRIMARY KEY,
    description TEXT NOT NULL,
    installed_on TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP,
    success BOOLEAN NOT NULL,
    checksum BLOB NOT NULL,
    execution_time BIGINT NOT NULL
);
INSERT INTO _sqlx_migrations(version, description, success, checksum, execution_time)
VALUES (1, 'oversized', 1, zeroblob(40000000), 1);",
        )
        .unwrap();
        drop(db);

        // 1. Oversized checksum (> SQLITE_LIMIT_LENGTH = 32 MiB) returns BudgetExceeded, not Unavailable.
        let bytes = std::fs::metadata(&db_path).unwrap().len();
        let file = std::fs::File::open(&db_path).unwrap();
        let too_big = crate::sqlite_range::with_database(
            file,
            bytes,
            &Cancellation::default(),
            notarium_control::store::sqlite_migrations_applied,
        );
        assert!(
            matches!(
                too_big,
                Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                    if diagnostic.reason == ValidationReason::BudgetExceeded
            ),
            "expected BudgetExceeded on oversized _sqlx_migrations checksum, got {too_big:?}"
        );

        // 2. Truncated image (keeping full declared `image_bytes` so header
        // validation passes and `sqlite_migrations_applied` itself observes
        // SQLITE_IOERR_SHORT_READ / SystemIoFailure) returns InvalidArchive.
        let mut raw = std::fs::read(&db_path).unwrap();
        let truncated_len = 8192_usize.min(raw.len() / 2);
        raw.truncate(truncated_len);
        let truncated = crate::sqlite_range::with_database(
            std::io::Cursor::new(raw),
            bytes,
            &Cancellation::default(),
            notarium_control::store::sqlite_migrations_applied,
        );
        assert!(
            matches!(
                truncated,
                Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                    if diagnostic.reason == ValidationReason::InvalidArchive
            ),
            "expected InvalidArchive on truncated SQLite image, got {truncated:?}"
        );

        // 3. `TargetTable::visit_sqlite_snapshot` maps SQLITE_TOOBIG (>32 MiB)
        // to BudgetExceeded rather than InvalidArchive.
        let oversized_path = dir.join("ctrl_table.sqlite");
        let db2 = rusqlite::Connection::open(&oversized_path).unwrap();
        for sql in notarium_control::store::sqlite_target_ddl() {
            db2.execute_batch(sql).unwrap();
        }
        db2.execute(
            "INSERT INTO provider_call_log(
                call_id, owner_id, principal, run_id, scope_id, intent_key,
                request_hash, resource_id, credential_id, policy_epochs,
                participating_spaces, model_id, reserved_tokens, bucket_keys,
                delivery_state, outcome, usage_source, input_tokens, output_tokens,
                diagnostic, dispatch_owner, created_at, settled_at
             ) VALUES (
                'oversized', 'usr_01010101010101010101010101010101', 'usr_01010101010101010101010101010101',
                NULL, 'spc_01010101010101010101010101010101', 'intent',
                zeroblob(32), 'prv_01010101010101010101010101010101', NULL, '{}',
                '[]', NULL, 0, '[]', 'settled', 'completed', 'exact', 0, 0,
                printf('%.*c', 40000000, 'x'), NULL, 1, 2
             )",
            [],
        )
        .unwrap();
        drop(db2);
        let bytes2 = std::fs::metadata(&oversized_path).unwrap().len();
        let file2 = std::fs::File::open(&oversized_path).unwrap();
        let table_too_big =
            crate::sqlite_range::with_database(file2, bytes2, &Cancellation::default(), |conn| {
                notarium_control::store::TargetTable::ProviderCallLog
                    .visit_sqlite_snapshot(conn, |_| Ok(()))
            });
        assert!(
            matches!(
                table_too_big,
                Err(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                    if diagnostic.reason == ValidationReason::BudgetExceeded
            ),
            "expected BudgetExceeded on oversized Control row in visit_sqlite_snapshot, got {table_too_big:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn thread_create_deletion_and_parent_chain_rejected_on_sqlite_and_spool() {
        use notarium_canonical::codec::ThreadRevisionMetadata;
        use notarium_core::{
            ids::{ChatThreadId, ThreadEntrySeq},
            ports::ChatThreadKind,
        };

        let db = trusted(true).unwrap();
        db.pragma_update(None, "foreign_keys", false).unwrap();
        let meta = |leaf: u64| {
            RevisionMetadataEnvelope::v1(RevisionMetadataPayload::Thread(ThreadRevisionMetadata {
                thread_id: ChatThreadId::parse("thr_00000000000000000000000000000001").unwrap(),
                kind: ChatThreadKind::Personal,
                owner_id: PrincipalId::parse("principal_00000000000000000000000000000001").unwrap(),
                project_folder_id: None,
                title: "Chat".into(),
                head_leaf_seq: ThreadEntrySeq::new(leaf).unwrap(),
                taint_mask: 0,
            }))
            .encode()
            .unwrap()
        };
        db.execute_batch(
            "INSERT INTO spaces VALUES
               ('s',zeroblob(16),'root','s','s','personal','principal_00000000000000000000000000000001','active',1,3,0,'{}',0,0);
             INSERT INTO change_commands VALUES
               ('s',zeroblob(16),'c1',1,1,'create_chat',NULL,0),
               ('s',zeroblob(16),'c2',2,2,'append_chat',NULL,0),
               ('s',zeroblob(16),'c3',3,3,'fork_chat',NULL,0);
             INSERT INTO change_log VALUES
               ('s',1,zeroblob(16),'c1',1,1,'thread','thr_00000000000000000000000000000001','create','rev_00000000000000000000000000000001','active',NULL,NULL,0,0),
               ('s',2,zeroblob(16),'c2',2,2,'thread','thr_00000000000000000000000000000001','edit','rev_00000000000000000000000000000002','active',NULL,NULL,0,0),
               ('s',3,zeroblob(16),'c3',3,3,'thread','thr_00000000000000000000000000000001','edit','rev_00000000000000000000000000000003','active',NULL,NULL,0,0);
             INSERT INTO chat_threads VALUES
               ('s',zeroblob(16),'thr_00000000000000000000000000000001','personal','principal_00000000000000000000000000000001',NULL,'Chat',0,'rev_00000000000000000000000000000003',
                2,NULL,0,1,3,0,0,0,0,NULL,NULL);
             INSERT INTO chat_entries
               (space_id,thread_id,entry_seq,revision_id,kind,author_id,inline_text,
                referenced_notes_json,ext_space_tainted,is_chain_node,branch_depth,created_space_seq,human_origin)
             VALUES ('s','thr_00000000000000000000000000000001',1,'rev_00000000000000000000000000000011','human','principal_00000000000000000000000000000001','hi','[]',0,1,0,2,1);",
        )
        .unwrap();
        db.execute(
            "INSERT INTO revisions
               (space_id,history_incarnation,rev_id,entity_type,entity_key,space_seq,visibility_seq,
                parent_rev_id,metadata_msgpack,actor_id,created_at_sec,created_at_nsec)
             VALUES ('s',zeroblob(16),'rev_00000000000000000000000000000001','thread','thr_00000000000000000000000000000001',1,1,NULL,?1,'principal_00000000000000000000000000000001',0,0),
                    ('s',zeroblob(16),'rev_00000000000000000000000000000002','thread','thr_00000000000000000000000000000001',2,2,'rev_00000000000000000000000000000001',?2,'principal_00000000000000000000000000000001',0,0),
                    ('s',zeroblob(16),'rev_00000000000000000000000000000003','thread','thr_00000000000000000000000000000001',3,3,'rev_00000000000000000000000000000002',?3,'principal_00000000000000000000000000000001',0,0)",
            [meta(0), meta(1), meta(0)],
        )
        .unwrap();
        let check = |valid, case: &str| {
            let cancel = Cancellation::default();
            let sqlite = revisions::sqlite(&db, &cancel)
                .and_then(|_| check_sqlite_chat_entries(&db, &cancel));
            assert_eq!(sqlite.is_ok(), valid, "SQLite {case}: {sqlite:?}");
            let spool = check_chat_spool(&db, &cancel);
            assert_eq!(spool.is_ok(), valid, "PG spool {case}: {:?}", spool.err());
        };
        check(true, "valid thread creation + append + fork");

        // Deleting create_chat revision and shifting created_seq to fork_chat must fail.
        db.execute_batch(
            "SAVEPOINT attack1;
             DELETE FROM revisions WHERE rev_id='rev_00000000000000000000000000000001';
             UPDATE revisions SET parent_rev_id=NULL WHERE rev_id='rev_00000000000000000000000000000002';
             UPDATE chat_threads SET created_seq=2 WHERE thread_id='thr_00000000000000000000000000000001';",
        )
        .unwrap();
        check(false, "deleted create_chat revision");
        db.execute_batch("ROLLBACK TO attack1; RELEASE attack1")
            .unwrap();

        // Breaking parent_rev_id on a thread revision must fail on both engines.
        db.execute_batch(
            "SAVEPOINT attack2;
             UPDATE revisions SET parent_rev_id='rev_00000000000000000000000000000003' WHERE rev_id='rev_00000000000000000000000000000002';",
        )
        .unwrap();
        check(false, "future parent_rev_id on thread");
        db.execute_batch("ROLLBACK TO attack2; RELEASE attack2")
            .unwrap();

        // Non-zero head_leaf_seq on creation revision must fail on both engines.
        db.execute_batch("SAVEPOINT attack3;").unwrap();
        db.execute(
            "UPDATE revisions SET metadata_msgpack=?1 WHERE rev_id='rev_00000000000000000000000000000001'",
            [meta(1)],
        )
        .unwrap();
        check(false, "non-zero leaf on thread creation");
        db.execute_batch("ROLLBACK TO attack3; RELEASE attack3")
            .unwrap();
    }

    #[test]
    fn vault_tables_validate_paths_digests_and_purged_observations_on_sqlite_and_spool() {
        use PostgresSpoolValue::{Bytes, Int, Null, Text};
        use notarium_core::ids::{FolderId, NoteId, SpaceId};

        let db = trusted(true).unwrap();
        db.pragma_update(None, "foreign_keys", false).unwrap();
        let space = SpaceId::from_bytes([1; 16]);
        let root = FolderId::from_bytes([1; 16]);
        let actor = PrincipalId::from_bytes([1; 16]);
        let note_live = NoteId::from_bytes([1; 16]);
        let note_purged = NoteId::from_bytes([2; 16]);
        let rev = RevisionId::from_bytes([1; 16]);
        let rel_path = "Team/Guide.md";
        let path_key = "team/guide.md";
        let key_hash = blake3::hash(path_key.as_bytes()).as_bytes().to_vec();
        let handoff_path = "Team/Old.md";
        let handoff_key = "team/old.md";
        let handoff_hash = blake3::hash(handoff_key.as_bytes()).as_bytes().to_vec();

        db.execute(
            "INSERT INTO spaces VALUES (?1,?2,?3,'s','s','personal',?4,'active',1,5,0,'{}',0,0)",
            params![space.as_str(), vec![1u8; 16], root.as_str(), actor.as_str()],
        )
        .unwrap();
        db.execute(
            "INSERT INTO note_heads(space_id,note_id,parent_folder_id,slug,slug_fold,title,title_fold,doc_class,
                head_rev_id,content_blake3,byte_size,lifecycle_state,created_seq,updated_seq,
                created_at_sec,created_at_nsec,updated_at_sec,updated_at_nsec,last_actor_id)
             VALUES (?1,?2,?3,'guide','guide','Guide','guide','user-doc',
                     ?4,?5,10,'active',1,1,0,0,0,0,?6),
                    (?1,?7,?3,'purged','purged','','','user-doc',
                     ?4,NULL,0,'purged',1,2,0,0,0,0,?6)",
            params![
                space.as_str(),
                note_live.as_str(),
                root.as_str(),
                rev.as_str(),
                vec![9u8; 32],
                actor.as_str(),
                note_purged.as_str()
            ],
        )
        .unwrap();
        db.execute(
            "INSERT INTO revisions
               (space_id,history_incarnation,rev_id,entity_type,entity_key,space_seq,visibility_seq,
                content_blake3,metadata_msgpack,actor_id,created_at_sec,created_at_nsec)
             VALUES (?1,?2,?3,'note',?4,1,1,?5,x'00',?6,0,0)",
            params![
                space.as_str(),
                vec![1u8; 16],
                rev.as_str(),
                note_live.as_str(),
                vec![9u8; 32],
                actor.as_str(),
            ],
        )
        .unwrap();
        db.execute(
            "INSERT INTO revision_purge_fences VALUES (?1,?2,?3,2,'purged',NULL,0,0,0)",
            params![space.as_str(), vec![1u8; 16], note_purged.as_str()],
        )
        .unwrap();
        // Deliberately use a different history_incarnation (0x02 vs space's 0x01) to prove PreserveOnRestore.
        db.execute(
            "INSERT INTO vault_bindings VALUES (?1,?2,?3,?4,?5,99,1)",
            params![
                space.as_str(),
                vec![0xAAu8; 32],
                vec![2u8; 16],
                vec![0xBBu8; 32],
                actor.as_str()
            ],
        )
        .unwrap();
        let team_ancestors = serde_json::to_string(&vec![FolderId::from_bytes([2; 16])]).unwrap();
        db.execute(
            "INSERT INTO vault_observations VALUES (?1,?2,?3,?4,?5,?6,?7,10,100,0,?8,?9,?10,?11)",
            params![
                space.as_str(),
                vec![0xAAu8; 32],
                note_live.as_str(),
                rel_path,
                path_key,
                key_hash,
                vec![0xCCu8; 32],
                vec![0xDDu8; 32],
                rev.as_str(),
                vec![0xEEu8; 32],
                team_ancestors.as_str(),
            ],
        )
        .unwrap();
        db.execute(
            "INSERT INTO vault_handoffs VALUES (?1,?2,?3,?4,?5,?6,?7,10,100,0,?8,?9,?10,?11,?12,?13,2)",
            params![
                space.as_str(),
                vec![0xAAu8; 32],
                note_purged.as_str(),
                handoff_path,
                handoff_key,
                handoff_hash,
                vec![0x11u8; 32],
                vec![0x22u8; 32],
                rev.as_str(),
                vec![0x33u8; 32],
                team_ancestors.as_str(),
                note_live.as_str(),
                rev.as_str(),
            ],
        )
        .unwrap();

        let check = |valid, case: &str| {
            let cancel = Cancellation::default();
            let sqlite = check_sqlite_vault_state(&db, &cancel);
            assert_eq!(sqlite.is_ok(), valid, "SQLite {case}: {sqlite:?}");
            let spool = Relations(BTreeMap::new()).verify(&cancel, |keys| {
                for table in [
                    "revision_purge_fences",
                    "note_heads",
                    "vault_bindings",
                    "vault_observations",
                    "vault_handoffs",
                ] {
                    let mut stmt = db.prepare(&format!("SELECT * FROM {table}")).unwrap();
                    let cols = stmt.column_count();
                    let mut rows = stmt.query([]).unwrap();
                    while let Some(row) = rows.next().unwrap() {
                        let vals: Vec<_> = (0..cols)
                            .map(|i| match row.get_ref(i).unwrap() {
                                ValueRef::Null => Null,
                                ValueRef::Integer(n) => Int(n),
                                ValueRef::Text(s) => {
                                    Text(std::str::from_utf8(s).unwrap().to_owned())
                                }
                                ValueRef::Blob(b) => Bytes(b.to_vec()),
                                ValueRef::Real(_) => unreachable!(),
                            })
                            .collect();
                        if table == "note_heads" {
                            // Only feed vault-related purged fence keys to isolate vault checks from CAS.
                            if SpoolRow(&vals)
                                .text(const { col("note_heads", "lifecycle_state") })?
                                == "purged"
                            {
                                keys.domain_key(
                                    "vault_obs_note",
                                    &[
                                        SpoolRow(&vals)
                                            .text(const { col("note_heads", "space_id") })?,
                                        SpoolRow(&vals)
                                            .text(const { col("note_heads", "note_id") })?,
                                    ],
                                    &[],
                                    FORBIDDEN,
                                );
                            }
                            continue;
                        }
                        if table == "revision_purge_fences" {
                            continue;
                        }
                        keys.record_blob_owners(table, &vals, None)?;
                    }
                }
                Ok(())
            });
            assert_eq!(spool.is_ok(), valid, "PG spool {case}: {:?}", spool.err());
        };
        check(true, "valid vault tables with preserved incarnation");

        let purged_obs_sql = format!(
            "UPDATE vault_observations SET note_id='{}'",
            note_purged.as_str()
        );
        let cycle_id = FolderId::from_bytes([9; 16]);
        let cycle_ancestors = serde_json::to_string(&vec![cycle_id.clone(), cycle_id]).unwrap();
        let deep_obs_hash = blake3::hash(b"team/sub/guide.md").as_bytes().to_vec();
        let deep_obs_hex: String = deep_obs_hash.iter().map(|b| format!("{b:02X}")).collect();
        let obs_cycle_sql = format!(
            "UPDATE vault_observations SET rel_path='Team/Sub/Guide.md', path_key='team/sub/guide.md', path_key_blake3=X'{deep_obs_hex}', ancestors_json='{cycle_ancestors}'"
        );
        let deep_ho_hash = blake3::hash(b"team/sub/old.md").as_bytes().to_vec();
        let deep_ho_hex: String = deep_ho_hash.iter().map(|b| format!("{b:02X}")).collect();
        let ho_cycle_sql = format!(
            "UPDATE vault_handoffs SET rel_path='Team/Sub/Old.md', path_key='team/sub/old.md', path_key_blake3=X'{deep_ho_hex}', ancestors_json='{cycle_ancestors}'"
        );
        for (sql, case) in [
            (
                "UPDATE vault_bindings SET actor_id='not-a-principal'",
                "bad binding actor",
            ),
            (
                "UPDATE vault_observations SET path_key_blake3=zeroblob(32)",
                "forged observation path_key_blake3",
            ),
            (
                "UPDATE vault_observations SET rel_path='.abilities/a.md', path_key='.abilities/a.md'",
                "dot-prefixed observation path",
            ),
            (
                purged_obs_sql.as_str(),
                "observation referencing purged note",
            ),
            (
                "UPDATE vault_observations SET ancestors_json='[]'",
                "observation ancestors_json depth mismatch",
            ),
            (
                "UPDATE vault_observations SET ancestors_json='not-json'",
                "observation malformed ancestors_json",
            ),
            (
                obs_cycle_sql.as_str(),
                "observation duplicate FolderId cycle in ancestors_json",
            ),
            (
                "UPDATE vault_handoffs SET path_key_blake3=zeroblob(32)",
                "forged handoff path_key_blake3",
            ),
            (
                "UPDATE vault_handoffs SET successor_note_id='bad-note-id'",
                "invalid handoff successor_note_id",
            ),
            (
                "UPDATE vault_handoffs SET ancestors_json='[]'",
                "handoff ancestors_json depth mismatch",
            ),
            (
                "UPDATE vault_handoffs SET ancestors_json='not-json'",
                "handoff malformed ancestors_json",
            ),
            (
                ho_cycle_sql.as_str(),
                "handoff duplicate FolderId cycle in ancestors_json",
            ),
        ] {
            db.execute_batch("SAVEPOINT vcheck").unwrap();
            assert_eq!(db.execute(sql, []).unwrap(), 1);
            check(false, case);
            db.execute_batch("ROLLBACK TO vcheck; RELEASE vcheck")
                .unwrap();
        }
    }

    #[test]
    fn multi_event_create_folder_rejected_on_pg_spool() {
        use PostgresSpoolValue::{Bytes, Int, Null, Text};

        let result = Relations(BTreeMap::new()).verify(&Cancellation::default(), |keys| {
            keys.history_row(
                "change_commands",
                &[
                    Text("s".into()),
                    Bytes(vec![1; 16]),
                    Text("cmd1".into()),
                    Int(1),
                    Int(2),
                    Text("create_folder".into()),
                    Null,
                    Int(0),
                ],
            )?;
            Ok(())
        });
        assert!(
            result.is_err(),
            "multi-event create_folder must fail on PG spool"
        );
    }
}
