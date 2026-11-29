use super::*;

pub(super) async fn verify_write_admission(
    store: &CanonicalStore,
    scope: &HistoryScope,
    owner: &PrincipalId,
    gate: Option<&PausedObjectRead>,
    local: Option<&TempDataRoot>,
) {
    let restricted = make_human_ctx(
        scope,
        owner.clone(),
        SpaceGrant {
            role: SpaceRole::Owner,
            read_classes: DocClass::all(),
            write_classes: BTreeSet::new(),
            project_root: None,
        },
        true,
        true,
    );
    let put_count = || gate.map_or(0, |gate| gate.data_puts.load(Ordering::SeqCst));
    let before = put_count();
    let create = |seed: u8| CreateNote {
        folder_page: false,
        note: sample_note_id(seed),
        parent: None,
        slug: format!("admission-{seed}"),
        class: DocClass::UserDoc,
        carrier: format!("# Admission {seed}\n"),
    };
    let denied = store
        .create_note(
            restricted.clone(),
            next_mutation(scope, owner, create(0xbd)),
        )
        .await;
    assert!(matches!(
        denied,
        Err(PortError::Domain(DomainError::SpaceReadOnly))
    ));
    let denied = store
        .accept_batch(
            restricted,
            AcceptBatch {
                items: vec![next_mutation(scope, owner, BatchItem::Create(create(0xbe)))],
            },
        )
        .await
        .unwrap();
    assert!(matches!(
        denied.items.as_slice(),
        [Err(DomainError::SpaceReadOnly)]
    ));
    assert_eq!(put_count(), before);
    if let Some(root) = local {
        for text in [create(0xbd).carrier, create(0xbe).carrier] {
            assert!(
                !root
                    .data_root()
                    .blob(&scope.space_id, notarium_syntax::content_digest(&text))
                    .exists()
            );
        }
    }
    if let Some(gate) = gate {
        // An accepted first upload followed by an unavailable second upload discards both private publications.
        let first = create(0xbf);
        let second = create(0xc0);
        let digests = [
            notarium_syntax::content_digest(&first.carrier),
            notarium_syntax::content_digest(&second.carrier),
        ];
        gate.fail_put.store(before + 2, Ordering::SeqCst);
        let result = store
            .accept_batch(
                owner_ctx(scope, owner.clone(), true, true),
                AcceptBatch {
                    items: vec![
                        next_mutation(scope, owner, BatchItem::Create(first)),
                        next_mutation(scope, owner, BatchItem::Create(second)),
                    ],
                },
            )
            .await;
        assert!(matches!(result, Err(PortError::Unavailable(_))));
        assert_eq!(put_count(), before + 2);
        tokio::time::timeout(std::time::Duration::from_secs(10), async {
            loop {
                if store
                    .execute_diagnostic_read_sql_for_test(
                        None,
                        "SELECT COUNT(*) FROM blob_retirements WHERE status='pending'",
                    )
                    .await
                    .unwrap()
                    == 0
                {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(15)).await;
            }
        })
        .await
        .unwrap();
        for digest in digests {
            let hex = digest.to_hex();
            let sql = format!(
                "SELECT COUNT(*) FROM blob_publications WHERE encode(content_blake3,'hex')='{hex}' AND state='retired'"
            );
            assert_eq!(
                store
                    .execute_diagnostic_read_sql_for_test(None, &sql)
                    .await
                    .unwrap(),
                1
            );
        }
    }
}
