//! Canonical snapshot watch and bounded ephemeral current-step streaming for a supervised run.
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex, MutexGuard},
};

use notarium_core::{
    DomainError, DomainResult,
    auth::BranchTaint,
    error::ValidationReason,
    ids::{AgentRunId, ChatThreadId, CommandKey, RevisionId, ThreadEntrySeq},
    ports::{ChatEntry, ChatEntryKind, ProviderToolCall},
};
use serde::{Deserialize, Serialize};
use tokio::sync::watch;

use crate::revocation::ThreadRedactionState;

pub const STREAM_CHUNK_BYTES: usize = 16 * 1024;
pub const MAX_EPHEMERAL_STEP_BYTES: usize = 256 * 1024;

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct StreamCursor {
    pub run: AgentRunId,
    pub committed_leaf: ThreadEntrySeq,
    pub revision: RevisionId,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct StreamSnapshot {
    pub run: AgentRunId,
    pub committed_leaf: ThreadEntrySeq,
    pub revision: RevisionId,
    pub redacted: bool,
    /// When set, the client discards any local partial deltas for this step.
    /// If the run is still active, the complete current step streams next from byte 0.
    pub incomplete_step: Option<u32>,
    pub terminal: Option<RunTerminal>,
}

impl StreamSnapshot {
    pub fn cursor(&self) -> StreamCursor {
        StreamCursor {
            run: self.run.clone(),
            committed_leaf: self.committed_leaf,
            revision: self.revision.clone(),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum RunTerminal {
    Finished,
    Failed { code: RunFailure },
}

/// Safe errors for a shared audience and resumed streams.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RunFailure {
    Cancelled,
    DeadlineExceeded,
    AuthorityRevoked,
    HistoryUnavailable,
    ProviderUnavailable,
    ContentFiltered,
    BudgetExceeded,
    Internal,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize)]
#[serde(
    tag = "type",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum EphemeralStepEvent {
    TextDelta {
        step: u32,
        text: String,
    },
    ToolCall {
        step: u32,
        call_id: CommandKey,
        name: String,
        arguments: BTreeMap<String, serde_json::Value>,
    },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum StreamRead {
    Delta(EphemeralStepEvent),
    Snapshot(StreamSnapshot),
    Closed,
}

struct EphemeralToolCall {
    call_id: CommandKey,
    name: String,
    arguments: BTreeMap<String, serde_json::Value>,
}

struct EphemeralStep {
    step: u32,
    text: String,
    tool_calls: Vec<EphemeralToolCall>,
    tool_call_bytes: usize,
}

impl EphemeralStep {
    fn new(step: u32) -> Self {
        Self {
            step,
            text: String::new(),
            tool_calls: Vec::new(),
            tool_call_bytes: 0,
        }
    }

    fn byte_len(&self) -> usize {
        self.text.len().saturating_add(self.tool_call_bytes)
    }

    fn has_output(&self) -> bool {
        !self.text.is_empty() || !self.tool_calls.is_empty()
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct WatchSignal {
    sync_seq: u64,
    ephemeral_seq: u64,
}

struct StreamState {
    committed_leaf: ThreadEntrySeq,
    revision: RevisionId,
    revision_redaction_gen: u64,
    superseded_revisions: std::collections::BTreeSet<RevisionId>,
    leaf_redacted: bool,
    base_redaction_gen: u64,
    observed_redaction_gen: u64,
    redacted: bool,
    terminal: Option<RunTerminal>,
    entry_tainted: bool,
    last_step: Option<u32>,
    ephemeral: Option<EphemeralStep>,
    aborted_step: Option<u32>,
    sync_seq: u64,
    ephemeral_seq: u64,
}

impl StreamState {
    fn advance_leaf(
        &mut self,
        leaf: ThreadEntrySeq,
        kind: &ChatEntryKind,
        revision: Option<&RevisionId>,
        redaction_gen: u64,
    ) {
        self.committed_leaf = leaf;
        self.superseded_revisions.clear();
        self.leaf_redacted = *kind == ChatEntryKind::Redacted;
        self.revision_redaction_gen = redaction_gen;
        if let Some(rev) = revision {
            self.revision = rev.clone();
        }
    }

    fn try_update_same_leaf_revision(
        &mut self,
        kind: &ChatEntryKind,
        revision: Option<&RevisionId>,
        redaction_gen: u64,
    ) -> bool {
        let Some(rev) = revision else {
            return false;
        };
        if redaction_gen < self.revision_redaction_gen {
            return false;
        }
        if rev == &self.revision || self.superseded_revisions.contains(rev) {
            return false;
        }
        if self.leaf_redacted && *kind != ChatEntryKind::Redacted {
            return false;
        }
        self.superseded_revisions.insert(self.revision.clone());
        self.revision = rev.clone();
        self.revision_redaction_gen = self.revision_redaction_gen.max(redaction_gen);
        if *kind == ChatEntryKind::Redacted {
            self.leaf_redacted = true;
        }
        true
    }
    fn incomplete_step(&self) -> Option<u32> {
        self.ephemeral
            .as_ref()
            .filter(|step| step.has_output())
            .map(|step| step.step)
            .or(self.aborted_step)
    }

    fn snapshot(&self, run: &AgentRunId) -> StreamSnapshot {
        StreamSnapshot {
            run: run.clone(),
            committed_leaf: self.committed_leaf,
            revision: self.revision.clone(),
            redacted: self.redacted,
            incomplete_step: self.incomplete_step(),
            terminal: self.terminal,
        }
    }

    fn signal(&self) -> WatchSignal {
        WatchSignal {
            sync_seq: self.sync_seq,
            ephemeral_seq: self.ephemeral_seq,
        }
    }

    fn require_open(&self) -> DomainResult<()> {
        if self.terminal.is_some() {
            return Err(invalid_state());
        }
        Ok(())
    }

    fn apply_redaction(&mut self, generation: u64) -> bool {
        if generation <= self.observed_redaction_gen {
            return false;
        }
        self.observed_redaction_gen = generation;
        if generation > self.base_redaction_gen {
            if let Some(step) = self.ephemeral.take()
                && step.has_output()
            {
                self.aborted_step = Some(step.step);
            }
            self.redacted = true;
            self.sync_seq = self.sync_seq.saturating_add(1);
            return true;
        }
        false
    }
}

pub(crate) struct RunStream {
    run: AgentRunId,
    thread: ChatThreadId,
    taint: BranchTaint,
    redaction: Arc<watch::Sender<ThreadRedactionState>>,
    state: Arc<Mutex<StreamState>>,
    changed: watch::Sender<WatchSignal>,
}

impl RunStream {
    pub fn new(
        run: AgentRunId,
        thread: ChatThreadId,
        initial_leaf: ThreadEntrySeq,
        initial_revision: RevisionId,
        taint: BranchTaint,
        redaction: Arc<watch::Sender<ThreadRedactionState>>,
    ) -> Self {
        let base_redaction_gen = redaction.borrow().generation;
        let state = StreamState {
            committed_leaf: initial_leaf,
            revision: initial_revision,
            revision_redaction_gen: base_redaction_gen,
            superseded_revisions: std::collections::BTreeSet::new(),
            leaf_redacted: false,
            base_redaction_gen,
            observed_redaction_gen: base_redaction_gen,
            redacted: false,
            terminal: None,
            entry_tainted: false,
            last_step: None,
            ephemeral: None,
            aborted_step: None,
            sync_seq: 0,
            ephemeral_seq: 0,
        };
        let (changed, _rx) = watch::channel(state.signal());
        Self {
            run,
            thread,
            taint,
            redaction,
            state: Arc::new(Mutex::new(state)),
            changed,
        }
    }

    pub(crate) fn redaction_keepalive(&self) -> Arc<watch::Sender<ThreadRedactionState>> {
        Arc::clone(&self.redaction)
    }

    pub(crate) fn redaction_generation_if_idle(&self) -> Option<u64> {
        let current = *self.redaction.borrow();
        (current.pending == 0).then_some(current.generation)
    }

    pub(crate) fn observe_revision(&self, revision: &RevisionId) {
        let mut state = lock(&self.state);
        self.sync_redaction(&mut state);
        if !state.redacted
            && state.terminal.is_none()
            && revision != &state.revision
            && !state.superseded_revisions.contains(revision)
        {
            let previous = state.revision.clone();
            state.superseded_revisions.insert(previous);
            state.revision = revision.clone();
        }
    }

    fn sync_redaction(&self, state: &mut StreamState) {
        let generation = self.redaction.borrow().generation;
        if state.apply_redaction(generation) {
            self.changed.send_replace(state.signal());
        }
    }

    pub fn begin_step(&self, step: u32) -> DomainResult<()> {
        let mut state = lock(&self.state);
        self.sync_redaction(&mut state);
        if state.redacted {
            return Ok(());
        }
        state.require_open()?;
        if state.ephemeral.is_some() || state.last_step.is_some_and(|previous| step <= previous) {
            return Err(invalid_state());
        }
        state.ephemeral = Some(EphemeralStep::new(step));
        state.last_step = Some(step);
        Ok(())
    }

    pub fn text_delta(&self, step: u32, text: &str) -> DomainResult<()> {
        if text.is_empty() {
            return Ok(());
        }
        let mut state = lock(&self.state);
        self.sync_redaction(&mut state);
        if state.redacted {
            return Ok(());
        }
        state.require_open()?;
        let ephemeral = state
            .ephemeral
            .as_mut()
            .filter(|current| current.step == step)
            .ok_or_else(invalid_state)?;
        if ephemeral.byte_len().saturating_add(text.len()) > MAX_EPHEMERAL_STEP_BYTES {
            return Err(DomainError::validation(ValidationReason::BudgetExceeded));
        }
        ephemeral.text.push_str(text);
        state.ephemeral_seq = state.ephemeral_seq.saturating_add(1);
        self.changed.send_replace(state.signal());
        Ok(())
    }

    pub fn tool_call(&self, step: u32, call: &ProviderToolCall) -> DomainResult<()> {
        let call_id = CommandKey::parse_v1(call.id.as_str())?;
        let args_len = serde_json::to_string(&call.arguments)
            .map_err(|_| invalid_state())?
            .len();
        let entry_bytes = call.name.len().saturating_add(args_len);
        let mut state = lock(&self.state);
        self.sync_redaction(&mut state);
        if state.redacted {
            return Ok(());
        }
        state.require_open()?;
        let ephemeral = state
            .ephemeral
            .as_mut()
            .filter(|current| current.step == step)
            .ok_or_else(invalid_state)?;
        if ephemeral.byte_len().saturating_add(entry_bytes) > MAX_EPHEMERAL_STEP_BYTES {
            return Err(DomainError::validation(ValidationReason::BudgetExceeded));
        }
        ephemeral.tool_calls.push(EphemeralToolCall {
            call_id,
            name: call.name.clone(),
            arguments: call.arguments.clone(),
        });
        ephemeral.tool_call_bytes = ephemeral.tool_call_bytes.saturating_add(entry_bytes);
        state.ephemeral_seq = state.ephemeral_seq.saturating_add(1);
        self.changed.send_replace(state.signal());
        Ok(())
    }

    /// Called after acknowledgment of a durable append. Clears any matching
    /// ephemeral step buffer and signals a canonical snapshot without rewinding
    /// `committed_leaf`.
    pub fn committed(
        &self,
        entry: &ChatEntry,
        step: Option<u32>,
        revision: Option<&RevisionId>,
    ) -> DomainResult<bool> {
        if entry.thread != self.thread || !entry.is_chain_node {
            return Err(invalid_state());
        }
        let mut state = lock(&self.state);
        self.sync_redaction(&mut state);
        // A peer may finish a durable submission while this run is closing.
        if state.terminal.is_some() {
            return if step.is_none() {
                Ok(false)
            } else {
                Err(invalid_state())
            };
        }
        if state.redacted {
            let base_gen = state.base_redaction_gen;
            return Ok(
                self.apply_redacted_commit(&mut state, entry, step, revision, base_gen, false)
            );
        }
        state.require_open()?;
        let superseded = entry.seq <= state.committed_leaf;
        match step {
            Some(step)
                if entry.kind == ChatEntryKind::Model && entry.run.as_ref() == Some(&self.run) =>
            {
                let matches_ephemeral = state
                    .ephemeral
                    .as_ref()
                    .is_some_and(|current| current.step == step);
                if superseded && !matches_ephemeral {
                    return Ok(false);
                }
                if !matches_ephemeral {
                    return Err(invalid_state());
                }
                state.ephemeral = None;
                state.aborted_step = None;
            }
            Some(_) => return Err(invalid_state()),
            None if superseded => return Ok(false),
            None => {}
        }
        let prev_leaf = state.committed_leaf;
        let current_gen = self.redaction.borrow().generation;
        if entry.seq > prev_leaf {
            state.advance_leaf(entry.seq, &entry.kind, revision, current_gen);
        } else if entry.seq == prev_leaf {
            state.try_update_same_leaf_revision(&entry.kind, revision, current_gen);
        }
        state.entry_tainted |= entry.tainted;
        state.sync_seq = state.sync_seq.saturating_add(1);
        self.changed.send_replace(state.signal());
        Ok(true)
    }

    #[cfg(test)]
    pub fn reconcile_committed(
        &self,
        entry: &ChatEntry,
        revision: Option<&RevisionId>,
    ) -> DomainResult<bool> {
        self.reconcile_committed_inner(entry, revision, None)
    }

    pub fn reconcile_peer_head(
        &self,
        entry: &ChatEntry,
        revision: Option<&RevisionId>,
        expected_redaction_gen: u64,
    ) -> DomainResult<bool> {
        self.reconcile_committed_inner(entry, revision, Some(expected_redaction_gen))
    }

    fn reconcile_committed_inner(
        &self,
        entry: &ChatEntry,
        revision: Option<&RevisionId>,
        expected_redaction_gen: Option<u64>,
    ) -> DomainResult<bool> {
        if entry.thread != self.thread || !entry.is_chain_node {
            return Err(invalid_state());
        }
        let mut state = lock(&self.state);
        let current = *self.redaction.borrow();
        if let Some(expected) = expected_redaction_gen
            && (current.pending > 0 || current.generation != expected)
        {
            return Ok(false);
        }
        let observed_gen = expected_redaction_gen.unwrap_or(current.generation);
        self.sync_redaction(&mut state);
        if state.redacted {
            return Ok(self.apply_redacted_commit(
                &mut state,
                entry,
                None,
                revision,
                observed_gen,
                true,
            ));
        }
        if state.terminal.is_some() || entry.seq < state.committed_leaf {
            return Ok(false);
        }
        if entry.seq == state.committed_leaf {
            if state.try_update_same_leaf_revision(&entry.kind, revision, observed_gen) {
                state.sync_seq = state.sync_seq.saturating_add(1);
                self.changed.send_replace(state.signal());
                return Ok(true);
            }
            return Ok(false);
        }
        if entry.kind == ChatEntryKind::Model && entry.run.as_ref() == Some(&self.run) {
            state.ephemeral = None;
            state.aborted_step = None;
        }
        state.advance_leaf(entry.seq, &entry.kind, revision, observed_gen);
        state.entry_tainted |= entry.tainted;
        state.sync_seq = state.sync_seq.saturating_add(1);
        self.changed.send_replace(state.signal());
        Ok(true)
    }

    fn apply_redacted_commit(
        &self,
        state: &mut StreamState,
        entry: &ChatEntry,
        step: Option<u32>,
        revision: Option<&RevisionId>,
        redaction_gen: u64,
        allow_same_leaf_revision: bool,
    ) -> bool {
        if state.terminal.is_some() {
            return false;
        }
        let mut changed = false;
        if entry.kind == ChatEntryKind::Model
            && entry.run.as_ref() == Some(&self.run)
            && state.aborted_step.is_some()
            && step.is_none_or(|s| state.aborted_step == Some(s))
        {
            state.aborted_step = None;
            changed = true;
        }
        let prev_leaf = state.committed_leaf;
        if entry.seq > prev_leaf {
            state.advance_leaf(entry.seq, &entry.kind, revision, redaction_gen);
            changed = true;
        } else if allow_same_leaf_revision
            && entry.seq == prev_leaf
            && state.try_update_same_leaf_revision(&entry.kind, revision, redaction_gen)
        {
            changed = true;
        }
        state.entry_tainted |= entry.tainted;
        if changed {
            state.sync_seq = state.sync_seq.saturating_add(1);
            self.changed.send_replace(state.signal());
        }
        changed
    }

    pub fn finish(&self) -> DomainResult<()> {
        self.finish_with(RunTerminal::Finished)
    }

    pub fn fail(&self, code: RunFailure) -> DomainResult<()> {
        self.finish_with(RunTerminal::Failed { code })
    }

    fn finish_with(&self, terminal: RunTerminal) -> DomainResult<()> {
        let mut state = lock(&self.state);
        self.sync_redaction(&mut state);
        if state.terminal.is_some() {
            return Ok(());
        }
        if matches!(terminal, RunTerminal::Finished) && state.ephemeral.is_some() {
            return Err(invalid_state());
        }
        if let Some(step) = state.ephemeral.take()
            && step.has_output()
        {
            state.aborted_step = Some(step.step);
        }
        state.terminal = Some(terminal);
        state.sync_seq = state.sync_seq.saturating_add(1);
        self.changed.send_replace(state.signal());
        Ok(())
    }

    pub fn subscribe(&self, cursor: Option<&StreamCursor>) -> StepSubscription {
        let mut state = lock(&self.state);
        self.sync_redaction(&mut state);
        let matches_cursor = cursor.is_some_and(|cursor| {
            cursor.run == self.run
                && cursor.committed_leaf == state.committed_leaf
                && cursor.revision == state.revision
                && !state.redacted
                && state.terminal.is_none()
                && state.incomplete_step().is_none()
        });
        let seen_sync = matches_cursor.then_some(state.sync_seq);
        let watch_rx = self.changed.subscribe();
        let redaction_rx = self.redaction.subscribe();
        drop(state);
        StepSubscription {
            run: self.run.clone(),
            taint: self.taint.clone(),
            state: Arc::clone(&self.state),
            watch_rx,
            redaction_rx,
            seen_sync,
            ephemeral_step: None,
            text_pos: 0,
            tool_call_pos: 0,
            delivered_terminal: false,
            #[cfg(test)]
            before_state_lock: None,
        }
    }
}

pub struct StepSubscription {
    run: AgentRunId,
    taint: BranchTaint,
    state: Arc<Mutex<StreamState>>,
    watch_rx: watch::Receiver<WatchSignal>,
    redaction_rx: watch::Receiver<ThreadRedactionState>,
    seen_sync: Option<u64>,
    ephemeral_step: Option<u32>,
    text_pos: usize,
    tool_call_pos: usize,
    delivered_terminal: bool,
    #[cfg(test)]
    before_state_lock: Option<std::sync::mpsc::SyncSender<()>>,
}

impl StepSubscription {
    #[cfg(test)]
    pub(crate) fn set_before_state_lock_hook(&mut self, tx: std::sync::mpsc::SyncSender<()>) {
        self.before_state_lock = Some(tx);
    }

    pub(crate) fn is_tainted(&self) -> bool {
        self.taint.is_tainted() || lock(&self.state).entry_tainted
    }

    pub async fn next(&mut self) -> StreamRead {
        if self.delivered_terminal {
            return StreamRead::Closed;
        }
        loop {
            let mut paused = false;
            {
                #[cfg(test)]
                if let Some(tx) = self.before_state_lock.take() {
                    let _ = tx.send(());
                }
                let mut state = lock(&self.state);
                let redaction = *self.redaction_rx.borrow_and_update();
                if redaction.pending > 0 {
                    paused = true;
                } else {
                    if redaction.generation > state.observed_redaction_gen {
                        state.apply_redaction(redaction.generation);
                    }
                    if self.seen_sync != Some(state.sync_seq) {
                        self.seen_sync = Some(state.sync_seq);
                        self.ephemeral_step = None;
                        self.text_pos = 0;
                        self.tool_call_pos = 0;
                        let snapshot = state.snapshot(&self.run);
                        if snapshot.terminal.is_some() {
                            self.delivered_terminal = true;
                        }
                        return StreamRead::Snapshot(snapshot);
                    }
                    if !state.redacted
                        && state.terminal.is_none()
                        && let Some(ephemeral) = &state.ephemeral
                    {
                        if self.ephemeral_step != Some(ephemeral.step) {
                            self.ephemeral_step = Some(ephemeral.step);
                            self.text_pos = 0;
                            self.tool_call_pos = 0;
                        }
                        if self.text_pos < ephemeral.text.len() {
                            let remaining = &ephemeral.text[self.text_pos..];
                            let chunk_len = if remaining.len() <= STREAM_CHUNK_BYTES {
                                remaining.len()
                            } else {
                                remaining.floor_char_boundary(STREAM_CHUNK_BYTES)
                            };
                            let chunk = remaining[..chunk_len].to_owned();
                            self.text_pos += chunk_len;
                            return StreamRead::Delta(EphemeralStepEvent::TextDelta {
                                step: ephemeral.step,
                                text: chunk,
                            });
                        }
                        if self.tool_call_pos < ephemeral.tool_calls.len() {
                            let call = &ephemeral.tool_calls[self.tool_call_pos];
                            self.tool_call_pos += 1;
                            return StreamRead::Delta(EphemeralStepEvent::ToolCall {
                                step: ephemeral.step,
                                call_id: call.call_id.clone(),
                                name: call.name.clone(),
                                arguments: call.arguments.clone(),
                            });
                        }
                    }
                    if state.terminal.is_some() {
                        self.delivered_terminal = true;
                        return StreamRead::Closed;
                    }
                    // Snapshot the watch value under `state` lock so no concurrent
                    // producer update can slip between unlock and `changed().await`.
                    drop(self.watch_rx.borrow_and_update());
                }
            }
            if paused {
                if self.redaction_rx.changed().await.is_err() {
                    self.delivered_terminal = true;
                    return StreamRead::Closed;
                }
                continue;
            }
            tokio::select! {
                changed = self.redaction_rx.changed() => {
                    if changed.is_err() {
                        self.delivered_terminal = true;
                        return StreamRead::Closed;
                    }
                }
                changed = self.watch_rx.changed() => {
                    if changed.is_err() {
                        let mut state = lock(&self.state);
                        let redaction = *self.redaction_rx.borrow_and_update();
                        if redaction.pending > 0 {
                            continue;
                        }
                        if redaction.generation > state.observed_redaction_gen {
                            state.apply_redaction(redaction.generation);
                        }
                        if self.seen_sync != Some(state.sync_seq) {
                            self.seen_sync = Some(state.sync_seq);
                            let snapshot = state.snapshot(&self.run);
                            self.delivered_terminal = true;
                            return StreamRead::Snapshot(snapshot);
                        }
                        self.delivered_terminal = true;
                        return StreamRead::Closed;
                    }
                }
            }
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

fn invalid_state() -> DomainError {
    DomainError::validation(ValidationReason::InvalidState)
}

#[cfg(test)]
mod tests;
