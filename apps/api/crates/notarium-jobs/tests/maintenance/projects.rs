//! Both engines must reject edited project facts before installing a paired archive.
use super::{
    ability_history::{disposition, mutation},
    revision_integrity::{
        assert_uninstalled, change_postgres_revisions, change_table, column_index, reject_archive,
    },
    *,
};
use notarium_canonical::{
    backup::PostgresSpoolValue::{self, Bytes, Int, Text},
    codec::{RevisionMetadataEnvelope, RevisionMetadataPayload},
};

pub(super) struct Project {
    archived: FolderRevision,
    memory: NoteRevision,
    nested: FolderRevision,
}

impl Project {
    pub(super) async fn check(&self, store: &CanonicalStore, ctx: &SpaceContext) {
        let project = store
            .project_by_slug(ctx.clone(), "con".into())
            .await
            .unwrap();
        assert!(project.is_root && project.archived);
        assert_eq!(project.folder, self.archived.folder);
        assert_eq!(project.revision, self.archived.revision);
        assert_eq!(project.project_slug, "home");
        assert_eq!(project.name, "My library");
        let nested = store
            .project_by_slug(ctx.clone(), "long-display-name".into())
            .await
            .unwrap();
        assert_eq!(nested.folder, self.nested.folder);
        assert_eq!(nested.revision, self.nested.revision);
        assert_eq!(nested.name, "🗂".repeat(1024));
        assert_eq!(nested.path, "Named");
        let slot = project_slot(store, ctx, &self.archived).await;
        assert_eq!(slot.resolved.note.note_id, self.memory.note);
        assert_eq!(slot.revision.as_ref(), Some(&self.memory.revision));
        let purged = store
            .inspect_memory_target(
                AccountContext::new(ctx.auth().clone(), budget()),
                MemoryTarget::Project {
                    folder: self.archived.folder.clone(),
                },
                "obsolete".into(),
            )
            .await;
        assert!(matches!(
            purged,
            Err(notarium_core::error::PortError::Domain(
                notarium_core::DomainError::ResourceNotFound
            ))
        ));
    }
}

async fn project_slot(
    store: &CanonicalStore,
    ctx: &SpaceContext,
    project: &FolderRevision,
) -> MemoryTargetSnapshot {
    store
        .inspect_memory_target(
            AccountContext::new(ctx.auth().clone(), budget()),
            MemoryTarget::Project {
                folder: project.folder.clone(),
            },
            "decisions".into(),
        )
        .await
        .unwrap()
}

pub(super) async fn exercise(
    store: &CanonicalStore,
    control: &ControlBackup,
    ctx: &SpaceContext,
    scratch: &Path,
    target: &RestoreTarget,
) -> Project {
    let root = store
        .resolve_folder_path(ctx.clone(), None, String::new())
        .await
        .unwrap()
        .unwrap();
    let folder = root.reference.folder_id;
    let mut mark = mutation(
        ctx,
        MarkProject {
            folder: folder.clone(),
            project_slug: "con".into(),
            display_name: None,
        },
    );
    mark.preconditions.revision = Some(root.revision);
    let marked = store.mark_project(ctx.clone(), mark).await.unwrap().value;
    let mut rename = mutation(
        ctx,
        RenameProject {
            folder: folder.clone(),
            project_slug: Some("home".into()),
            display_name: Some("My library".into()),
        },
    );
    rename.preconditions.revision = Some(marked.revision.clone());
    let renamed = store
        .rename_project(ctx.clone(), rename)
        .await
        .unwrap()
        .into_value();
    let mut archive = mutation(
        ctx,
        SetProjectArchived {
            folder,
            archived: true,
        },
    );
    archive.preconditions.revision = Some(renamed.revision.clone());
    let archived = store
        .set_project_archived(ctx.clone(), archive)
        .await
        .unwrap()
        .value;
    // The existing User slot has the same category and physical parent.
    let request = mutation(
        ctx,
        AppendMemory {
            target: project_slot(store, ctx, &archived).await.resolved,
            text: "Keep both slots".into(),
            summary: None,
            mode: MemoryWriteMode::RequireAbsent,
        },
    );
    let first = store
        .append_memory(ctx.clone(), request.clone())
        .await
        .unwrap()
        .value
        .revision;
    let mut append = mutation(
        ctx,
        AppendMemory {
            text: "Updated project memory".into(),
            mode: MemoryWriteMode::RequireExisting,
            ..request.input
        },
    );
    append.preconditions.revision = Some(first.revision.clone());
    let memory = store
        .append_memory(ctx.clone(), append)
        .await
        .unwrap()
        .value
        .revision;
    let obsolete = store
        .inspect_memory_target(
            AccountContext::new(ctx.auth().clone(), budget()),
            MemoryTarget::Project {
                folder: archived.folder.clone(),
            },
            "obsolete".into(),
        )
        .await
        .unwrap()
        .resolved;
    store
        .append_memory(
            ctx.clone(),
            mutation(
                ctx,
                AppendMemory {
                    target: obsolete.clone(),
                    text: "Obsolete project memory".into(),
                    summary: None,
                    mode: MemoryWriteMode::RequireAbsent,
                },
            ),
        )
        .await
        .unwrap();
    disposition(store, ctx, &obsolete.note.note_id, DeleteDisposition::Purge).await;
    let (_, ordinary, _) = store
        .create_folder(notarium_canonical::CreateFolderSpec {
            scope: ctx.scope().clone(),
            active_epoch: store
                .read_space(&ctx.scope().space_id)
                .await
                .unwrap()
                .active_epoch,
            folder_id: FolderId::from_bytes(codec::ordered_id_16().unwrap()),
            parent: None,
            slug: "Named".into(),
            display_name: "Named".into(),
            is_project: false,
            project_slug: None,
            actor: ctx.auth().principal().clone(),
            timestamp: None,
        })
        .await
        .unwrap();
    let nested = store
        .resolve_folder_path(ctx.clone(), None, "Named".into())
        .await
        .unwrap()
        .unwrap();
    let child = FolderId::from_bytes(codec::ordered_id_16().unwrap());
    store
        .create_folder(notarium_canonical::CreateFolderSpec {
            scope: ctx.scope().clone(),
            active_epoch: store
                .read_space(&ctx.scope().space_id)
                .await
                .unwrap()
                .active_epoch,
            folder_id: child.clone(),
            parent: Some(nested.reference.folder_id.clone()),
            slug: "Child".into(),
            display_name: "Child".into(),
            is_project: false,
            project_slug: None,
            actor: ctx.auth().principal().clone(),
            timestamp: None,
        })
        .await
        .unwrap();
    let mut mark = mutation(
        ctx,
        MarkProject {
            folder: nested.reference.folder_id,
            project_slug: "long-display-name".into(),
            display_name: None,
        },
    );
    mark.preconditions.revision = Some(nested.revision);
    let nested = store.mark_project(ctx.clone(), mark).await.unwrap().value;
    let mut rename = mutation(
        ctx,
        RenameProject {
            folder: nested.folder.folder_id,
            project_slug: None,
            display_name: Some("🗂".repeat(1024)),
        },
    );
    let nested_mark = nested.revision.clone();
    rename.preconditions.revision = Some(nested.revision);
    let nested = store
        .rename_project(ctx.clone(), rename)
        .await
        .unwrap()
        .into_value();
    let project = Project {
        archived,
        memory,
        nested,
    };
    project.check(store, ctx).await;

    let path = scratch.join("project-history.zip");
    Box::pin(capture_verified_archive(store, control, &path, target)).await;
    let directory = store
        .resolve_folder_path(ctx.clone(), None, ".abilities".into())
        .await
        .unwrap()
        .unwrap();
    reject_head_and_alias_changes(&path, scratch, target, &directory.reference.folder_id).await;
    reject_root_revisions(
        &path,
        scratch,
        target,
        [
            &marked.revision,
            &renamed.revision,
            &project.archived.revision,
        ],
        [&first.revision, &project.memory.revision],
        (&ordinary, &nested_mark, &child),
    )
    .await;
    reject_purged_binding(&path, scratch, target).await;
    assert_uninstalled(target).await;
    project
}

async fn reject_head_and_alias_changes(
    path: &Path,
    scratch: &Path,
    target: &RestoreTarget,
    directory: &FolderId,
) {
    let foreign = PrincipalId::from_bytes([0xa3; 16]).to_string();
    let root = |column, value| ("folder_heads", "slug", "root", column, value);
    let alias = |column, value| {
        (
            "project_aliases",
            "old_project_slug_fold",
            "con",
            column,
            value,
        )
    };
    let slot = |kind, column, value| ("note_heads", "memory_slot_kind", kind, column, Text(value));
    // All replacements preserve the physical CHECK and FK constraints.
    for (table, selector, id, column, replacement) in [
        root("project_archived", Int(0)),
        root("root_project_display_name", Text("Other".into())),
        alias("target_folder_id", Text(directory.to_string())),
        alias("old_project_slug_fold", Text(".abilities".into())),
        alias("old_project_slug_fold", Text("MixedCase".into())),
        alias("created_seq", Int(i64::MAX)),
        slot("user", "memory_slot_owner", foreign),
        slot("user", "parent_folder_id", directory.to_string()),
        slot("project", "parent_folder_id", directory.to_string()),
        slot("project", "memory_slot_category", "other".into()),
    ] {
        let edited = match target {
            RestoreTarget::Local { .. } => {
                change_sqlite_archive(path, scratch, "canonical", |db| {
                    let value: &dyn rusqlite::ToSql = match &replacement {
                        Text(text) => text,
                        Int(i) => i,
                        _ => unreachable!(),
                    };
                    let sql = format!("UPDATE {table} SET {column}=?1 WHERE {selector}=?2");
                    assert_eq!(db.execute(&sql, rusqlite::params![value, id]).unwrap(), 1);
                })
            }
            RestoreTarget::Cloud(_) => repackage_database(path, "canonical", |spool| {
                change_table(spool, table, |rows| {
                    let key = column_index(table, selector);
                    let row = rows
                        .iter_mut()
                        .find(|r| matches!(&r[key], Text(text) if text == id))
                        .unwrap();
                    let field = column_index(table, column);
                    assert_ne!(row[field], replacement);
                    row[field] = replacement;
                });
            }),
        };
        reject_archive(target, edited, (table, id, column)).await;
    }
}

async fn reject_root_revisions(
    path: &Path,
    scratch: &Path,
    target: &RestoreTarget,
    [marked, renamed, archived]: [&RevisionId; 3],
    [previous_memory, current_memory]: [&RevisionId; 2],
    (ordinary, nested_mark, child): (&RevisionId, &RevisionId, &FolderId),
) {
    let col = |c| column_index("revisions", c);
    let initial_root = |row: &[PostgresSpoolValue]| {
        matches!(&row[col("entity_type")], Text(kind) if kind == "folder")
            && row[col("space_seq")] == Int(0)
    };
    // A later project revision cannot legitimize an initially marked root.
    // Also check a malformed historical display name and a one-sided status change.
    for (rev, invalid_parent) in [
        (None, false),
        (Some(marked), false),
        (Some(archived), false),
        (Some(previous_memory), false),
        (Some(ordinary), false),
        (Some(ordinary), true),    // parent does not exist yet
        (Some(nested_mark), true), // parent exists but closes a historical cycle
        (Some(renamed), false),
    ] {
        let corrupt = |bytes: &[u8]| {
            let mut envelope = RevisionMetadataEnvelope::decode(bytes).unwrap();
            if let RevisionMetadataPayload::Note(note) = &mut envelope.payload {
                assert_eq!(rev, Some(previous_memory));
                assert!(note.memory_slot.take().is_some());
                return envelope.encode().unwrap();
            }
            let RevisionMetadataPayload::Folder(f) = &mut envelope.payload else {
                unreachable!()
            };
            if invalid_parent {
                assert!(!f.is_root);
                f.parent_folder_id = Some(child.clone());
                return envelope.encode().unwrap();
            }
            if rev == Some(ordinary) {
                // A create can start a project, but then a later mark cannot.
                assert!(!f.is_project);
                f.is_project = true;
                f.project_slug = Some("long-display-name".into());
                return envelope.encode().unwrap();
            }
            assert!(f.is_root);
            match rev {
                None => {
                    assert!(!f.is_project);
                    f.is_project = true;
                    f.project_slug = Some("initial".into());
                }
                Some(id) if id == renamed => {
                    // A valid ordinary root in isolation, but a mark cannot disappear.
                    f.is_project = false;
                    f.project_slug = None;
                    f.root_project_display_name = None;
                }
                Some(id) if id == marked => f.root_project_display_name = Some(" ".into()),
                Some(_) => {
                    assert!(f.project_archived);
                    f.project_archived = false;
                }
            }
            envelope.encode().unwrap()
        };
        let edited = match target {
            RestoreTarget::Local { .. } => {
                change_sqlite_archive(path, scratch, "canonical", |db| {
                    let sql = "SELECT rev_id, metadata_msgpack FROM revisions
                               WHERE rev_id=?1 OR (?1 IS NULL AND entity_type='folder' AND space_seq=0)";
                    let (id, bytes): (String, Vec<u8>) = db
                        .query_row(sql, [rev.map(RevisionId::as_str)], |row| {
                            Ok((row.get(0)?, row.get(1)?))
                        })
                        .unwrap();
                    let changed = db
                        .execute(
                            "UPDATE revisions SET metadata_msgpack=?1 WHERE rev_id=?2",
                            rusqlite::params![corrupt(&bytes), id],
                        )
                        .unwrap();
                    assert_eq!(changed, 1);
                })
            }
            RestoreTarget::Cloud(_) => change_postgres_revisions(path, |rows| {
                let row = rows
                    .iter_mut()
                    .find(|row| match rev {
                        None => initial_root(row),
                        Some(id) => {
                            matches!(&row[col("rev_id")], Text(text) if text == id.as_str())
                        }
                    })
                    .unwrap();
                let field = col("metadata_msgpack");
                let Bytes(bytes) = &row[field] else {
                    unreachable!()
                };
                row[field] = Bytes(corrupt(bytes));
            }),
        };
        reject_archive(target, edited, ("project revision", rev)).await;
    }

    // A surviving event and a later head cannot substitute for a missing placement.
    let omitted = match target {
        RestoreTarget::Local { .. } => change_sqlite_archive(path, scratch, "canonical", |db| {
            assert_eq!(
                db.execute("DELETE FROM revisions WHERE rev_id=?1", [ordinary.as_str()])
                    .unwrap(),
                1
            );
        }),
        RestoreTarget::Cloud(_) => {
            change_postgres_revisions(path, |rows| {
                let at = rows.iter().position(|row| matches!(&row[col("rev_id")], Text(text) if text == ordinary.as_str())).unwrap();
                rows.remove(at);
            })
        }
    };
    reject_archive(target, omitted, "missing folder revision").await;

    // Delaying a revision to the next command preserves the current
    // head and the order of states, but changes historical ownership.
    for (revision, later, zero) in [
        (marked, renamed, false),
        (previous_memory, current_memory, false),
        // Only the initial root may have a zero placement sequence.
        (previous_memory, current_memory, true),
    ] {
        let delayed = match target {
            RestoreTarget::Local { .. } => {
                change_sqlite_archive(path, scratch, "canonical", |db| {
                    let sql = "UPDATE revisions SET visibility_seq=(SELECT space_seq FROM revisions WHERE rev_id=?2),
                         space_seq=CASE WHEN ?3 THEN 0 ELSE space_seq END WHERE rev_id=?1";
                    assert_eq!(
                        db.execute(sql, (revision.as_str(), later.as_str(), zero))
                            .unwrap(),
                        1
                    );
                })
            }
            RestoreTarget::Cloud(_) => change_postgres_revisions(path, |rows| {
                let at = |id: &RevisionId| {
                    rows.iter()
                        .position(
                            |row| matches!(&row[col("rev_id")], Text(text) if text == id.as_str()),
                        )
                        .unwrap()
                };
                let original = at(revision);
                let delayed = at(later);
                if zero {
                    rows[original][col("space_seq")] = Int(0);
                }
                rows[original][col("visibility_seq")] = rows[delayed][col("space_seq")].clone();
            }),
        };
        reject_archive(target, delayed, ("delayed revision", revision)).await;
    }

    let linked = match target {
        RestoreTarget::Local { .. } => change_sqlite_archive(path, scratch, "canonical", |db| {
            let sql = "UPDATE revisions SET parent_rev_id=?1
                       WHERE entity_type='folder' AND space_seq=0 AND parent_rev_id IS NULL";
            assert_eq!(db.execute(sql, [marked.as_str()]).unwrap(), 1);
        }),
        RestoreTarget::Cloud(_) => change_postgres_revisions(path, |rows| {
            let initial = rows.iter_mut().find(|row| initial_root(row)).unwrap();
            initial[col("parent_rev_id")] = Text(marked.to_string());
        }),
    };
    reject_archive(target, linked, "initial root with a parent revision").await;
}

async fn reject_purged_binding(path: &Path, scratch: &Path, target: &RestoreTarget) {
    let purged = match target {
        RestoreTarget::Local { .. } => {
            change_sqlite_archive_unchecked(path, scratch, "canonical", |db| {
                let sql = "UPDATE note_heads SET memory_slot_kind='project',
                               memory_slot_owner=parent_folder_id,memory_slot_category='obsolete'
                           WHERE lifecycle_state='purged' AND doc_class='agent-memory'";
                assert_eq!(db.execute(sql, []).unwrap(), 1);
            })
        }
        RestoreTarget::Cloud(_) => repackage_database(path, "canonical", |spool| {
            change_table(spool, "note_heads", |rows| {
                let col = |c| column_index("note_heads", c);
                let row = rows
                    .iter_mut()
                    .find(|r| {
                        matches!(&r[col("lifecycle_state")], Text(s) if s == "purged")
                            && matches!(&r[col("doc_class")], Text(s) if s == "agent-memory")
                    })
                    .unwrap();
                row[col("memory_slot_kind")] = Text("project".into());
                row[col("memory_slot_owner")] = row[col("parent_folder_id")].clone();
                row[col("memory_slot_category")] = Text("obsolete".into());
            });
        }),
    };
    reject_archive(target, purged, "purged note still bound").await;

    // Parity between SQLite and PostgreSQL integrity validators: `mark_project` and
    // `create_folder` command kinds attached to a payload-less non-folder event
    // (where `EffectSource` cannot catch a mismatch) must be rejected on both drivers.
    for bogus_kind in ["mark_project", "create_folder"] {
        let bogus = match target {
            RestoreTarget::Local { .. } => {
                change_sqlite_archive_unchecked(path, scratch, "canonical", |db| {
                    let sql = "UPDATE change_commands SET command_kind = ?1
                               WHERE rowid = (
                                   SELECT c.rowid FROM change_commands c
                                   JOIN change_log l
                                     ON l.space_id=c.space_id AND l.space_seq=c.last_seq
                                    AND l.command_id=c.command_id
                                   WHERE c.first_seq=c.last_seq
                                     AND c.payload_id IS NULL
                                     AND l.entity_type != 'folder'
                                   LIMIT 1
                               )";
                    assert_eq!(db.execute(sql, [bogus_kind]).unwrap(), 1);
                })
            }
            RestoreTarget::Cloud(_) => repackage_database(path, "canonical", |spool| {
                let mut payloadless_cmds = std::collections::BTreeSet::new();
                change_table(spool, "change_commands", |rows| {
                    let cid = column_index("change_commands", "command_id");
                    let first = column_index("change_commands", "first_seq");
                    let last = column_index("change_commands", "last_seq");
                    let pid = column_index("change_commands", "payload_id");
                    for r in rows.iter() {
                        if r[first] == r[last]
                            && matches!(r[pid], PostgresSpoolValue::Null)
                            && let Text(c) = &r[cid]
                        {
                            payloadless_cmds.insert(c.clone());
                        }
                    }
                });
                let mut target_cmd_id = None;
                change_table(spool, "change_log", |rows| {
                    let et = column_index("change_log", "entity_type");
                    let cid = column_index("change_log", "command_id");
                    target_cmd_id = rows.iter().find_map(|r| match (&r[et], &r[cid]) {
                        (Text(e), Text(c)) if e != "folder" && payloadless_cmds.contains(c) => {
                            Some(c.clone())
                        }
                        _ => None,
                    });
                });
                let target_cmd_id = target_cmd_id.expect("payload-less non-folder change_log row");
                change_table(spool, "change_commands", |rows| {
                    let cid = column_index("change_commands", "command_id");
                    let kind = column_index("change_commands", "command_kind");
                    let row = rows
                        .iter_mut()
                        .find(|r| matches!(&r[cid], Text(c) if *c == target_cmd_id))
                        .unwrap();
                    row[kind] = Text(bogus_kind.into());
                });
            }),
        };
        reject_archive(
            target,
            bogus,
            &format!("{bogus_kind} on payload-less non-folder event"),
        )
        .await;
    }
}
