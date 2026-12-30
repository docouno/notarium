use super::*;
use notarium_core::{classes::AbilityKind, model::NoteRef};

struct AbilityHistory {
    original: NoteRevision,
    restored: RevisionId,
    unavailable: Vec<NoteId>,
}

fn skill_carrier(slug: &str) -> String {
    format!(
        "---\nclass: skill\nkind: skill\nname: {slug}\ndescription: Check revision retention\n---\n# Revision-pinned skill\n"
    )
}

pub(super) fn mutation<T>(ctx: &SpaceContext, input: T) -> Mutation<T> {
    Mutation {
        identity: CommandIdentity {
            scope: ctx.scope().clone(),
            actor: ctx.auth().principal().clone(),
            key: CommandKey::from_bytes(codec::ordered_id_16().unwrap()),
            hash: ContentDigest::from_bytes([0; 32]),
        },
        preconditions: Preconditions::default(),
        input,
    }
}

async fn skill(store: &CanonicalStore, ctx: &SpaceContext, slug: &str) -> NoteRevision {
    store
        .create_note_at(
            ctx.clone(),
            mutation(
                ctx,
                CreateNoteAt {
                    folder_page: false,
                    note: NoteId::from_bytes(codec::ordered_id_16().unwrap()),
                    destination: NoteDestination::EnsureSuffix {
                        base: None,
                        suffix: ".abilities".into(),
                    },
                    slug: slug.into(),
                    class: DocClass::Skill,
                    carrier: skill_carrier(slug),
                },
            ),
        )
        .await
        .unwrap()
        .value
        .note_revision()
}

pub(super) async fn disposition(
    store: &CanonicalStore,
    ctx: &SpaceContext,
    note: &NoteId,
    action: DeleteDisposition,
) -> RevisionId {
    store
        .delete_note(
            ctx.clone(),
            mutation(
                ctx,
                DeleteNote {
                    note: note.clone(),
                    disposition: action,
                },
            ),
        )
        .await
        .unwrap()
        .value
        .revision
}

async fn empty_memory(store: &CanonicalStore, ctx: &SpaceContext) -> ResolvedMemoryTarget {
    let slot = store
        .inspect_memory_target(
            AccountContext::new(ctx.auth().clone(), budget()),
            MemoryTarget::User {
                owner: ctx.auth().principal().clone(),
            },
            "decisions".into(),
        )
        .await
        .unwrap();
    assert!(slot.revision.is_none());
    slot.resolved
}

pub(super) fn agent_context(ctx: &SpaceContext) -> (AgentRunId, SpaceContext) {
    use notarium_core::auth::ChatAudience;

    let run = AgentRunId::from_bytes(codec::ordered_id_16().unwrap());
    let agent = ctx
        .auth()
        .for_agent_run(
            run.clone(),
            ctx.scope().space_id.clone(),
            ChatAudience::Personal,
            ctx.auth().spaces().clone(),
        )
        .unwrap();
    (
        run,
        SpaceContext::new(agent, ctx.scope().clone(), budget()).unwrap(),
    )
}

async fn undo_memory(store: &CanonicalStore, ctx: &SpaceContext) -> RollbackResult {
    let (run, agent) = agent_context(ctx);
    let request = AppendMemory {
        target: empty_memory(store, ctx).await,
        text: "Temporary decision".into(),
        summary: None,
        mode: MemoryWriteMode::CreateIfMissing,
    };
    let created = store
        .append_memory(agent, mutation(ctx, request))
        .await
        .unwrap();
    assert_eq!(created.value.outcome, MemoryAppendOutcome::Created);
    store
        .rollback_agent_run_by_id(ctx.clone(), mutation(ctx, run))
        .await
        .unwrap()
        .value
}

impl AbilityHistory {
    async fn create(store: &CanonicalStore, scope: &HistoryScope, owner: &PrincipalId) -> Self {
        let ctx = human_context(scope, owner, true);
        let original = skill(store, &ctx, "retained-skill").await;
        disposition(store, &ctx, &original.note, DeleteDisposition::Trash).await;
        let restored = disposition(store, &ctx, &original.note, DeleteDisposition::Restore).await;
        assert_ne!(original.revision, restored);
        let mut unavailable = Vec::new();
        for (slug, purge) in [("trashed-skill", false), ("purged-skill", true)] {
            let entry = skill(store, &ctx, slug).await;
            disposition(store, &ctx, &entry.note, DeleteDisposition::Trash).await;
            if purge {
                disposition(store, &ctx, &entry.note, DeleteDisposition::Purge).await;
            }
            unavailable.push(entry.note);
        }
        Self {
            original,
            restored,
            unavailable,
        }
    }

    async fn check(&self, store: &CanonicalStore, scope: &HistoryScope, owner: &PrincipalId) {
        let ctx = auth(scope, owner);
        let account = AccountContext::new(ctx.auth().clone(), budget());
        let identity = |note: &NoteId| AbilityIdentity::Note {
            note: NoteRef {
                space_id: scope.space_id.clone(),
                note_id: note.clone(),
            },
        };
        let current = store
            .ability_summary(account.clone(), identity(&self.original.note))
            .await
            .unwrap();
        assert_eq!(current.reference.revision, self.restored);
        assert_eq!(
            current.reference.scope,
            AbilityScope::Space(scope.space_id.clone())
        );
        assert_eq!(current.name, "retained-skill");
        assert_eq!(current.kind, AbilityKind::Skill);
        assert!(current.healthy);
        for revision in [&self.original.revision, &self.restored] {
            let snapshot = store
                .get_note(
                    ctx.clone(),
                    GetNote {
                        note: self.original.note.clone(),
                        revision: Some(revision.clone()),
                        causal: CausalBasis::Exact(ReceiptSet::default()),
                    },
                )
                .await
                .unwrap();
            assert_eq!(snapshot.document.revision(), revision);
            assert_eq!(
                snapshot.document.explicit_read(ctx.auth()).unwrap(),
                skill_carrier("retained-skill")
            );
        }
        for note in &self.unavailable {
            let result = store.ability_summary(account.clone(), identity(note)).await;
            assert!(matches!(
                result,
                Err(notarium_core::error::PortError::Domain(
                    notarium_core::DomainError::ResourceNotFound
                ))
            ));
        }
    }
}

fn foreign_owner(bytes: &[u8]) -> Vec<u8> {
    change_note_metadata(bytes, |note| note.note_id = NoteId::from_bytes([0x95; 16]))
}

// Exercise the actual writer, including a superseded descriptor and a
// current schema whose Absent observations alone exceed 131,072 nodes.
async fn install_schemas(store: &CanonicalStore, ctx: &SpaceContext) -> NoteId {
    use notarium_canonical::UpdateSpaceSchema;
    use notarium_core::query::{FieldSchema, FieldType};
    let mut previous = None;
    let wide = NoteId::from_bytes([0x97; 16]);
    for (note, name, count) in [
        (NoteId::from_bytes([0x96; 16]), "initial-schema", 1),
        (wide.clone(), "wide-schema", 65_536),
    ] {
        let schema = (0..count)
            .map(|i| {
                (
                    format!("k{i:05}"),
                    FieldSchema {
                        kind: FieldType::Map,
                        nullable: true,
                    },
                )
            })
            .collect();
        let update = UpdateSpaceSchema {
            schema_note: note,
            parent: None,
            slug: name.into(),
            carrier: format!("# {name}\n"),
            schema,
            expected_schema_revision: previous,
        };
        let committed = store
            .update_space_schema(ctx.clone(), mutation(ctx, update))
            .await
            .unwrap();
        if count == 1 {
            // A later edit retains the schema ID but is not its installation.
            let mut rename = mutation(
                ctx,
                RenameNote {
                    note: committed.value.schema_note,
                    slug: "renamed-schema".into(),
                    title: Some("Renamed schema".into()),
                    plan: None,
                },
            );
            rename.preconditions.revision = Some(committed.value.note_revision);
            store.rename_note(ctx.clone(), rename).await.unwrap();
        }
        previous = Some(committed.value.schema_revision);
    }
    wide
}

async fn replace_cover(store: &CanonicalStore, ctx: &SpaceContext) {
    // Older folder revisions retain the old cover and the intermediate
    // empty state. Only the latest one describes the current assignment.
    for id in [0x98, 0x99] {
        let cover = CreateNote {
            folder_page: true,
            note: NoteId::from_bytes([id; 16]),
            parent: None,
            slug: "index".into(),
            class: DocClass::UserDoc,
            // The archive tests also use these real CAS frames at the
            // message size limit and one byte over it.
            carrier: format!(
                "# Cover\n{}",
                "x".repeat(
                    ChatInputBody::MAX_ENTRY_BYTES + usize::from(id == 0x99) - "# Cover\n".len()
                )
            ),
        };
        let created = store
            .create_note(ctx.clone(), mutation(ctx, cover))
            .await
            .unwrap();
        if id == 0x98 {
            disposition(store, ctx, &created.value.note, DeleteDisposition::Trash).await;
        }
    }
}

pub(super) enum ModelFixture<'a> {
    Sqlite(PathBuf),
    Postgres(&'a notarium_canonical::PgConnectConfig),
}

impl ModelFixture<'_> {
    pub(super) async fn set_format(&self, old: i32, new: i32) {
        use sqlx::{Connection, PgConnection};

        // Target only the plain CAS reply from sample_model_bodies.
        let digest = notarium_syntax::content_digest(&"x".repeat(40 * 1024));
        let hash = digest.as_bytes().as_slice();
        let changed = match self {
            Self::Sqlite(path) => rusqlite::Connection::open(path)
                .unwrap()
                .execute(
                    "UPDATE chat_entries SET body_format=?1
                     WHERE kind='model' AND body_format=?2 AND payload_blake3=?3",
                    rusqlite::params![new, old, hash],
                )
                .unwrap() as u64,
            Self::Postgres(config) => {
                let mut db = PgConnection::connect_with(
                    &notarium_canonical::build_pg_connect_options(config),
                )
                .await
                .unwrap();
                sqlx::query(
                    "UPDATE v1_canonical.chat_entries SET body_format=$1
                     WHERE kind='model' AND body_format=$2 AND payload_blake3=$3",
                )
                .bind(new)
                .bind(old)
                .bind(hash)
                .execute(&mut db)
                .await
                .unwrap()
                .rows_affected()
            }
        };
        assert_eq!(changed, 1);
    }

    async fn reject_mislabeled_reply(
        &self,
        canonical: &CanonicalStore,
        control: &ControlBackup,
        path: &Path,
        target: &RestoreTarget,
    ) {
        use notarium_core::{
            DomainError,
            error::{PortError, ValidationReason},
        };
        let (options, keyring) = backup_parameters(target);
        let live = || {
            run_fsck(
                authority(ServicePurpose::Fsck),
                FsckInput::Live { canonical, control },
                keyring,
                options.clone(),
            )
        };
        live().await.unwrap();
        self.set_format(0, 1).await;
        let checked = live().await.unwrap_err();
        // Online `run_backup` checks witness/schema/FK/CAS-refs without full
        // domain `db_integrity`; offline `run_fsck` catches the corrupted chat
        // body format in the captured archive.
        run_backup(
            authority(ServicePurpose::Backup),
            canonical,
            control,
            path,
            options.clone(),
        )
        .await
        .unwrap();
        let archive_checked = run_fsck(
            authority(ServicePurpose::Fsck),
            FsckInput::Archive(ArchiveInput::new(fs::File::open(path).unwrap()).unwrap()),
            keyring,
            options.clone(),
        )
        .await
        .unwrap_err();
        fs::remove_file(path).unwrap();
        for (operation, error) in [("live fsck", checked), ("archive fsck", archive_checked)] {
            assert!(
                matches!(&error, PortError::Domain(DomainError::ValidationFailed { diagnostic })
                if diagnostic.reason == ValidationReason::InvalidArchive),
                "{operation}: {error:?}"
            );
        }
        assert!(!path.try_exists().unwrap());
        self.set_format(1, 0).await;
        live().await.unwrap();
    }
}

pub(super) async fn round_trip(
    store: &CanonicalStore,
    control: &ControlBackup,
    scope: &HistoryScope,
    owner: &PrincipalId,
    scratch: &Path,
    model: ModelFixture<'_>,
    target: RestoreTarget,
) {
    let history = AbilityHistory::create(store, scope, owner).await;
    history.check(store, scope, owner).await;
    Box::pin(replace_cover(store, &auth(scope, owner))).await;
    if matches!(&target, RestoreTarget::Local { .. }) {
        Box::pin(paired_load::sample_model_bodies(store, scope, owner)).await;
    }
    // A terminal import still appears on a change page after rotation.
    let ctx = auth(scope, owner);
    let archive_ctx = archive_auth(scope, owner);
    let import_artifact = ArtifactId::from_bytes([26; 16]);
    let namespace = ContentDigest::from_bytes([0x26; 32]);
    let payload = b"PK\x05\x06";
    let digest = ContentDigest::from_bytes(*blake3::hash(payload).as_bytes());
    store
        .reserve_archive_source_upload(
            &archive_ctx,
            import_artifact.clone(),
            payload.len() as u64,
            namespace,
        )
        .await
        .unwrap();
    store
        .finish_archive_source_upload(
            &archive_ctx,
            notarium_canonical::peers::archive_import::ArchiveObject {
                installation: store.installation_id().clone(),
                namespace,
                scope: scope.clone(),
                id: import_artifact.clone(),
                kind: notarium_canonical::peers::archive_import::ArchiveObjectKind::Source,
                digest,
                bytes: payload.len() as u64,
                segments: vec![notarium_canonical::peers::archive_import::ArchiveSegment {
                    digest,
                    bytes: payload.len() as u32,
                    version: None,
                }],
            },
            Box::new(TestArchiveLease),
        )
        .await
        .unwrap();
    let import = store
        .create_archive_job(
            archive_ctx,
            mutation(
                &ctx,
                ContentJobKind::Import {
                    artifact: import_artifact,
                },
            ),
            Box::new(TestArchiveLease),
        )
        .await
        .unwrap()
        .value;
    store
        .cancel_job(
            ctx.clone(),
            mutation(
                &ctx,
                CancelJob {
                    job: import.id,
                    expected_lease: import.lease,
                },
            ),
        )
        .await
        .unwrap();
    // The second rollback restores the first rollback's tombstone.
    // Reopening the memory slot then needs both revision links.
    let first = Box::pin(undo_memory(store, &ctx)).await;
    let second = Box::pin(undo_memory(store, &ctx)).await;
    let board = Box::pin(rank_history::create(store, &ctx)).await;
    let project = Box::pin(projects::exercise(
        store,
        control,
        &human_context(scope, owner, true),
        scratch,
        &target,
    ))
    .await;
    let schema = Box::pin(install_schemas(store, &auth(scope, owner))).await;
    let path = scratch.join("ability-history.zip");
    let cleared = scratch.join("cleared.zip");
    Box::pin(capture_verified_archive(store, control, &path, &target)).await;
    Box::pin(model.reject_mislabeled_reply(store, control, &cleared, &target)).await;
    Box::pin(reject_corrupt_skills(&history, &path, scratch, &target)).await;
    Box::pin(revision_integrity::reject_broken_links(
        &path,
        scratch,
        &target,
        &first.trashed[0].revision,
        &second.restored[0].revision,
        &history.restored,
    ))
    .await;
    Box::pin(revision_integrity::reject_corrupt_history(
        &path, scratch, &target,
    ))
    .await;
    // Purging the current carrier leaves the other schema inactive. A clear
    // after its installation prevents it from resurfacing at this later cut.
    let ctx = auth(scope, owner);
    for action in [DeleteDisposition::Trash, DeleteDisposition::Purge] {
        Box::pin(disposition(store, &ctx, &schema, action)).await;
    }
    Box::pin(capture_verified_archive(store, control, &cleared, &target)).await;

    let (options, _) = backup_parameters(&target);
    let restored = run_restore(
        authority(ServicePurpose::Restore),
        open(&path),
        target.clone(),
        options,
    )
    .await
    .unwrap();
    #[cfg(unix)]
    Box::pin(local_recovery::resumed_model_bodies(
        &path, &target, &restored,
    ))
    .await;
    let config = restored_config(restored.installation, target);
    let (cold, runtime) = CanonicalRuntime::open(config).await.unwrap();
    let rotated = &restored.histories[0].scope;
    assert_ne!(rotated.incarnation, scope.incarnation);
    board.check(&cold, &restored.histories[0]).await;
    history.check(&cold, rotated, owner).await;
    project.check(&cold, &auth(rotated, owner)).await;
    empty_memory(&cold, &auth(rotated, owner)).await;
    let snapshot = cold
        .get_note(
            auth(rotated, owner),
            GetNote {
                note: schema,
                revision: None,
                causal: CausalBasis::Exact(ReceiptSet::default()),
            },
        )
        .await
        .unwrap();
    assert_eq!(snapshot.fields.len(), 65_536);
    assert!(
        snapshot
            .fields
            .values()
            .all(|field| matches!(field, notarium_core::query::FieldObservation::Absent))
    );
    runtime.shutdown().await.unwrap();
}

async fn reject_corrupt_skills(
    history: &AbilityHistory,
    path: &Path,
    scratch: &Path,
    target: &RestoreTarget,
) {
    use notarium_canonical::backup::PostgresSpoolValue;

    // Reject forged note ownership for the historical revision and the active tip.
    for revision in [&history.original.revision, &history.restored] {
        let invalid = match target {
            RestoreTarget::Local { .. } => {
                change_sqlite_archive(path, scratch, "canonical", |db| {
                    let bytes: Vec<u8> = db
                        .query_row(
                            "SELECT metadata_msgpack FROM revisions WHERE rev_id=?1",
                            [revision.as_str()],
                            |row| row.get(0),
                        )
                        .unwrap();
                    assert_eq!(
                        db.execute(
                            "UPDATE revisions SET metadata_msgpack=?1 WHERE rev_id=?2",
                            rusqlite::params![foreign_owner(&bytes), revision.as_str()]
                        )
                        .unwrap(),
                        1
                    );
                })
            }
            RestoreTarget::Cloud(_) => {
                revision_integrity::change_postgres_revisions(path, |rows| {
                    let row = rows.iter_mut().find(|row| matches!(&row[2], PostgresSpoolValue::Text(rev) if rev == revision.as_str())).unwrap();
                    let PostgresSpoolValue::Bytes(bytes) = &mut row[11] else {
                        panic!("expected skill revision bytes")
                    };
                    *bytes = foreign_owner(bytes);
                })
            }
        };
        revision_integrity::reject_archive(target, invalid, revision).await;
    }
}
