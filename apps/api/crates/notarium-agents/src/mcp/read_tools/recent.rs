use super::{
    super::{EgressTarget, ToolCallContext, corpus, decode, invalid, session},
    scope::targets,
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use notarium_core::{
    DomainError,
    classes::DocClass,
    error::{PortError, ValidationReason},
    ids::{EpisodeId, HistoryIncarnation, NoteId, RevisionId, SpaceId, SpaceSeq},
    model::{FolderRef, Lifecycle},
    ports::{
        Change, ChangeKind, ChangeRead, ChangeReadResult, EntityId, GetNote, PageLimit,
        SpaceContext,
    },
    receipt::{CausalBasis, ChangeCursor},
    value::Timestamp,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};

const SPACE_WINDOW: u16 = 200;
const MAX_CANDIDATES: usize = 4096;
const MAX_IN_APP_CANDIDATES: usize = 4096;
const MAX_METADATA_PROBES: usize = 512;
const MAX_EXTERNAL_METADATA_PROBES: usize = 4096;
const MAX_SCAN_PAGES_PER_SPACE: usize = 64;
const CURSOR_PREFIX: &str = "ra1:";
const MAX_CURSOR_BYTES: usize = 36_864;
const MAX_CURSOR_SPACES: usize = 256;

struct PreparedTarget {
    project_only: Option<FolderRef>,
    allowed_classes: Option<BTreeSet<DocClass>>,
}

struct SpaceProgress {
    incarnation: HistoryIncarnation,
    start_after: SpaceSeq,
    emitted_through: SpaceSeq,
    page_end: Option<SpaceSeq>,
    last_seq: SpaceSeq,
    stopped_early: bool,
    foreign: bool,
    truncated: bool,
    resync_required: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Args {
    project: Option<String>,
    session: Option<EpisodeId>,
    limit: Option<u16>,
    since: Option<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSinceCursor {
    v: u8,
    s: Vec<(SpaceId, String, u64)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    t: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum Since {
    None,
    Timestamp(Timestamp),
    Cursor {
        spaces: BTreeMap<SpaceId, (HistoryIncarnation, SpaceSeq)>,
        after_ts: Option<Timestamp>,
    },
}

impl Since {
    fn after_timestamp(&self) -> Option<Timestamp> {
        match self {
            Self::Timestamp(ts) => Some(*ts),
            Self::Cursor { after_ts, .. } => *after_ts,
            Self::None => None,
        }
    }
}

fn encode_incarnation(inc: &HistoryIncarnation) -> String {
    let mut out = String::with_capacity(32);
    for byte in inc.as_bytes() {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    out
}

fn decode_incarnation(raw: &str) -> Result<HistoryIncarnation, PortError> {
    if raw.len() != 32 || !raw.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(invalid(ValidationReason::InvalidQuery));
    }
    let mut bytes = [0u8; 16];
    for (idx, chunk) in raw.as_bytes().as_chunks::<2>().0.iter().enumerate() {
        let pair =
            std::str::from_utf8(chunk).map_err(|_| invalid(ValidationReason::InvalidQuery))?;
        bytes[idx] =
            u8::from_str_radix(pair, 16).map_err(|_| invalid(ValidationReason::InvalidQuery))?;
    }
    Ok(HistoryIncarnation::from_bytes(bytes))
}

fn parse_since(raw: Option<&str>) -> Result<Since, PortError> {
    let Some(raw) = raw else {
        return Ok(Since::None);
    };
    if raw.is_empty() || raw.len() > MAX_CURSOR_BYTES {
        return Err(invalid(ValidationReason::InvalidQuery));
    }
    if let Some(encoded) = raw.strip_prefix(CURSOR_PREFIX) {
        let bytes = URL_SAFE_NO_PAD
            .decode(encoded)
            .map_err(|_| invalid(ValidationReason::InvalidQuery))?;
        if bytes.len() > MAX_CURSOR_BYTES {
            return Err(invalid(ValidationReason::InvalidQuery));
        }
        let parsed: RawSinceCursor =
            serde_json::from_slice(&bytes).map_err(|_| invalid(ValidationReason::InvalidQuery))?;
        if parsed.v != 1 || parsed.s.len() > MAX_CURSOR_SPACES {
            return Err(invalid(ValidationReason::InvalidQuery));
        }
        let mut map = BTreeMap::new();
        for (space_id, inc_hex, seq_raw) in parsed.s {
            let inc = decode_incarnation(&inc_hex)?;
            let seq =
                SpaceSeq::new(seq_raw).map_err(|_| invalid(ValidationReason::InvalidQuery))?;
            if map.insert(space_id, (inc, seq)).is_some() {
                return Err(invalid(ValidationReason::InvalidQuery));
            }
        }
        let after_ts = parsed
            .t
            .as_deref()
            .map(|raw_ts| {
                Timestamp::parse(raw_ts).map_err(|_| invalid(ValidationReason::InvalidQuery))
            })
            .transpose()?;
        return Ok(Since::Cursor {
            spaces: map,
            after_ts,
        });
    }
    let ts = Timestamp::parse(raw).map_err(|_| invalid(ValidationReason::InvalidQuery))?;
    Ok(Since::Timestamp(ts))
}

fn encode_cursor(
    entries: &[(SpaceId, HistoryIncarnation, SpaceSeq)],
    after_ts: Option<Timestamp>,
) -> Result<String, PortError> {
    if entries.len() > MAX_CURSOR_SPACES {
        return Err(invalid(ValidationReason::BudgetExceeded));
    }
    let raw = RawSinceCursor {
        v: 1,
        s: entries
            .iter()
            .map(|(space, inc, seq)| (space.clone(), encode_incarnation(inc), seq.get()))
            .collect(),
        t: after_ts.map(String::from),
    };
    let json = serde_json::to_vec(&raw).map_err(|_| invalid(ValidationReason::InvalidState))?;
    let encoded = format!("{CURSOR_PREFIX}{}", URL_SAFE_NO_PAD.encode(json));
    if encoded.len() > MAX_CURSOR_BYTES {
        return Err(invalid(ValidationReason::BudgetExceeded));
    }
    Ok(encoded)
}

fn is_resync_error(error: &PortError) -> bool {
    matches!(
        error,
        PortError::Domain(DomainError::ValidationFailed { diagnostic })
            if matches!(
                diagnostic.reason,
                ValidationReason::CursorStale
                    | ValidationReason::HistoryIncarnationMismatch
                    | ValidationReason::GenerationMismatch
                    | ValidationReason::PurgeResync
                    | ValidationReason::InvalidCutoff
            )
    )
}

pub(super) async fn recent(
    call: &mut ToolCallContext<'_>,
    args: Value,
) -> Result<Value, PortError> {
    let args: Args = decode(args)?;
    let limit = usize::from(PageLimit::new(args.limit.unwrap_or(20))?.get());
    let since = parse_since(args.since.as_deref())?;
    let cursor_mode = matches!(since, Since::Cursor { .. });
    let drain_mode = matches!(since, Since::Cursor { .. } | Since::Timestamp(_));
    let has_since = !matches!(since, Since::None);
    let external = matches!(call.target, EgressTarget::ExternalMcp);
    let auth_project_pinned = call
        .auth
        .spaces()
        .values()
        .any(|grant| grant.project_root.is_some());
    if cursor_mode && (auth_project_pinned || (!external && args.project.is_some())) {
        return Err(invalid(ValidationReason::InvalidQuery));
    }
    let resolved = targets(call, args.project.as_deref(), args.session.as_ref(), true).await?;
    let targets = resolved.targets;
    let targeted_project = resolved.targeted_project;
    if !external && cursor_mode && targets.iter().any(|target| target.project.is_some()) {
        return Err(invalid(ValidationReason::InvalidQuery));
    }
    let mut candidates = Vec::new();
    let mut prepared_targets: Vec<Option<PreparedTarget>> =
        (0..targets.len()).map(|_| None).collect();
    let mut space_progress = BTreeMap::<SpaceId, SpaceProgress>::new();
    let mut visible_limit_truncated = false;
    let mut candidate_cap_truncated = false;
    let mut scan_cap_truncated = false;
    let mut space_wide_window_truncated = false;
    let mut observed_foreign = false;
    let mut observed_foreign_scopes: BTreeMap<SpaceId, SpaceContext> = BTreeMap::new();
    let outcome: Result<Value, PortError> = async {
        for (index, target) in targets.iter().enumerate() {
            let mut read_scope = call.space(target.scope.clone())?;
            let raw_scope = read_scope.clone();
            let foreign_space = !external
                && !read_scope.auth().is_instance_space(&target.scope.space_id)
                && read_scope
                    .auth()
                    .pinned_write_space()
                    .is_some_and(|pin| pin != &target.scope.space_id);
            let mut prepared = PreparedTarget {
                project_only: target.project.clone(),
                allowed_classes: None,
            };
            let mut recorded_folder_origin = false;
            if !external {
                let selection = match call.provider_selection(&read_scope).await {
                    Ok(selection) => selection,
                    Err(error) if corpus::hidden(&error) => continue,
                    Err(error) => return Err(error),
                };
                if let Some(sel) = selection {
                    if let Some(required) = sel.project_only {
                        read_scope = match read_scope.restrict_to_project(&required) {
                            Ok(narrowed) => narrowed,
                            Err(_) => continue,
                        };
                        prepared.project_only = Some(required);
                    }
                    if foreign_space && targeted_project {
                        // Targeting a consented foreign project observes that Space even
                        // when allowed classes leave no readable classes.
                        call.auth.taint().mark_external_read();
                        observed_foreign = true;
                        observed_foreign_scopes
                            .entry(target.scope.space_id.clone())
                            .or_insert_with(|| raw_scope.clone());
                        if let Some(project) = &target.project {
                            let origin_scope = match read_scope.clone().restrict_to_project(project)
                            {
                                Ok(narrowed) => narrowed,
                                Err(_) => continue,
                            };
                            match corpus::record_folder_origin(call, &origin_scope, project).await {
                                Ok(()) => recorded_folder_origin = true,
                                Err(error) if corpus::hidden(&error) => continue,
                                Err(error) => return Err(error),
                            }
                        }
                    }
                    read_scope = match read_scope.restrict_read_classes(&sel.policy.allowed_classes)
                    {
                        Ok(narrowed) => narrowed,
                        Err(DomainError::ResourceNotFound) => continue,
                        Err(error) => return Err(error.into()),
                    };
                    prepared.allowed_classes = Some(sel.policy.allowed_classes);
                }
            }
            if let Some(project) = &target.project {
                read_scope = match read_scope.restrict_to_project(project) {
                    Ok(narrowed) => narrowed,
                    Err(_) => continue,
                };
                prepared.project_only = Some(project.clone());
            }
            if foreign_space && targeted_project {
                // Targeting a consented foreign project (explicitly or via episode
                // project_hint) observes that Space even when its recent activity list is empty.
                call.auth.taint().mark_external_read();
                observed_foreign = true;
                observed_foreign_scopes
                    .entry(target.scope.space_id.clone())
                    .or_insert_with(|| raw_scope.clone());
                if !external
                    && !recorded_folder_origin
                    && let Some(project) = &target.project
                {
                    corpus::record_folder_origin(call, &read_scope, project).await?;
                }
            }
            let default_window_after = SpaceSeq::new(
                target
                    .last_seq
                    .get()
                    .saturating_sub(u64::from(SPACE_WINDOW)),
            )?;
            let start_after = match &since {
                Since::Cursor { spaces: map, .. } => {
                    if let Some(existing) = space_progress.get(&target.scope.space_id) {
                        existing.start_after
                    } else {
                        if external && space_progress.len() >= MAX_CURSOR_SPACES {
                            return Err(invalid(ValidationReason::BudgetExceeded));
                        }
                        let mut space_resync = false;
                        let start = match map.get(&target.scope.space_id) {
                            Some((inc, seq)) => {
                                if inc != &target.scope.incarnation || *seq > target.last_seq {
                                    space_resync = true;
                                    default_window_after
                                } else {
                                    *seq
                                }
                            }
                            None => SpaceSeq::ZERO,
                        };
                        space_progress.insert(
                            target.scope.space_id.clone(),
                            SpaceProgress {
                                incarnation: target.scope.incarnation,
                                start_after: start,
                                emitted_through: start,
                                page_end: None,
                                last_seq: target.last_seq,
                                stopped_early: false,
                                foreign: foreign_space,
                                truncated: false,
                                resync_required: space_resync,
                            },
                        );
                        start
                    }
                }
                Since::Timestamp(_) => {
                    if external
                        && !space_progress.contains_key(&target.scope.space_id)
                        && space_progress.len() >= MAX_CURSOR_SPACES
                    {
                        return Err(invalid(ValidationReason::BudgetExceeded));
                    }
                    space_progress
                        .entry(target.scope.space_id.clone())
                        .or_insert(SpaceProgress {
                            incarnation: target.scope.incarnation,
                            start_after: SpaceSeq::ZERO,
                            emitted_through: SpaceSeq::ZERO,
                            page_end: None,
                            last_seq: target.last_seq,
                            stopped_early: false,
                            foreign: foreign_space,
                            truncated: false,
                            resync_required: false,
                        });
                    SpaceSeq::ZERO
                }
                Since::None => {
                    if external
                        && !space_progress.contains_key(&target.scope.space_id)
                        && space_progress.len() >= MAX_CURSOR_SPACES
                    {
                        return Err(invalid(ValidationReason::BudgetExceeded));
                    }
                    space_progress
                        .entry(target.scope.space_id.clone())
                        .or_insert(SpaceProgress {
                            incarnation: target.scope.incarnation,
                            start_after: default_window_after,
                            emitted_through: target.last_seq,
                            page_end: Some(target.last_seq),
                            last_seq: target.last_seq,
                            stopped_early: false,
                            foreign: foreign_space,
                            truncated: false,
                            resync_required: false,
                        });
                    default_window_after
                }
            };
            if target.last_seq == SpaceSeq::ZERO || (cursor_mode && start_after == target.last_seq)
            {
                if let Some(prog) = space_progress.get_mut(&target.scope.space_id) {
                    prog.page_end = Some(target.last_seq);
                }
                if foreign_space {
                    observed_foreign = true;
                    observed_foreign_scopes
                        .entry(target.scope.space_id.clone())
                        .or_insert_with(|| raw_scope.clone());
                }
                continue;
            }
            if drain_mode && external && candidates.len() >= MAX_CANDIDATES {
                candidate_cap_truncated = true;
                if let Some(prog) = space_progress.get_mut(&target.scope.space_id) {
                    prog.stopped_early = true;
                    prog.truncated = true;
                }
                continue;
            }
            if drain_mode && !external && candidates.len() >= MAX_IN_APP_CANDIDATES {
                candidate_cap_truncated = true;
                if let Some(prog) = space_progress.get_mut(&target.scope.space_id) {
                    prog.stopped_early = true;
                    prog.truncated = true;
                }
                continue;
            }
            let space_project_confined = auth_project_pinned
                || !call.auth.can_access_space_wide(&target.scope.space_id)
                || (!external && (target.project.is_some() || prepared.project_only.is_some()));
            let confined_project_id = prepared
                .project_only
                .as_ref()
                .map(|p| p.folder_id.clone())
                .or_else(|| {
                    read_scope
                        .auth()
                        .spaces()
                        .get(&target.scope.space_id)
                        .and_then(|grant| grant.project_root.clone())
                });
            let use_project_recent = confined_project_id.is_some()
                && !cursor_mode
                && (space_project_confined || !drain_mode);
            prepared_targets[index] = Some(prepared);
            let mut effective_after = start_after;
            let space_window = PageLimit::new(SPACE_WINDOW)?;
            let call_ref: &ToolCallContext<'_> = call;
            let read_once = |scope: SpaceContext, after: SpaceSeq| {
                let refreshed = call_ref.refresh_space(&scope);
                let project_id = confined_project_id.clone();
                let since_ts = since.after_timestamp();
                async move {
                    let scope = refreshed?;
                    let req = if use_project_recent {
                        ChangeRead::ProjectRecent {
                            scope: target.scope.clone(),
                            project: project_id.expect("project_id checked"),
                            through: target.last_seq,
                            after_timestamp: since_ts,
                            limit: space_window,
                        }
                    } else {
                        ChangeRead::Log {
                            after: ChangeCursor {
                                scope: target.scope.clone(),
                                after,
                            },
                            through: target.last_seq,
                            limit: space_window,
                        }
                    };
                    call_ref.registry.engine.recent_activity(scope, req).await
                }
            };
            // Change-log discovery scans non-note entries (including chat threads) that
            // `recent_activity` discards before emitting notes; always use preflight taint
            // here so discarded chat threads never taint clean human callers. Surviving
            // emitted notes still run full metadata authorization on `scope`.
            let scope_for_log = read_scope.with_preflight_taint();
            let mut pages_scanned = 0usize;
            let mut space_candidates = 0usize;
            loop {
                let mut page_result = read_once(scope_for_log.clone(), effective_after).await;
                if pages_scanned == 0
                    && cursor_mode
                    && (matches!(page_result, Ok(ChangeReadResult::Seed(_)))
                        || page_result.as_ref().is_err_and(is_resync_error))
                {
                    effective_after = default_window_after;
                    if let Some(prog) = space_progress.get_mut(&target.scope.space_id) {
                        prog.resync_required = true;
                        prog.start_after = effective_after;
                        prog.emitted_through = effective_after;
                    }
                    page_result = read_once(scope_for_log.clone(), effective_after).await;
                    if matches!(page_result, Ok(ChangeReadResult::Seed(_))) {
                        if let Some(prog) = space_progress.get_mut(&target.scope.space_id) {
                            prog.page_end = Some(target.last_seq);
                        }
                        if foreign_space {
                            observed_foreign = true;
                            observed_foreign_scopes
                                .entry(target.scope.space_id.clone())
                                .or_insert_with(|| raw_scope.clone());
                        }
                        break;
                    }
                }
                let page = page_result.inspect_err(|error| {
                    if foreign_space
                        && !matches!(error, PortError::Domain(DomainError::ResourceNotFound))
                    {
                        observed_foreign = true;
                        observed_foreign_scopes
                            .entry(target.scope.space_id.clone())
                            .or_insert_with(|| raw_scope.clone());
                    }
                })?;
                if foreign_space {
                    observed_foreign = true;
                    observed_foreign_scopes
                        .entry(target.scope.space_id.clone())
                        .or_insert_with(|| raw_scope.clone());
                }
                let ChangeReadResult::Log(page) = page else {
                    return Err(invalid(ValidationReason::InvalidState));
                };
                target.scope.check(&page.next.scope)?;
                if page.cutoff != target.last_seq || page.changes.len() > usize::from(SPACE_WINDOW)
                {
                    return Err(invalid(ValidationReason::InvalidState));
                }
                pages_scanned += 1;
                let mut hit_candidate_cap = false;
                for change in page.changes {
                    let EntityId::Note(_) = &change.entity else {
                        continue;
                    };
                    change.cursor.scope.check(&target.scope)?;
                    if change.class == Some(DocClass::EncryptedNote)
                        || target.project.as_ref().is_some_and(|project| {
                            change
                                .provenance
                                .as_ref()
                                .and_then(|facts| facts.project.as_ref())
                                != Some(&project.folder_id)
                        })
                    {
                        continue;
                    }
                    if change.provenance.is_none() {
                        // Rank-only revisions and purged rows have no authored note metadata.
                        continue;
                    }
                    if let Some(since_ts) = since.after_timestamp()
                        && change
                            .provenance
                            .as_ref()
                            .is_some_and(|facts| facts.modified_at < since_ts)
                    {
                        continue;
                    }
                    if !external && candidates.len() >= MAX_IN_APP_CANDIDATES {
                        if drain_mode {
                            candidate_cap_truncated = true;
                            if let Some(prog) = space_progress.get_mut(&target.scope.space_id) {
                                prog.stopped_early = true;
                                prog.truncated = true;
                            }
                            hit_candidate_cap = true;
                            break;
                        }
                        return Err(invalid(ValidationReason::BudgetExceeded));
                    }
                    if drain_mode && external && candidates.len() >= MAX_CANDIDATES {
                        candidate_cap_truncated = true;
                        if let Some(prog) = space_progress.get_mut(&target.scope.space_id) {
                            prog.stopped_early = true;
                            prog.truncated = true;
                        }
                        hit_candidate_cap = true;
                        break;
                    }
                    candidates.push(Candidate { index, change });
                    space_candidates += 1;
                }
                if use_project_recent {
                    if !page.complete {
                        scan_cap_truncated = true;
                        if let Some(prog) = space_progress.get_mut(&target.scope.space_id) {
                            prog.truncated = true;
                        }
                    }
                    if let Some(prog) = space_progress.get_mut(&target.scope.space_id) {
                        prog.page_end = Some(page.next.after);
                    }
                    break;
                }
                if drain_mode {
                    if let Some(prog) = space_progress.get_mut(&target.scope.space_id) {
                        prog.page_end = Some(page.next.after);
                    }
                    if page.complete || hit_candidate_cap {
                        if !page.complete {
                            scan_cap_truncated = true;
                            if let Some(prog) = space_progress.get_mut(&target.scope.space_id) {
                                prog.truncated = true;
                            }
                        }
                        break;
                    }
                    if !space_project_confined && space_candidates > 0 {
                        if let Some(prog) = space_progress.get_mut(&target.scope.space_id) {
                            prog.truncated = true;
                        }
                        break;
                    }
                    if pages_scanned >= MAX_SCAN_PAGES_PER_SPACE {
                        if let Some(prog) = space_progress.get_mut(&target.scope.space_id) {
                            // Do NOT mark `stopped_early` on a scan-cap stop when no
                            // unemitted candidates were left behind; `page_end` is
                            // already set to the last scanned page boundary so the
                            // cursor advances past scanned pre-`since` prefixes.
                            prog.truncated = true;
                        }
                        scan_cap_truncated = true;
                        break;
                    }
                    if page.next.after <= effective_after {
                        return Err(invalid(ValidationReason::InvalidState));
                    }
                    effective_after = page.next.after;
                } else {
                    let window_truncated = effective_after > SpaceSeq::ZERO || !page.complete;
                    if let Some(prog) = space_progress.get_mut(&target.scope.space_id) {
                        prog.truncated |= window_truncated;
                    }
                    if !space_project_confined {
                        space_wide_window_truncated |= window_truncated;
                    }
                    break;
                }
            }
        }
        if drain_mode {
            candidates.sort_by(rank_cursor);
        } else {
            candidates.sort_by(rank);
        }
        let any_project_confined = auth_project_pinned
            || space_progress
                .keys()
                .any(|space_id| !call.auth.can_access_space_wide(space_id))
            || (!external
                && (targets.iter().any(|target| target.project.is_some())
                    || prepared_targets
                        .iter()
                        .flatten()
                        .any(|prepared| prepared.project_only.is_some())));
        let need_truncation_witness = (!external && has_since) || any_project_confined;
        let mut items = Vec::new();
        let mut seen_changes = BTreeSet::<(SpaceId, NoteId, RevisionId)>::new();
        let mut handles = BTreeMap::<_, Option<String>>::new();
        let mut inactive_notes = BTreeSet::<(usize, NoteId)>::new();
        let mut scope_cache = BTreeMap::<usize, SpaceContext>::new();
        let mut metadata_probes = 0usize;
        let mut stopped_at: Option<usize> = None;
        let mut prefetched: BTreeMap<usize, Option<notarium_core::ports::NoteMetadataSnapshot>> =
            BTreeMap::new();
        let mut prefetched_through = 0usize;
        const METADATA_BATCH_WINDOW: usize = 64;
        for (pos, Candidate { index, change }) in candidates.iter().enumerate() {
            if items.len() == limit && !need_truncation_witness {
                visible_limit_truncated = true;
                stopped_at = Some(pos);
                break;
            }
            let index = *index;
            let EntityId::Note(ref id) = change.entity else {
                return Err(invalid(ValidationReason::InvalidState));
            };
            let target = &targets[index];
            let advance_cursor = |progress: &mut BTreeMap<SpaceId, SpaceProgress>| {
                if drain_mode && let Some(prog) = progress.get_mut(&target.scope.space_id) {
                    prog.emitted_through = prog.emitted_through.max(change.cursor.after);
                }
            };
            let change_key = (
                target.scope.space_id.clone(),
                id.clone(),
                change.revision.clone(),
            );
            if seen_changes.contains(&change_key) {
                advance_cursor(&mut space_progress);
                continue;
            }
            if inactive_notes.contains(&(index, id.clone())) {
                advance_cursor(&mut space_progress);
                continue;
            }
            let ensure_cached_scope = |cache: &mut BTreeMap<usize, SpaceContext>,
                                       idx: usize|
             -> Result<bool, PortError> {
                if let std::collections::btree_map::Entry::Vacant(slot) = cache.entry(idx) {
                    let Some(prep) = prepared_targets[idx].as_ref() else {
                        return Ok(false);
                    };
                    let mut scope = call.space(targets[idx].scope.clone())?;
                    if let Some(classes) = &prep.allowed_classes {
                        scope = match scope.restrict_read_classes(classes) {
                            Ok(narrowed) => narrowed,
                            Err(DomainError::ResourceNotFound) => return Ok(false),
                            Err(error) => return Err(error.into()),
                        };
                    }
                    if let Some(project) = &prep.project_only {
                        match scope.restrict_to_project(project) {
                            Ok(narrowed) => {
                                slot.insert(narrowed);
                            }
                            Err(_) => return Ok(false),
                        }
                    } else {
                        slot.insert(scope);
                    }
                }
                Ok(cache.contains_key(&idx))
            };
            let class_admitted = |scope: &SpaceContext, idx: usize, chg: &Change| {
                chg.class.is_none_or(|c| {
                    let space_id = &targets[idx].scope.space_id;
                    let project = chg
                        .provenance
                        .as_ref()
                        .and_then(|facts| facts.project.as_ref());
                    scope
                        .auth()
                        .readable_classes_for_project(space_id, project)
                        .contains(&c)
                })
            };
            if !ensure_cached_scope(&mut scope_cache, index)? {
                advance_cursor(&mut space_progress);
                continue;
            }
            if !class_admitted(&scope_cache[&index], index, change) {
                advance_cursor(&mut space_progress);
                continue;
            }
            metadata_probes += 1;
            if !external && metadata_probes > MAX_METADATA_PROBES {
                if drain_mode {
                    candidate_cap_truncated = true;
                    if let Some(prog) = space_progress.get_mut(&change.cursor.scope.space_id) {
                        prog.truncated = true;
                    }
                    stopped_at = Some(pos);
                    break;
                }
                return Err(invalid(ValidationReason::BudgetExceeded));
            }
            if external && metadata_probes > MAX_EXTERNAL_METADATA_PROBES {
                candidate_cap_truncated = true;
                if drain_mode
                    && let Some(prog) = space_progress.get_mut(&change.cursor.scope.space_id)
                {
                    prog.truncated = true;
                }
                stopped_at = Some(pos);
                break;
            }
            if pos >= prefetched_through {
                let remaining_limit = limit.saturating_sub(items.len()).max(1);
                let window_size = remaining_limit.clamp(16, METADATA_BATCH_WINDOW);
                let mut end = (pos + window_size).min(candidates.len());
                if !external {
                    let probe_allowance = MAX_METADATA_PROBES.saturating_sub(metadata_probes) + 1;
                    end = end.min(pos.saturating_add(probe_allowance));
                }
                let mut by_space: BTreeMap<usize, Vec<(usize, GetNote)>> = BTreeMap::new();
                for (
                    wpos,
                    Candidate {
                        index: widx,
                        change: wchg,
                    },
                ) in candidates[pos..end].iter().enumerate()
                {
                    let abs_pos = pos + wpos;
                    let widx = *widx;
                    let EntityId::Note(ref wid) = wchg.entity else {
                        continue;
                    };
                    if inactive_notes.contains(&(widx, wid.clone())) {
                        continue;
                    }
                    if !ensure_cached_scope(&mut scope_cache, widx)? {
                        continue;
                    }
                    if !class_admitted(&scope_cache[&widx], widx, wchg) {
                        continue;
                    }
                    by_space.entry(widx).or_default().push((
                        abs_pos,
                        GetNote {
                            note: wid.clone(),
                            revision: Some(wchg.revision.clone()),
                            causal: CausalBasis::Await(Default::default()),
                        },
                    ));
                }
                for (widx, batch) in by_space {
                    let mut wscope = scope_cache
                        .get(&widx)
                        .expect("cached scope")
                        .with_preflight_taint();
                    wscope.budget = call.budget();
                    let (positions, reqs): (Vec<usize>, Vec<GetNote>) = batch.into_iter().unzip();
                    match call
                        .registry
                        .engine
                        .get_note_metadata_batch(wscope, reqs)
                        .await
                    {
                        Ok(results) => {
                            if results.len() != positions.len() {
                                return Err(invalid(ValidationReason::SourceMismatch));
                            }
                            for (abs_pos, snap) in positions.into_iter().zip(results) {
                                prefetched.insert(abs_pos, snap);
                            }
                        }
                        Err(error) if corpus::hidden(&error) => {
                            for abs_pos in positions {
                                prefetched.insert(abs_pos, None);
                            }
                        }
                        Err(error) => return Err(error),
                    }
                }
                prefetched_through = end;
            }
            let base_scope = scope_cache.get(&index).expect("cached target scope");
            let facts = {
                let mut scope = base_scope.clone();
                scope.budget = call.budget();
                let Some(snapshot) = prefetched.remove(&pos).flatten() else {
                    advance_cursor(&mut space_progress);
                    continue;
                };
                let metadata = &snapshot.metadata;
                if external {
                    let _ = notarium_core::classes::ClassEgressFence::mcp_note_metadata(
                        metadata,
                        scope.auth(),
                    );
                }
                if metadata.reference().note_id != *id || metadata.revision() != &change.revision {
                    return Err(invalid(ValidationReason::SourceMismatch));
                }
                if metadata.current_lifecycle() != Lifecycle::Active
                    || metadata.current_class() == DocClass::EncryptedNote
                {
                    inactive_notes.insert((index, id.clone()));
                    advance_cursor(&mut space_progress);
                    continue;
                }
                if metadata.class() == DocClass::EncryptedNote {
                    advance_cursor(&mut space_progress);
                    continue;
                }
                let Some(facts) = snapshot.provenance else {
                    return Err(invalid(ValidationReason::SourceMismatch));
                };
                if let Some(since_ts) = since.after_timestamp()
                    && facts.modified_at < since_ts
                {
                    advance_cursor(&mut space_progress);
                    continue;
                }
                if target
                    .project
                    .as_ref()
                    .is_some_and(|project| !metadata.in_project(project))
                {
                    advance_cursor(&mut space_progress);
                    continue;
                }
                match corpus::note_metadata(call, &scope, metadata).await {
                    Ok(()) => (),
                    Err(error) if corpus::hidden(&error) => {
                        advance_cursor(&mut space_progress);
                        continue;
                    }
                    Err(error) => return Err(error),
                }
                facts
            };
            if items.len() == limit {
                visible_limit_truncated = true;
                stopped_at = Some(pos);
                break;
            }
            seen_changes.insert(change_key);
            advance_cursor(&mut space_progress);
            let project = if external {
                if let Some(id) = &facts.project {
                    let project = FolderRef {
                        space_id: target.scope.space_id.clone(),
                        folder_id: id.clone(),
                    };
                    let key = (target.scope.space_id.clone(), id.clone());
                    match handles.get(&key) {
                        Some(handle) => handle.clone(),
                        None => {
                            let handle = match session::project_for_folder(call, &project).await {
                                Ok(info) => Some(format!("{}/{}", target.slug, info.project_slug)),
                                Err(error) if corpus::hidden(&error) => None,
                                Err(error) => return Err(error),
                            };
                            handles.insert(key, handle.clone());
                            handle
                        }
                    }
                } else {
                    None
                }
            } else {
                None
            };
            items.push(json!({
                "noteId": id,
                "spaceId": target.scope.space_id,
                "kind": kind(change.kind),
                "revision": change.revision,
                "title": facts.title,
                "principal": facts.principal,
                "projectId": facts.project,
                "project": project,
                "path": facts.path,
                "modifiedAt": facts.modified_at,
            }));
        }
        if drain_mode {
            if let Some(pos) = stopped_at {
                for remaining in &candidates[pos..] {
                    if let Some(prog) =
                        space_progress.get_mut(&remaining.change.cursor.scope.space_id)
                    {
                        prog.stopped_early = true;
                    }
                }
            }
            for prog in space_progress.values_mut() {
                if !prog.stopped_early
                    && let Some(end) = prog.page_end
                {
                    prog.emitted_through = prog.emitted_through.max(end);
                }
                if prog.emitted_through < prog.last_seq {
                    prog.truncated = true;
                }
            }
        }
        let mut result = json!({ "items": items });
        if external || has_since || any_project_confined {
            if !external && space_progress.values().any(|prog| prog.foreign) {
                call.commit_external_read();
            }
            if !any_project_confined {
                let cursor_checkpoint = call.egress_checkpoint();
                let mut cursor_entries: Vec<(SpaceId, HistoryIncarnation, SpaceSeq)> =
                    Vec::with_capacity(space_progress.len());
                let mut effective_truncated = visible_limit_truncated || candidate_cap_truncated;
                let mut effective_resync = false;
                for (space_id, prog) in &space_progress {
                    if !external {
                        let history = notarium_core::model::HistoryScope {
                            space_id: space_id.clone(),
                            incarnation: prog.incarnation,
                        };
                        let space_ctx = match call.space(history) {
                            Ok(ctx) => ctx,
                            Err(err) if corpus::hidden(&err) => continue,
                            Err(err) => {
                                call.rollback_egress(cursor_checkpoint);
                                return Err(err);
                            }
                        };
                        match corpus::record_space_origin(call, &space_ctx).await {
                            Ok(()) => {}
                            Err(err) if corpus::hidden(&err) => continue,
                            Err(err) => {
                                call.rollback_egress(cursor_checkpoint);
                                return Err(err);
                            }
                        }
                    }
                    effective_truncated |= prog.truncated;
                    effective_resync |= prog.resync_required;
                    let seq = if drain_mode {
                        prog.emitted_through
                    } else {
                        prog.last_seq
                    };
                    cursor_entries.push((space_id.clone(), prog.incarnation, seq));
                }
                let encoded = match encode_cursor(&cursor_entries, since.after_timestamp()) {
                    Ok(cursor) => cursor,
                    Err(err) => {
                        call.rollback_egress(cursor_checkpoint);
                        return Err(err);
                    }
                };
                result["truncated"] = json!(effective_truncated);
                result["cursor"] = json!(encoded);
                result["resyncRequired"] = json!(effective_resync);
            } else {
                // Under project-confined or mixed reads, report project-local
                // truncation plus any space-wide window truncation from spaces
                // where the caller holds full space-wide access (never leaking
                // Space-wide volume from unconsented projects or hidden Spaces).
                result["truncated"] = json!(
                    visible_limit_truncated
                        || scan_cap_truncated
                        || candidate_cap_truncated
                        || space_wide_window_truncated
                );
            }
        }
        Ok(result)
    }
    .await;
    if outcome.is_err() && observed_foreign {
        call.commit_external_read();
        if !external {
            for mut space_ctx in observed_foreign_scopes.into_values() {
                space_ctx.budget = call.budget();
                let _ = corpus::record_space_origin(call, &space_ctx).await;
            }
        }
    }
    outcome
}

struct Candidate {
    index: usize,
    change: Change,
}

fn rank(left: &Candidate, right: &Candidate) -> std::cmp::Ordering {
    let order = |change: &Change| change.provenance.as_ref().map(|facts| facts.modified_at);
    order(&right.change)
        .cmp(&order(&left.change))
        .then_with(|| {
            left.change
                .cursor
                .scope
                .space_id
                .cmp(&right.change.cursor.scope.space_id)
        })
        .then_with(|| right.change.cursor.after.cmp(&left.change.cursor.after))
}

fn rank_cursor(left: &Candidate, right: &Candidate) -> std::cmp::Ordering {
    left.change
        .cursor
        .scope
        .space_id
        .cmp(&right.change.cursor.scope.space_id)
        .then_with(|| left.change.cursor.after.cmp(&right.change.cursor.after))
        .then_with(|| left.index.cmp(&right.index))
}

fn kind(kind: ChangeKind) -> &'static str {
    match kind {
        ChangeKind::Create => "create",
        ChangeKind::Edit => "edit",
        ChangeKind::Move => "move",
        ChangeKind::Rename => "rename",
        ChangeKind::Trash => "trash",
        ChangeKind::Restore => "restore",
        ChangeKind::Purge => "purge",
        ChangeKind::Redact => "redact",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn since_cursor_roundtrips_and_rejects_malformed_inputs() {
        let s1 = SpaceId::from_bytes([1; 16]);
        let s2 = SpaceId::from_bytes([2; 16]);
        let i1 = HistoryIncarnation::from_bytes([0xA1; 16]);
        let i2 = HistoryIncarnation::from_bytes([0xB2; 16]);
        let encoded = encode_cursor(
            &[
                (s1.clone(), i1, SpaceSeq::new(7).unwrap()),
                (s2.clone(), i2, SpaceSeq::ZERO),
            ],
            None,
        )
        .unwrap();
        assert!(encoded.starts_with(CURSOR_PREFIX));
        let parsed = parse_since(Some(&encoded)).unwrap();
        assert_eq!(
            parsed,
            Since::Cursor {
                spaces: BTreeMap::from([
                    (s1.clone(), (i1, SpaceSeq::new(7).unwrap())),
                    (s2.clone(), (i2, SpaceSeq::ZERO)),
                ]),
                after_ts: None,
            }
        );

        let ts_bound = Timestamp::parse("2026-11-28T12:34:56Z").unwrap();
        let encoded_ts = encode_cursor(
            &[(s1.clone(), i1, SpaceSeq::new(3).unwrap())],
            Some(ts_bound),
        )
        .unwrap();
        assert_eq!(
            parse_since(Some(&encoded_ts)).unwrap(),
            Since::Cursor {
                spaces: BTreeMap::from([(s1.clone(), (i1, SpaceSeq::new(3).unwrap()))]),
                after_ts: Some(ts_bound),
            }
        );

        let ts = parse_since(Some("2026-11-28T12:34:56Z")).unwrap();
        assert!(matches!(ts, Since::Timestamp(_)));
        assert_eq!(parse_since(None).unwrap(), Since::None);

        // Malformed ra1 cursor and bad timestamp both fail InvalidQuery.
        assert!(matches!(
            parse_since(Some("ra1:!!!not-base64!!!")),
            Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
                if diagnostic.reason == ValidationReason::InvalidQuery
        ));
        let bad_ver = format!(
            "{CURSOR_PREFIX}{}",
            URL_SAFE_NO_PAD.encode(br#"{"v":2,"s":[]}"#)
        );
        assert!(matches!(
            parse_since(Some(&bad_ver)),
            Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
                if diagnostic.reason == ValidationReason::InvalidQuery
        ));
        let dup_space = format!(
            "{CURSOR_PREFIX}{}",
            URL_SAFE_NO_PAD.encode(
                serde_json::to_vec(&RawSinceCursor {
                    v: 1,
                    s: vec![
                        (s1.clone(), encode_incarnation(&i1), 1),
                        (s1, encode_incarnation(&i1), 2),
                    ],
                    t: None,
                })
                .unwrap()
            )
        );
        assert!(matches!(
            parse_since(Some(&dup_space)),
            Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
                if diagnostic.reason == ValidationReason::InvalidQuery
        ));
        assert!(matches!(
            parse_since(Some("not-a-timestamp")),
            Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
                if diagnostic.reason == ValidationReason::InvalidQuery
        ));
    }

    #[test]
    fn since_cursor_accepts_256_spaces_and_rejects_257() {
        let entries: Vec<(SpaceId, HistoryIncarnation, SpaceSeq)> = (0u16..256)
            .map(|idx| {
                let mut bytes = [0u8; 16];
                bytes[0] = (idx >> 8) as u8;
                bytes[1] = (idx & 0xff) as u8;
                bytes[15] = 0x5A;
                (
                    SpaceId::from_bytes(bytes),
                    HistoryIncarnation::from_bytes(bytes),
                    SpaceSeq::new(i64::MAX as u64).unwrap(),
                )
            })
            .collect();
        let ts_bound = Timestamp::parse("2026-11-28T12:34:56.123456789Z").unwrap();
        let encoded = encode_cursor(&entries, Some(ts_bound))
            .expect("256-space max-seq cursor with timestamp must fit within 36 KiB");
        assert!(encoded.len() <= MAX_CURSOR_BYTES);
        let Since::Cursor { spaces, after_ts } = parse_since(Some(&encoded)).unwrap() else {
            panic!("expected cursor");
        };
        assert_eq!(spaces.len(), 256);
        assert_eq!(after_ts, Some(ts_bound));

        let mut too_many = entries;
        too_many.push((
            SpaceId::from_bytes([0xFF; 16]),
            HistoryIncarnation::from_bytes([0xEE; 16]),
            SpaceSeq::ZERO,
        ));
        assert!(matches!(
            encode_cursor(&too_many, None),
            Err(PortError::Domain(DomainError::ValidationFailed { diagnostic }))
                if diagnostic.reason == ValidationReason::BudgetExceeded
        ));
    }
}
