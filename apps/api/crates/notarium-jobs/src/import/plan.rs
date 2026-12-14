use std::{
    path::{Path, PathBuf},
    sync::Arc,
};

use notarium_canonical::{
    CanonicalStore,
    peers::archive_import::{
        ImportParent, ImportPathCheck, PlannedImportFolder, PlannedImportNote,
    },
};
use notarium_core::{
    DomainError,
    classes::DocClass,
    error::{PortError, ValidationReason},
    ids::{ContentDigest, FolderId, JobId, NoteId},
    model::HistoryScope,
    ports::{Cancellation, CreateNote},
};
use rusqlite::{Connection, OpenFlags, OptionalExtension, params};

use super::{
    PLAN_VERSION, PreflightError, check_cancelled, invalid, open_plan_writer, plan_error, sync_plan,
};
use crate::{ArchiveStorage, artifacts::ScratchDirectory, worker::JobExecution};

const MAX_BATCH_NOTES: usize = 200;
const MAX_BATCH_BYTES: usize = 32 * 1024 * 1024;

struct Placement {
    ordinal: u64,
    path_key: String,
    entry_path: String,
    slug: String,
    id: String,
    existing_folder: Option<FolderId>,
    parent: ImportParent,
    new_ancestors: bool,
    class: Option<DocClass>,
}

pub(crate) enum ImportBatch {
    Folder(PlannedImportFolder),
    Notes(Vec<PlannedImportNote>),
}

/// Resolve already-existing directories before sealing. A new ancestor can
/// have no preexisting descendants, so only existing paths require a read.
pub(crate) async fn bind_paths(
    store: &CanonicalStore,
    job: &JobExecution,
    scratch: &Arc<ScratchDirectory>,
    path: PathBuf,
    root: FolderId,
) -> Result<Result<u64, PreflightError>, PortError> {
    let mut ctx = job.authorize().await?;
    let preflight = match store.import_preflight(&ctx).await {
        Ok(preflight) => Arc::new(preflight),
        Err(err) => return Ok(Err(PreflightError::from(err))),
    };
    let (mut db, entries) = scratch
        .run(job.io(), {
            let path = path.clone();
            move |_, _| {
                let db = open_plan(&path, true)?;
                let count: i64 = db
                    .query_row("SELECT count(*) FROM plan_order", [], |row| row.get(0))
                    .map_err(plan_error)?;
                Ok((db, count as u64))
            }
        })
        .await?;
    let mut ordinal = 1;
    let mut refresh_after = MAX_BATCH_NOTES;
    while ordinal <= entries {
        // Keep the authorization interval across shorter reads split by folders.
        if refresh_after == 0 {
            ctx = job.authorize().await?;
            refresh_after = MAX_BATCH_NOTES;
        }
        let (connection, page) = scratch
            .run(job.io(), {
                let root = root.clone();
                let preflight = preflight.clone();
                move |_, cancellation| {
                    let mut page = Vec::new();
                    let mut remaining = MAX_BATCH_BYTES;
                    for current in ordinal..=entries.min(ordinal + refresh_after as u64 - 1) {
                        let placement = placement(&db, &root, current, cancellation)?
                            .ok_or_else(|| invalid(ValidationReason::InvalidState))?;
                        // Retain paths only. Validate and drop one carrier at a time.
                        let checked = if let Some(class) = placement.class {
                            let note = read_note(&db, &placement, class)?;
                            remaining = remaining.saturating_sub(note.carrier.len());
                            preflight.validate_note(&note, &placement.parent)
                        } else {
                            Ok(())
                        };
                        // Resolve a folder before reading its descendants and their parent IDs.
                        let stop = placement.class.is_none() || checked.is_err() || remaining == 0;
                        page.push((placement, checked));
                        if stop {
                            break;
                        }
                    }
                    Ok((db, page))
                }
            })
            .await?;
        db = connection;
        refresh_after -= page.len();
        let space_grant = &ctx.auth().spaces()[&ctx.scope().space_id];
        let mut check_indices = Vec::new();
        let mut checks = Vec::new();
        for (idx, (placement, checked)) in page.iter().enumerate() {
            if let Err(err) = checked {
                return Ok(Err(PreflightError::at(err.clone(), &placement.entry_path)));
            }
            let class = placement.class.unwrap_or(DocClass::UserDoc);
            if !space_grant.write_classes.contains(&class) {
                return Ok(Err(PreflightError::at(
                    DomainError::SpaceReadOnly.into(),
                    &placement.entry_path,
                )));
            }
            if !placement.new_ancestors {
                check_indices.push(idx);
                checks.push(ImportPathCheck {
                    parent: placement.parent.clone(),
                    slug: placement.slug.clone(),
                    class: placement.class,
                });
            }
        }
        if !checks.is_empty() {
            let outcomes = match store.inspect_import_paths(&ctx, &checks).await {
                Ok(outcomes) => outcomes,
                Err(err) => return Ok(Err(PreflightError::from(err))),
            };
            let mut updates: Vec<(String, FolderId)> = Vec::new();
            for (pos, outcome) in outcomes.into_iter().enumerate() {
                let placement = &page[check_indices[pos]].0;
                match outcome {
                    Ok(Some(id)) => updates.push((placement.path_key.clone(), id)),
                    Ok(None) => {}
                    Err(err) => return Ok(Err(PreflightError::at(err, &placement.entry_path))),
                }
            }
            if !updates.is_empty() {
                db = scratch
                    .run(job.io(), move |_, _| {
                        let tx = db.transaction().map_err(plan_error)?;
                        {
                            let mut stmt = tx
                                .prepare_cached(
                                    "UPDATE entries SET resolved_folder=?1 WHERE key=?2",
                                )
                                .map_err(plan_error)?;
                            for (key, id) in updates {
                                stmt.execute(params![id.as_str(), key])
                                    .map_err(plan_error)?;
                            }
                        }
                        tx.commit().map_err(plan_error)?;
                        Ok(db)
                    })
                    .await?;
            }
        }
        ordinal += page.len() as u64;
        tokio::task::yield_now().await;
    }
    scratch
        .run(job.io(), move |_, _| {
            db.close().map_err(|(_, error)| plan_error(error))?;
            sync_plan(&path)
        })
        .await?;
    Ok(Ok(entries))
}

pub(crate) fn validate_plan(
    path: &Path,
    scope: &HistoryScope,
    job: &JobId,
    source_digest: ContentDigest,
    entries: u64,
) -> Result<(), PortError> {
    let db = open_plan(path, false)?;
    let identity: (String, Vec<u8>, String, Vec<u8>) = db
        .query_row(
            "SELECT space, history, job, source_digest FROM plan WHERE singleton=1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .map_err(plan_error)?;
    let units: i64 = db
        .query_row("SELECT count(*) FROM plan_order", [], |row| row.get(0))
        .map_err(plan_error)?;
    if identity.0 != scope.space_id.as_str()
        || identity.1 != scope.incarnation.as_bytes()
        || identity.2 != job.as_str()
        || identity.3 != source_digest.as_bytes()
        || units as u64 != entries
    {
        return Err(invalid(ValidationReason::InvalidDigest));
    }
    Ok(())
}

pub(crate) fn read_batch(
    path: &Path,
    root: &FolderId,
    ordinal: u64,
    cancellation: &Cancellation,
) -> Result<Option<ImportBatch>, PortError> {
    check_cancelled(cancellation)?;
    let db = open_plan(path, false)?;
    collect_batch(&db, root, ordinal, cancellation)
}

pub(super) fn collect_batch(
    db: &Connection,
    root: &FolderId,
    ordinal: u64,
    cancellation: &Cancellation,
) -> Result<Option<ImportBatch>, PortError> {
    let mut notes = Vec::new();
    let mut remaining = MAX_BATCH_BYTES;
    for current in ordinal..ordinal + MAX_BATCH_NOTES as u64 {
        let Some(placement) = placement(db, root, current, cancellation)? else {
            break;
        };
        let Some(class) = placement.class else {
            if !notes.is_empty() {
                break;
            }
            let (id, reuse) = match placement.existing_folder {
                Some(id) => (id, true),
                None => (FolderId::parse(&placement.id)?, false),
            };
            return Ok(Some(ImportBatch::Folder(PlannedImportFolder {
                ordinal: placement.ordinal,
                parent: placement.parent,
                id,
                slug: placement.slug,
                reuse,
            })));
        };
        let len: i64 = db
            .query_row(
                "SELECT length(CAST(carrier AS BLOB)) FROM entries WHERE key=?1",
                [&placement.path_key],
                |row| row.get(0),
            )
            .map_err(plan_error)?;
        if len < 0 || len as usize > MAX_BATCH_BYTES {
            return Err(invalid(ValidationReason::BudgetExceeded));
        }
        if len as usize > remaining {
            break;
        }
        remaining -= len as usize;
        check_cancelled(cancellation)?;
        let note = read_note(db, &placement, class)?;
        notes.push(PlannedImportNote {
            ordinal: current,
            parent: placement.parent,
            note,
        });
    }
    Ok((!notes.is_empty()).then_some(ImportBatch::Notes(notes)))
}

fn read_note(
    db: &Connection,
    placement: &Placement,
    class: DocClass,
) -> Result<CreateNote, PortError> {
    let (carrier, digest): (String, Vec<u8>) = db
        .prepare_cached("SELECT carrier, final_digest FROM entries WHERE key=?1")
        .map_err(plan_error)?
        .query_row([&placement.path_key], |row| Ok((row.get(0)?, row.get(1)?)))
        .map_err(plan_error)?;
    if notarium_syntax::content_digest(&carrier)
        .as_bytes()
        .as_slice()
        != digest
    {
        return Err(invalid(ValidationReason::InvalidDigest));
    }
    Ok(CreateNote {
        note: NoteId::parse(&placement.id)?,
        parent: Some(placement.parent.folder().clone()),
        slug: placement.slug.clone(),
        class,
        carrier,
        folder_page: false,
    })
}

fn open_plan(path: &Path, write: bool) -> Result<Connection, PortError> {
    let db = if write {
        open_plan_writer(path, ArchiveStorage::plan_limit())?
    } else {
        Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).map_err(plan_error)?
    };
    let version: u32 = db
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .map_err(plan_error)?;
    if version != PLAN_VERSION {
        return Err(invalid(ValidationReason::UnsupportedContainer));
    }
    db.pragma_update(None, "cache_size", -4096i64)
        .map_err(plan_error)?;
    db.pragma_update(None, "trusted_schema", false)
        .map_err(plan_error)?;
    Ok(db)
}

fn placement(
    db: &Connection,
    root: &FolderId,
    ordinal: u64,
    cancellation: &Cancellation,
) -> Result<Option<Placement>, PortError> {
    check_cancelled(cancellation)?;
    let row = db
        .prepare_cached(
            "SELECT e.key, e.parent, e.slug, e.id, e.resolved_folder, e.class, e.path
         FROM plan_order p JOIN entries e ON e.key=p.key WHERE p.ordinal=?1",
        )
        .map_err(plan_error)?
        .query_row([ordinal as i64], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, String>(6)?,
            ))
        })
        .optional()
        .map_err(plan_error)?;
    let Some((path_key, mut parent, slug, id, existing, class, entry_path)) = row else {
        return Ok(None);
    };
    let mut ancestors = Vec::new();
    let mut new_ancestors = false;
    let mut query = db
        .prepare_cached(
            "SELECT parent, slug, id, resolved_folder FROM entries WHERE key=?1 AND class IS NULL",
        )
        .map_err(plan_error)?;
    while !parent.is_empty() {
        check_cancelled(cancellation)?;
        if ancestors.len() == 64 {
            return Err(invalid(ValidationReason::InvalidArchive));
        }
        let (prefix, part, id, reused) = query
            .query_row([parent], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, Option<String>>(3)?,
                ))
            })
            .map_err(plan_error)?;
        new_ancestors |= reused.is_none();
        let id = FolderId::parse(reused.as_deref().unwrap_or(&id))?;
        ancestors.push((part, id));
        parent = prefix;
    }
    ancestors.reverse();
    let class = class
        .as_deref()
        .map(notarium_canonical::codec::doc_class_from_db)
        .transpose()?;
    Ok(Some(Placement {
        ordinal,
        path_key,
        entry_path,
        slug,
        id,
        parent: ImportParent {
            root: root.clone(),
            ancestors,
        },
        existing_folder: existing.as_deref().map(FolderId::parse).transpose()?,
        new_ancestors,
        class,
    }))
}
