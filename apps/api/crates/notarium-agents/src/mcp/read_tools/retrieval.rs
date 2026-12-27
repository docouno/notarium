use super::{
    super::{EgressTarget, ToolCallContext, ToolName, corpus, decode, derive_digest, invalid},
    predicates::unrestricted,
    scope::targets,
};
use notarium_core::{
    DomainError,
    auth::EngineAuthContext,
    classes::{ClassifiedMetadata, DocClass},
    error::{PortError, ValidationReason},
    ids::{EpisodeId, NoteId, RequestId},
    model::FolderRef,
    ports::{
        AgentRetrieval, PageLimit, PortFuture, RecallQuery, RetrievalKind, SearchDegradation,
        SearchHit, SearchQuery, SearchRecipient, SpaceContext,
    },
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeSet;

const MAX_CANDIDATES: usize = 200;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Args {
    query: String,
    project: Option<String>,
    session: Option<EpisodeId>,
    class: Option<DocClass>,
    response_format: Option<Format>,
    limit: Option<u16>,
    budget_tokens: Option<u32>,
    depth: Option<u8>,
    max_per_source: Option<u16>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Format {
    Concise,
    Detailed,
}

struct Recipient<'a, 'registry> {
    call: &'a ToolCallContext<'registry>,
    scope: &'a SpaceContext,
    classes: &'a BTreeSet<DocClass>,
    project: Option<&'a FolderRef>,
    source_classes: Option<BTreeSet<DocClass>>,
    source_project: Option<Option<FolderRef>>,
    max_note_tokens: Option<u32>,
}

impl SearchRecipient for Recipient<'_, '_> {
    fn filters_notes(&self) -> bool {
        // The live project may have changed since the ranked snapshot.
        self.project.is_some() || !matches!(self.call.target, EgressTarget::ExternalMcp)
    }

    fn requires_steady_state_preflight(&self) -> bool {
        !matches!(self.call.target, EgressTarget::ExternalMcp)
    }

    fn admit<'a>(&'a self, card: &'a ClassifiedMetadata) -> PortFuture<'a, bool> {
        Box::pin(async move {
            if !matches_target(card, self.classes, self.project, self.scope.auth()) {
                return Ok(false);
            }
            match corpus::admit_search_card(self.call, self.scope, card).await {
                Ok(()) => Ok(true),
                Err(error) if corpus::hidden(&error) => Ok(false),
                Err(error) => Err(error),
            }
        })
    }

    fn framing_tokens(&self, note: &NoteId, first_chunk: bool) -> u32 {
        framing_tokens(note, first_chunk)
    }

    fn title_only_framing_tokens(&self, note: &NoteId) -> u32 {
        title_only_framing_tokens(note)
    }

    fn max_note_tokens(&self) -> Option<u32> {
        self.max_note_tokens
    }

    fn query_source_classes(&self) -> Option<BTreeSet<DocClass>> {
        self.source_classes.clone()
    }

    fn query_source_project(&self) -> Option<Option<FolderRef>> {
        self.source_project.clone()
    }
}

fn matches_target(
    card: &ClassifiedMetadata,
    classes: &BTreeSet<DocClass>,
    project: Option<&FolderRef>,
    auth: &EngineAuthContext,
) -> bool {
    classes.contains(&card.class())
        && classes.contains(&card.current_class())
        && project.is_none_or(|project| card.in_project_subtree(project, auth))
}

fn title_only_framing_tokens(note: &NoteId) -> u32 {
    // The heading is "## <note>\n" with no chunk trailer when there are no chunks.
    4 + note.as_str().len() as u32
}

fn framing_tokens(note: &NoteId, first_chunk: bool) -> u32 {
    // The heading is "## <note>\n" and each chunk ends with two newlines.
    let heading = if first_chunk {
        title_only_framing_tokens(note)
    } else {
        0
    };
    heading + 2
}

pub(super) async fn retrieve(
    call: &mut ToolCallContext<'_>,
    name: ToolName,
    args: Value,
) -> Result<Value, PortError> {
    let args: Args = decode(args)?;
    let recall = name == ToolName::Recall;
    let external = matches!(call.target, EgressTarget::ExternalMcp);
    let classes = match args.class {
        Some(DocClass::EncryptedNote) => {
            return Err(invalid(ValidationReason::ClassEgressForbidden));
        }
        Some(class) => BTreeSet::from([class]),
        None => BTreeSet::from([DocClass::UserDoc, DocClass::AgentMemory]),
    };
    let limit = usize::from(args.limit.unwrap_or(if recall { 100 } else { 20 }));
    let budget = args.budget_tokens.unwrap_or(4000);
    // Validate pure query/numeric limits before resolving any target Space so
    // malformed requests never act as zero-taint project-slug oracles.
    if args.query.len() > 4096 {
        return Err(invalid(ValidationReason::InvalidQuery));
    }
    let top_k =
        PageLimit::new(u16::try_from(limit).map_err(|_| invalid(ValidationReason::InvalidLimit))?)?;
    let (source_budget, max_per_source) = if recall {
        if args.depth.unwrap_or(1) > RecallQuery::MAX_GRAPH_DEPTH {
            return Err(invalid(ValidationReason::InvalidLimit));
        }
        if !(1..=131_072).contains(&budget) {
            return Err(invalid(ValidationReason::TokenBudgetExceeded));
        }
        let source_budget = args
            .max_per_source
            .map_or_else(|| (budget / 2).max(1).min(u32::from(u16::MAX)), u32::from)
            .min(budget);
        let source_cap =
            u16::try_from(source_budget).map_err(|_| invalid(ValidationReason::InvalidLimit))?;
        if source_cap == 0 {
            return Err(invalid(ValidationReason::TokenBudgetExceeded));
        }
        (source_budget, Some(source_cap))
    } else {
        (budget, None)
    };
    let mut remaining = budget;
    let resolved = targets(call, args.project.as_deref(), args.session.as_ref()).await?;
    let targeted_project = resolved.targeted_project;
    let mut candidates = Vec::new();
    let mut candidate_bytes = 0usize;
    let mut truncated = false;
    let mut own_degradation = BTreeSet::new();
    let mut foreign_degradation = BTreeSet::new();
    let mut any_vector_ran = false;
    let mut observed_scope: Option<(
        notarium_core::model::HistoryScope,
        BTreeSet<DocClass>,
        Option<notarium_core::ids::FolderId>,
    )> = None;
    let mut observed_foreign_space: Option<notarium_core::ids::SpaceId> = None;
    let mut observed_foreign_skill_space = false;
    let err_checkpoint = call.egress_checkpoint();
    let target = resolved.target;
    let outcome: Result<Value, PortError> = async {
        let mut delivery_scope: Option<SpaceContext> = None;
        if let Some(target) = target.as_ref() {
            let foreign_space = call.is_in_app()
                && !call.auth.is_instance_space(&target.scope.space_id)
                && call
                    .auth
                    .pinned_write_space()
                    .is_some_and(|pin| pin != &target.scope.space_id);
            let mut effective_classes = classes.clone();
            let mut effective_project = target.project.clone();
            let mut run_query = true;
            let mut source_classes = None;
            let mut source_project = None;
            let maybe_scope = if call.is_in_app() {
                if let Some(narrowed) = call.try_narrowed_space(target.scope.clone()).await? {
                    let scope = narrowed.scope;
                    if let Some(allowed) = &narrowed.allowed_classes {
                        effective_classes.retain(|class| allowed.contains(class));
                    }
                    if let Some(confined) = &narrowed.project_only {
                        if effective_project
                            .as_ref()
                            .is_some_and(|existing| existing != confined)
                        {
                            run_query = false;
                        } else {
                            effective_project = Some(confined.clone());
                        }
                    }
                    // Profiles remain Space-wide even when stored inside a project.
                    if effective_project.is_some() {
                        effective_classes.remove(&DocClass::Profile);
                    }
                    let observed_project =
                        if scope.auth().can_access_space_wide(&scope.scope().space_id) {
                            None
                        } else {
                            effective_project.as_ref().map(|p| p.folder_id.clone())
                        };
                    observed_scope = Some((
                        scope.scope().clone(),
                        effective_classes.clone(),
                        observed_project,
                    ));
                    if run_query {
                        if foreign_space
                            && targeted_project
                            && scope.auth().can_access_space_wide(&scope.scope().space_id)
                        {
                            // Targeting a consented foreign project observes that Space even
                            // when class intersection leaves no searchable classes or zero hits.
                            call.auth.taint().mark_external_read();
                            observed_foreign_space = Some(scope.scope().space_id.clone());
                        }
                        if targeted_project && let Some(proj) = &effective_project {
                            corpus::record_folder_origin(call, &scope, proj).await?;
                        }
                        source_classes = narrowed.allowed_classes;
                        source_project = Some(narrowed.project_only);
                    }
                    Some(scope)
                } else {
                    run_query = false;
                    None
                }
            } else {
                let scope = call.confined_space(target.scope.clone()).await?;
                if effective_project.is_some() {
                    effective_classes.remove(&DocClass::Profile);
                }
                observed_scope = Some((
                    scope.scope().clone(),
                    effective_classes.clone(),
                    effective_project.as_ref().map(|p| p.folder_id.clone()),
                ));
                Some(scope)
            };
            if let Some(mut scope) = maybe_scope {
                // Scope remote query intent ids to this tool invocation so multi-step
                // chat/keeper runs sharing one run RequestId can issue repeated search
                // or recall calls without colliding on provider_call_log intent keys.
                let req_digest = derive_digest(
                    "notarium.mcp.retrieval.request.v1",
                    &[
                        call.request.as_str().as_bytes(),
                        call.request_key.as_str().as_bytes(),
                        if recall { b"recall" } else { b"search" },
                    ],
                );
                scope.budget.request = RequestId::from_bytes(
                    req_digest.as_bytes()[..16]
                        .try_into()
                        .expect("fixed digest"),
                );
                delivery_scope = Some(scope.clone());
                if run_query && !effective_classes.is_empty() {
                    if foreign_space
                        && scope.auth().can_access_space_wide(&scope.scope().space_id)
                        && effective_classes.contains(&DocClass::Skill)
                    {
                        // Re-verify live Skill consent after any async folder-origin read
                        // so a 0-hit result never emits a stale `skill_spaces` witness.
                        if call
                            .witness_foreign_space_error_if_live(
                                &scope.scope().space_id,
                                super::super::ForeignSpaceWitnessKind::Skill,
                                Some(scope.scope()),
                            )
                            .await?
                        {
                            observed_foreign_skill_space = true;
                        } else {
                            effective_classes.remove(&DocClass::Skill);
                            if let Some((_, recorded_classes, _)) = &mut observed_scope {
                                *recorded_classes = effective_classes.clone();
                            }
                            if effective_classes.is_empty()
                                && !call
                                    .egress_delta_live_allowed_fresh(
                                        &call.egress_delta_since(&err_checkpoint),
                                        Some((
                                            scope.scope(),
                                            None,
                                            Some(super::super::RequiredProjectScope::SpaceWide),
                                        )),
                                    )
                                    .await?
                            {
                                call.rollback_egress(err_checkpoint.clone());
                                return Err(DomainError::ResourceNotFound.into());
                            }
                        }
                    }
                    if !effective_classes.is_empty() {
                        let query = SearchQuery {
                            text: args.query.clone(),
                            filter: unrestricted(),
                            classes: effective_classes.clone(),
                            top_k,
                            model: None,
                            causal: target.causal(),
                            include_chats: false,
                            // The root also shares storage with Space abilities and memory.
                            // An implicit project pin already excludes them by authority.
                            exclude_space_service: target.selected_root,
                            folder: effective_project
                                .as_ref()
                                .map(|project| project.folder_id.clone()),
                        };
                        let recipient = Recipient {
                            call,
                            scope: &scope,
                            classes: &effective_classes,
                            project: effective_project.as_ref(),
                            source_classes,
                            source_project,
                            max_note_tokens: recall.then_some(budget),
                        };
                        let result = if recall {
                            call.registry
                                .engine
                                .recall_for(
                                    scope.clone(),
                                    RecallQuery {
                                        query,
                                        graph_depth: args.depth.unwrap_or(1),
                                        token_budget: budget,
                                        max_per_source,
                                    },
                                    Some(&recipient),
                                )
                                .await
                        } else {
                            let recipient = recipient
                                .filters_notes()
                                .then_some(&recipient as &dyn SearchRecipient);
                            call.registry
                                .engine
                                .search_for(scope.clone(), query, recipient)
                                .await
                        }?;
                        target.scope.check(&result.cut.scope)?;
                        if result.hits.len() > usize::from(top_k.get()) {
                            return Err(invalid(ValidationReason::InvalidState));
                        }
                        truncated |= result.truncated;
                        if let Some(reason) = result.degraded {
                            if foreign_space {
                                foreign_degradation.insert(degraded(reason));
                            } else {
                                own_degradation.insert(degraded(reason));
                            }
                        } else if call.registry.vector_search && !args.query.trim().is_empty() {
                            any_vector_ran = true;
                        }
                        const MAX_IN_APP_CANDIDATES: usize = 4096;
                        const MAX_CANDIDATE_BYTES: usize = 16 * 1024 * 1024;
                        let hit_byte_size = |hit: &notarium_core::ports::SearchHit| -> usize {
                            hit.card
                                .title
                                .len()
                                .saturating_add(hit.card.path.len())
                                .saturating_add(
                                    hit.chunks
                                        .iter()
                                        .map(|chunk| chunk.text().len())
                                        .sum::<usize>(),
                                )
                        };
                        for mut hit in result.hits {
                            let metadata = hit.card.document.provenance();
                            if metadata.reference().space_id != target.scope.space_id
                                || !hit.score.is_finite()
                            {
                                return Err(invalid(ValidationReason::SourceMismatch));
                            }
                            if !matches_target(
                                metadata,
                                &effective_classes,
                                effective_project.as_ref(),
                                scope.auth(),
                            ) {
                                continue;
                            }
                            if recall {
                                let note_id = &metadata.reference().note_id;
                                let eligible = if hit.chunks.is_empty() {
                                    title_only_framing_tokens(note_id) <= budget
                                } else {
                                    let first_charge = framing_tokens(note_id, true);
                                    let tail_charge = framing_tokens(note_id, false);
                                    let any_first = hit.chunks.iter().any(|chunk| {
                                        let tokens = chunk.part().tokens();
                                        tokens <= source_budget
                                            && tokens.saturating_add(first_charge) <= budget
                                    });
                                    if any_first {
                                        let before_len = hit.chunks.len();
                                        hit.chunks.retain(|chunk| {
                                            let tokens = chunk.part().tokens();
                                            tokens <= source_budget
                                                && tokens.saturating_add(tail_charge) <= budget
                                        });
                                        if hit.chunks.len() < before_len {
                                            truncated = true;
                                        }
                                    }
                                    any_first
                                };
                                if !eligible {
                                    truncated = true;
                                    continue;
                                }
                            }
                            let hit_bytes = hit_byte_size(&hit);
                            candidate_bytes = candidate_bytes.saturating_add(hit_bytes);
                            if (!external && candidates.len() >= MAX_IN_APP_CANDIDATES)
                                || candidate_bytes > MAX_CANDIDATE_BYTES
                            {
                                return Err(invalid(ValidationReason::BudgetExceeded));
                            }
                            candidates.push(hit);
                        }
                        if external && candidates.len() > MAX_CANDIDATES {
                            candidates.sort_by(rank);
                            candidates.truncate(MAX_CANDIDATES);
                            truncated = true;
                        }
                    }
                }
            }
        }
        candidates.sort_by(rank);
        let mut seen = BTreeSet::new();
        let mut hits = Vec::new();
        let mut output = Vec::new();
        let mut combined = String::new();
        let mut best = None;

        if let Some(narrowed_scope) = delivery_scope {
            if recall {
                struct RecalledNote {
                    hit: notarium_core::ports::SearchHit,
                    scope: SpaceContext,
                    selection: Option<super::super::ProviderSelection>,
                    source_remaining: u32,
                    parts: Vec<(usize, String)>,
                    first_chunk_idx: Option<usize>,
                }

                // Pass 1: admit up to `limit` distinct notes in score order,
                // taking each note's best eligible chunk first.
                let mut recalled: Vec<RecalledNote> = Vec::new();
                for hit in candidates {
                    let scope = narrowed_scope.clone();
                    let metadata = hit.card.document.provenance();
                    let reference = metadata.reference();
                    let key = (reference.space_id.clone(), reference.note_id.clone());
                    if seen.contains(&key) {
                        continue;
                    }
                    if recalled.len() >= limit {
                        truncated = true;
                        break;
                    }
                    let title_charge = title_only_framing_tokens(&reference.note_id);
                    let header_charge = framing_tokens(&reference.note_id, true);
                    if hit.chunks.is_empty() {
                        if title_charge > remaining {
                            truncated = true;
                            continue;
                        }
                    } else if !hit.chunks.iter().any(|chunk| {
                        let tokens = chunk.part().tokens();
                        tokens <= source_budget && tokens.saturating_add(header_charge) <= remaining
                    }) {
                        truncated = true;
                        continue;
                    }
                    let egress_checkpoint = call.egress_checkpoint();
                    let selection =
                        match corpus::note_metadata_selection(call, &scope, metadata).await {
                            Ok(selection) => selection,
                            Err(error) if corpus::hidden(&error) => continue,
                            Err(error) => return Err(error),
                        };
                    if hit.chunks.is_empty() {
                        match corpus::admit_metadata_with_selection(
                            call,
                            &scope,
                            metadata,
                            selection.as_ref(),
                        )
                        .await
                        {
                            Ok(()) => {}
                            Err(error) if corpus::hidden(&error) => {
                                call.rollback_egress(egress_checkpoint);
                                continue;
                            }
                            Err(error) => return Err(error),
                        }
                        remaining -= title_charge;
                        best.get_or_insert(hit.score);
                        seen.insert(key);
                        recalled.push(RecalledNote {
                            hit,
                            scope,
                            selection,
                            source_remaining: source_budget,
                            parts: Vec::new(),
                            first_chunk_idx: None,
                        });
                        continue;
                    }
                    let mut first_part = None;
                    for (chunk_idx, chunk) in hit.chunks.iter().enumerate() {
                        if chunk.provenance().reference() != reference
                            || chunk.provenance().revision() != metadata.revision()
                            || chunk.provenance().digest() != metadata.digest()
                        {
                            return Err(invalid(ValidationReason::SourceMismatch));
                        }
                        let tokens = chunk.part().tokens();
                        let charge = tokens + header_charge;
                        if tokens > source_budget || charge > remaining {
                            truncated = true;
                            continue;
                        }
                        let text = match corpus::search_part_with_selection(
                            call,
                            &scope,
                            metadata,
                            chunk,
                            selection.as_ref(),
                        )
                        .await
                        {
                            Ok(text) => text,
                            Err(error) if corpus::hidden(&error) => continue,
                            Err(error) => return Err(error),
                        };
                        remaining -= charge;
                        first_part = Some((chunk_idx, text, source_budget - tokens));
                        break;
                    }
                    let Some((first_idx, text, source_remaining)) = first_part else {
                        call.rollback_egress(egress_checkpoint);
                        continue;
                    };
                    best.get_or_insert(hit.score);
                    seen.insert(key);
                    recalled.push(RecalledNote {
                        hit,
                        scope,
                        selection,
                        source_remaining,
                        parts: vec![(first_idx, text)],
                        first_chunk_idx: Some(first_idx),
                    });
                }

                // Pass 2: pack secondary chunks across all admitted notes in
                // rank-decayed score order (`score / (chunk_idx + 1)`).
                let mut secondary: Vec<(usize, usize, f64)> = Vec::new();
                for (note_idx, entry) in recalled.iter().enumerate() {
                    for (chunk_idx, _) in entry.hit.chunks.iter().enumerate() {
                        if entry.first_chunk_idx == Some(chunk_idx) {
                            continue;
                        }
                        let decayed = entry.hit.score / ((chunk_idx + 1) as f64);
                        secondary.push((note_idx, chunk_idx, decayed));
                    }
                }
                secondary.sort_by(|a, b| {
                    b.2.total_cmp(&a.2)
                        .then_with(|| a.0.cmp(&b.0))
                        .then_with(|| a.1.cmp(&b.1))
                });
                for (note_idx, chunk_idx, _) in secondary {
                    let entry = &mut recalled[note_idx];
                    let metadata = entry.hit.card.document.provenance();
                    let reference = metadata.reference();
                    let chunk = &entry.hit.chunks[chunk_idx];
                    if chunk.provenance().reference() != reference
                        || chunk.provenance().revision() != metadata.revision()
                        || chunk.provenance().digest() != metadata.digest()
                    {
                        return Err(invalid(ValidationReason::SourceMismatch));
                    }
                    let tokens = chunk.part().tokens();
                    let charge = tokens + framing_tokens(&reference.note_id, false);
                    if tokens > entry.source_remaining || charge > remaining {
                        truncated = true;
                        continue;
                    }
                    let text = match corpus::search_part_with_selection(
                        call,
                        &entry.scope,
                        metadata,
                        chunk,
                        entry.selection.as_ref(),
                    )
                    .await
                    {
                        Ok(text) => text,
                        Err(error) if corpus::hidden(&error) => continue,
                        Err(error) => return Err(error),
                    };
                    entry.source_remaining -= tokens;
                    remaining -= charge;
                    entry.parts.push((chunk_idx, text));
                }

                for mut entry in recalled {
                    entry.parts.sort_by_key(|(idx, _)| *idx);
                    let metadata = entry.hit.card.document.provenance();
                    corpus::record_note_path(call, &entry.scope, metadata)?;
                    let reference = metadata.reference();
                    combined.push_str(&format!("## {}\n", reference.note_id));
                    for (_, part) in &entry.parts {
                        combined.push_str(part);
                        combined.push_str("\n\n");
                    }
                    let mut item = json!({
                        "noteId": reference.note_id,
                        "spaceId": reference.space_id,
                        "versionToken": metadata.revision(),
                        "title": entry.hit.card.title,
                        "path": entry.hit.card.path,
                        "class": metadata.class(),
                    });
                    if external {
                        item["score"] = json!(entry.hit.score);
                    }
                    hits.push(reference.clone());
                    output.push(item);
                }
            } else {
                for hit in candidates {
                    let scope = narrowed_scope.clone();
                    let metadata = hit.card.document.provenance();
                    let reference = metadata.reference();
                    let key = (reference.space_id.clone(), reference.note_id.clone());
                    if seen.contains(&key) {
                        continue;
                    }
                    if output.len() >= limit {
                        truncated = true;
                        break;
                    }
                    let search_parts = if matches!(args.response_format, Some(Format::Detailed)) {
                        3
                    } else {
                        1
                    };
                    let selection =
                        match corpus::note_metadata_selection(call, &scope, metadata).await {
                            Ok(selection) => selection,
                            Err(error) if corpus::hidden(&error) => continue,
                            Err(error) => return Err(error),
                        };
                    match corpus::admit_metadata_with_selection(
                        call,
                        &scope,
                        metadata,
                        selection.as_ref(),
                    )
                    .await
                    {
                        Ok(()) => (),
                        Err(error) if corpus::hidden(&error) => continue,
                        Err(error) => return Err(error),
                    }
                    let mut parts = Vec::new();
                    for chunk in &hit.chunks {
                        if chunk.provenance().reference() != reference
                            || chunk.provenance().revision() != metadata.revision()
                            || chunk.provenance().digest() != metadata.digest()
                        {
                            return Err(invalid(ValidationReason::SourceMismatch));
                        }
                        if parts.len() == search_parts {
                            break;
                        }
                        let text = match corpus::search_part_with_selection(
                            call,
                            &scope,
                            metadata,
                            chunk,
                            selection.as_ref(),
                        )
                        .await
                        {
                            Ok(text) => text,
                            Err(error) if corpus::hidden(&error) => continue,
                            Err(error) => return Err(error),
                        };
                        parts.push(text);
                    }
                    corpus::record_note_path(call, &scope, metadata)?;
                    let mut item = json!({
                        "noteId": reference.note_id,
                        "spaceId": reference.space_id,
                        "versionToken": metadata.revision(),
                        "title": hit.card.title,
                        "path": hit.card.path,
                        "class": metadata.class(),
                        "snippet": parts.first(),
                    });
                    if external {
                        item["score"] = json!(hit.score);
                    }
                    if matches!(args.response_format, Some(Format::Detailed)) {
                        item["chunks"] = json!(parts);
                    }
                    best.get_or_insert(hit.score);
                    seen.insert(key);
                    hits.push(reference.clone());
                    output.push(item);
                }
            }
        }

        let mut degradation = own_degradation;
        if let Some(target) = target.as_ref()
            && !foreign_degradation.is_empty()
            && call.auth.taint().is_tainted()
            && call
                .clone_egress()
                .spaces()
                .contains(&target.scope.space_id)
        {
            degradation.extend(foreign_degradation);
        }

        let graph_used = recall && args.depth.unwrap_or(1) > 0;
        let kind = if graph_used || any_vector_ran {
            RetrievalKind::Hybrid
        } else {
            RetrievalKind::FullText
        };
        call.set_pending_retrieval(AgentRetrieval {
            id: call.call_id.clone(),
            call: Some(call.call_id.clone()),
            kind,
            result_count: u32::try_from(hits.len())
                .map_err(|_| DomainError::validation(ValidationReason::InvalidLimit))?,
            hits,
            top_score: best,
        });

        let mut result = if recall {
            json!({"sources": output, "context": combined, "tokens": budget - remaining,
                "degraded": degradation})
        } else {
            json!({"results": output, "degraded": degradation})
        };
        if external {
            result["truncated"] = json!(truncated);
        }
        Ok(result)
    }
    .await;
    if let Err(err) = outcome {
        let mut extra_foreign = std::collections::BTreeMap::new();
        if let Some(space_id) = observed_foreign_space
            && !call.egress_overflowed()
        {
            let kind = if observed_foreign_skill_space {
                super::super::ForeignSpaceWitnessKind::Skill
            } else {
                super::super::ForeignSpaceWitnessKind::Metadata
            };
            extra_foreign.insert(space_id, kind);
        }
        let known_scopes: Vec<_> = observed_scope
            .as_ref()
            .map(
                |(history, classes, project)| super::super::RejectedKnownScope::Classes {
                    history,
                    classes,
                    project: Some(super::super::RequiredProjectScope::from_option(
                        project.as_ref(),
                    )),
                },
            )
            .into_iter()
            .collect();
        let settled = call
            .settle_rejected_error_egress(
                err_checkpoint.clone(),
                err_checkpoint,
                &known_scopes,
                extra_foreign,
                err,
            )
            .await?;
        return Err(settled);
    }
    outcome
}

fn rank(left: &SearchHit, right: &SearchHit) -> std::cmp::Ordering {
    let left_ref = left.card.document.provenance().reference();
    let right_ref = right.card.document.provenance().reference();
    right
        .score
        .total_cmp(&left.score)
        .then_with(|| left_ref.space_id.cmp(&right_ref.space_id))
        .then_with(|| left_ref.note_id.cmp(&right_ref.note_id))
}

fn degraded(reason: SearchDegradation) -> &'static str {
    match reason {
        SearchDegradation::EmbeddingsPending => "embeddings_pending",
        SearchDegradation::ModelUnavailable => "model_unavailable",
        SearchDegradation::ProviderUnavailable => "provider_unavailable",
        SearchDegradation::BudgetExceeded => "budget_exceeded",
    }
}
