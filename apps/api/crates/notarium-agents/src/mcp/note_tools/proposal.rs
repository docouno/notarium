//! Read-only preparation and guarded execution of confirmed note actions.
use std::{collections::BTreeMap, fmt};

use notarium_core::{
    DomainError,
    auth::PrincipalKind,
    classes::{ClassEgressFence, DocClass},
    error::{PortError, ValidationReason},
    ids::{FolderId, NoteId, RevisionId},
    model::{FolderRef, HistoryScope, Lifecycle, MAX_FOLDER_DEPTH},
    ports::{
        ConfirmedMoveSource, ConfirmedNoteDestination, DeleteDisposition, DeleteNote, EditNote,
        FolderSnapshot, Mutation, NoteSnapshot, RenameNote, SpaceContext,
    },
    receipt::{CausalBasis, CommandIdentity, ReceiptSet},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::{
    EgressTarget, MoveInput, NoteInput, NoteRoute, RenameInput, ToolCallContext, ToolName,
    authorize_metadata_note_write, authorize_note_write, clean_path, corpus, create, decode,
    edit::EditInput, folder_base, generated_slug, invalid, metadata_snapshot, note_slug,
    preconditions, receipt_result, snapshot, validated_title,
};

pub(in crate::mcp) type ConfirmedStep<'a> = dyn Fn(&HistoryScope, &'static str, u16) -> Result<(SpaceContext, CommandIdentity), PortError>
    + Send
    + Sync
    + 'a;

#[derive(Clone, Debug, Eq, PartialEq)]
pub(in crate::mcp) struct UnifiedPreview {
    pub diff: String,
    pub truncated: bool,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub(in crate::mcp) enum PreparedNoteAction {
    Create(create::proposal::ProposedCreates),
    Edit {
        route: NoteRoute,
        plan: notarium_core::patch::CarrierPatchPlan,
        #[serde(deserialize_with = "notarium_core::ports::control::deserialize_required_option")]
        edited_view: Option<notarium_core::ids::ViewKey>,
    },
    Delete {
        route: NoteRoute,
    },
    Move {
        route: NoteRoute,
        destination: Destination,
        slug: String,
        class: DocClass,
    },
    Rename {
        route: NoteRoute,
        slug: String,
        title: String,
    },
}

impl PreparedNoteAction {
    pub(in crate::mcp) fn target_space(&self) -> &notarium_core::ids::SpaceId {
        match self {
            Self::Create(creates) => creates.target_space(),
            Self::Edit { route, .. }
            | Self::Delete { route }
            | Self::Move { route, .. }
            | Self::Rename { route, .. } => &route.scope.space_id,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(in crate::mcp) struct Destination {
    pub(super) anchor: FolderRef,
    revision: RevisionId,
    #[serde(deserialize_with = "notarium_core::ports::control::deserialize_required_option")]
    project: Option<FolderId>,
    tail: String,
    path: String,
    ancestors: Vec<FolderId>,
    ancestor_revisions: Vec<RevisionId>,
}

impl PreparedNoteAction {
    pub(in crate::mcp) fn scope(&self) -> &HistoryScope {
        match self {
            Self::Create(create) => create.scope(),
            Self::Edit { route, .. }
            | Self::Delete { route }
            | Self::Move { route, .. }
            | Self::Rename { route, .. } => &route.scope,
        }
    }

    pub(in crate::mcp) fn tool_name(&self) -> ToolName {
        match self {
            Self::Create(create) => create.tool_name(),
            Self::Edit { .. } => ToolName::EditNote,
            Self::Delete { .. } => ToolName::DeleteNote,
            Self::Move { .. } => ToolName::MoveNote,
            Self::Rename { .. } => ToolName::RenameNote,
        }
    }
}

impl fmt::Debug for PreparedNoteAction {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PreparedNoteAction")
            .field("tool", &self.tool_name())
            .field("scope", self.scope())
            .finish_non_exhaustive()
    }
}

async fn review_note_scope(
    reviewer: &ToolCallContext<'_>,
    route: &NoteRoute,
) -> Result<SpaceContext, PortError> {
    let scope = reviewer.confined_space(route.scope.clone()).await?;
    let current = corpus::note_in_space(reviewer, &scope, &route.note).await?;
    super::authorize_proposal_note_class(current.facts.class)?;
    authorize_note_write(&scope, &current.facts)?;
    if current.facts.project != route.project {
        return Err(DomainError::ResourceNotFound.into());
    }
    Ok(scope)
}

pub(in crate::mcp) async fn describe_proposal(
    reviewer: &mut ToolCallContext<'_>,
    action: &PreparedNoteAction,
    steps: &ConfirmedStep<'_>,
) -> Result<Value, PortError> {
    if !matches!(reviewer.target, EgressTarget::ExternalMcp)
        || !matches!(reviewer.auth.kind(), PrincipalKind::DirectHuman)
    {
        return Err(DomainError::AccessDenied.into());
    }
    let route = match action {
        PreparedNoteAction::Create(creates) => {
            return create::proposal::describe(reviewer, creates, steps).await;
        }
        PreparedNoteAction::Edit { route, .. }
        | PreparedNoteAction::Delete { route }
        | PreparedNoteAction::Move { route, .. }
        | PreparedNoteAction::Rename { route, .. } => route,
    };
    let scope = review_note_scope(reviewer, route).await?;
    let mut change = json!({
        "spaceId":route.scope.space_id, "noteId":route.note,
        "versionToken":route.revision, "projectFolder":route.project,
    });
    if matches!(action, PreparedNoteAction::Edit { .. }) {
        return Ok(change);
    }
    let before = metadata_snapshot(
        reviewer,
        &scope,
        &route.note,
        None,
        CausalBasis::Await(Default::default()),
    )
    .await?;
    corpus::note_metadata(reviewer, &scope, &before.metadata).await?;
    if before.metadata.current_project().map(|p| p.folder_id) != route.project {
        return Err(DomainError::ResourceNotFound.into());
    }
    if before.metadata.revision() != &route.revision {
        return Err(DomainError::RevisionConflict {
            current: before.metadata.revision().clone(),
            lineage: None,
        }
        .into());
    }
    let metadata = before
        .provenance
        .ok_or_else(|| invalid(ValidationReason::NotReady))?;
    change["title"] = json!(metadata.title);
    change["path"] = json!(metadata.path);
    match action {
        PreparedNoteAction::Move {
            destination, class, ..
        } => {
            let (step, _) = steps(&route.scope, "move_note", 0)?;
            let bound = destination.bind(step, Some(route))?;
            change["destination"] = destination
                .describe(reviewer, &bound, &scope, *class)
                .await?;
        }
        PreparedNoteAction::Rename { title, slug, .. } => {
            change["newTitle"] = json!(title);
            change["fileName"] = json!(format!("{slug}.md"));
        }
        _ => (),
    }
    Ok(change)
}

pub(in crate::mcp) async fn preview_proposal(
    viewer: &mut ToolCallContext<'_>,
    action: &PreparedNoteAction,
) -> Result<Option<UnifiedPreview>, PortError> {
    let PreparedNoteAction::Edit { route, plan, .. } = action else {
        return Ok(None);
    };
    let scope = if matches!(viewer.target, EgressTarget::ExternalMcp) {
        review_note_scope(viewer, route).await?
    } else {
        viewer.invalidate_provider_selection(&route.scope.space_id);
        viewer.confined_space(route.scope.clone()).await?
    };
    let before = snapshot(
        viewer,
        &scope,
        &route.note,
        None,
        CausalBasis::Await(Default::default()),
    )
    .await?;
    let scope = if viewer.is_in_app() {
        viewer
            .confine_post_write_scope(scope)
            .await
            .map_err(|err| viewer.collapse_hidden(err))?
    } else {
        scope
    };
    if before
        .document
        .metadata()
        .current_project()
        .map(|p| p.folder_id)
        != route.project
        || before.document.metadata().current_class() != route.class
    {
        return Err(DomainError::ResourceNotFound.into());
    }
    let original = corpus::note_document(viewer, &scope, &before.document).await?;
    if before.document.revision() != &route.revision
        || before.document.digest() != plan.base_content_hash
    {
        return Err(DomainError::RevisionConflict {
            current: before.document.revision().clone(),
            lineage: None,
        }
        .into());
    }
    Ok(unified_preview_from_plan(&original, plan))
}

// Clipping between CR and LF would invent a bare CR in the preview.
fn preview_boundary(text: &str, index: usize) -> bool {
    text.is_char_boundary(index)
        && !(index > 0
            && text.as_bytes()[index - 1] == b'\r'
            && text.as_bytes().get(index) == Some(&b'\n'))
}

fn floor_preview_boundary(text: &str, mut index: usize) -> usize {
    index = index.min(text.len());
    while index > 0 && !preview_boundary(text, index) {
        index -= 1;
    }
    index
}

fn ceil_preview_boundary(text: &str, mut index: usize) -> usize {
    index = index.min(text.len());
    while index < text.len() && !preview_boundary(text, index) {
        index += 1;
    }
    index
}

/// Render a multi-hunk unified diff directly from `ByteSpan` edits without
/// cloning the full target document or building an `O(lines)` index. Bounds
/// unchanged context lines and huge single-line edits so changed bytes remain
/// visible within the display cap (leaving JSON-escaping headroom under
/// `MAX_DISPLAY_BYTES`), recognizes LF, CRLF, and bare CR line endings
/// consistently with `Carrier`, and reports `truncated = true` whenever any
/// byte or hunk is omitted.
fn unified_preview_from_plan(
    before: &str,
    plan: &notarium_core::patch::CarrierPatchPlan,
) -> Option<UnifiedPreview> {
    const PREVIEW_CAP_BYTES: usize = 20 * 1024;
    const CONTEXT_LINES: usize = 3;
    const MAX_CONTEXT_LINE_BYTES: usize = 512;
    const LARGE_REGION_THRESHOLD: usize = 8 * 1024;
    const INLINE_WINDOW_BYTES: usize = 128;
    const MIN_SPLICE_BYTES: usize = 32;
    const NO_NEWLINE_MARKER: &str = "\n\\ No newline at end of file\n";
    const BARE_CR_MARKER: &str = "\n\\ Bare CR\n";

    // Budget the line prefixes and CR annotations too. Otherwise a run of
    // short CR-terminated lines can consume the entire diff before the '+'.
    fn display_size(text: &str) -> usize {
        let mut size = text.len();
        for (_, end) in notarium_syntax::lines::with_endings_spans(text) {
            size += if text.as_bytes()[end - 1] == b'\r' {
                BARE_CR_MARKER.len()
            } else {
                1
            };
        }
        size
    }

    fn edge_bytes(bytes: impl Iterator<Item = u8>, budget: usize) -> usize {
        let mut used = 0;
        bytes
            .take_while(|&byte| {
                used += match byte {
                    b'\r' => BARE_CR_MARKER.len() + 1,
                    b'\n' => 2,
                    _ => 1,
                };
                used <= budget
            })
            .count()
    }

    fn append_splice(snippet: &mut String, text: &str, budget: usize) -> bool {
        if text.len() <= budget && display_size(text) <= budget {
            snippet.push_str(text);
            return false;
        }
        // A single replacement may change both ends of a long passage.
        let head = edge_bytes(text.bytes(), budget / 2);
        let tail = edge_bytes(text.bytes().rev(), budget / 2);
        snippet.push_str(&text[..floor_preview_boundary(text, head)]);
        snippet.push_str("...");
        snippet.push_str(&text[ceil_preview_boundary(text, text.len() - tail)..]);
        true
    }

    let active_edits: Vec<(usize, usize, &str)> = plan
        .edits
        .iter()
        .filter_map(|edit| {
            // Strip shared edges before any display clipping, including
            // when CR annotations make a short splice expensive to show.
            let (span, text) =
                notarium_syntax::patch::minimal_edit_ref(before, edit.bytes.0, &edit.replacement)
                    .ok()?;
            (span.slice(before).ok()? != text).then_some((span.start(), span.end(), text))
        })
        .collect();
    if active_edits.is_empty() {
        return None;
    }

    struct EditSpan {
        start: usize,
        end: usize,
        replacement: usize,
        first_line: usize,
        last_line_excl: usize,
    }

    let mut window: std::collections::VecDeque<(usize, (usize, usize))> =
        std::collections::VecDeque::with_capacity(CONTEXT_LINES + 3);
    let mut saved_lines: BTreeMap<usize, (usize, usize)> = BTreeMap::new();
    let mut mapped_opt: Vec<Option<EditSpan>> = (0..active_edits.len()).map(|_| None).collect();
    let mut edit_cursor = 0usize;
    let mut open_edits: Vec<(usize, usize, usize, usize, &str)> = Vec::new();
    let mut collect_until = 0usize;
    let mut total_lines = 0usize;

    for (line_idx, (ls, le)) in notarium_syntax::lines::with_endings_spans(before).enumerate() {
        total_lines = line_idx + 1;
        while edit_cursor < active_edits.len() {
            let (start, end, replacement) = active_edits[edit_cursor];
            if start >= le {
                break;
            }
            for &(prev_idx, prev_span) in &window {
                saved_lines.insert(prev_idx, prev_span);
            }
            saved_lines.insert(line_idx, (ls, le));
            // Left-boundary CRLF coalescing: if `start` sits immediately after a bare
            // `\r` line break and the post-edit text at `start` begins with `\n`,
            // `\r` + `\n` coalesce into one CRLF break so the preceding bare-`\r`
            // line belongs to the edited region.
            let left_coalesces = line_idx > 0
                && start == ls
                && start > 0
                && before.as_bytes()[start - 1] == b'\r'
                && (replacement.starts_with('\n')
                    || (replacement.is_empty() && before[end..].starts_with('\n')));
            let first_line = if left_coalesces {
                line_idx - 1
            } else {
                line_idx
            };
            if start == end {
                // Right-boundary CRLF coalescing on pure insert at `ls`: if the
                // replacement ends with bare `\r` immediately before a `\n`-starting
                // line, the following line's leading `\n` coalesces into CRLF.
                let right_coalesces =
                    start == ls && replacement.ends_with('\r') && before[start..].starts_with('\n');
                let last_line_excl = if start == ls
                    && notarium_syntax::lines::ends_with_eol(replacement)
                    && !right_coalesces
                {
                    line_idx
                } else {
                    line_idx + 1
                };
                mapped_opt[edit_cursor] = Some(EditSpan {
                    start,
                    end,
                    replacement: edit_cursor,
                    first_line,
                    last_line_excl,
                });
                collect_until = collect_until.max(last_line_excl + CONTEXT_LINES + 2);
            } else {
                open_edits.push((edit_cursor, start, end, first_line, replacement));
            }
            edit_cursor += 1;
        }
        let mut remaining_open = Vec::new();
        for (idx, start, end, first_line, replacement) in open_edits {
            if end <= le {
                saved_lines.insert(line_idx, (ls, le));
                let mut last_line_excl = line_idx + 1;
                let first_ls = saved_lines[&first_line].0;
                let line_break_removed = le == end
                    && end < before.len()
                    && notarium_syntax::lines::ends_with_eol(&before[..end])
                    && !notarium_syntax::lines::ends_with_eol(replacement)
                    && (!replacement.is_empty() || start > first_ls);
                // Right-boundary CRLF coalescing: if `end` sits right before a `\n`-starting
                // line and the post-edit byte immediately before `end` is `\r`, the next
                // line's leading `\n` is swallowed into CRLF and must be included in the span.
                let right_coalesces = le == end
                    && end < before.len()
                    && before.as_bytes()[end] == b'\n'
                    && (replacement.ends_with('\r')
                        || (replacement.is_empty()
                            && start > 0
                            && before.as_bytes()[start - 1] == b'\r'));
                if line_break_removed || right_coalesces {
                    last_line_excl += 1;
                }
                mapped_opt[idx] = Some(EditSpan {
                    start,
                    end,
                    replacement: idx,
                    first_line,
                    last_line_excl,
                });
                collect_until = collect_until.max(last_line_excl + CONTEXT_LINES + 2);
            } else {
                remaining_open.push((idx, start, end, first_line, replacement));
            }
        }
        open_edits = remaining_open;

        if line_idx < collect_until {
            saved_lines.insert(line_idx, (ls, le));
        }
        if window.len() == CONTEXT_LINES + 3 {
            window.pop_front();
        }
        window.push_back((line_idx, (ls, le)));
    }
    while edit_cursor < active_edits.len() {
        let (start, end, replacement) = active_edits[edit_cursor];
        for &(prev_idx, prev_span) in &window {
            saved_lines.insert(prev_idx, prev_span);
        }
        let eof_left_coalesces = total_lines > 0
            && before.as_bytes().last() == Some(&b'\r')
            && replacement.starts_with('\n');
        let (first_line, last_line_excl) = if total_lines == 0 {
            (0, 0)
        } else if eof_left_coalesces {
            (total_lines - 1, total_lines)
        } else if notarium_syntax::lines::ends_with_eol(before) {
            (total_lines, total_lines)
        } else {
            (total_lines - 1, total_lines)
        };
        mapped_opt[edit_cursor] = Some(EditSpan {
            start,
            end,
            replacement: edit_cursor,
            first_line,
            last_line_excl,
        });
        edit_cursor += 1;
    }
    let mapped: Vec<EditSpan> = mapped_opt
        .into_iter()
        .map(|slot| {
            let mut span = slot.expect("every active edit mapped");
            span.first_line = span.first_line.min(total_lines);
            span.last_line_excl = span.last_line_excl.min(total_lines);
            span
        })
        .collect();

    struct HunkGroup {
        ctx_start: usize,
        edit_start: usize,
        edit_end: usize,
        ctx_end: usize,
        edits: Vec<usize>,
    }

    impl HunkGroup {
        /// Only the pre-context (`<= 3`), boundary (`edit_start`, `edit_end - 1`),
        /// and post-context (`<= 3`) line spans are needed; never index interior lines
        /// of a huge edited region.
        fn needs_line(&self, idx: usize, total_lines: usize) -> bool {
            (self.ctx_start..self.edit_start).contains(&idx)
                || (self.edit_start < total_lines && idx == self.edit_start)
                || (self.edit_end > self.edit_start && idx + 1 == self.edit_end)
                || (self.edit_end..self.ctx_end).contains(&idx)
        }

        fn has_missing_line(
            &self,
            saved: &BTreeMap<usize, (usize, usize)>,
            total_lines: usize,
        ) -> bool {
            (self.ctx_start..self.edit_start).any(|i| !saved.contains_key(&i))
                || (self.edit_start < total_lines && !saved.contains_key(&self.edit_start))
                || (self.edit_end > self.edit_start && !saved.contains_key(&(self.edit_end - 1)))
                || (self.edit_end..self.ctx_end).any(|i| !saved.contains_key(&i))
        }
    }

    let mut hunks: Vec<HunkGroup> = Vec::new();
    for (idx, edit) in mapped.iter().enumerate() {
        let ctx_start = edit.first_line.saturating_sub(CONTEXT_LINES);
        let ctx_end = (edit.last_line_excl + CONTEXT_LINES).min(total_lines);
        if let Some(prev) = hunks.last_mut()
            && ctx_start <= prev.ctx_end
        {
            prev.edit_start = prev.edit_start.min(edit.first_line);
            prev.ctx_start = prev.ctx_start.min(ctx_start);
            prev.edit_end = prev.edit_end.max(edit.last_line_excl);
            prev.ctx_end = prev.ctx_end.max(ctx_end);
            prev.edits.push(idx);
        } else {
            hunks.push(HunkGroup {
                ctx_start,
                edit_start: edit.first_line,
                edit_end: edit.last_line_excl,
                ctx_end,
                edits: vec![idx],
            });
        }
    }

    // Post-mapping hunk-boundary closure: verify effective first/last post-edit
    // bytes across touching multi-edit boundaries so LF line-joins and CR+LF
    // coalescing across adjacent edits always include every affected line.
    loop {
        let mut changed = false;
        let mut missing_lines = false;
        for hunk in &mut hunks {
            let Some(region_start) = (if hunk.edit_start < total_lines {
                saved_lines.get(&hunk.edit_start).map(|&(ls, _)| ls)
            } else {
                Some(before.len())
            }) else {
                missing_lines = true;
                continue;
            };
            let Some(region_end) = (if hunk.edit_end == hunk.edit_start {
                Some(region_start)
            } else {
                saved_lines.get(&(hunk.edit_end - 1)).map(|&(_, le)| le)
            }) else {
                missing_lines = true;
                continue;
            };
            let mut first_byte: Option<u8> = None;
            let mut last_byte: Option<u8> = None;
            let mut cursor = region_start;
            for &edit_idx in &hunk.edits {
                let edit = &mapped[edit_idx];
                let gap = &before.as_bytes()[cursor..edit.start];
                if !gap.is_empty() {
                    first_byte.get_or_insert(gap[0]);
                    last_byte = Some(gap[gap.len() - 1]);
                }
                let repl = active_edits[edit.replacement].2.as_bytes();
                if !repl.is_empty() {
                    first_byte.get_or_insert(repl[0]);
                    last_byte = Some(repl[repl.len() - 1]);
                }
                cursor = edit.end;
            }
            let tail = &before.as_bytes()[cursor..region_end];
            if !tail.is_empty() {
                first_byte.get_or_insert(tail[0]);
                last_byte = Some(tail[tail.len() - 1]);
            }

            let effective_first = first_byte.or_else(|| before.as_bytes().get(region_end).copied());
            if hunk.edit_start > 0
                && before.as_bytes()[region_start - 1] == b'\r'
                && effective_first == Some(b'\n')
            {
                hunk.edit_start -= 1;
                hunk.ctx_start = hunk.edit_start.saturating_sub(CONTEXT_LINES);
                changed = true;
            }
            if hunk.edit_end < total_lines {
                let joins_next_line = last_byte.is_some_and(|byte| byte != b'\n' && byte != b'\r');
                let right_crlf = before.as_bytes()[region_end] == b'\n'
                    && (last_byte == Some(b'\r')
                        || (last_byte.is_none()
                            && region_start > 0
                            && before.as_bytes()[region_start - 1] == b'\r'));
                if joins_next_line || right_crlf {
                    hunk.edit_end += 1;
                    hunk.ctx_end = (hunk.edit_end + CONTEXT_LINES).min(total_lines);
                    changed = true;
                }
            }
        }
        let mut merged: Vec<HunkGroup> = Vec::with_capacity(hunks.len());
        for hunk in hunks {
            if let Some(prev) = merged.last_mut()
                && hunk.ctx_start <= prev.ctx_end
            {
                prev.edit_start = prev.edit_start.min(hunk.edit_start);
                prev.ctx_start = prev.ctx_start.min(hunk.ctx_start);
                prev.edit_end = prev.edit_end.max(hunk.edit_end);
                prev.ctx_end = prev.ctx_end.max(hunk.ctx_end);
                prev.edits.extend(hunk.edits);
                changed = true;
            } else {
                merged.push(hunk);
            }
        }
        hunks = merged;
        if missing_lines
            || hunks
                .iter()
                .any(|hunk| hunk.has_missing_line(&saved_lines, total_lines))
        {
            for (idx, span) in notarium_syntax::lines::with_endings_spans(before).enumerate() {
                if hunks.iter().any(|hunk| hunk.needs_line(idx, total_lines)) {
                    saved_lines.insert(idx, span);
                }
            }
            if missing_lines {
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }

    let push_raw = |out: &mut String, piece: &str, truncated: &mut bool| -> bool {
        if out.len().saturating_add(piece.len()) <= PREVIEW_CAP_BYTES {
            out.push_str(piece);
            true
        } else {
            let room = PREVIEW_CAP_BYTES.saturating_sub(out.len());
            let end = floor_preview_boundary(piece, room);
            out.push_str(&piece[..end]);
            *truncated = true;
            false
        }
    };

    let push_diff_line = |out: &mut String,
                          marker: char,
                          line: &str,
                          cap: Option<usize>,
                          truncated: &mut bool|
     -> bool {
        if out.len() >= PREVIEW_CAP_BYTES {
            *truncated = true;
            return false;
        }
        let ending = match notarium_syntax::lines::ending(line) {
            Some("\r") => BARE_CR_MARKER,
            Some(eol) => eol,
            None => NO_NEWLINE_MARKER,
        };
        let body = notarium_syntax::lines::strip_ending(line);
        out.push(marker);
        if let Some(limit) = cap
            && line.len() > limit
        {
            *truncated = true;
            let end = floor_preview_boundary(body, limit.saturating_sub(4));
            if !push_raw(out, &body[..end], truncated) || !push_raw(out, "...", truncated) {
                return false;
            }
        } else if !push_raw(out, body, truncated) {
            return false;
        }
        // An annotation belongs to the preceding line and never counts as
        // another line in the hunk. Keep CRLF and both annotations atomic.
        if out.len() + ending.len() > PREVIEW_CAP_BYTES {
            *truncated = true;
            return false;
        }
        out.push_str(ending);
        true
    };

    // Try all hunks together before clipping any context or changed bytes.
    // Count each region only once: a large untouched line may span the document.
    let mut measurements = Vec::new();
    let mut limit = PREVIEW_CAP_BYTES;
    loop {
        let full = limit == PREVIEW_CAP_BYTES;
        let mut output = String::from("--- current\n+++ proposed\n");
        let mut truncated = false;
        let mut line_delta: isize = 0;
        let mut complete = 0;
        let context_limit = (!full).then_some(MAX_CONTEXT_LINE_BYTES.min(limit / 8));
        'hunks: for (index, hunk) in hunks.iter().enumerate() {
            let region_start = if hunk.edit_start < total_lines {
                saved_lines[&hunk.edit_start].0
            } else {
                before.len()
            };
            let region_end = if hunk.edit_end == hunk.edit_start {
                region_start
            } else {
                saved_lines[&(hunk.edit_end - 1)].1
            };
            let old_region = &before[region_start..region_end];
            let old_region_lines = hunk.edit_end - hunk.edit_start;
            let pre_count = hunk.edit_start - hunk.ctx_start;
            let post_count = hunk.ctx_end - hunk.edit_end;
            if index == measurements.len() {
                let mut new_breaks = 0usize;
                let mut cursor = region_start;
                let mut prev_was_cr = false;
                let mut last_byte: Option<u8> = None;
                let mut new_bytes = 0;
                let mut feed_piece = |piece: &str| {
                    if piece.is_empty() {
                        return;
                    }
                    new_bytes += piece.len();
                    for &b in piece.as_bytes() {
                        match b {
                            b'\n' => {
                                if !prev_was_cr {
                                    new_breaks += 1;
                                }
                                prev_was_cr = false;
                            }
                            b'\r' => {
                                new_breaks += 1;
                                prev_was_cr = true;
                            }
                            _ => {
                                prev_was_cr = false;
                            }
                        }
                        last_byte = Some(b);
                    }
                };
                for &edit_idx in &hunk.edits {
                    let edit = &mapped[edit_idx];
                    let repl = active_edits[edit.replacement].2;
                    feed_piece(&before[cursor..edit.start]);
                    feed_piece(repl);
                    cursor = edit.end;
                }
                feed_piece(&before[cursor..region_end]);
                let new_region_lines = if new_bytes == 0 {
                    0
                } else if matches!(last_byte, Some(b'\n' | b'\r')) {
                    new_breaks
                } else {
                    new_breaks + 1
                };
                measurements.push((new_bytes, new_region_lines, last_byte));
            }
            let (new_bytes, new_region_lines, last_byte) = measurements[index];
            // The complete diff needs at least the raw bytes of both sides.
            // Reject an oversized region before copying it into the snippet.
            if full && old_region.len() + new_bytes > PREVIEW_CAP_BYTES - output.len() {
                break 'hunks;
            }
            let (radius, per_splice) = if full
                || (limit == LARGE_REGION_THRESHOLD
                    && old_region.len().max(new_bytes) <= LARGE_REGION_THRESHOLD)
            {
                (limit, PREVIEW_CAP_BYTES)
            } else {
                (INLINE_WINDOW_BYTES.min(limit / 4), limit)
            };
            let old_count = pre_count + old_region_lines + post_count;
            let new_count = pre_count + new_region_lines + post_count;
            let old_line = hunk.ctx_start + usize::from(old_count > 0);
            let new_base = (hunk.ctx_start as isize + line_delta).max(0) as usize;
            let new_line = new_base + usize::from(new_count > 0);
            line_delta += new_region_lines as isize - old_region_lines as isize;

            let header = format!("@@ -{old_line},{old_count} +{new_line},{new_count} @@\n");
            if !push_raw(&mut output, &header, &mut truncated) {
                break 'hunks;
            }
            for idx in hunk.ctx_start..hunk.edit_start {
                let (ls, le) = saved_lines[&idx];
                if !push_diff_line(
                    &mut output,
                    ' ',
                    &before[ls..le],
                    context_limit,
                    &mut truncated,
                ) {
                    break 'hunks;
                }
            }
            // Combine overlapping context windows. Each side must include all edits
            // in the window, or a neighbor's deleted text can appear as an addition.
            let mut snippet = String::new();
            for group in hunk
                .edits
                .chunk_by(|&left, &right| mapped[right].start - mapped[left].end <= 2 * radius)
            {
                let first = &mapped[group[0]];
                let last = &mapped[group[group.len() - 1]];
                let win_start = ceil_preview_boundary(before, first.start.saturating_sub(radius))
                    .max(region_start);
                let win_end =
                    floor_preview_boundary(before, last.end.saturating_add(radius).min(region_end));
                for marker in ['-', '+'] {
                    snippet.clear();
                    if win_start > region_start {
                        truncated = true;
                        snippet.push_str("...");
                    }
                    let mut cursor = win_start;
                    for &edit_idx in group {
                        // An oversized fragment already forces a retry at the output cap.
                        if snippet.len() >= PREVIEW_CAP_BYTES {
                            break;
                        }
                        let edit = &mapped[edit_idx];
                        snippet.push_str(&before[cursor..edit.start]);
                        let text = if marker == '-' {
                            &before[edit.start..edit.end]
                        } else {
                            active_edits[edit.replacement].2
                        };
                        if full {
                            snippet.push_str(text);
                        } else {
                            truncated |= append_splice(&mut snippet, text, per_splice);
                        }
                        cursor = edit.end;
                    }
                    snippet.push_str(&before[last.end..win_end]);
                    if win_end < region_end {
                        truncated = true;
                        snippet.push_str("...");
                    }
                    if snippet.is_empty() {
                        continue;
                    }
                    // Only synthesize a terminator for display fragments.
                    // At EOF the original and proposed text may differ by
                    // just the last newline. Keep that distinction visible.
                    let end_byte = if marker == '-' {
                        before.as_bytes().last().copied()
                    } else {
                        last_byte
                    };
                    let at_unterminated_eof = win_end == before.len()
                        && end_byte.is_some_and(|byte| !matches!(byte, b'\r' | b'\n'));
                    if !at_unterminated_eof && !notarium_syntax::lines::ends_with_eol(&snippet) {
                        snippet.push('\n');
                    }
                    for (ls, le) in notarium_syntax::lines::with_endings_spans(&snippet) {
                        if !push_diff_line(
                            &mut output,
                            marker,
                            &snippet[ls..le],
                            None,
                            &mut truncated,
                        ) {
                            break 'hunks;
                        }
                    }
                }
            }
            for idx in hunk.edit_end..hunk.ctx_end {
                let (ls, le) = saved_lines[&idx];
                if !push_diff_line(
                    &mut output,
                    ' ',
                    &before[ls..le],
                    context_limit,
                    &mut truncated,
                ) {
                    break 'hunks;
                }
            }
            complete += 1;
        }
        if complete == hunks.len() || limit <= MIN_SPLICE_BYTES {
            debug_assert!(output.len() <= PREVIEW_CAP_BYTES);
            return Some(UnifiedPreview {
                diff: output,
                truncated,
            });
        }
        limit = (limit / 2).min(LARGE_REGION_THRESHOLD);
    }
}

#[cfg(test)]
fn preview_note_route() -> NoteRoute {
    use notarium_core::ids::{HistoryIncarnation, SpaceId};

    NoteRoute {
        scope: HistoryScope {
            space_id: SpaceId::from_bytes([1; 16]),
            incarnation: HistoryIncarnation::from_bytes([2; 16]),
        },
        note: NoteId::from_bytes([3; 16]),
        revision: RevisionId::from_bytes([4; 16]),
        class: DocClass::UserDoc,
        project: None,
    }
}

#[cfg(test)]
fn preview_replace(before: &str, after: &str) -> UnifiedPreview {
    let route = preview_note_route();
    let input: EditInput = decode(json!({
        "ref": route.note, "operation": "replace", "content": after,
    }))
    .unwrap();
    input.validate().unwrap();
    let plan = input
        .plan(before, DocClass::UserDoc, &route, &BTreeMap::new())
        .unwrap();
    let rendered = unified_preview_from_plan(before, &plan).unwrap();
    assert_eq!(notarium_syntax::patch::apply(before, &plan).unwrap(), after);
    rendered
}

#[cfg(test)]
#[test]
fn preview_full_new_fields_share_one_header_insertion() {
    let route = preview_note_route();
    let before = "Draft\n";
    let input: EditInput = decode(json!({
        "ref": route.note,
        "fields": { "a": "A".repeat(5000), "b": "release", "c": "C".repeat(5000) },
    }))
    .unwrap();
    input.validate().unwrap();
    let plan = input
        .plan(before, DocClass::UserDoc, &route, &BTreeMap::new())
        .unwrap();
    let after = notarium_syntax::patch::apply(before, &plan).unwrap();
    let preview = unified_preview_from_plan(before, &plan).unwrap();
    assert!(preview.diff.contains("\n+\"b\": \"release\"\n"));
    assert!(!preview.truncated);
    let added = preview
        .diff
        .lines()
        .skip(2)
        .filter_map(|line| line.strip_prefix('+'));
    assert!(added.eq(after.strip_suffix(before).unwrap().lines()));
}

#[cfg(test)]
#[test]
fn preview_full_replacement_keeps_the_middle_change() {
    let gap = "x".repeat(4500);
    let before = format!("A\n{gap}\nOLD\n{gap}\nEND\n");
    let after = format!("B\n{gap}\nNEW\n{gap}\nFIN\n");
    let preview = preview_replace(&before, &after);
    assert!(preview.diff.contains("\n-OLD\n"));
    assert!(preview.diff.contains("\n+NEW\n"));
    assert!(!preview.truncated);
    assert_eq!(
        preview.diff,
        format!(
            "--- current\n+++ proposed\n@@ -1,5 +1,5 @@\n-A\n-{gap}\n-OLD\n-{gap}\n-END\n\
             +B\n+{gap}\n+NEW\n+{gap}\n+FIN\n"
        )
    );
}

#[cfg(test)]
#[test]
fn preview_full_context_at_the_display_limit() {
    let header = "--- current\n+++ proposed\n@@ -1,2 +1,2 @@\n ";
    let changes = "\n-OLD\n+NEW\n";
    let width = 20 * 1024 - header.len() - changes.len();
    let render =
        |prefix: &str| preview_replace(&format!("{prefix}\nOLD\n"), &format!("{prefix}\nNEW\n"));
    let prefix = "x".repeat(width);
    let exact = render(&prefix);
    assert!(!exact.truncated);
    assert_eq!(exact.diff, format!("{header}{prefix}{changes}"));

    let over = render(&format!("{prefix}x"));
    assert!(over.truncated);
    assert!(over.diff.len() <= 20 * 1024);
    assert!(over.diff.ends_with(changes));
}

#[cfg(test)]
#[test]
fn preview_distinguishes_bare_cr_from_lf() {
    let marker = "\\ Bare CR\n";
    for prefix in [String::new(), "x".repeat(9000)] {
        let lf = preview_replace(&format!("{prefix}A\r"), &format!("{prefix}A\n"));
        assert_eq!(lf.diff.matches(marker).count(), 1);
        assert!(lf.diff.contains(&format!("A\n{marker}+")));
        assert!(lf.diff.ends_with("A\n"));

        let cr = preview_replace(&format!("A\r{prefix}B\n"), &format!("A\r{prefix}B\r"));
        assert!(cr.diff.contains(&format!("A\n{marker}")));
        assert!(cr.diff.contains("B\n+"));
        assert!(cr.diff.ends_with(&format!("B\n{marker}")));
        assert!(cr.diff.len() <= 20 * 1024);
    }
    let crlf = preview_replace("A\r\n", "A\n");
    assert!(crlf.diff.ends_with("-A\r\n+A\n"));
    assert!(!crlf.diff.contains(marker));

    // Clipping the middle of a CRLF passage must never create a bare CR.
    let gap = "\r\n".repeat(9000);
    for width in 1..=16 {
        let start = "A".repeat(width);
        let clipped = preview_replace(&format!("{start}{gap}X"), &format!("B{gap}Y"));
        assert!(!clipped.diff.contains(marker));
        assert!(clipped.diff.ends_with("Y\n\\ No newline at end of file\n"));
    }
}

#[cfg(test)]
#[test]
fn preview_shows_both_ends_of_a_large_splice() {
    for gap in ["x".repeat(12_000), "界".repeat(30_000), "\r".repeat(9000)] {
        let rendered = preview_replace(&format!("a\r{gap}OLD\n"), &format!("a\n{gap}NEW\n"));
        assert!(rendered.truncated);
        assert!(rendered.diff.len() <= 20 * 1024);
        assert!(rendered.diff.contains("OLD\n+a\n"));
        assert!(rendered.diff.ends_with("NEW\n"));
        assert!(rendered.diff.contains("-a\n\\ Bare CR\n"));
    }
}

#[cfg(test)]
#[test]
fn preview_large_body_replacement_shows_the_changed_text() {
    let prefix = "x".repeat(12_000);
    let tail = preview_replace(&format!("{prefix}OLD\n"), &format!("{prefix}NEW\n"));
    assert!(tail.diff.contains("OLD\n+..."));
    assert!(tail.diff.ends_with("NEW\n"));

    // The differing first and last scalars share partial UTF-8 bytes.
    let suffix = "界".repeat(3000);
    let middle = preview_replace(
        &format!("{prefix}🎯OLDé{suffix}\r\n"),
        &format!("{prefix}🎁NEWΩ{suffix}\r\n"),
    );
    assert!(middle.truncated);
    assert!(middle.diff.contains("🎯OLDé"));
    assert!(middle.diff.contains("🎁NEWΩ"));

    // Deleting X joins a bare CR and LF across the trimmed boundaries.
    let lines = "line\r\n".repeat(1500);
    let separated = format!("{lines}a\rX\nb\r\n");
    let joined = preview_replace(&separated, &format!("{lines}a\r\nb\r\n"));
    assert!(!joined.truncated);
    assert!(joined.diff.ends_with("-a\n\\ Bare CR\n-X\n+a\r\n b\r\n"));

    let marker = "\\ No newline at end of file\n";
    let added = preview_replace(&prefix, &format!("{prefix}\n"));
    assert!(added.diff.contains(&format!("{marker}+...")));
    let removed = preview_replace(&format!("{prefix}\n"), &prefix);
    assert!(removed.diff.ends_with(marker));
}

#[cfg(test)]
#[test]
fn preview_large_body_replacement_with_new_frontmatter_matches_the_plan() {
    let route = preview_note_route();
    let before = format!("OLD\n{}", "x".repeat(24_000));
    let input: EditInput = decode(json!({
        "ref": route.note, "fields": { "status": "done" },
        "operation": "replace", "content": "short",
    }))
    .unwrap();
    input.validate().unwrap();
    let plan = input
        .plan(&before, DocClass::UserDoc, &route, &BTreeMap::new())
        .unwrap();
    let after = notarium_syntax::patch::apply(&before, &plan).unwrap();
    let preview = unified_preview_from_plan(&before, &plan).unwrap();
    assert!(preview.truncated);
    assert!(preview.diff.contains("\n-OLD\n"));
    let added = preview
        .diff
        .lines()
        .skip(2)
        .filter_map(|line| line.strip_prefix('+'));
    assert!(added.eq(after.lines()), "{}", preview.diff);
}

#[cfg(test)]
fn preview_field_and_body_changes(width: usize, gap: &str) -> UnifiedPreview {
    let route = preview_note_route();
    let a = "A".repeat(width);
    let b = "B".repeat(width);
    let c = "C".repeat(width);
    let d = "D".repeat(width);
    let before = format!("---\na: {a}\nb: {b}\n---\n{gap}OLD\n");
    let after = format!("---\na: {c}\nb: {d}\n---\n{gap}NEW\n");
    let input: EditInput = decode(json!({
        "ref": route.note, "fields": { "a": c, "b": d },
        "operation": "replace", "content": format!("{gap}NEW\n"),
    }))
    .unwrap();
    input.validate().unwrap();
    let plan = input
        .plan(&before, DocClass::UserDoc, &route, &BTreeMap::new())
        .unwrap();
    assert_eq!(
        notarium_syntax::patch::apply(&before, &plan).unwrap(),
        after
    );
    unified_preview_from_plan(&before, &plan).unwrap()
}

#[cfg(test)]
#[test]
fn preview_grouped_changes_use_the_available_budget() {
    let result = preview_field_and_body_changes(4110, "");
    assert!(!result.truncated);
    assert_eq!(result.diff.len(), 16_526);
    assert!(result.diff.contains("\n----\n-OLD\n+a: "));
    assert!(result.diff.ends_with("\n+---\n+NEW\n"));
}

#[cfg(test)]
#[test]
fn preview_grouped_changes_keep_each_splice_when_clipped() {
    // Same window, separate windows on one long line, and separate hunks.
    for gap in [String::new(), "界".repeat(9000), "context\r\n".repeat(10)] {
        let result = preview_field_and_body_changes(16_384, &gap);
        assert!(result.truncated);
        assert!(result.diff.len() <= 20 * 1024);
        for ch in ['A', 'B', 'C', 'D'] {
            assert!(result.diff.contains(&format!("{ch}...{ch}")));
        }
        assert!(result.diff.contains("OLD\n"));
        assert!(result.diff.ends_with("NEW\n"));
    }
}

#[cfg(test)]
#[test]
fn preview_large_windows_compose_nearby_edits_and_keep_utf8_context() {
    use notarium_core::{patch::CarrierEditOrigin, span::ByteSpan};

    let before = format!("OLD_A🎯OLD_B{}OLD_COLD_D\r\n", "界".repeat(4000));
    let edits = [
        ("OLD_A", "first"),
        ("OLD_B", "second"),
        ("OLD_C", "third"),
        ("OLD_D", ""),
    ]
    .into_iter()
    .map(|(old, new)| {
        let start = before.find(old).unwrap();
        (
            CarrierEditOrigin::Body,
            ByteSpan::new(start, start + old.len()).unwrap(),
            new.to_owned(),
        )
    })
    .collect();
    let body = ByteSpan::new(0, before.len()).unwrap();
    let plan = notarium_syntax::patch::plan(&before, body, edits).unwrap();
    let preview = unified_preview_from_plan(&before, &plan).unwrap();
    assert!(preview.truncated);
    assert!(preview.diff.len() <= 20 * 1024);
    let added = preview
        .diff
        .lines()
        .skip(2)
        .filter_map(|line| line.strip_prefix('+'));
    // Each 128-byte window fits 42 whole three-byte scalars.
    let context = "界".repeat(42);
    let first = format!("first🎯second{context}...");
    let second = format!("...{context}third");
    assert!(
        added.eq([first.as_str(), second.as_str()]),
        "{}",
        preview.diff
    );
}

#[cfg(test)]
#[test]
fn preview_keeps_changed_lines_and_final_newline_semantics() {
    let plan_for = |before: &str, edits: Vec<(usize, usize, &str)>| {
        let body = notarium_core::span::ByteSpan::new(0, before.len()).unwrap();
        let ops = edits
            .into_iter()
            .map(|(s, e, r)| {
                (
                    notarium_core::patch::CarrierEditOrigin::Body,
                    notarium_core::span::ByteSpan::new(s, e).unwrap(),
                    r.to_owned(),
                )
            })
            .collect();
        notarium_syntax::patch::plan(before, body, ops).unwrap()
    };

    let old = "Far away.\nFirst.\nSecond.\nThird.\nOld.";
    assert_eq!(unified_preview_from_plan(old, &plan_for(old, vec![])), None);
    let old_pos = old.find("Old.").unwrap();
    let preview =
        unified_preview_from_plan(old, &plan_for(old, vec![(old_pos, old.len(), "New.\n")]))
            .unwrap();
    assert!(!preview.truncated);
    assert_eq!(
        preview.diff,
        concat!(
            "--- current\n+++ proposed\n@@ -2,4 +2,4 @@\n",
            " First.\n Second.\n Third.\n-Old.\n\\ No newline at end of file\n+New.\n",
        )
    );

    // Separate huge unchanged preceding line must not crowd out `-OLD`/`+NEW`.
    let huge_prefix_line = format!("{}\nOLD\n", "x".repeat(70_000));
    let old_idx = huge_prefix_line.find("OLD").unwrap();
    let preview_sep = unified_preview_from_plan(
        &huge_prefix_line,
        &plan_for(&huge_prefix_line, vec![(old_idx, old_idx + 3, "NEW")]),
    )
    .unwrap();
    assert!(preview_sep.truncated);
    assert!(preview_sep.diff.len() <= 32 * 1024);
    assert!(preview_sep.diff.contains("-OLD\n+NEW\n"));

    // Huge unchanged prefix on the SAME line must still expose OLD -> NEW directly.
    let same_line = format!("{}OLD\n", "x".repeat(70_000));
    let same_idx = same_line.find("OLD").unwrap();
    let preview_same = unified_preview_from_plan(
        &same_line,
        &plan_for(&same_line, vec![(same_idx, same_idx + 3, "NEW")]),
    )
    .unwrap();
    assert!(preview_same.truncated);
    assert!(preview_same.diff.len() <= 32 * 1024);
    assert!(preview_same.diff.contains("OLD"));
    assert!(preview_same.diff.contains("NEW"));

    // A real EOF is significant even when the start of the line is elided.
    for (old, new, marker_after) in [("OLD", "OLD\n", '-'), ("OLD\n", "OLD", '+')] {
        let source = format!("{}{old}", "x".repeat(12_000));
        let plan = plan_for(&source, vec![(12_000, source.len(), new)]);
        let preview = unified_preview_from_plan(&source, &plan).unwrap();
        assert!(preview.truncated);
        let previous = preview
            .diff
            .lines()
            .zip(preview.diff.lines().skip(1))
            .filter_map(|(line, next)| (next == "\\ No newline at end of file").then_some(line))
            .collect::<Vec<_>>();
        assert_eq!(previous.len(), 1);
        assert!(previous[0].starts_with(marker_after));
    }
    let interior = format!("{}OLD{}\n", "x".repeat(9000), "y".repeat(9000));
    let plan = plan_for(&interior, vec![(9000, 9003, "new")]);
    let preview = unified_preview_from_plan(&interior, &plan).unwrap();
    assert!(preview.truncated);
    assert!(!preview.diff.contains("No newline at end of file"));

    // Multi-hunk distant edits stay compact with 2 separate hunks.
    let prefix = "\n".repeat(100_000);
    let large_old = format!("first\n{prefix}old\n");
    let end_idx = large_old.len() - 4;
    let multi = unified_preview_from_plan(
        &large_old,
        &plan_for(
            &large_old,
            vec![(0, 5, "FIRST"), (end_idx, end_idx + 3, "new")],
        ),
    )
    .unwrap();
    assert!(!multi.truncated);
    assert!(multi.diff.contains("-first\n+FIRST\n"));
    assert!(multi.diff.contains("-old\n+new\n"));
    assert!(multi.diff.len() < 512);

    // Exact 20 KiB cap even with missing trailing newline marker (leaves JSON headroom under 32 KiB).
    let huge_before = "a".repeat(100_000);
    let capped = unified_preview_from_plan(
        &huge_before,
        &plan_for(
            &huge_before,
            vec![(0, huge_before.len(), &"b".repeat(100_000))],
        ),
    )
    .unwrap();
    assert!(capped.truncated);
    assert!(capped.diff.len() <= 20 * 1024);

    // Whole-line deletion before a huge next line must not pull the next line into the diff.
    let del_before = format!("line1\n{}\n", "x".repeat(10_000));
    let del_preview =
        unified_preview_from_plan(&del_before, &plan_for(&del_before, vec![(0, 6, "")])).unwrap();
    assert!(del_preview.diff.contains("-line1\n"));
    assert!(!del_preview.diff.contains("-xxxx"));
    assert!(!del_preview.diff.contains("+xxxx"));

    // Large insertion into an empty document must not emit a phantom deleted blank line.
    let ins_preview =
        unified_preview_from_plan("", &plan_for("", vec![(0, 0, &"a".repeat(10_000))])).unwrap();
    assert!(!ins_preview.diff.contains("\n-\n"));
    assert!(ins_preview.diff.contains("\n+aaaa"));

    // Bare `\r`, `\r\n`, and all CRLF-coalescing boundary edits must produce unified diffs
    // whose hunk line counts and content match `notarium_syntax::patch::apply` exactly.
    let plan_with_origins =
        |before: &str,
         body_start: usize,
         edits: Vec<(notarium_core::patch::CarrierEditOrigin, usize, usize, &str)>| {
            let body = notarium_core::span::ByteSpan::new(body_start, before.len()).unwrap();
            let ops = edits
                .into_iter()
                .map(|(origin, s, e, r)| {
                    (
                        origin,
                        notarium_core::span::ByteSpan::new(s, e).unwrap(),
                        r.to_owned(),
                    )
                })
                .collect();
            notarium_syntax::patch::plan(before, body, ops).unwrap()
        };
    let assert_hunk_parity_plan =
        |label: &str, before: &str, plan: notarium_core::patch::CarrierPatchPlan| {
            let after = notarium_syntax::patch::apply(before, &plan).unwrap();
            let preview = unified_preview_from_plan(before, &plan)
                .unwrap_or_else(|| panic!("{label}: expected non-empty unified preview"));
            assert!(!preview.truncated, "{label}: unexpected truncation");
            let before_lines: Vec<&str> = notarium_syntax::lines::with_endings_spans(before)
                .map(|(s, e)| notarium_syntax::lines::strip_ending(&before[s..e]))
                .collect();
            let after_lines: Vec<&str> = notarium_syntax::lines::with_endings_spans(&after)
                .map(|(s, e)| notarium_syntax::lines::strip_ending(&after[s..e]))
                .collect();
            // Reconstruct `after_lines` by applying every hunk from `preview.diff` to `before_lines`,
            // strictly verifying both `-old_start,old_count` and `+new_start,new_count` headers.
            let mut reconstructed: Vec<String> = Vec::new();
            let mut cursor = 0usize;
            let mut lines_iter = preview.diff.lines();
            assert_eq!(lines_iter.next(), Some("--- current"), "{label}");
            assert_eq!(lines_iter.next(), Some("+++ proposed"), "{label}");
            struct ActiveHunk {
                expected_old: usize,
                expected_new: usize,
                seen_old: usize,
                seen_new: usize,
            }
            let mut active_hunk: Option<ActiveHunk> = None;
            let finish_hunk = |hunk: Option<ActiveHunk>| {
                if let Some(h) = hunk {
                    assert_eq!(
                        h.seen_old, h.expected_old,
                        "{label}: hunk old_count mismatch in diff:\n{}",
                        preview.diff
                    );
                    assert_eq!(
                        h.seen_new, h.expected_new,
                        "{label}: hunk new_count mismatch in diff:\n{}",
                        preview.diff
                    );
                }
            };
            for line in lines_iter {
                if matches!(line, "\\ No newline at end of file" | "\\ Bare CR") {
                    continue;
                }
                if let Some(rest) = line.strip_prefix("@@ -") {
                    finish_hunk(active_hunk.take());
                    let mut parts = rest.split(' ');
                    let old_part = parts.next().unwrap();
                    let new_part = parts.next().unwrap().strip_prefix('+').unwrap();
                    assert_eq!(parts.next(), Some("@@"), "{label}: malformed hunk header");
                    let (old_start_s, old_count_s) =
                        old_part.split_once(',').unwrap_or((old_part, "1"));
                    let (new_start_s, new_count_s) =
                        new_part.split_once(',').unwrap_or((new_part, "1"));
                    let old_start: usize = old_start_s.parse().unwrap();
                    let old_count: usize = old_count_s.parse().unwrap();
                    let new_start: usize = new_start_s.parse().unwrap();
                    let new_count: usize = new_count_s.parse().unwrap();
                    let target_idx = if old_count == 0 {
                        old_start
                    } else {
                        old_start.saturating_sub(1)
                    };
                    while cursor < target_idx {
                        reconstructed.push(before_lines[cursor].to_owned());
                        cursor += 1;
                    }
                    let expected_new_start = if new_count == 0 {
                        reconstructed.len()
                    } else {
                        reconstructed.len() + 1
                    };
                    assert_eq!(
                        new_start, expected_new_start,
                        "{label}: hunk +new_start mismatch in diff:\n{}",
                        preview.diff
                    );
                    active_hunk = Some(ActiveHunk {
                        expected_old: old_count,
                        expected_new: new_count,
                        seen_old: 0,
                        seen_new: 0,
                    });
                    continue;
                }
                let hunk = active_hunk
                    .as_mut()
                    .unwrap_or_else(|| panic!("{label}: unexpected line before hunk: {line:?}"));
                if let Some(ctx) = line.strip_prefix(' ') {
                    assert_eq!(
                        before_lines[cursor], ctx,
                        "{label}: context mismatch at line {cursor} in diff:\n{}",
                        preview.diff
                    );
                    reconstructed.push(ctx.to_owned());
                    cursor += 1;
                    hunk.seen_old += 1;
                    hunk.seen_new += 1;
                } else if let Some(del) = line.strip_prefix('-') {
                    assert_eq!(
                        before_lines[cursor], del,
                        "{label}: deleted-line mismatch at line {cursor} in diff:\n{}",
                        preview.diff
                    );
                    cursor += 1;
                    hunk.seen_old += 1;
                } else if let Some(add) = line.strip_prefix('+') {
                    reconstructed.push(add.to_owned());
                    hunk.seen_new += 1;
                } else {
                    panic!("{label}: unexpected diff prefix in {line:?}");
                }
            }
            finish_hunk(active_hunk.take());
            while cursor < before_lines.len() {
                reconstructed.push(before_lines[cursor].to_owned());
                cursor += 1;
            }
            assert_eq!(
                reconstructed,
                after_lines
                    .iter()
                    .map(|s| (*s).to_owned())
                    .collect::<Vec<_>>(),
                "{label}: unified diff does not reconstruct exact patched lines!\ndiff:\n{}",
                preview.diff
            );
        };
    let assert_hunk_parity = |label: &str, before: &str, edits: Vec<(usize, usize, &str)>| {
        let plan = plan_for(before, edits);
        assert_hunk_parity_plan(label, before, plan);
    };
    // 1. Bare CR document edit.
    assert_hunk_parity("bare_cr_replace", "a\rb\rc\r", vec![(2, 3, "B")]);
    // 2. Pure insert of `\n` immediately after bare `\r` (left CRLF coalescing).
    assert_hunk_parity("insert_lf_after_cr", "a\rb\rc", vec![(2, 2, "\n")]);
    // 3. Pure insert of `\n` at EOF immediately after trailing bare `\r` (EOF CRLF coalescing).
    assert_hunk_parity("eof_insert_lf_after_cr", "a\rb\r", vec![(4, 4, "\n")]);
    // 4. Replace ending in `\r` immediately before `\n` (right CRLF coalescing).
    assert_hunk_parity(
        "replace_ending_cr_before_lf",
        "a\nb\nc\n",
        vec![(0, 1, "A\r")],
    );
    // 5. Delete leaving preceding `\r` adjacent to following `\n` (bridged CRLF coalescing).
    assert_hunk_parity("delete_between_cr_and_lf", "a\rX\nb\n", vec![(2, 3, "")]);
    // 6. Standard CRLF document edit.
    assert_hunk_parity(
        "crlf_mid_edit",
        "one\r\ntwo\r\nthree\r\n",
        vec![(5, 8, "TWO")],
    );
    // 7. Touching Header+Body boundary edits: header insert `"x"` at 0..0 + body delete `"a\n"` at 0..2 joins onto line 1 (`"xb\n"`).
    assert_hunk_parity_plan(
        "touching_insert_plus_line_delete_joins_next_line",
        "a\nb\nc\n",
        plan_with_origins(
            "a\nb\nc\n",
            0,
            vec![
                (notarium_core::patch::CarrierEditOrigin::Header, 0, 0, "x"),
                (notarium_core::patch::CarrierEditOrigin::Body, 0, 2, ""),
            ],
        ),
    );
    // 8. Touching multi-edits: two adjacent deletes bridging bare `\r` and `\n` coalesce into CRLF.
    assert_hunk_parity(
        "touching_deletes_bridge_cr_lf",
        "a\rXY\nb\n",
        vec![(2, 3, ""), (3, 4, "")],
    );
    // 9. Touching multi-edits: first edit ends with `\r`, second edit deletes text before `\n`.
    assert_hunk_parity(
        "touching_cr_plus_delete_before_lf",
        "a\nX\nb\n",
        vec![(0, 2, "a\r"), (2, 3, "")],
    );
    // 10. Hunk merge where Header insert at `body_start` + Body `\n` splice has an earlier `first_line` via left CRLF coalescing.
    assert_hunk_parity_plan(
        "hunk_merge_earlier_first_line_on_left_coalesce",
        "a\rb\rc\n",
        plan_with_origins(
            "a\rb\rc\n",
            2,
            vec![
                (notarium_core::patch::CarrierEditOrigin::Header, 2, 2, "x"),
                (notarium_core::patch::CarrierEditOrigin::Body, 2, 3, "\n"),
            ],
        ),
    );
}

async fn admit_destination_anchor_snapshot(
    provider: &ToolCallContext<'_>,
    confined_provider: &SpaceContext,
    anchor: &FolderSnapshot,
    tail: &str,
    class: DocClass,
    project_drifted: bool,
) -> Result<bool, PortError> {
    let project = match super::note_destination_project(confined_provider, anchor, tail, class) {
        Ok(project) => project,
        Err(error) => {
            if crate::mcp::is_destination_validation_error(&error) {
                corpus::record_folder_origin_checking_drift(
                    provider,
                    confined_provider,
                    &anchor.reference,
                    anchor.project.as_ref(),
                )
                .await?;
                if project_drifted {
                    corpus::witness_folder_project_change(provider, confined_provider)
                        .map_err(|err| provider.collapse_hidden(err))?;
                }
            }
            return Err(error);
        }
    };
    corpus::admit_folder_write(
        provider,
        confined_provider,
        &anchor.reference,
        project,
        class,
    )
    .await
    .map_err(|err| provider.collapse_hidden(err))?;
    let space_wide_dest = project.is_none();
    if !tail.is_empty() && project != anchor.project.as_ref() {
        // A missing suffix cannot introduce a new project boundary after approval.
        corpus::record_folder_origin_checking_drift(
            provider,
            confined_provider,
            &anchor.reference,
            anchor.project.as_ref(),
        )
        .await?;
        if project_drifted {
            corpus::witness_folder_project_change(provider, confined_provider)
                .map_err(|err| provider.collapse_hidden(err))?;
        } else if space_wide_dest {
            corpus::witness_space_metadata(provider, confined_provider)?;
        }
        return Err(invalid(ValidationReason::InvalidAuthority));
    }
    Ok(space_wide_dest)
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn resolve_destination(
    owner: &ToolCallContext<'_>,
    provider: &ToolCallContext<'_>,
    anchor_scope: &SpaceContext,
    write_scope: &SpaceContext,
    provider_scope: &SpaceContext,
    base: Option<FolderId>,
    path: &str,
    class: DocClass,
    mut observed_scopes: Option<&mut std::collections::BTreeSet<(Option<FolderId>, DocClass)>>,
) -> Result<(FolderSnapshot, String), PortError> {
    let confined_provider = provider
        .confine_scope(provider_scope.clone())
        .await
        .map_err(|err| provider.collapse_hidden(err))?;
    let preflight_provider = confined_provider.with_preflight_taint();
    let (visible_anchor, tail) =
        corpus::resolve_nearest_live_folder(provider, &preflight_provider, base, path)
            .await
            .map_err(|err| provider.collapse_hidden(err))?;
    if let Some(scopes) = observed_scopes.as_deref_mut() {
        scopes.insert((visible_anchor.project.clone(), class));
    }
    let tail_segments = super::segment_count(&tail)?;
    if usize::from(visible_anchor.depth) + usize::from(tail_segments) > MAX_FOLDER_DEPTH {
        corpus::record_folder_origin_checking_drift(
            provider,
            &confined_provider,
            &visible_anchor.reference,
            visible_anchor.project.as_ref(),
        )
        .await?;
        return Err(invalid(ValidationReason::InvalidPathComponent));
    }
    // Missing suffix segments are already validated by `PortableFilename::parse`
    // (<=255 UTF-8/UTF-16, non-empty after trim, no control characters), which
    // strictly implies valid folder display names.
    let space_wide_dest = admit_destination_anchor_snapshot(
        provider,
        &confined_provider,
        &visible_anchor,
        &tail,
        class,
        false,
    )
    .await?;
    super::authorize_proposal_note_class(class)?;
    // Load the full Space-relative ancestor chain strictly for the already
    // provider-visible anchor ID without ever descending `tail` under `owner`,
    // then re-check depth and project drift before authorizing direct write
    // against the caller's target write scope.
    let mut anchor = folder_base(owner, anchor_scope, &visible_anchor.reference.folder_id).await?;
    if let Some(scopes) = observed_scopes.as_deref_mut() {
        scopes.insert((anchor.project.clone(), class));
    }
    let mut project_drifted = anchor.project != visible_anchor.project;
    let require_space_wide_for_drift = || -> Result<(), PortError> {
        if provider.is_in_app()
            && !confined_provider
                .auth()
                .can_access_space_wide(&confined_provider.scope().space_id)
        {
            return Err(DomainError::ResourceNotFound.into());
        }
        Ok(())
    };
    if usize::from(anchor.depth) + usize::from(tail_segments) > MAX_FOLDER_DEPTH {
        if project_drifted {
            require_space_wide_for_drift()?;
        }
        corpus::record_folder_origin_checking_drift(
            provider,
            &confined_provider,
            &anchor.reference,
            anchor.project.as_ref(),
        )
        .await?;
        if project_drifted {
            corpus::witness_folder_project_change(provider, &confined_provider)
                .map_err(|err| provider.collapse_hidden(err))?;
        }
        return Err(invalid(ValidationReason::InvalidPathComponent));
    }
    if project_drifted {
        require_space_wide_for_drift()?;
        let _ = admit_destination_anchor_snapshot(
            provider,
            &confined_provider,
            &anchor,
            &tail,
            class,
            true,
        )
        .await?;
    }
    let reconfinement = if provider.tool == ToolName::CreateNotes {
        corpus::ReadOnlyReconfinement::DeferredToBatchCut
    } else {
        corpus::ReadOnlyReconfinement::Immediate
    };
    let live_folder = authorize_destination_anchor(
        owner,
        provider,
        write_scope,
        &confined_provider,
        &anchor,
        class,
        reconfinement,
        space_wide_dest,
        project_drifted,
    )
    .await?;
    if live_folder.project != anchor.project {
        project_drifted = true;
        require_space_wide_for_drift()?;
        // Re-read a complete FolderSnapshot so revision, path, depth, and
        // ancestor revisions remain consistent with the moved project.
        anchor = folder_base(owner, anchor_scope, &anchor.reference.folder_id).await?;
        if let Some(scopes) = observed_scopes.as_deref_mut() {
            scopes.insert((anchor.project.clone(), class));
        }
        if usize::from(anchor.depth) + usize::from(tail_segments) > MAX_FOLDER_DEPTH {
            corpus::record_folder_origin_checking_drift(
                provider,
                &confined_provider,
                &anchor.reference,
                anchor.project.as_ref(),
            )
            .await?;
            corpus::witness_folder_project_change(provider, &confined_provider)
                .map_err(|err| provider.collapse_hidden(err))?;
            return Err(invalid(ValidationReason::InvalidPathComponent));
        }
        let _ = admit_destination_anchor_snapshot(
            provider,
            &confined_provider,
            &anchor,
            &tail,
            class,
            true,
        )
        .await?;
        let rechecked = authorize_destination_anchor(
            owner,
            provider,
            write_scope,
            &confined_provider,
            &anchor,
            class,
            reconfinement,
            space_wide_dest,
            true,
        )
        .await?;
        if rechecked.project != anchor.project {
            let latest = folder_base(owner, anchor_scope, &anchor.reference.folder_id).await?;
            if let Some(scopes) = observed_scopes {
                scopes.insert((latest.project.clone(), class));
            }
            corpus::record_folder_origin_checking_drift(
                provider,
                &confined_provider,
                &latest.reference,
                latest.project.as_ref(),
            )
            .await?;
            corpus::witness_folder_project_change(provider, &confined_provider)
                .map_err(|err| provider.collapse_hidden(err))?;
            return Err(DomainError::RevisionConflict {
                current: latest.revision,
                lineage: None,
            }
            .into());
        }
    }
    if project_drifted {
        corpus::witness_folder_project_change(provider, &confined_provider)
            .map_err(|err| provider.collapse_hidden(err))?;
    } else if space_wide_dest {
        corpus::witness_space_metadata(provider, &confined_provider)?;
    }
    Ok((anchor, tail))
}

#[allow(clippy::too_many_arguments)]
async fn authorize_destination_anchor(
    owner: &ToolCallContext<'_>,
    provider: &ToolCallContext<'_>,
    write_scope: &SpaceContext,
    confined_provider: &SpaceContext,
    current: &FolderSnapshot,
    class: DocClass,
    reconfinement: corpus::ReadOnlyReconfinement,
    space_wide_dest: bool,
    drifted: bool,
) -> Result<notarium_core::ports::CatalogFolder, PortError> {
    let before = provider.egress_checkpoint();
    match corpus::authorize_folder_direct_write_with_witness(
        owner,
        write_scope,
        Some((provider, confined_provider)),
        corpus::FolderWriteCheck {
            target: &current.reference,
            expected_project: current.project.as_ref(),
            class,
            required_read: Some(class),
            reconfinement,
        },
    )
    .await
    {
        Ok(folder) => Ok(folder),
        Err(error) => {
            if (space_wide_dest || drifted)
                && matches!(error, PortError::Domain(DomainError::SpaceReadOnly))
                && !provider.egress_checkpoint().difference(&before).is_empty()
            {
                let res: Result<(), PortError> = async {
                    let fresh_dest = provider
                        .confine_scope(confined_provider.clone())
                        .await
                        .map_err(|e| provider.collapse_hidden(e))?;
                    if drifted {
                        corpus::witness_folder_project_change(provider, &fresh_dest)
                            .map_err(|e| provider.collapse_hidden(e))
                    } else {
                        corpus::witness_space_metadata(provider, &fresh_dest)
                            .map_err(|e| provider.collapse_hidden(e))
                    }
                }
                .await;
                if let Err(err) = res {
                    provider.rollback_egress(before);
                    return Err(err);
                }
            }
            Err(error)
        }
    }
}

impl Destination {
    pub(super) fn new(anchor: FolderSnapshot, tail: String) -> Self {
        Self {
            anchor: anchor.reference,
            revision: anchor.revision,
            project: anchor.project,
            tail,
            path: anchor.path,
            ancestors: anchor.ancestor_folders,
            ancestor_revisions: anchor.ancestor_revisions,
        }
    }

    pub(super) fn exact(&self) -> Option<&FolderRef> {
        self.tail.is_empty().then_some(&self.anchor)
    }

    async fn checked_anchor(
        &self,
        call: &ToolCallContext<'_>,
        scope: &SpaceContext,
        class: DocClass,
    ) -> Result<FolderSnapshot, PortError> {
        let current = folder_base(call, scope, &self.anchor.folder_id).await?;
        if current.reference != self.anchor {
            return Err(invalid(ValidationReason::ScopeMismatch));
        }
        corpus::authorize_active_folder_direct_write(call, scope, &self.anchor, class).await?;
        if current.revision != self.revision
            || current.project != self.project
            || current.path != self.path
            || current.ancestor_folders != self.ancestors
            || current.ancestor_revisions != self.ancestor_revisions
        {
            return Err(DomainError::RevisionConflict {
                current: current.revision,
                lineage: None,
            }
            .into());
        }
        Ok(current)
    }

    pub(super) async fn describe(
        &self,
        reviewer: &mut ToolCallContext<'_>,
        approval: &SpaceContext,
        display: &SpaceContext,
        class: DocClass,
    ) -> Result<Value, PortError> {
        // Confirmation binds the original chain. Only the displayed path
        // and its proof may be relative to a narrower project.
        let anchor = self.checked_anchor(reviewer, approval, class).await?;
        let project = super::note_destination_project(display, &anchor, &self.tail, class)?;
        let visible = display
            .auth()
            .visible_ancestor_count(&anchor.reference.space_id, &anchor.ancestor_folders)?;
        let proof = corpus::folder_metadata_proof(reviewer, display, &anchor).await?;
        if proof.revision != anchor.revision
            || proof.ancestor_folders != anchor.ancestor_folders[..visible]
            || proof.ancestor_revisions != anchor.ancestor_revisions[..visible]
        {
            return Err(DomainError::RevisionConflict {
                current: proof.revision,
                lineage: None,
            }
            .into());
        }
        let path = proof.card["path"]
            .as_str()
            .ok_or_else(|| invalid(ValidationReason::SourceMismatch))?;
        Ok(json!({
            "folderPath":corpus::join_folder_path(path, &self.tail),
            "folderId":self.exact().map(|folder| &folder.folder_id),
            "projectFolder":project,
        }))
    }

    pub(super) fn bind(
        &self,
        scope: SpaceContext,
        expected_source: Option<&NoteRoute>,
    ) -> Result<SpaceContext, PortError> {
        Ok(
            scope.with_confirmed_note_destination(ConfirmedNoteDestination {
                anchor: self.anchor.clone(),
                anchor_revision: self.revision.clone(),
                anchor_path: self.path.clone(),
                anchor_ancestors: self.ancestors.clone(),
                anchor_ancestor_revisions: self.ancestor_revisions.clone(),
                anchor_project: self.project.clone(),
                missing_suffix: self.tail.clone(),
                move_source: expected_source.map(|route| ConfirmedMoveSource {
                    note: route.note.clone(),
                    revision: route.revision.clone(),
                    project: notarium_core::ports::ConfirmedProject::from_option(
                        route.project.clone(),
                    ),
                }),
            })?,
        )
    }

    pub(super) fn to_port(&self) -> notarium_core::ports::NoteDestination {
        if self.tail.is_empty() {
            notarium_core::ports::NoteDestination::Existing(Some(self.anchor.folder_id.clone()))
        } else {
            notarium_core::ports::NoteDestination::EnsureSuffix {
                base: Some(self.anchor.folder_id.clone()),
                suffix: self.tail.clone(),
            }
        }
    }
}

/// Validate pure note-tool proposal argument syntax without touching canonical
/// or catalog state. Runs before proposal target resolution so malformed inputs
/// cannot distinguish missing vs existing foreign targets. Returns `Ok(true)`
/// when a `CreateNote` / `CreateNotes` normalized carrier exceeds the chat
/// proposal envelope lower bound (enforced only if routed to a proposal).
pub(in crate::mcp) fn validate_proposal_input(
    tool: ToolName,
    args: &Value,
) -> Result<bool, PortError> {
    match tool {
        ToolName::CreateNote | ToolName::CreateNotes => {
            create::proposal::validate_create_input(tool, args)
        }
        ToolName::EditNote => {
            let input: EditInput = decode(args.clone())?;
            input.validate()?;
            Ok(false)
        }
        ToolName::DeleteNote => {
            let _: NoteInput = decode(args.clone())?;
            Ok(false)
        }
        ToolName::RenameNote => {
            let input: RenameInput = decode(args.clone())?;
            let _ = validated_title(&input.title)?;
            Ok(false)
        }
        ToolName::MoveNote => {
            let input: MoveInput = decode(args.clone())?;
            let _ = clean_path(&input.to_folder)?;
            Ok(false)
        }
        _ => Err(invalid(ValidationReason::InvalidQuery)),
    }
}

/// The request uses the path visible to the provider, even if a different
/// principal later reviews or executes the proposal.
async fn move_path(
    provider: &ToolCallContext<'_>,
    scope: &SpaceContext,
    path: String,
) -> Result<(Option<FolderId>, String), PortError> {
    let confined = provider
        .confine_scope(scope.clone())
        .await
        .map_err(|err| provider.collapse_hidden(err))?;
    let grant = confined
        .auth()
        .spaces()
        .get(&confined.scope().space_id)
        .ok_or(DomainError::ResourceNotFound)?;
    let Some(base) = &grant.project_root else {
        return Ok((None, path));
    };
    let root = folder_base(provider, &confined.with_preflight_taint(), base)
        .await
        .map_err(|err| provider.collapse_hidden(err))?;
    let suffix =
        corpus::strip_folder_prefix(&path, &root.path).ok_or(DomainError::ResourceNotFound)?;
    Ok((Some(base.clone()), suffix))
}

/// Check the destination under both grants before staging cross-Space taint
/// or reading note content under detached human authority.
pub(in crate::mcp) async fn preflight_move(
    provider: &ToolCallContext<'_>,
    owner: &ToolCallContext<'_>,
    provider_scope: &SpaceContext,
    owner_scope: &SpaceContext,
    class: DocClass,
    args: &Value,
    observed_scopes: Option<&mut std::collections::BTreeSet<(Option<FolderId>, DocClass)>>,
) -> Result<(), PortError> {
    let input: MoveInput = decode(args.clone())?;
    let (base, path) = move_path(provider, provider_scope, clean_path(&input.to_folder)?).await?;
    resolve_destination(
        owner,
        provider,
        owner_scope,
        owner_scope,
        provider_scope,
        base,
        &path,
        class,
        observed_scopes,
    )
    .await?;
    Ok(())
}

async fn observe_note_for_proposal(
    owner: &ToolCallContext<'_>,
    provider: &mut ToolCallContext<'_>,
    target_scope: HistoryScope,
    note: &NoteId,
    expected: Option<&RevisionId>,
    read_document: bool,
) -> Result<
    (
        NoteRoute,
        SpaceContext,
        Option<NoteSnapshot>,
        Option<notarium_core::ports::NoteMetadataSnapshot>,
    ),
    PortError,
> {
    let scope = owner.confined_space(target_scope).await?;
    let catalog = corpus::note_in_space_preflight(owner, &scope, note).await?;
    if provider.is_in_app() {
        provider.invalidate_provider_selection(&scope.scope().space_id);
    }
    let provider_scope = provider
        .confined_space(scope.scope().clone())
        .await
        .map_err(|err| provider.collapse_hidden(err))?;
    corpus::admit_provider_note_read(provider, &provider_scope, &catalog)
        .await
        .map_err(|err| provider.collapse_hidden(err))?;
    let (provider_scope, revision, project, doc_snap, meta_snap) = if read_document {
        let before = snapshot(
            owner,
            &scope,
            note,
            None,
            CausalBasis::Await(Default::default()),
        )
        .await?;
        let provider_scope = if provider.is_in_app() {
            provider
                .confine_post_write_scope(provider_scope)
                .await
                .map_err(|err| provider.collapse_hidden(err))?
        } else {
            provider_scope
        };
        let metadata = before.document.metadata();
        if metadata.lifecycle() != Lifecycle::Active {
            return Err(DomainError::ResourceNotFound.into());
        }
        corpus::admit_note_metadata_write(provider, &provider_scope, &metadata)
            .await
            .map_err(|err| provider.collapse_hidden(err))?;
        let revision = metadata.revision().clone();
        (
            provider_scope,
            revision,
            metadata.current_project(),
            Some(before),
            None,
        )
    } else {
        let before = metadata_snapshot(
            owner,
            &scope,
            note,
            None,
            CausalBasis::Await(Default::default()),
        )
        .await?;
        let provider_scope = if provider.is_in_app() {
            provider
                .confine_post_write_scope(provider_scope)
                .await
                .map_err(|err| provider.collapse_hidden(err))?
        } else {
            provider_scope
        };
        if before.metadata.lifecycle() != Lifecycle::Active {
            return Err(DomainError::ResourceNotFound.into());
        }
        corpus::admit_note_metadata_write(provider, &provider_scope, &before.metadata)
            .await
            .map_err(|err| provider.collapse_hidden(err))?;
        let revision = before.metadata.revision().clone();
        (
            provider_scope,
            revision,
            before.metadata.current_project(),
            None,
            Some(before),
        )
    };
    corpus::admit_note_write(owner, &scope, &catalog).await?;
    let doc_meta = doc_snap.as_ref().map(|d| d.document.metadata());
    let current_meta = doc_meta
        .as_ref()
        .or_else(|| meta_snap.as_ref().map(|m| &m.metadata))
        .expect("either doc_snap or meta_snap is always loaded");
    super::authorize_note_write_with_witness(
        &scope,
        &catalog.facts,
        true,
        provider,
        &provider_scope,
        note,
        Some(current_meta),
        corpus::ReadOnlyReconfinement::Immediate,
    )
    .await?;
    if expected.is_some_and(|expected| expected != &revision) {
        corpus::note_metadata(provider, &provider_scope, current_meta)
            .await
            .map_err(|err| provider.collapse_hidden(err))?;
        return Err(DomainError::RevisionConflict {
            current: revision,
            lineage: None,
        }
        .into());
    }
    if let Some(doc) = &doc_snap {
        let _ = corpus::note_document(provider, &provider_scope, &doc.document)
            .await
            .map_err(|err| provider.collapse_hidden(err))?;
    } else {
        corpus::note_metadata(provider, &provider_scope, current_meta)
            .await
            .map_err(|err| provider.collapse_hidden(err))?;
    }
    let route = NoteRoute {
        scope: scope.scope().clone(),
        note: note.clone(),
        revision,
        class: current_meta.current_class(),
        project: project.map(|p| p.folder_id),
    };
    Ok((route, scope, doc_snap, meta_snap))
}

pub(in crate::mcp) async fn plan_proposal(
    owner: &ToolCallContext<'_>,
    provider: &mut ToolCallContext<'_>,
    tool: ToolName,
    arguments: Value,
    project: Option<super::ProjectRoute>,
    note_scope: Option<HistoryScope>,
    dest_scopes: &mut Vec<(HistoryScope, DocClass, Option<FolderId>)>,
) -> Result<PreparedNoteAction, PortError> {
    Ok(match tool {
        ToolName::CreateNote | ToolName::CreateNotes => PreparedNoteAction::Create(
            create::proposal::prepare(
                owner,
                provider,
                tool,
                arguments,
                project.ok_or_else(|| invalid(ValidationReason::InvalidState))?,
            )
            .await?,
        ),
        ToolName::EditNote => {
            let input: EditInput = decode(arguments)?;
            input.validate()?;
            let target_scope = note_scope.ok_or_else(|| invalid(ValidationReason::InvalidState))?;
            let (route, scope, before, _) = observe_note_for_proposal(
                owner,
                provider,
                target_scope,
                &input.note,
                input.version_token.as_ref(),
                true,
            )
            .await?;
            let before = before.ok_or_else(|| invalid(ValidationReason::InvalidState))?;
            let original = ClassEgressFence::mcp_note(&before.document, scope.auth())?;
            let schema = if input.edits_view() {
                owner.registry.engine.space_schema(scope.clone()).await?
            } else {
                std::collections::BTreeMap::new()
            };
            let edited_view = input.edited_view_key()?;
            let plan = input.plan(original, before.document.class(), &route, &schema)?;
            PreparedNoteAction::Edit {
                route,
                plan,
                edited_view,
            }
        }
        ToolName::DeleteNote => {
            let input: NoteInput = decode(arguments)?;
            let target_scope = note_scope.ok_or_else(|| invalid(ValidationReason::InvalidState))?;
            let (route, _, _, _) =
                observe_note_for_proposal(owner, provider, target_scope, &input.note, None, false)
                    .await?;
            PreparedNoteAction::Delete { route }
        }
        ToolName::MoveNote => {
            let input: MoveInput = decode(arguments)?;
            let target_scope = note_scope.ok_or_else(|| invalid(ValidationReason::InvalidState))?;
            let (route, scope, _, before) = observe_note_for_proposal(
                owner,
                provider,
                target_scope,
                &input.target.note,
                None,
                false,
            )
            .await?;
            let before = before.ok_or_else(|| invalid(ValidationReason::InvalidState))?;
            if before.fixed_memory {
                return Err(invalid(ValidationReason::InvalidState));
            }
            let slug = note_slug(before.provenance.as_ref())?;
            let class = before.metadata.class();
            let provider_scope = provider
                .confined_space(route.scope.clone())
                .await
                .map_err(|err| provider.collapse_hidden(err))?;
            let (base, path) =
                move_path(provider, &provider_scope, clean_path(&input.to_folder)?).await?;
            let mut move_dest = std::collections::BTreeSet::new();
            let resolved_dest = resolve_destination(
                owner,
                provider,
                &scope,
                &scope,
                &provider_scope,
                base,
                &path,
                class,
                Some(&mut move_dest),
            )
            .await;
            for (project, dest_class) in move_dest {
                dest_scopes.push((provider_scope.scope().clone(), dest_class, project));
            }
            let (anchor, tail) = resolved_dest?;
            if before.provenance.is_some_and(|meta| meta.folder_page) {
                create::check_cover_destination_with_witness(
                    provider,
                    &provider_scope,
                    &anchor,
                    &tail,
                    Some(&route.note),
                )
                .await?;
            }
            let destination = Destination::new(anchor, tail);
            if let Some(origin) =
                corpus::record_folder_origin_info(provider, &provider_scope, &destination.anchor)
                    .await
                    .map_err(|err| provider.collapse_hidden(err))?
                && origin.project != destination.project
            {
                corpus::witness_folder_project_change(provider, &provider_scope)
                    .map_err(|err| provider.collapse_hidden(err))?;
            }
            PreparedNoteAction::Move {
                route,
                destination,
                slug,
                class,
            }
        }
        ToolName::RenameNote => {
            let input: RenameInput = decode(arguments)?;
            let title = validated_title(&input.title)?;
            let target_scope = note_scope.ok_or_else(|| invalid(ValidationReason::InvalidState))?;
            let (route, _, _, before) = observe_note_for_proposal(
                owner,
                provider,
                target_scope,
                &input.target.note,
                None,
                false,
            )
            .await?;
            let before = before.ok_or_else(|| invalid(ValidationReason::InvalidState))?;
            let metadata = before
                .provenance
                .ok_or_else(|| invalid(ValidationReason::NotReady))?;
            let slug = if metadata.folder_page {
                "index".to_owned()
            } else {
                generated_slug(&title, &route.note)
            };
            if !metadata.folder_page && notarium_syntax::unicode::lookup_key(&slug) == "index" {
                return Err(invalid(ValidationReason::InvalidPathComponent));
            }
            PreparedNoteAction::Rename { route, slug, title }
        }
        _ => return Err(invalid(ValidationReason::InvalidQuery)),
    })
}

pub(super) async fn assert_absent_id(
    provider: &ToolCallContext<'_>,
    provider_scope: &SpaceContext,
    project_id: &FolderId,
    note: &NoteId,
) -> Result<(), PortError> {
    let catalog = match corpus::note_in_space_preflight(provider, provider_scope, note).await {
        Ok(catalog) => catalog,
        Err(error) if corpus::hidden(&error) => return Ok(()),
        Err(error) => return Err(error),
    };
    if catalog.facts.project.as_ref() != Some(project_id) {
        return Ok(());
    }
    let preflight_scope = provider_scope.with_preflight_taint();
    let current = match metadata_snapshot(
        provider,
        &preflight_scope,
        note,
        None,
        CausalBasis::Await(Default::default()),
    )
    .await
    {
        Ok(current) => current,
        Err(error) if corpus::hidden(&error) => return Ok(()),
        Err(error) => return Err(error),
    };
    if current.metadata.lifecycle() != notarium_core::model::Lifecycle::Active
        || current
            .metadata
            .current_project()
            .as_ref()
            .map(|p| &p.folder_id)
            != Some(project_id)
    {
        return Ok(());
    }
    match corpus::note_metadata(provider, provider_scope, &current.metadata).await {
        Ok(()) => {}
        Err(err) if corpus::hidden(&err) => return Ok(()),
        Err(err) => return Err(provider.collapse_hidden(err)),
    }
    Err(DomainError::RevisionConflict {
        current: current.metadata.revision().clone(),
        lineage: None,
    }
    .into())
}

pub(in crate::mcp) async fn apply_proposal(
    owner: &mut ToolCallContext<'_>,
    action: PreparedNoteAction,
    step: &ConfirmedStep<'_>,
) -> Result<Value, PortError> {
    match action {
        PreparedNoteAction::Create(creates) => create::proposal::apply(owner, creates, step).await,
        PreparedNoteAction::Edit {
            route,
            plan,
            edited_view,
        } => {
            let (scope, identity) = step(&route.scope, "edit_note", 0)?;
            let scope = scope.with_confirmed_note_projects(
                notarium_core::ports::ConfirmedProject::from_option(route.project.clone()),
                None,
            )?;
            let schema_label = edited_view
                .as_ref()
                .map(|_| "confirmed-edit-note-view-schema");
            if let super::edit::EditReplaySchema::Ready(schema_revision) =
                super::edit::lookup_edit_schema_revision(owner, schema_label).await?
            {
                let replay_ctx = owner.fence_confirmed_effect(scope.clone()).await?;
                let post_scope = owner.post_write_scope(&replay_ctx)?;
                if let Some(committed) = super::edit::replay_edit(
                    owner,
                    replay_ctx,
                    &route,
                    identity.clone(),
                    notarium_syntax::patch::plan_digest(&plan),
                    schema_revision,
                )
                .await?
                {
                    owner.mark_write_outcome(committed.replayed);
                    const LABEL: &str = "notarium.mcp.confirmed-edit-note.v1";
                    super::check_note_receipt(
                        LABEL,
                        post_scope.scope(),
                        &route.note,
                        committed.receipt.scope(),
                        &committed.value.note,
                    )?;
                    super::verify_proposal_note_replay_write(
                        owner,
                        &post_scope,
                        &route.note,
                        false,
                        CausalBasis::Exact(
                            ReceiptSet::new([committed.receipt.clone()])
                                .map_err(|err| super::post_commit_error(LABEL, err.into()))?,
                        ),
                    )
                    .await
                    .map_err(|err| {
                        super::finish_commit_receipt_error(LABEL, !owner.has_real_commit(), err)
                    })?;
                    let cp = owner.egress_checkpoint();
                    return receipt_result(
                        owner,
                        post_scope,
                        &route,
                        committed,
                        "edited",
                        super::SpaceWitness::None,
                        &cp,
                    )
                    .await;
                }
            }
            let before = snapshot(
                owner,
                &scope,
                &route.note,
                Some(route.revision.clone()),
                CausalBasis::Await(Default::default()),
            )
            .await?;
            let before_meta = before.document.metadata();
            if before_meta.class() == DocClass::EncryptedNote
                || before_meta.current_class() == DocClass::EncryptedNote
            {
                return Err(DomainError::ResourceNotFound.into());
            }
            super::authorize_proposal_note_class(before_meta.class())?;
            super::authorize_proposal_note_class(before_meta.current_class())?;
            authorize_metadata_note_write(&scope, &before_meta)?;
            let original = before.document.explicit_read(scope.auth())?;
            if before.document.digest() != plan.base_content_hash {
                return Err(DomainError::RevisionConflict {
                    current: before.document.revision().clone(),
                    lineage: None,
                }
                .into());
            }
            let expected_schema_revision = if let Some(view_key) = edited_view {
                let changed = notarium_syntax::patch::apply(original, &plan)?;
                Some(
                    super::edit::validate_confirmed_view_with_schema_journal(
                        owner,
                        &scope,
                        "confirmed-edit-note-view-schema",
                        &changed,
                        &view_key,
                    )
                    .await?,
                )
            } else {
                None
            };
            let mut pre = preconditions(&route);
            pre.schema_revision = expected_schema_revision;
            let fenced = owner.fence_confirmed_effect(scope.clone()).await?;
            let post_scope = owner.post_write_scope(&fenced)?;
            let result = owner
                .registry
                .engine
                .edit_note(
                    fenced,
                    Mutation {
                        identity,
                        preconditions: pre,
                        input: EditNote {
                            note: route.note.clone(),
                            plan,
                        },
                    },
                )
                .await?;
            owner.mark_write_outcome(result.replayed);
            let cp = owner.egress_checkpoint();
            receipt_result(
                owner,
                post_scope,
                &route,
                result,
                "edited",
                super::SpaceWitness::None,
                &cp,
            )
            .await
        }
        PreparedNoteAction::Delete { route } => {
            let (scope, identity) = step(&route.scope, "trash_note", 0)?;
            let scope = scope.with_confirmed_note_projects(
                notarium_core::ports::ConfirmedProject::from_option(route.project.clone()),
                None,
            )?;
            super::verify_proposal_note_replay_write(
                owner,
                &scope,
                &route.note,
                false,
                CausalBasis::Await(Default::default()),
            )
            .await?;
            let fenced = owner.fence_confirmed_effect(scope.clone()).await?;
            let post_scope = owner.post_write_scope(&fenced)?;
            let result = owner
                .registry
                .engine
                .delete_note(
                    fenced,
                    Mutation {
                        identity,
                        preconditions: preconditions(&route),
                        input: DeleteNote {
                            note: route.note.clone(),
                            disposition: DeleteDisposition::Trash,
                        },
                    },
                )
                .await?;
            owner.mark_write_outcome(result.replayed);
            let cp = owner.egress_checkpoint();
            receipt_result(
                owner,
                post_scope,
                &route,
                result,
                "trashed",
                super::SpaceWitness::None,
                &cp,
            )
            .await
        }
        PreparedNoteAction::Move {
            route,
            destination,
            slug,
            ..
        } => {
            let (scope, identity) = step(&route.scope, "move_note", 0)?;
            let bound = destination.bind(scope.clone(), Some(&route))?;
            super::verify_proposal_note_replay_write(
                owner,
                &bound,
                &route.note,
                false,
                CausalBasis::Await(Default::default()),
            )
            .await?;
            let leased = owner.fence_confirmed_effect(bound).await?;
            let post_scope = owner.post_write_scope(&leased)?;
            let result = owner
                .registry
                .engine
                .move_note_to(
                    leased,
                    Mutation {
                        identity,
                        preconditions: preconditions(&route),
                        input: notarium_core::ports::MoveNoteTo {
                            note: route.note.clone(),
                            destination: destination.to_port(),
                            slug,
                        },
                    },
                )
                .await?;
            owner.mark_write_outcome(result.replayed);
            let result = notarium_core::ports::Committed {
                value: result.value.note_revision(),
                receipt: result.receipt,
                replayed: result.replayed,
            };
            let cp = owner.egress_checkpoint();
            receipt_result(
                owner,
                post_scope,
                &route,
                result,
                "moved",
                super::SpaceWitness::None,
                &cp,
            )
            .await
        }
        PreparedNoteAction::Rename { route, slug, title } => {
            let (scope, identity) = step(&route.scope, "rename_note", 0)?;
            let scope = scope.with_confirmed_note_projects(
                notarium_core::ports::ConfirmedProject::from_option(route.project.clone()),
                None,
            )?;
            super::verify_proposal_note_replay_write(
                owner,
                &scope,
                &route.note,
                false,
                CausalBasis::Await(Default::default()),
            )
            .await?;
            let fenced = owner.fence_confirmed_effect(scope.clone()).await?;
            let post_scope = owner.post_write_scope(&fenced)?;
            let result = owner
                .registry
                .engine
                .rename_note(
                    fenced,
                    Mutation {
                        identity,
                        preconditions: preconditions(&route),
                        input: RenameNote {
                            note: route.note.clone(),
                            slug,
                            title: Some(title),
                            plan: None,
                        },
                    },
                )
                .await?;
            owner.mark_write_outcome(result.replayed);
            let cp = owner.egress_checkpoint();
            receipt_result(
                owner,
                post_scope,
                &route,
                result,
                "renamed",
                super::SpaceWitness::None,
                &cp,
            )
            .await
        }
    }
}
