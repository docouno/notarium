use std::sync::Arc;

use notarium_canonical::{
    AppendCollabUpdates, CanonicalConfig, CanonicalRuntime, CreateFolderSpec, CreateSpaceSpec,
    OpenCollabSession,
};
use notarium_core::{
    auth::{
        AuthenticatedCredential, EngineAuthContext, SpaceGrant, SpaceKind, SpaceRole, VerifiedHuman,
    },
    classes::DocClass,
    ids::*,
    model::HistoryScope,
    ports::{
        AccountContext, AuthorityGuard, Cancellation, CreateNote, GetNote, MarkProject, MoveFolder,
        Mutation, NoteWritePort, Preconditions, RevocationLease,
    },
    receipt::{CausalBasis, CommandIdentity, ReceiptSet},
};
use tokio::time::Instant;

use super::*;
use crate::{CollabConfig, CollabHub, carrier::RoomCarrierState, crdt::TwinDoc, room::RoomLease};

#[path = "../../../../notarium-canonical/tests/support/mod.rs"]
mod storage;

struct AllowLease;

impl RevocationLease for AllowLease {
    fn check(&self) -> Result<(), PortError> {
        Ok(())
    }
}

#[derive(Clone, Copy, Debug)]
enum Caller {
    Allowed,
    OtherProject,
    Cancelled,
    Expired,
    GuardStopped,
}

fn context(scope: &HistoryScope, project: Option<FolderId>) -> SpaceContext {
    let restricted = project.is_some();
    let grant = SpaceGrant {
        role: if restricted {
            SpaceRole::Editor
        } else {
            SpaceRole::Owner
        },
        read_classes: DocClass::all(),
        write_classes: DocClass::all(),
        project_root: project,
    };
    let auth = VerifiedHuman::attest(
        PrincipalId::from_bytes([1; 16]),
        GrantId::from_bytes([2; 16]),
        BTreeMap::from([(scope.space_id.clone(), grant)]),
        !restricted,
    )
    .with_human_management(!restricted)
    .with_credential(AuthenticatedCredential::Session(AuthSessionId::from_bytes(
        [10; 16],
    )));
    SpaceContext::new(
        EngineAuthContext::for_human(auth),
        scope.clone(),
        CallBudget {
            request: RequestId::from_bytes([3; 16]),
            cancellation: Cancellation::default(),
            remaining: Duration::from_secs(10),
        },
    )
    .unwrap()
}

fn mutation<T>(ctx: &SpaceContext, input: T) -> Mutation<T> {
    let key = storage::random_bytes_16();
    Mutation {
        identity: CommandIdentity {
            scope: ctx.scope().clone(),
            actor: ctx.auth().principal().clone(),
            key: CommandKey::from_bytes(key),
            hash: notarium_core::ids::ContentDigest::from_bytes(*blake3::hash(&key).as_bytes()),
        },
        preconditions: Preconditions::default(),
        input,
    }
}

#[tokio::test]
async fn sqlite_checkpoint_rechecks_command_access_and_keeps_accepted_edits() {
    let root = storage::TempDataRoot::new("command-checkpoint");
    let (store, runtime) = CanonicalRuntime::open(CanonicalConfig::local_default(
        InstallationId::from_bytes([4; 16]),
        root.data_root(),
    ))
    .await
    .unwrap();
    check_checkpoint(&store).await;
    runtime.shutdown().await.unwrap();
}

#[tokio::test]
async fn postgres_checkpoint_rechecks_command_access_and_keeps_accepted_edits() {
    let fixtures = storage::StorageTestFixtures::load_required();
    let schema = fixtures.fresh_pg_schema();
    let config = fixtures
        .open_pg_s3_config(InstallationId::from_bytes([4; 16]), &schema)
        .await;
    let (store, runtime) = CanonicalRuntime::open(config).await.unwrap();
    check_checkpoint(&store).await;
    runtime.shutdown().await.unwrap();
    fixtures.drop_pg_schema(&schema).await;
}

async fn check_checkpoint(store: &CanonicalStore) {
    let scope = HistoryScope {
        space_id: SpaceId::from_bytes([5; 16]),
        incarnation: HistoryIncarnation::from_bytes([6; 16]),
    };
    let owner = context(&scope, None);
    let epoch = LeaseEpoch::new(1).unwrap();
    store
        .create_space(CreateSpaceSpec {
            space_id: scope.space_id.clone(),
            incarnation: scope.incarnation,
            root_folder_id: FolderId::from_bytes([7; 16]),
            slug: "checkpoint".into(),
            kind: SpaceKind::Shared,
            owner: owner.auth().principal().clone(),
            active_epoch: epoch,
            initial_last_seq: SpaceSeq::ZERO,
            created_at: None,
        })
        .await
        .unwrap();
    let team = FolderId::from_bytes([8; 16]);
    let other = FolderId::from_bytes([9; 16]);
    for (folder, slug) in [(&team, "team"), (&other, "other")] {
        store
            .create_folder(CreateFolderSpec {
                scope: scope.clone(),
                active_epoch: epoch,
                folder_id: folder.clone(),
                parent: None,
                slug: slug.into(),
                display_name: slug.into(),
                is_project: true,
                project_slug: Some(slug.into()),
                actor: owner.auth().principal().clone(),
                timestamp: None,
            })
            .await
            .unwrap();
    }
    let editor = context(&scope, Some(team.clone()));
    let hub = CollabHub::new(store.clone(), CollabConfig::default()).unwrap();
    for mark in [false, true] {
        for (index, mode) in [
            Caller::Allowed,
            Caller::OtherProject,
            Caller::Cancelled,
            Caller::Expired,
            Caller::GuardStopped,
        ]
        .into_iter()
        .enumerate()
        {
            let folder = FolderId::from_bytes(storage::random_bytes_16());
            let note = NoteId::from_bytes(storage::random_bytes_16());
            store
                .create_folder(CreateFolderSpec {
                    scope: scope.clone(),
                    active_epoch: epoch,
                    folder_id: folder.clone(),
                    parent: Some(team.clone()),
                    slug: format!("branch-{}-{index}", u8::from(mark)),
                    display_name: "Branch".into(),
                    is_project: false,
                    project_slug: None,
                    actor: owner.auth().principal().clone(),
                    timestamp: None,
                })
                .await
                .unwrap();
            let seed = "---\nstatus: todo\n---\nAccepted body.\n";
            let created = store
                .create_note(
                    owner.clone(),
                    mutation(
                        &owner,
                        CreateNote {
                            folder_page: false,
                            note: note.clone(),
                            parent: Some(folder.clone()),
                            slug: "note".into(),
                            class: DocClass::UserDoc,
                            carrier: seed.into(),
                        },
                    ),
                )
                .await
                .unwrap()
                .value;
            let (carrier, body) =
                RoomCarrierState::from_carrier(created.revision.clone(), digest(seed), seed)
                    .unwrap();
            let twin = TwinDoc::seed(body).unwrap();
            let opened = store
                .open_collab_session(
                    &owner.budget,
                    OpenCollabSession {
                        scope: scope.clone(),
                        note: note.clone(),
                        owner_id: hub.0.owner.to_string(),
                        expected_carrier_rev: created.revision.clone(),
                        expected_lease: Some(LeaseEpoch::ZERO),
                        expected_lineage: None,
                        initial_yrs_snapshot: Some(twin.live_snapshot()),
                        allow_fenced_recovery: false,
                    },
                )
                .await
                .unwrap();
            let (slug, _) = tokio::sync::watch::channel("note".into());
            let mut room = Room {
                store: store.clone(),
                config: CollabConfig::default(),
                hub: Arc::downgrade(&hub.0),
                lease: Arc::new(RoomLease {
                    scope: scope.clone(),
                    note: note.clone(),
                    epoch: opened.lease_epoch,
                    lineage: opened.lineage_epoch,
                    owner: hub.0.owner.clone(),
                }),
                slug,
                last_self_seq: Default::default(),
                last_validated_auth_gen: None,
                policy_eviction_requested: Default::default(),
                policy_eviction_settled: Default::default(),
                policy_evicted_scopes: Default::default(),
                twin,
                carrier,
                last_seq: 0,
                updates_since_checkpoint: 0,
                first_dirty: None,
                last_dirty: None,
                empty_since: None,
                peers: Default::default(),
                presence: Default::default(),
            };
            let fields = BTreeMap::from([(
                "status".into(),
                AppliedFmEntry::Set(YamlValue::String("accepted".into())),
            )]);
            let (update, _, _) = room
                .twin
                .stage_command(None, &fields, &room.carrier)
                .unwrap();
            let writes = [super::super::persistence::PendingUpdate {
                peer: 1,
                peer_seq: 1,
                auth: editor.auth().clone(),
                original: update,
                staged: None,
            }];
            let seq = store
                .append_collab_updates(
                    &owner.budget,
                    AppendCollabUpdates {
                        scope: scope.clone(),
                        note: note.clone(),
                        owner_id: hub.0.owner.to_string(),
                        expected_lease: opened.lease_epoch,
                        expected_lineage: opened.lineage_epoch,
                        updates: room.wal_entries(&writes).unwrap(),
                    },
                )
                .await
                .unwrap();
            room.publish(seq, &writes).unwrap();

            // The common checkpoint boundary must use the current project,
            // regardless of the command payload that requested settlement.
            if mark {
                let revision = store
                    .read_entity_revision_at_cutoff(&scope, "folder", folder.as_str(), None)
                    .await
                    .unwrap()
                    .unwrap()
                    .revision_id;
                let mut command = mutation(
                    &owner,
                    MarkProject {
                        folder: folder.clone(),
                        project_slug: format!("marked-{index}"),
                        display_name: None,
                    },
                );
                command.preconditions.revision = Some(revision);
                store.mark_project(owner.clone(), command).await.unwrap();
            } else {
                store
                    .move_folder(
                        owner.clone(),
                        mutation(
                            &owner,
                            MoveFolder {
                                folder,
                                new_parent: Some(other.clone()),
                            },
                        ),
                    )
                    .await
                    .unwrap();
            }
            let mut caller = if matches!(mode, Caller::OtherProject) {
                editor.clone()
            } else {
                owner.clone()
            };
            if matches!(mode, Caller::Cancelled) {
                caller.budget.cancellation = Cancellation::default();
                caller.budget.cancellation.cancel();
            }
            if matches!(mode, Caller::GuardStopped) {
                let account = AccountContext::new(caller.auth().clone(), caller.budget.clone());
                let stopped = Cancellation::default();
                let guard = AuthorityGuard::new(stopped.clone(), None, Arc::new(AllowLease));
                caller = caller.with_canonical_effect(&account, guard).unwrap();
                caller.canonical_effect().unwrap().check().unwrap();
                stopped.cancel();
                assert!(!caller.budget.cancellation.is_cancelled());
            }
            let started = if matches!(mode, Caller::Expired) {
                Instant::now() - caller.budget.remaining
            } else {
                Instant::now()
            };
            let mut fatal = None;
            if matches!(mode, Caller::OtherProject) {
                let conflict = room.conflict();
                let rejected = room
                    .checkpoint_result(&caller, started, &mut fatal, Err(conflict.into()))
                    .await;
                assert!(matches!(
                    rejected,
                    Err(PortError::Domain(DomainError::ResourceNotFound))
                ));
                assert!(room.first_dirty.is_some());
                assert!(fatal.is_none());
            }
            let result = room
                .checkpoint_for_command(&caller, started, &mut fatal)
                .await;
            match mode {
                Caller::Allowed => result.unwrap(),
                Caller::OtherProject => assert!(matches!(
                    result,
                    Err(PortError::Domain(DomainError::ResourceNotFound))
                )),
                Caller::Cancelled | Caller::GuardStopped => {
                    assert!(matches!(result, Err(PortError::Cancelled(_))))
                }
                Caller::Expired => assert!(matches!(result, Err(PortError::DeadlineExceeded(_)))),
            }
            assert!(fatal.is_none());
            assert!(room.first_dirty.is_none());
            let durable = store
                .read_collab_session(None, &scope, &note)
                .await
                .unwrap()
                .unwrap();
            assert!(durable.updates.is_empty());
            assert!(!durable.session.carrier_dirty);
            assert_ne!(durable.session.carrier_rev_id, created.revision);
            let snapshot = store
                .get_note(
                    owner.clone(),
                    GetNote {
                        note,
                        revision: None,
                        causal: CausalBasis::Exact(ReceiptSet::default()),
                    },
                )
                .await
                .unwrap();
            assert_eq!(
                snapshot.document.revision(),
                &durable.session.carrier_rev_id
            );
            assert_eq!(
                snapshot.document.explicit_read(owner.auth()).unwrap(),
                "---\nstatus: accepted\n---\nAccepted body.\n"
            );
            room.close(&owner.budget).await.unwrap();
        }
    }

    // Post-checkpoint lease loss during refresh_metadata must surface Unavailable(NotCommitted)
    // and populate `fatal` so the room tears down instead of serving stale authority.
    {
        let folder = FolderId::from_bytes(storage::random_bytes_16());
        let note = NoteId::from_bytes(storage::random_bytes_16());
        store
            .create_folder(CreateFolderSpec {
                scope: scope.clone(),
                active_epoch: epoch,
                folder_id: folder.clone(),
                parent: Some(team.clone()),
                slug: "lease-loss-post-checkpoint".into(),
                display_name: "Lease Loss".into(),
                is_project: false,
                project_slug: None,
                actor: owner.auth().principal().clone(),
                timestamp: None,
            })
            .await
            .unwrap();
        let seed = "---\nstatus: todo\n---\nLease body.\n";
        let created = store
            .create_note(
                owner.clone(),
                mutation(
                    &owner,
                    CreateNote {
                        folder_page: false,
                        note: note.clone(),
                        parent: Some(folder),
                        slug: "note".into(),
                        class: DocClass::UserDoc,
                        carrier: seed.into(),
                    },
                ),
            )
            .await
            .unwrap()
            .value;
        let (carrier, body) =
            RoomCarrierState::from_carrier(created.revision.clone(), digest(seed), seed).unwrap();
        let twin = TwinDoc::seed(body).unwrap();
        let opened = store
            .open_collab_session(
                &owner.budget,
                OpenCollabSession {
                    scope: scope.clone(),
                    note: note.clone(),
                    owner_id: hub.0.owner.to_string(),
                    expected_carrier_rev: created.revision.clone(),
                    expected_lease: Some(LeaseEpoch::ZERO),
                    expected_lineage: None,
                    initial_yrs_snapshot: Some(twin.live_snapshot()),
                    allow_fenced_recovery: false,
                },
            )
            .await
            .unwrap();
        let (slug, _) = tokio::sync::watch::channel("note".into());
        let mut room = Room {
            store: store.clone(),
            config: CollabConfig::default(),
            hub: Arc::downgrade(&hub.0),
            lease: Arc::new(RoomLease {
                scope: scope.clone(),
                note: note.clone(),
                epoch: opened.lease_epoch,
                lineage: opened.lineage_epoch,
                owner: hub.0.owner.clone(),
            }),
            slug,
            last_self_seq: Default::default(),
            last_validated_auth_gen: None,
            policy_eviction_requested: Default::default(),
            policy_eviction_settled: Default::default(),
            policy_evicted_scopes: Default::default(),
            twin,
            carrier,
            last_seq: 0,
            updates_since_checkpoint: 0,
            first_dirty: None,
            last_dirty: None,
            empty_since: None,
            peers: Default::default(),
            presence: Default::default(),
        };
        // Close the old session and let a competing owner acquire the next lease epoch
        // before post-checkpoint `refresh_metadata` runs on the stale `room`.
        room.close(&owner.budget).await.unwrap();
        store
            .open_collab_session(
                &owner.budget,
                OpenCollabSession {
                    scope: scope.clone(),
                    note: note.clone(),
                    owner_id: "competing-owner".into(),
                    expected_carrier_rev: created.revision,
                    expected_lease: None,
                    expected_lineage: None,
                    initial_yrs_snapshot: Some(room.twin.live_snapshot()),
                    allow_fenced_recovery: false,
                },
            )
            .await
            .unwrap();
        let mut fatal = None;
        let err = room
            .checkpoint_result(&owner, Instant::now(), &mut fatal, Ok(()))
            .await
            .unwrap_err();
        assert!(
            matches!(
                err,
                PortError::Unavailable(ref failure)
                    if failure.effect() == CommitEffect::NotCommitted
            ),
            "expected Unavailable(NotCommitted) on post-checkpoint lease loss, got {err:?}"
        );
        assert!(
            matches!(
                fatal,
                Some(PortError::Domain(DomainError::ValidationFailed { ref diagnostic }))
                    if diagnostic.reason == ValidationReason::InvalidAuthority
            ),
            "expected fatal InvalidAuthority on post-checkpoint lease loss, got {fatal:?}"
        );
    }
    hub.shutdown(&owner.budget).await.unwrap();
}
