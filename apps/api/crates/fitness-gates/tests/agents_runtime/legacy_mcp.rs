use super::{runtime_ability_cases::identity, *};
use notarium_core::classes::DocClass;

pub(super) async fn stored_legacy_episodes_and_notes_round_trip_through_mcp(
    fixture: &RuntimeFixture,
    personal: &SpaceContext,
) {
    let owner = &fixture.human;
    let principal = owner.auth().principal();
    let v1 = EpisodeId::from_bytes([250; 16]);
    for (index, spelling) in [
        "ses_abcdefghijkl",
        "ABcdE-123_4Z",
        "0123456789ABCDEF",
        v1.as_str(),
    ]
    .into_iter()
    .enumerate()
    {
        let id: EpisodeId = serde_json::from_value(json!(spelling)).unwrap();
        let tag = 246 + index as u8;
        let seeded = fixture
            .control
            .start_or_resume_episode(
                owner.clone(),
                AccountMutation {
                    identity: identity(fixture, owner, tag).await,
                    input: StartEpisode {
                        selector: EpisodeSelector::New {
                            requested: id,
                            name: None,
                        },
                        project_hint: None,
                        active_role: None,
                        expected_project_hint: Default::default(),
                    },
                },
            )
            .await
            .unwrap();
        let EpisodeStartResult::New(seeded) = seeded.value else {
            panic!("expected a fresh stored episode")
        };
        assert_eq!(seeded.id.as_str(), spelling);
        let resumed = call(
            fixture,
            owner,
            tag,
            "start_session",
            json!({"session":{"id":spelling}}),
        )
        .await
        .unwrap();
        assert_eq!(resumed.structured_content["session"]["id"], spelling);
        assert_eq!(resumed.structured_content["session"]["state"], "resumed");
    }

    for (index, spelling) in ["ABcdE-123_4Z", "0123456789ABCDEF"].into_iter().enumerate() {
        let note = NoteId::parse(spelling).unwrap();
        let tag = 250 + index as u8;
        fixture
            .canonical
            .create_note(
                personal.clone(),
                Mutation {
                    identity: CommandIdentity {
                        scope: personal.scope().clone(),
                        actor: principal.clone(),
                        key: CommandKey::from_bytes([tag; 16]),
                        hash: ContentDigest::from_bytes([tag; 32]),
                    },
                    preconditions: Preconditions::default(),
                    input: CreateNote {
                        note: note.clone(),
                        parent: None,
                        slug: format!("legacy-fixture-{tag}"),
                        class: DocClass::UserDoc,
                        carrier: "# Legacy note\n\nOriginal content.".into(),
                        folder_page: false,
                    },
                },
            )
            .await
            .unwrap();
        let read = call(
            fixture,
            owner,
            tag,
            "get_note",
            json!({"ref":note,"responseFormat":"concise"}),
        )
        .await
        .unwrap();
        assert_eq!(read.structured_content["noteId"], spelling);
        call(fixture, owner, tag, "edit_note", json!({
            "ref":note, "operation":"append", "content":"Written via the legacy ID.",
            "versionToken":read.structured_content["versionToken"], "session":"ses_abcdefghijkl",
        })).await.unwrap();
        let snapshot = fixture
            .canonical
            .get_note(
                personal.clone(),
                GetNote {
                    note,
                    revision: None,
                    causal: CausalBasis::Await(Default::default()),
                },
            )
            .await
            .unwrap();
        assert!(
            snapshot
                .document
                .explicit_read(owner.auth())
                .unwrap()
                .contains("Written via the legacy ID.")
        );
    }

    assert!(
        call(
            fixture,
            owner,
            253,
            "get_note",
            json!({"ref":"ses_abcdefghijkl"})
        )
        .await
        .is_err()
    );
}

#[tokio::test]
async fn sqlite_episode_target_commands_replay_old_receipts_and_survive_account_changes() {
    let _guard = support::AUTH_TEST_LOCK.lock().await;
    exercise_episode_target_commands_replay_old_receipts_and_survive_account_changes(false).await;
}

#[tokio::test]
async fn postgres_episode_target_commands_replay_old_receipts_and_survive_account_changes() {
    let _guard = support::AUTH_TEST_LOCK.lock().await;
    exercise_episode_target_commands_replay_old_receipts_and_survive_account_changes(true).await;
}

async fn exercise_episode_target_commands_replay_old_receipts_and_survive_account_changes(
    pg: bool,
) {
    let fixture = RuntimeFixture::open_named(pg, "episode_command_replay").await;
    let human = &fixture.human;
    let plane = &fixture.control_plane;
    let start = AccountMutation {
        identity: identity(&fixture, human, 110).await,
        input: StartEpisode {
            selector: EpisodeSelector::New {
                requested: EpisodeId::from_bytes([110; 16]),
                name: None,
            },
            project_hint: None,
            active_role: None,
            expected_project_hint: Default::default(),
        },
    };
    let saved = fixture
        .control
        .start_or_resume_episode(human.clone(), start.clone())
        .await
        .unwrap();
    let replayed = plane
        .start_or_resume_episode(human.clone(), start.clone())
        .await
        .unwrap();
    assert_eq!(saved.revision, replayed.revision);
    let EpisodeStartResult::New(ep) = replayed.value else {
        panic!("expected saved episode")
    };

    let mut second = start;
    second.identity.key = CommandKey::from_bytes([111; 16]);
    second.input.selector = EpisodeSelector::New {
        requested: EpisodeId::from_bytes([111; 16]),
        name: None,
    };
    plane
        .start_or_resume_episode(human.clone(), second)
        .await
        .unwrap();

    let first_role = fixture
        .registry
        .catalog()
        .ability_summary(
            human.clone(),
            AbilityIdentity::System {
                name: "research".into(),
            },
        )
        .await
        .unwrap();
    let next_role = fixture
        .registry
        .catalog()
        .ability_summary(
            human.clone(),
            AbilityIdentity::System {
                name: "grooming".into(),
            },
        )
        .await
        .unwrap();
    let full_update = AccountMutation {
        identity: identity(&fixture, human, 112).await,
        input: EpisodeMutation::Full(EpisodeUpdate {
            episode: ep.id.clone(),
            name: ep.name,
            active_role: Some(first_role.reference.clone()),
            project_hint: None,
        }),
    };
    let saved = fixture
        .control
        .update_episode(human.clone(), full_update.clone())
        .await
        .unwrap();
    let replay = plane
        .update_episode(human.clone(), full_update)
        .await
        .unwrap();
    assert_eq!(saved.revision, replay.revision);

    let binding = AccountMutation {
        identity: notarium_core::receipt::AccountCommandIdentity {
            key: CommandKey::from_bytes([113; 16]),
            ..identity(&fixture, human, 113).await
        },
        input: EpisodeMutation::BindRole(BindEpisodeRole {
            episode: ep.id,
            active_role: next_role.reference.clone(),
            project_hint: None,
            clear_project_hint: false,
            expected_project_hint: Default::default(),
        }),
    };
    let rebound = plane.update_episode(human.clone(), binding).await.unwrap();
    assert_eq!(rebound.value.active_role, Some(next_role.reference));
    fixture.close().await;
}

#[tokio::test]
async fn sqlite_ordinary_mcp_calls_resume_flat_session_in_place() {
    let _guard = support::AUTH_TEST_LOCK.lock().await;
    exercise_ordinary_mcp_calls_resume_flat_session_in_place(false).await;
}

#[tokio::test]
async fn postgres_ordinary_mcp_calls_resume_flat_session_in_place() {
    let _guard = support::AUTH_TEST_LOCK.lock().await;
    exercise_ordinary_mcp_calls_resume_flat_session_in_place(true).await;
}

async fn exercise_ordinary_mcp_calls_resume_flat_session_in_place(pg: bool) {
    let fixture = RuntimeFixture::open_named(pg, "episode_mcp_activity").await;
    let human = &fixture.human;
    let start = call(&fixture, human, 115, "start_session", json!({}))
        .await
        .unwrap();
    let session = start.structured_content["session"]["id"].clone();
    let advance = |minutes: i64| {
        fixture
            .storage
            .clock
            .0
            .fetch_add(minutes * 60_000, std::sync::atomic::Ordering::SeqCst);
    };
    advance(20);
    call(&fixture, human, 116, "whoami", json!({"session":session}))
        .await
        .unwrap();
    advance(20);
    let joined = call(
        &fixture,
        human,
        117,
        "start_session",
        json!({"session":{"id":session}}),
    )
    .await
    .unwrap();
    assert_eq!(joined.structured_content["session"]["state"], "resumed");
    assert_eq!(joined.structured_content["session"]["id"], session);
    assert!(
        joined.structured_content["session"]
            .get("parentId")
            .is_none()
    );
    fixture.close().await;
}
