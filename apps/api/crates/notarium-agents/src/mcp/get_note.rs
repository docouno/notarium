use super::{EgressTarget, ToolCallContext, corpus, invalid, session};
use notarium_core::{
    DomainError,
    document::{MAX_BATCH_METADATA_BYTES, ViewBlock, ViewState, charge_metadata},
    error::{CommitEffect, OperationalFailure, PortError, RetryAdvice, ValidationReason},
    ids::{ContentDigest, NoteId, SpaceSeq},
    ports::{
        GetNote, GraphNodeId, GraphQuery, GraphTier, GroupKey, PageLimit, SpaceContext, ViewQuery,
        ViewRef,
    },
    query::{FieldFilterAstV1, Predicate, ReadRequest},
    receipt::{AwaitWatermarks, CausalBasis},
    value::{ScalarValue, YamlValue},
};
use notarium_syntax::{frontmatter, markdown, nota};
use serde_json::{Map, Value, json};
use std::collections::BTreeSet;

const MAX_OUTLINE_HEADINGS: usize = 1024;
const MAX_VIEW_ROWS: usize = 50;
const MAX_VIEW_QUERIES: usize = 50;
const MAX_LINK_NODES: usize = 128;

pub(super) struct NoteOutput {
    pub structured: Value,
    pub display: Value,
}

pub(super) async fn get(
    call: &mut ToolCallContext<'_>,
    args: Value,
) -> Result<NoteOutput, PortError> {
    tokio::time::timeout_at(call.deadline, read(call, args))
        .await
        .map_err(|_| {
            PortError::DeadlineExceeded(
                OperationalFailure::new(
                    ContentDigest::from_bytes(*blake3::hash(b"mcp get_note deadline").as_bytes()),
                    CommitEffect::NotCommitted,
                    RetryAdvice::Never,
                    false,
                )
                .expect("read-only deadline"),
            )
        })?
}

async fn read(call: &mut ToolCallContext<'_>, args: Value) -> Result<NoteOutput, PortError> {
    let note = NoteId::parse(
        args["ref"]
            .as_str()
            .ok_or_else(|| invalid(ValidationReason::InvalidQuery))?,
    )?;
    let detailed = args["responseFormat"].as_str() != Some("concise");
    let (ctx, located) = corpus::locate_note_preflight(call, &note).await?;
    let err_checkpoint = call.egress_checkpoint();
    let mut body_recorded = false;
    let mut observed_query_scopes: Vec<(
        notarium_core::model::HistoryScope,
        BTreeSet<notarium_core::classes::DocClass>,
        Option<notarium_core::ids::FolderId>,
    )> = Vec::new();
    let outcome: Result<NoteOutput, PortError> = async {
        let snapshot = call
            .registry
            .engine
            .get_note(
                ctx.with_preflight_taint(),
                GetNote {
                    note: note.clone(),
                    revision: None,
                    causal: CausalBasis::Await(Default::default()),
                },
            )
            .await
            .map_err(note_error)?;
        if snapshot.document.reference().note_id != note {
            return Err(invalid(ValidationReason::SourceMismatch));
        }
        let carrier = corpus::note_document(call, &ctx, &snapshot.document)
            .await
            .map_err(note_error)?;
        body_recorded = true;
        let header = frontmatter::analyze(&carrier, snapshot.document.class())?;
        let markdown = markdown::analyze(&carrier, header.carrier.body)?;
        let views = nota::analyze(&carrier, header.carrier.body, &note, &markdown, false)?.blocks;
        let mut omitted = 0;
        let fields = safe_fields(header.fields.unwrap_or_default(), &mut omitted);
        let mut payload = json!({
            "noteId": note,
            "versionToken": snapshot.document.revision(),
            "class": snapshot.document.class(),
            "spaceId": ctx.scope().space_id,
            "frontmatter": fields,
            "unsafeFrontmatterKeysOmitted": omitted,
        });
        if let Some(provenance) = snapshot.provenance {
            if call.is_in_app() && snapshot.document.path_requires_space_wide(ctx.auth()) {
                call.record_space_metadata_witness(&ctx.scope().space_id)?;
            }
            payload["title"] = json!(provenance.title);
            payload["path"] = json!(provenance.path);
            payload["projectId"] = json!(provenance.project);
            payload["provenance"] = json!({
                "principal": provenance.principal,
                "modifiedAt": provenance.modified_at,
            });
            if provenance.folder_page
                && let Some(folder) = call
                    .registry
                    .engine
                    .resolve_folder_path(
                        call.refresh_space(&ctx)?.with_preflight_taint(),
                        snapshot.parent,
                        String::new(),
                    )
                    .await?
                && folder.cover_note.as_ref() == Some(&note)
                && provenance.path.rsplit_once('/').map_or("", |(dir, _)| dir) == folder.path
            {
                match corpus::folder_metadata(call, &ctx, &folder).await {
                    Ok(_) => {
                        payload["folderPage"] = json!({
                            "status": "present",
                            "folderId": folder.reference.folder_id,
                            "folderPath": folder.path,
                            "noteId": note,
                        })
                    }
                    Err(error) if corpus::hidden(&error) => (),
                    Err(error) => return Err(error),
                }
            }
        }

        // Observe the Space after reading the carrier so the derived reads include
        // both the returned view definition and writes to its candidate notes.
        let head = if detailed {
            let space = session::readable_space(call, &ctx.scope().space_id).await?;
            ctx.scope().check(&space.history)?;
            Some(space.last_seq)
        } else {
            None
        };
        let mut display_body = String::new();
        let mut offset = header.carrier.body.start();
        let mut views_out = Vec::with_capacity(views.len());
        let mut view_rows = MAX_VIEW_ROWS;
        let mut view_bytes = MAX_BATCH_METADATA_BYTES;
        let mut view_rows_truncated = false;
        for (index, view) in views.into_iter().enumerate() {
            display_body.push_str(&carrier[offset..view.span.start()]);
            let result = describe_view(
                call,
                &ctx,
                (&note, snapshot.document.revision()),
                &view,
                index,
                head,
                (&mut view_rows, view_bytes),
                &mut observed_query_scopes,
            )
            .await?;
            view_rows_truncated |= result["rowsTruncated"] == true;
            append_view(
                &mut display_body,
                detailed.then_some(&mut views_out),
                &mut view_bytes,
                result,
            )?;
            offset = view.span.end();
        }
        display_body.push_str(&carrier[offset..header.carrier.body.end()]);
        if let Some(head) = head {
            if markdown.headings.len() > MAX_OUTLINE_HEADINGS {
                payload["outlineTruncated"] = Value::Bool(true);
            }
            payload["outline"] = Value::Array(
                markdown
                    .headings
                    .into_iter()
                    .take(MAX_OUTLINE_HEADINGS)
                    .map(|heading| {
                        json!({
                            "level": heading.level, "title": heading.title,
                        })
                    })
                    .collect(),
            );
            payload["links"] = graph(call, &ctx, &note, head, &mut observed_query_scopes).await?;
            if !views_out.is_empty() {
                payload["views"] = Value::Array(views_out);
                if view_rows_truncated {
                    payload["viewRowsTruncated"] = Value::Bool(true);
                }
            }
        }
        let mut display = payload.clone();
        display["content"] = Value::String(display_body);
        payload["content"] = Value::String(carrier);
        Ok(NoteOutput {
            structured: payload,
            display,
        })
    }
    .await;
    if let Err(error) = outcome {
        let mut extra_foreign = std::collections::BTreeMap::new();
        let is_keeper = matches!(
            call.auth.kind(),
            notarium_core::auth::PrincipalKind::Keeper(_)
        );
        let is_foreign_wide = call.is_in_app()
            && call.auth.pinned_write_space() != Some(&ctx.scope().space_id)
            && !is_keeper
            && ctx.auth().can_access_space_wide(&ctx.scope().space_id);
        let mut final_error = error;
        if !body_recorded && is_foreign_wide {
            extra_foreign.insert(
                ctx.scope().space_id.clone(),
                if located.facts.class == notarium_core::classes::DocClass::Skill {
                    super::ForeignSpaceWitnessKind::Skill
                } else {
                    super::ForeignSpaceWitnessKind::Metadata
                },
            );
        } else if call.is_in_app()
            && !body_recorded
            && notarium_core::auth::PendingTaint::commits_on_error(&final_error)
            && !corpus::provider_hidden(&final_error)
            && let Err(witness_err) =
                corpus::record_note_origin_scope_by_id(call, &ctx, &note).await
        {
            final_error = call.collapse_hidden(witness_err);
        }
        if is_foreign_wide
            && observed_query_scopes
                .iter()
                .any(|(_, _, project)| project.is_none())
        {
            super::merge_foreign_space(
                &mut extra_foreign,
                ctx.scope().space_id.clone(),
                super::ForeignSpaceWitnessKind::Metadata,
            );
        }
        let mut known_scopes = Vec::with_capacity(1 + observed_query_scopes.len());
        known_scopes.push(super::RejectedKnownScope::NoteFacts {
            history: ctx.scope(),
            facts: &located.facts,
        });
        for (history, classes, project) in &observed_query_scopes {
            known_scopes.push(super::RejectedKnownScope::Classes {
                history,
                classes,
                project: Some(super::RequiredProjectScope::from_option(project.as_ref())),
            });
        }
        let settled = call
            .settle_rejected_error_egress(
                err_checkpoint.clone(),
                err_checkpoint,
                &known_scopes,
                extra_foreign,
                final_error,
            )
            .await?;
        return Err(settled);
    }
    outcome
}

fn append_view(
    display: &mut String,
    views: Option<&mut Vec<Value>>,
    remaining: &mut usize,
    result: Value,
) -> Result<(), PortError> {
    let encoded =
        serde_json::to_string(&result).map_err(|_| invalid(ValidationReason::InvalidState))?;
    let framing = match &views {
        Some(items) if items.is_empty() => 2, // Array brackets.
        Some(_) => 1,                         // Separator.
        None => 0,
    };
    charge_metadata(remaining, encoded.len() + framing)?;
    display.push_str("\n[nota view] ");
    display.push_str(&encoded);
    display.push('\n');
    if let Some(views) = views {
        views.push(result);
    }
    Ok(())
}

fn charge_group_text(remaining: &mut usize, group: &GroupKey) -> Result<(), PortError> {
    if let GroupKey::Value(ScalarValue::String(text)) = group {
        charge_metadata(remaining, text.len())?;
    }
    Ok(())
}

fn record_observed_query_scope(
    call: &ToolCallContext<'_>,
    query_scope: &SpaceContext,
    observed: &mut Vec<(
        notarium_core::model::HistoryScope,
        BTreeSet<notarium_core::classes::DocClass>,
        Option<notarium_core::ids::FolderId>,
    )>,
) {
    if !call.is_in_app() {
        return;
    }
    let Some(grant) = query_scope
        .auth()
        .spaces()
        .get(&query_scope.scope().space_id)
    else {
        return;
    };
    let entry = (
        query_scope.scope().clone(),
        grant.read_classes.clone(),
        grant.project_root.clone(),
    );
    if !observed.contains(&entry) {
        observed.push(entry);
    }
}

#[allow(clippy::too_many_arguments)]
async fn describe_view(
    call: &mut ToolCallContext<'_>,
    ctx: &SpaceContext,
    (note, note_revision): (&NoteId, &notarium_core::ids::RevisionId),
    view: &ViewBlock,
    index: usize,
    head: Option<SpaceSeq>,
    (remaining, mut bytes): (&mut usize, usize),
    observed_query_scopes: &mut Vec<(
        notarium_core::model::HistoryScope,
        BTreeSet<notarium_core::classes::DocClass>,
        Option<notarium_core::ids::FolderId>,
    )>,
) -> Result<Value, PortError> {
    let mut item = json!({"block": index + 1});
    let Some(key) = &view.id else {
        item["status"] = json!("invalid");
        return Ok(item);
    };
    if view.state != ViewState::Ready {
        item["status"] = json!("invalid");
        return Ok(item);
    }
    item["viewRef"] = json!(format!("{note}:{key}"));
    let Some(head) = head else {
        return Ok(item);
    };
    if index >= MAX_VIEW_QUERIES || *remaining == 0 {
        item["status"] = json!("incomplete");
        item["rowsTruncated"] = json!(true);
        return Ok(item);
    }
    const MAX_VIEW_SCAN_PAGES: usize = 8;
    let budget = *remaining;
    let external = matches!(call.target, EgressTarget::ExternalMcp);
    let page_limit = PageLimit::new(if external {
        budget as u16
    } else {
        (budget as u16).max(MAX_VIEW_ROWS as u16)
    })?;
    let mut request = ReadRequest::Open {
        query: ViewQuery {
            view: ViewRef {
                note: note.clone(),
                key: key.clone(),
            },
            filter: unconstrained(),
            sort: None,
            group_by: None,
            limit: page_limit,
        },
        causal: CausalBasis::Await(AwaitWatermarks::at(ctx.scope().clone(), head)),
    };
    let mut rows = Vec::new();
    let mut rows_truncated = false;
    let mut page_incomplete = false;
    let mut projected_seq = head;
    let mut canonical_seq = head;
    let Some(narrowed) = call.try_narrowed_space(ctx.scope().clone()).await? else {
        item["status"] = json!("ready");
        item["rows"] = Value::Array(Vec::new());
        return Ok(item);
    };
    let query_scope = narrowed.scope;
    record_observed_query_scope(call, &query_scope, observed_query_scopes);
    for page_idx in 0..MAX_VIEW_SCAN_PAGES {
        let result = call
            .registry
            .engine
            .query_view(query_scope.clone(), request)
            .await;
        let page = match result {
            Ok(page) => page,
            Err(error) => match view_error_status(&error) {
                Some(status) => {
                    item["status"] = json!(status);
                    return Ok(item);
                }
                None => return Err(error),
            },
        };
        ctx.scope().check(&page.rows.scope)?;
        if &page.view_revision != note_revision {
            item["status"] = json!("incomplete");
            return Ok(item);
        }
        if page_idx == 0 {
            if page.source_folder.space_id != query_scope.scope().space_id {
                return Err(invalid(ValidationReason::SourceMismatch));
            }
            let view_origin =
                match corpus::record_folder_origin_info(call, &query_scope, &page.source_folder)
                    .await
                {
                    Ok(origin) => origin,
                    Err(error) => match view_error_status(&error) {
                        Some(status) => {
                            item["status"] = json!(status);
                            return Ok(item);
                        }
                        None => return Err(error),
                    },
                };
            if let Some(origin) = view_origin {
                if origin.project != page.source_project
                    && let Err(error) = corpus::witness_folder_project_change(call, &query_scope)
                {
                    match view_error_status(&error) {
                        Some(status) => {
                            item["status"] = json!(status);
                            return Ok(item);
                        }
                        None => return Err(error),
                    }
                }
                let space_id = &query_scope.scope().space_id;
                if !query_scope.auth().is_instance_space(space_id)
                    && query_scope.auth().can_access_space_wide(space_id)
                {
                    call.record_space_metadata_witness(space_id)?;
                }
            }
            projected_seq = page.rows.projected_seq;
            canonical_seq = page.rows.canonical_seq;
            // Bound large strings while building a single block. Only append_view
            // charges the exact encoded size against the note's shared budget.
            if external {
                if page.groups.len() > MAX_VIEW_ROWS {
                    item["groupsTruncated"] = json!(true);
                }
                let mut groups = Vec::new();
                for group in page.groups.into_iter().take(MAX_VIEW_ROWS) {
                    charge_group_text(&mut bytes, &group.group)?;
                    groups.push(json!({"group": group.group, "count": group.count}));
                }
                item["groups"] = Value::Array(groups);
            }
        }
        page_incomplete |= page.rows.incomplete;
        for row in page.rows.items {
            let proof = row.card.document.provenance();
            if *remaining == 0 {
                match corpus::note_metadata(call, ctx, proof).await {
                    Ok(()) => {
                        rows_truncated = true;
                        break;
                    }
                    Err(error) if corpus::hidden(&error) => continue,
                    Err(error) => return Err(error),
                }
            }
            match corpus::note_metadata(call, ctx, proof).await {
                Ok(()) => {
                    corpus::record_note_path(call, &query_scope, proof)?;
                    charge_metadata(&mut bytes, row.card.title.len() + row.card.path.len())?;
                    charge_group_text(&mut bytes, &row.group)?;
                    let mut fields = json!({"id": proof.reference().note_id, "group": row.group});
                    fields["title"] = Value::String(row.card.title);
                    fields["filePath"] = Value::String(row.card.path);
                    rows.push(fields);
                    *remaining -= 1;
                }
                Err(error) if corpus::hidden(&error) => (),
                Err(error) => return Err(error),
            }
        }
        if rows_truncated {
            break;
        }
        let Some(next_cursor) = page.rows.next else {
            break;
        };
        if external {
            rows_truncated = true;
            break;
        }
        if page_idx + 1 == MAX_VIEW_SCAN_PAGES {
            rows_truncated = true;
            break;
        }
        request = ReadRequest::Continue {
            cursor: next_cursor,
        };
    }
    let incomplete = page_incomplete || projected_seq < head.max(canonical_seq) || rows_truncated;
    item["status"] = json!(if incomplete { "incomplete" } else { "ready" });
    item["rows"] = Value::Array(rows);
    if rows_truncated {
        item["rowsTruncated"] = json!(true);
    }
    Ok(item)
}

async fn graph(
    call: &mut ToolCallContext<'_>,
    ctx: &SpaceContext,
    note: &NoteId,
    head: SpaceSeq,
    observed_query_scopes: &mut Vec<(
        notarium_core::model::HistoryScope,
        BTreeSet<notarium_core::classes::DocClass>,
        Option<notarium_core::ids::FolderId>,
    )>,
) -> Result<Value, PortError> {
    let external = matches!(call.target, EgressTarget::ExternalMcp);
    let Some(narrowed) = call.try_narrowed_space(ctx.scope().clone()).await? else {
        return Ok(json!({"status": "ready", "edges": []}));
    };
    let query_scope = narrowed.scope;
    record_observed_query_scope(call, &query_scope, observed_query_scopes);
    let result = call
        .registry
        .engine
        .query_graph(
            query_scope,
            GraphQuery {
                tier: GraphTier::Neighborhood {
                    note: note.clone(),
                    hops: 1,
                },
                filter: unconstrained(),
                causal: Some(CausalBasis::Await(AwaitWatermarks::at(
                    ctx.scope().clone(),
                    head,
                ))),
            },
        )
        .await;
    let graph = match result {
        Ok(graph) => graph,
        Err(error) if optional_projection(&error) => {
            return Ok(json!({"status": "incomplete", "edges": []}));
        }
        Err(error) => return Err(error),
    };
    ctx.scope().check(&graph.cut.scope)?;
    let mut admitted = BTreeSet::from([note.clone()]);
    let mut admitted_neighbors = 0usize;
    let mut admitted_truncated = false;
    for node in graph.nodes {
        let (GraphNodeId::Note(id), Some(card)) = (node.id, node.card) else {
            continue;
        };
        if id == *note {
            continue;
        }
        let proof = card.document.provenance();
        if proof.reference().note_id != id {
            return Err(invalid(ValidationReason::SourceMismatch));
        }
        if admitted_neighbors >= MAX_LINK_NODES {
            match corpus::note_metadata(call, ctx, proof).await {
                Ok(()) => {
                    admitted_truncated = true;
                    break;
                }
                Err(error) if corpus::hidden(&error) => continue,
                Err(error) => return Err(error),
            }
        }
        match corpus::note_metadata(call, ctx, proof).await {
            Ok(()) => {
                if admitted.insert(id) {
                    admitted_neighbors += 1;
                }
            }
            Err(error) if corpus::hidden(&error) => (),
            Err(error) => return Err(error),
        }
    }
    let edges: Vec<_> = graph
        .edges
        .into_iter()
        .filter_map(|edge| match (edge.source, edge.target) {
            (GraphNodeId::Note(source), GraphNodeId::Note(target))
                if admitted.contains(&source) && admitted.contains(&target) =>
            {
                Some(json!({"from": source, "to": target, "weight": edge.weight}))
            }
            _ => None,
        })
        .collect();
    const MAX_GRAPH_EDGES: usize = 16_000;
    let admitted_edge_truncated = graph.truncated && edges.len() >= MAX_GRAPH_EDGES;
    let incomplete = graph.cut.projected_seq < head.max(graph.cut.canonical_seq)
        || admitted_truncated
        || admitted_edge_truncated
        || (external && graph.truncated);
    Ok(json!({"status": if incomplete { "incomplete" } else { "ready" }, "edges": edges}))
}

fn safe_fields(
    fields: std::collections::BTreeMap<String, YamlValue>,
    omitted: &mut usize,
) -> Map<String, Value> {
    fields
        .into_iter()
        .filter_map(|(key, value)| {
            if corpus::validate_field_key(&key).is_err() {
                *omitted += 1;
                None
            } else {
                Some((key, yaml_json(value, omitted)))
            }
        })
        .collect()
}

fn yaml_json(value: YamlValue, omitted: &mut usize) -> Value {
    match value {
        YamlValue::Null => Value::Null,
        YamlValue::Bool(value) => Value::Bool(value),
        YamlValue::String(value) => Value::String(value),
        YamlValue::Number(value) => Value::Number(value.as_json().clone()),
        YamlValue::Sequence(items) => Value::Array(
            items
                .into_iter()
                .map(|item| yaml_json(item, omitted))
                .collect(),
        ),
        YamlValue::Mapping(fields) => Value::Object(safe_fields(fields, omitted)),
    }
}

fn note_error(error: PortError) -> PortError {
    if corpus::hidden(&error) {
        DomainError::ResourceNotFound.into()
    } else {
        error
    }
}

fn view_error_status(error: &PortError) -> Option<&'static str> {
    if matches!(error, PortError::Unavailable(_)) || corpus::hidden(error) {
        return Some("incomplete");
    }
    let PortError::Domain(DomainError::ValidationFailed { diagnostic }) = error else {
        return None;
    };
    match diagnostic.reason {
        ValidationReason::InvalidView
        | ValidationReason::DuplicateViewId
        | ValidationReason::PendingView
        | ValidationReason::UnsupportedQueryVersion
        | ValidationReason::UnsupportedSortType
        | ValidationReason::InvalidQuery
        | ValidationReason::InvalidRange
        | ValidationReason::InvalidDate
        | ValidationReason::InvalidTimestamp
        | ValidationReason::InvalidNumber
        | ValidationReason::InvalidLimit => Some("invalid"),
        ValidationReason::NotReady
        | ValidationReason::CursorStale
        | ValidationReason::GenerationMismatch => Some("incomplete"),
        ValidationReason::InvalidId
        | ValidationReason::InvalidDigest
        | ValidationReason::SequenceOverflow
        | ValidationReason::ZeroReceipt
        | ValidationReason::InvalidSpan
        | ValidationReason::InvalidUtf8
        | ValidationReason::InvalidUtf16
        | ValidationReason::SourceMismatch
        | ValidationReason::OverlappingEdits
        | ValidationReason::OriginMismatch
        | ValidationReason::HistoryIncarnationMismatch
        | ValidationReason::CursorScopeMismatch
        | ValidationReason::InvalidCutoff
        | ValidationReason::PurgeResync
        | ValidationReason::ReceiptLimitExceeded
        | ValidationReason::InvalidAuthority
        | ValidationReason::ClassMismatch
        | ValidationReason::ClassEgressForbidden
        | ValidationReason::ProviderConsentRequired
        | ValidationReason::ProviderContentFiltered
        | ValidationReason::ProtectedField
        | ValidationReason::InvalidPathComponent
        | ValidationReason::FilenameTooLong
        | ValidationReason::TitleTooLong
        | ValidationReason::DisallowedCodePoint
        | ValidationReason::ForbiddenKey
        | ValidationReason::InvalidYaml
        | ValidationReason::FmNotWritable
        | ValidationReason::UnterminatedFrontmatter
        | ValidationReason::DuplicateKey
        | ValidationReason::AmbiguousClass
        | ValidationReason::AmbiguousSection
        | ValidationReason::UnsupportedContainer
        | ValidationReason::InvalidAgeCarrier
        | ValidationReason::InvalidArmor
        | ValidationReason::MissingModelProfile
        | ValidationReason::TokenBudgetExceeded
        | ValidationReason::InvalidState
        | ValidationReason::BudgetExceeded
        | ValidationReason::InvalidArchive
        | ValidationReason::UnsupportedArchiveEntry
        | ValidationReason::ArchivePathConflict
        | ValidationReason::ScopeMismatch => None,
    }
}

fn optional_projection(error: &PortError) -> bool {
    matches!(error, PortError::Unavailable(_))
        || corpus::hidden(error)
        || matches!(
            error, PortError::Domain(DomainError::ValidationFailed { diagnostic })
                if matches!(
                    diagnostic.reason,
                    ValidationReason::BudgetExceeded
                        | ValidationReason::NotReady
                        | ValidationReason::CursorStale
                        | ValidationReason::GenerationMismatch
                )
        )
}

fn unconstrained() -> FieldFilterAstV1 {
    FieldFilterAstV1 {
        version: 1,
        predicate: Predicate::All(Vec::new()),
    }
}

#[test]
fn get_note_view_budget_counts_repeated_rows_and_escaped_groups_across_blocks() {
    let row = json!({"title": "α\"β", "filePath": "shelf/book.md"});
    let first = json!({"block": 1, "rows": [row]});
    let second = json!({"block": 2, "rows": [row], "groups": [{"group": "a\nb", "count": 1}]});
    let mut remaining = json!([first, second]).to_string().len();
    let mut views = Vec::new();
    let mut display = String::from("Reading list");
    append_view(
        &mut display,
        Some(&mut views),
        &mut remaining,
        first.clone(),
    )
    .unwrap();

    let mut short = remaining - 1;
    let rejected = append_view(&mut display, Some(&mut views), &mut short, second.clone());
    assert!(matches!(
        rejected,
        Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
            if diagnostic.reason == ValidationReason::BudgetExceeded
    ));
    assert_eq!(views, std::slice::from_ref(&first));
    assert_eq!(display, format!("Reading list\n[nota view] {first}\n"));

    append_view(
        &mut display,
        Some(&mut views),
        &mut remaining,
        second.clone(),
    )
    .unwrap();
    assert_eq!(remaining, 0);
    assert_eq!(
        display,
        format!("Reading list\n[nota view] {first}\n\n[nota view] {second}\n")
    );
    assert_eq!(views, [first, second]);
}

#[test]
fn get_note_budget_overflow_is_optional_only_for_links() {
    let overflow = invalid(ValidationReason::BudgetExceeded);
    assert!(optional_projection(&overflow));
    assert_eq!(view_error_status(&overflow), None);
    assert!(!optional_projection(&invalid(
        ValidationReason::SourceMismatch
    )));
}
