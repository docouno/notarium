//! As-of pages for a whole-Space export that exceeds the compact read cut.
//! Updates preserve only the first pre-image per cut. Removing the scoped CAS
//! hold also removes its cut and retained rows.

use std::{
    collections::{BTreeMap, HashMap},
    time::Instant,
};

use notarium_core::{
    auth::SpaceKind,
    classes::DocClass,
    ids::{FolderId, LeaseEpoch, PrincipalId},
    ports::{ContentJobKind, SpaceContext},
};
use serde::de::DeserializeOwned;
use sqlx::AssertSqlSafe;

use super::{
    capture::{
        ChatRow, SCHEMA_CARRIER, charge_path, chat_entry, chat_rows_select, insert_chat_header,
    },
    *,
};
use crate::{
    ClaimedContentJob,
    blobs::lock_and_check_space_tx,
    codec::{MAX_MSGPACK_DECODE_BYTES, doc_class_from_db},
    peers::{authorize_full_space_export, require_active_job_lease_tx},
    schema::archive_versions::{VERSIONED, Versioned},
    sql_exec::on_backend,
};

const PAGE: i64 = 256;
const PAGE_BUDGET: Duration = Duration::from_millis(45);
const TITLE_PAGE_BYTES: usize = 1024 * 1024;
const MAX_EXPORT_FOLDERS: usize = 200_000;

struct SchemaCarrier {
    duplicate_note_id: Option<String>,
    digest: ContentDigest,
}

#[derive(Clone)]
struct VersionedCut {
    hold: BackupId,
    scope: HistoryScope,
    seq: SpaceSeq,
    generation: u64,
    root: FolderId,
}

pub(super) async fn capture(
    store: &CanonicalStore,
    ctx: &SpaceContext,
    claim: &ClaimedContentJob,
    mut hold: ExportHold,
    encrypted: bool,
    budget: ExportBudget<'_>,
    after_registration: impl std::future::Future<Output = Result<(), PortError>>,
) -> Result<(ExportHold, ExportManifest), PortError> {
    let acquire = async |id| {
        let scope = ctx.scope().clone();
        let epoch = store
            .read_space_fast_or_pool(&scope.space_id, Some(&budget.limited(PAGE_BUDGET)?))
            .await?
            .active_epoch;
        store.inner.check_writer_epoch(&scope.space_id, epoch)?;
        let registration = budget.limited(PAGE_BUDGET)?;
        let deadline = CommandDeadline::start(&registration, "register_versioned_export");
        let auth = ctx.auth().clone();
        let claimant = claim.clone();
        let started = Instant::now();
        let inner = std::sync::Arc::clone(&store.inner);
        let (cut, space, current_schema) = store
            .with_standalone_command(
                scope.space_id.clone(),
                Some((&registration, deadline)),
                Ok,
                move |tx| {
                    Box::pin(async move {
                        register(&inner, tx, scope, epoch, &auth, &claimant, id).await
                    })
                },
            )
            .await?;
        let elapsed = started.elapsed();
        Ok::<_, PortError>((cut, space, current_schema, elapsed))
    };

    // Nothing has escaped to the reader. A timeout can race COMMIT, so
    // release the entire generation (including any shadows) before one
    // fresh registration. Never replay a command with an unknown outcome.
    let result = acquire(hold.id.clone()).await;
    let retry = matches!(&result, Ok((_, _, _, elapsed)) if *elapsed >= CUT_LIMIT)
        || matches!(result, Err(PortError::DeadlineExceeded(_)))
        || matches!(&result, Err(PortError::Internal(f)) if f.effect() == notarium_core::error::CommitEffect::Unknown);
    let (cut, space, current_schema, elapsed) = if retry {
        drop(result);
        budget.deadline.remaining(budget.call)?;
        hold.guard.release().await?;
        hold = ExportHold::acquire(store, ctx.scope(), budget).await?;
        acquire(hold.id.clone()).await?
    } else {
        result?
    };
    if elapsed >= CUT_LIMIT {
        return Err(invalid(ValidationReason::BudgetExceeded));
    }
    after_registration.await?;
    let folders = read_folders(store, budget, &cut).await?;
    let mut remaining = MAX_EXPORT_METADATA_BYTES;
    let mut files = read_notes(
        store,
        budget,
        &cut,
        &folders,
        current_schema.as_ref(),
        encrypted,
        &mut remaining,
    )
    .await?;
    read_chats(
        store,
        budget,
        &cut,
        &space,
        ctx.auth(),
        &mut files,
        &mut remaining,
    )
    .await?;
    Ok((hold, (cut.seq, cut.generation, files, elapsed)))
}

async fn register(
    inner: &crate::runtime::CanonicalInner,
    tx: &mut BackendConn<'_>,
    scope: HistoryScope,
    epoch: LeaseEpoch,
    auth: &notarium_core::auth::EngineAuthContext,
    claim: &ClaimedContentJob,
    hold: BackupId,
) -> Result<(VersionedCut, crate::SpaceRecord, Option<SchemaCarrier>), PortError> {
    let space = lock_and_check_space_tx(inner, tx, &scope, epoch).await?;
    authorize_job_write_for_export(auth, &space)?;
    authorize_full_space_export(auth, &space.space)?;
    let (job, _, erased, _) = require_active_job_lease_tx(
        tx,
        &scope,
        &claim.job.id,
        &claim.lease_owner,
        claim.job.lease,
    )
    .await?;
    if erased
        || !matches!((job.kind, &claim.job.kind),
        (ContentJobKind::ExportSpace { encrypted }, ContentJobKind::ExportSpace { encrypted: requested }) if encrypted == *requested)
    {
        return Err(DomainError::ResourceNotFound.into());
    }
    let generation = privacy_generation_tx(tx, &scope.space_id).await?;
    // A replacement may commit as soon as we release the Space lock.
    let schema = read_schema(tx, &scope).await?;
    const INSERT: &str =
        "INSERT INTO archive_export_cuts(backup_id,space_id,cutoff_seq) VALUES($1,$2,$3)";
    on_backend!(tx, |conn| {
        sqlx::query(INSERT)
            .bind(hold.as_str())
            .bind(scope.space_id.as_str())
            .bind(space.last_seq.get() as i64)
            .execute(&mut **conn)
            .await
            .map(|_| ())
    })
    .map_err(sql_error)?;
    Ok((
        VersionedCut {
            hold,
            scope,
            seq: space.last_seq,
            generation,
            root: space.root_folder_id.clone(),
        },
        space,
        schema,
    ))
}

async fn check_cut(tx: &mut BackendConn<'_>, cut: &VersionedCut) -> Result<(), PortError> {
    const EXISTS: &str = "SELECT EXISTS(
        SELECT 1 FROM archive_export_cuts c JOIN backup_holds h
           ON h.space_id=c.space_id AND h.backup_id=c.backup_id
        JOIN spaces s ON s.space_id=c.space_id AND s.history_incarnation=h.history_incarnation
        LEFT JOIN archive_privacy p ON p.space_id=c.space_id
        WHERE c.backup_id=$1 AND c.space_id=$2 AND c.cutoff_seq=$3 AND COALESCE(p.generation,0)=$4
        AND s.history_incarnation=$5 AND s.lifecycle_state='active')";
    let current: bool = on_backend!(tx, |conn| {
        sqlx::query_scalar(EXISTS)
            .bind(cut.hold.as_str())
            .bind(cut.scope.space_id.as_str())
            .bind(cut.seq.get() as i64)
            .bind(cut.generation as i64)
            .bind(cut.scope.incarnation.as_bytes().as_slice())
            .fetch_one(&mut **conn)
            .await
    })
    .map_err(sql_error)?;
    if current {
        Ok(())
    } else {
        Err(DomainError::ResourceNotFound.into())
    }
}

fn page_sql(spec: &Versioned, pg: bool) -> String {
    // An ordered, single-key range keeps PostgreSQL on (space_id, key)
    // even before ANALYZE. An equality probe can pick a sibling index and
    // filter every row in the space once per key in a fresh database.
    let as_of = |old: &str, live: &str| {
        format!(
            "COALESCE(
                (SELECT {old} FROM archive_export_shadows old WHERE old.space_id=$1
                  AND old.backup_id=$3 AND old.entity_kind='{kind}' AND old.entity_id=k.id),
                (SELECT {live} FROM {table} live WHERE live.space_id=$1
                  AND live.{key}>=k.id AND live.{key}<=k.id AND live.created_seq<=$2
                  ORDER BY live.{key} LIMIT 1))",
            key = spec.key,
            table = spec.table,
            kind = spec.kind,
        )
    };
    let payload = as_of("old.payload", &spec.payload("live", pg));
    let (page, payload, title) = if spec.kind == "thread" {
        // A hidden pre-image must win over a visible live row. Resolve the
        // boolean at the cut before measuring or fetching either title.
        let old = if pg {
            "old.payload::json"
        } else {
            "old.payload"
        };
        let visible = as_of(
            &format!("{old}->>0=$6 OR {old}->>1='space_group'"),
            "live.owner_id=$6 OR live.kind='space_group'",
        );
        let length = as_of("octet_length(old.thread_title)", "octet_length(live.title)");
        let title = as_of("old.thread_title", "live.title");
        // NULL sizes advance the cursor without consuming title bytes. Allow
        // the first nonempty visible title even if it exceeds the page limit.
        (
            format!(
                "(WITH sizes AS MATERIALIZED (
                    SELECT k.id, CASE WHEN {visible} THEN {length} END AS bytes FROM keys k
                  )
                  SELECT id, bytes FROM (
                    SELECT id, bytes, SUM(COALESCE(bytes,0)) OVER (ORDER BY id) AS total FROM sizes
                  ) measured WHERE total <= {TITLE_PAGE_BYTES} OR total = bytes)"
            ),
            format!("CASE WHEN k.bytes IS NOT NULL THEN {payload} END"),
            format!("CASE WHEN k.bytes <= {MAX_MSGPACK_DECODE_BYTES} THEN {title} END"),
        )
    } else {
        (
            "keys".to_string(),
            payload,
            "CAST(NULL AS TEXT)".to_string(),
        )
    };
    format!(
        "WITH keys(id) AS MATERIALIZED (
            SELECT id FROM (SELECT {key} AS id FROM {table}
              WHERE space_id=$1 AND {key}>$4 AND {key}<=$5 ORDER BY {key} LIMIT {PAGE}) live_keys
            UNION
            SELECT id FROM (SELECT entity_id AS id FROM archive_export_shadows
              WHERE space_id=$1 AND backup_id=$3 AND entity_kind='{kind}'
                AND entity_id>$4 AND entity_id<=$5 ORDER BY entity_id LIMIT {PAGE}) shadow_keys
            ORDER BY id LIMIT {PAGE}
         )
         SELECT k.id, {payload}, {title} FROM {page} k ORDER BY k.id",
        key = spec.key,
        table = spec.table,
        kind = spec.kind,
    )
}

#[cfg(test)]
#[test]
fn title_pages_count_raw_bytes_at_the_cut_and_advance_past_a_large_title() {
    use rusqlite::{Connection, named_params, params};

    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(crate::schema::SQLITE_BASELINE_DDL)
        .unwrap();
    db.execute_batch(
        "PRAGMA foreign_keys=OFF; INSERT INTO archive_export_cuts VALUES ('cut','s',1);",
    )
    .unwrap();
    let half = TITLE_PAGE_BYTES / 2;
    for (id, owner, kind, bytes) in [
        ("a", "owner", "personal", half),
        ("a1", "peer", "personal", TITLE_PAGE_BYTES + 1),
        ("a2", "keeper", "keeper_log", TITLE_PAGE_BYTES + 1),
        ("b", "peer", "space_group", half),
        ("c", "owner", "personal", 1),
        ("d", "owner", "personal", 4 * half),
        ("e", "peer", "space_group", 3),
    ] {
        db.execute(
            "INSERT INTO chat_threads(space_id,history_incarnation,thread_id,kind,owner_id,title,
              head_leaf_seq,head_rev_id,next_entry_seq,ext_space_tainted_mask,created_seq,updated_seq,
              created_at_sec,created_at_nsec,updated_at_sec,updated_at_nsec)
             VALUES ('s',zeroblob(16),?1,?2,?3,?4,0,'r',1,0,1,1,0,0,0,0)",
            params![id, kind, owner, "\u{1}".repeat(bytes)],
        ).unwrap();
    }
    db.execute_batch(
        "UPDATE chat_threads SET title='short' WHERE thread_id IN ('a','a1','b','d');
         DELETE FROM chat_threads WHERE thread_id='d';",
    )
    .unwrap();
    let spec = VERSIONED.iter().find(|spec| spec.kind == "thread").unwrap();
    let mut statement = db.prepare(&page_sql(spec, false)).unwrap();
    let mut page = |after: &str| {
        statement
            .query_map(
                named_params! {
                    "$1": "s", "$2": 1, "$3": "cut", "$4": after, "$5": "e", "$6": "owner"
                },
                |row| {
                    let payload = row.get::<_, Option<String>>(1)?;
                    let title = row.get::<_, Option<String>>(2)?;
                    assert_eq!(payload.is_some(), title.is_some());
                    assert!(payload.is_none_or(|value| value.len() < 1024));
                    Ok(title.map(|value| value.len()))
                },
            )
            .unwrap()
            .collect::<Result<Vec<_>, _>>()
            .unwrap()
    };
    assert_eq!(page(""), [Some(half), None, None, Some(half)]);
    assert_eq!(page("b"), [Some(1)]);
    assert_eq!(page("c"), [Some(4 * half)]);
    assert_eq!(page("d"), [Some(3)]);
}

#[cfg(test)]
#[test]
fn archive_pages_bound_shadow_work_and_advance_across_post_cut_keys() {
    use rusqlite::{Connection, StatementStatus, named_params};

    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(
        "CREATE TABLE heads(space_id TEXT, id TEXT, created_seq INTEGER, body TEXT, PRIMARY KEY(space_id,id));
         CREATE TABLE archive_export_shadows(backup_id TEXT, space_id TEXT, entity_kind TEXT,
           entity_id TEXT, payload TEXT, PRIMARY KEY(backup_id,space_id,entity_kind,entity_id));
         WITH RECURSIVE gen(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM gen WHERE i<32000)
         INSERT INTO heads SELECT 's',printf('k%05d',i),1,'current' FROM gen;
         INSERT INTO archive_export_shadows SELECT 'cut','s','test',id,json_array('previous') FROM heads;
         WITH RECURSIVE gen(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM gen WHERE i<256)
         INSERT INTO heads SELECT 'other',printf('p%05d',i),2,'post-cut' FROM gen;
         INSERT INTO heads VALUES ('other','q',1,'retained'), ('other','z2',2,'past the bound');
         INSERT INTO archive_export_shadows VALUES ('cut','other','test','r',json_array('removed'));",
    ).unwrap();
    db.execute_batch("ANALYZE").unwrap();
    let spec = Versioned {
        table: "heads",
        kind: "test",
        key: "id",
        values: &["body"],
    };
    let sql = page_sql(&spec, false);
    let read = |space: &str, after: &str| {
        let mut page = db.prepare(&sql).unwrap();
        let rows: Vec<(String, Option<String>)> = page
            .query_map(
                named_params! {"$1": space, "$2": 1, "$3": "cut", "$4": after, "$5": "z"},
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert!(page.get_status(StatementStatus::VmStep) < 25_000);
        rows
    };
    let shadowed = read("s", "");
    assert_eq!(shadowed.len(), PAGE as usize);
    assert!(
        shadowed
            .iter()
            .all(|(_, value)| value.as_deref() == Some("[\"previous\"]"))
    );
    let post_cut = read("other", "");
    assert_eq!(post_cut.len(), PAGE as usize);
    assert!(post_cut.iter().all(|(_, value)| value.is_none()));
    assert_eq!(
        read("other", &post_cut.last().unwrap().0),
        [
            ("q".into(), Some("[\"retained\"]".into())),
            ("r".into(), Some("[\"removed\"]".into())),
        ]
    );
}

// Bound the scan against concurrent appends. If a live key at the boundary
// changes or disappears after this read, its pre-image retains the same key.
async fn last_key(
    tx: &mut BackendConn<'_>,
    cut: &VersionedCut,
    spec: &Versioned,
) -> Result<Option<String>, PortError> {
    let sql = format!(
        "SELECT id FROM (
            SELECT id FROM (SELECT {key} AS id FROM {table} WHERE space_id=$1
              ORDER BY {key} DESC LIMIT 1) live_tip
            UNION ALL
            SELECT id FROM (SELECT entity_id AS id FROM archive_export_shadows
              WHERE space_id=$1 AND backup_id=$2 AND entity_kind='{kind}'
              ORDER BY entity_id DESC LIMIT 1) shadow_tip
        ) tips ORDER BY id DESC LIMIT 1",
        key = spec.key,
        table = spec.table,
        kind = spec.kind,
    );
    on_backend!(tx, |conn| {
        sqlx::query_scalar(AssertSqlSafe(sql))
            .bind(cut.scope.space_id.as_str())
            .bind(cut.hold.as_str())
            .fetch_optional(&mut **conn)
            .await
    })
    .map_err(sql_error)
}

// Nothing is emitted until the read transaction completes. A short snapshot
// timeout can discard the whole page and reopen it once at the same cursor.
// Each attempt checks the retained cut inside its own bounded transaction.
async fn read_page<T, F>(
    store: &CanonicalStore,
    budget: ExportBudget<'_>,
    read: F,
) -> Result<T, PortError>
where
    F: Clone
        + for<'c> FnOnce(&'c mut BackendConn<'_>) -> crate::BoxFuture<'c, Result<T, PortError>>,
{
    let page = budget.limited(PAGE_BUDGET)?;
    let result = store.with_read_tx_budget(Some(&page), read.clone()).await;
    if matches!(result, Err(PortError::DeadlineExceeded(_))) && page.remaining == PAGE_BUDGET {
        let retry = budget.limited(PAGE_BUDGET)?;
        return store.with_read_tx_budget(Some(&retry), read).await;
    }
    result
}

async fn visit_pages<T: DeserializeOwned>(
    store: &CanonicalStore,
    budget: ExportBudget<'_>,
    cut: &VersionedCut,
    kind: &str,
    caller: Option<&PrincipalId>,
    mut visit: impl FnMut(String, T, Option<String>) -> Result<(), PortError>,
) -> Result<(), PortError> {
    let spec = VERSIONED
        .iter()
        .find(|spec| spec.kind == kind)
        .ok_or_else(|| invalid(ValidationReason::InvalidState))?;
    type PageRow = (String, Option<String>, Option<String>);
    let mut after = String::new();
    let mut last = None;
    loop {
        let from = after.clone();
        let upper = last.clone();
        let cut = cut.clone();
        let caller = caller.cloned();
        let (bound, rows) = read_page(store, budget, move |tx| {
            Box::pin(async move {
                check_cut(tx, &cut).await?;
                let limit = match upper {
                    Some(key) => Some(key),
                    None => last_key(tx, &cut, spec).await?,
                };
                let Some(limit) = limit else {
                    return Ok((None, Vec::new()));
                };
                // Read at most one page of raw keys from each peer index. Apply the
                // as-of filter after choosing which keys this page visits.
                let select = page_sql(spec, tx.is_postgres());
                let rows = on_backend!(tx, |conn| {
                    let mut query = sqlx::query_as::<_, PageRow>(AssertSqlSafe(select))
                        .bind(cut.scope.space_id.as_str())
                        .bind(cut.seq.get() as i64)
                        .bind(cut.hold.as_str())
                        .bind(from)
                        .bind(&limit);
                    if let Some(caller) = &caller {
                        query = query.bind(caller.as_str());
                    }
                    query.fetch_all(&mut **conn).await
                })
                .map_err(sql_error)?;
                Ok((Some(limit), rows))
            })
        })
        .await?;
        let Some((last_visited, _, _)) = rows.last() else {
            return Ok(());
        };
        after.clone_from(last_visited);
        last = bound;
        for (id, row, title) in rows {
            let Some(row) = row else {
                continue;
            };
            let value =
                serde_json::from_str(&row).map_err(|_| invalid(ValidationReason::InvalidState))?;
            visit(id, value, title)?;
        }
        if last.as_ref() == Some(&after) {
            return Ok(());
        }
    }
}

type FolderRow = (Option<String>, i64, String, String);

async fn read_folders(
    store: &CanonicalStore,
    budget: ExportBudget<'_>,
    cut: &VersionedCut,
) -> Result<HashMap<String, FolderRow>, PortError> {
    let mut folders = HashMap::new();
    visit_pages(store, budget, cut, "folder", None, |id, row, _| {
        if folders.len() >= MAX_EXPORT_FOLDERS {
            return Err(invalid(ValidationReason::BudgetExceeded));
        }
        folders.insert(id, row);
        Ok(())
    })
    .await?;
    Ok(folders)
}

fn folder_path(
    folders: &HashMap<String, FolderRow>,
    folder: &str,
    root: &FolderId,
) -> Result<Option<String>, PortError> {
    let mut names = Vec::new();
    let mut next = folder;
    for _ in 0..=crate::domain::common::MAX_FOLDER_DEPTH {
        let (parent, is_root, slug, lifecycle) = folders
            .get(next)
            .ok_or_else(|| invalid(ValidationReason::InvalidState))?;
        if lifecycle != "active" {
            return Ok(None);
        }
        match parent {
            None if *is_root == 1 && next == root.as_str() => {
                names.reverse();
                let mut path = names.join("/");
                if !path.is_empty() {
                    path.push('/');
                }
                return Ok(Some(path));
            }
            Some(parent) if *is_root == 0 => {
                names.push(slug.as_str());
                next = parent;
            }
            _ => break,
        }
    }
    Err(invalid(ValidationReason::InvalidArchive))
}

async fn read_schema(
    tx: &mut BackendConn<'_>,
    scope: &HistoryScope,
) -> Result<Option<SchemaCarrier>, PortError> {
    let row: Option<(Option<String>, Option<Vec<u8>>)> = on_backend!(tx, |conn| {
        sqlx::query_as(SCHEMA_CARRIER)
            .bind(scope.space_id.as_str())
            .bind(scope.incarnation.as_bytes().as_slice())
            .fetch_optional(&mut **conn)
            .await
    })
    .map_err(sql_error)?;
    let Some((duplicate_note_id, bytes)) = row else {
        return Ok(None);
    };
    Ok(Some(SchemaCarrier {
        duplicate_note_id,
        digest: digest(bytes.ok_or_else(|| invalid(ValidationReason::InvalidDigest))?)?,
    }))
}

type NoteRow = (String, String, String, Option<String>, String);

async fn read_notes(
    store: &CanonicalStore,
    budget: ExportBudget<'_>,
    cut: &VersionedCut,
    folders: &HashMap<String, FolderRow>,
    schema: Option<&SchemaCarrier>,
    encrypted: bool,
    remaining: &mut usize,
) -> Result<Vec<ExportEntry>, PortError> {
    let mut result = Vec::new();
    if let Some(schema) = schema {
        charge_path(remaining, SCHEMA_PATH)?;
        result.push(ExportEntry {
            path: SCHEMA_PATH.into(),
            data: ExportData::Blob(schema.digest),
        });
    }
    let duplicate_note_id = schema.and_then(|s| s.duplicate_note_id.as_ref());
    let mut cached_paths = HashMap::new();
    let mut cached_bytes = MAX_EXPORT_METADATA_BYTES;
    visit_pages::<NoteRow>(
        store,
        budget,
        cut,
        "note",
        None,
        |id, (folder, name, class, hash, lifecycle), _| {
            if lifecycle != "active" {
                return Ok(());
            }
            let path = match cached_paths.entry(folder) {
                std::collections::hash_map::Entry::Occupied(path) => path.into_mut(),
                std::collections::hash_map::Entry::Vacant(path) => {
                    let resolved = folder_path(folders, path.key(), &cut.root)?;
                    if let Some(path) = &resolved {
                        charge_path(&mut cached_bytes, path)?;
                    }
                    path.insert(resolved)
                }
            };
            let Some(path) = path else {
                return Ok(());
            };
            if doc_class_from_db(&class)? == DocClass::EncryptedNote && !encrypted {
                return Err(invalid(ValidationReason::ClassEgressForbidden));
            }
            let hash = hex::decode(hash.ok_or_else(|| invalid(ValidationReason::InvalidDigest))?)
                .map_err(|_| invalid(ValidationReason::InvalidDigest))?;
            let hash = digest(hash)?;
            if duplicate_note_id == Some(&id) {
                return Ok(());
            }
            if result.len() >= budget.max_files as usize {
                return Err(invalid(ValidationReason::BudgetExceeded));
            }
            let path = format!("{path}{name}.md");
            charge_path(remaining, &path)?;
            result.push(ExportEntry {
                path,
                data: ExportData::Blob(hash),
            });
            Ok(())
        },
    )
    .await?;
    Ok(result)
}

async fn read_chats(
    store: &CanonicalStore,
    budget: ExportBudget<'_>,
    cut: &VersionedCut,
    space: &crate::SpaceRecord,
    auth: &notarium_core::auth::EngineAuthContext,
    files: &mut Vec<ExportEntry>,
    remaining: &mut usize,
) -> Result<(), PortError> {
    type Head = (String, String, Option<String>, i64, i64, i64);
    let mut chats = BTreeMap::new();
    let limit = budget.max_files - files.len() as i64;
    visit_pages::<Head>(
        store,
        budget,
        cut,
        "thread",
        Some(auth.principal()),
        |id, (owner, kind, project, taint, head, next), title| {
            // Recheck the decoded header before charging export budgets.
            if kind != "space_group" && owner != auth.principal().as_str() {
                return Ok(());
            }
            let title = title.ok_or_else(|| invalid(ValidationReason::InvalidState))?;
            insert_chat_header(
                space,
                auth,
                limit,
                remaining,
                &mut chats,
                (id, owner, kind, title, project, taint, head, next),
            )
        },
    )
    .await?;
    files.extend(chats.into_iter().map(|(thread, chat)| ExportEntry {
        path: format!("chats/{thread}.jsonl"),
        data: ExportData::PagedChat(
            chat.header,
            VersionedChatEntries {
                cut: cut.clone(),
                space_kind: space.space.kind,
                thread,
                next_entry_seq: chat.next_entry_seq,
            },
        ),
    }));
    Ok(())
}

/// Reads one thread at a published export cut. The provider retains no SQL
/// transaction while the consumer writes or compresses the returned page.
pub struct VersionedChatEntries {
    cut: VersionedCut,
    space_kind: SpaceKind,
    thread: String,
    next_entry_seq: i64,
}

// A fork can move the selected leaf behind other exported branches. The
// allocator's high-water mark bounds all branches, including the final page.
const CHAT_PAGE: &str = chat_rows_select!(
    "",
    "AND e.thread_id=$2 AND e.entry_seq>$3 AND e.entry_seq<$4 AND e.created_space_seq<=$5
     ORDER BY e.entry_seq LIMIT $6"
);

#[cfg(test)]
#[test]
fn empty_chat_page_does_not_scan_post_cut_appends() {
    use rusqlite::{Connection, StatementStatus, params};

    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(crate::schema::SQLITE_BASELINE_DDL)
        .unwrap();
    db.execute_batch(
        "PRAGMA foreign_keys=OFF;
         WITH RECURSIVE seq(i) AS (VALUES(1) UNION ALL SELECT i+1 FROM seq WHERE i<10000)
         INSERT INTO chat_entries(space_id,thread_id,entry_seq,revision_id,kind,author_id,
           inline_text,referenced_notes_json,ext_space_tainted,human_origin,is_chain_node,branch_depth,created_space_seq)
         SELECT 's','t',i,'r','human','a','text','[]',0,1,1,0,i FROM seq;",
    )
    .unwrap();
    for analyzed in [false, true] {
        if analyzed {
            db.execute_batch("ANALYZE").unwrap();
        }
        let mut query = db.prepare(CHAT_PAGE).unwrap();
        assert!(!query.exists(params!["s", "t", 1, 2, 1, PAGE]).unwrap());
        let steps = query.get_status(StatementStatus::VmStep);
        assert!(steps < 1_000, "{steps} steps with analyzed={analyzed}");
    }
}

impl VersionedChatEntries {
    pub async fn page(
        &self,
        store: &CanonicalStore,
        budget: &CallBudget,
        after: u64,
    ) -> Result<Vec<ExportChatEntry>, PortError> {
        let after = i64::try_from(after).map_err(|_| invalid(ValidationReason::InvalidRange))?;
        let cut = self.cut.clone();
        let thread = self.thread.clone();
        let next_entry_seq = self.next_entry_seq;
        let space_kind = self.space_kind;
        let budget = ExportBudget::start(budget, "archive_export_chat_page");
        read_page(store, budget, move |tx| {
            Box::pin(async move {
                check_cut(tx, &cut).await?;
                let rows = on_backend!(tx, |conn| {
                    sqlx::query_as::<_, ChatRow>(CHAT_PAGE)
                        .bind(cut.scope.space_id.as_str())
                        .bind(thread)
                        .bind(after)
                        .bind(next_entry_seq)
                        .bind(cut.seq.get() as i64)
                        .bind(PAGE)
                        .fetch_all(&mut **conn)
                        .await
                })
                .map_err(sql_error)?;
                rows.into_iter()
                    .map(|row| chat_entry(row, space_kind))
                    .collect()
            })
        })
        .await
    }
}
