//! Canonical snapshot watch and bounded ephemeral current-step streaming for a supervised run.
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex, MutexGuard},
};

use notarium_core::{
    DomainError, DomainResult,
    auth::BranchTaint,
    error::ValidationReason,
    ids::{AgentRunId, ChatThreadId, CommandKey, RevisionId, SpaceSeq, ThreadEntrySeq},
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
    base_leaf: ThreadEntrySeq,
    text: String,
    tool_calls: Vec<EphemeralToolCall>,
    tool_call_bytes: usize,
}

impl EphemeralStep {
    fn new(step: u32, base_leaf: ThreadEntrySeq) -> Self {
        Self {
            step,
            base_leaf,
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

#[derive(Clone, Debug, Eq, PartialEq)]
struct HeadCursor {
    base_seq: SpaceSeq,
    seq: SpaceSeq,
    leaf: ThreadEntrySeq,
    revision: RevisionId,
}

impl HeadCursor {
    /// Advance from a committed chain entry on this run's branch.
    /// Rejects pre-fork entries committed before this run started (`seq < base_seq`),
    /// while still allowing a concurrent step commit (`base_seq <= seq < self.seq`)
    /// that raced with a higher-`SpaceSeq` redaction to advance `leaf` without
    /// rewinding `seq` or `revision`.
    fn advance_committed(
        &mut self,
        seq: SpaceSeq,
        leaf: ThreadEntrySeq,
        revision: Option<&RevisionId>,
    ) -> bool {
        let mut changed = false;
        if seq >= self.base_seq && leaf > self.leaf {
            self.leaf = leaf;
            changed = true;
        }
        if seq > self.seq {
            self.seq = seq;
            if let Some(rev) = revision {
                self.revision = rev.clone();
            }
            changed = true;
        }
        changed
    }

    /// Advance from a thread-level redaction watermark.
    /// Requires `seq >= self.seq` before applying `leaf` so stale/pre-fork
    /// redaction watermarks from an older `SpaceSeq` never overwrite a forked
    /// run's lower `leaf`.
    fn advance_redaction(
        &mut self,
        seq: SpaceSeq,
        leaf: Option<ThreadEntrySeq>,
        revision: Option<&RevisionId>,
    ) -> bool {
        let mut changed = false;
        if seq >= self.seq
            && let Some(leaf) = leaf
            && leaf > self.leaf
        {
            self.leaf = leaf;
            changed = true;
        }
        if seq > self.seq {
            self.seq = seq;
            if let Some(rev) = revision {
                self.revision = rev.clone();
            }
            changed = true;
        }
        changed
    }
}

struct StreamState {
    head: HeadCursor,
    base_redaction_gen: u64,
    observed_redaction_gen: u64,
    redacted: bool,
    terminal: Option<RunTerminal>,
    entry_tainted: bool,
    last_step: Option<u32>,
    ephemeral: Option<EphemeralStep>,
    aborted_step: Option<(u32, ThreadEntrySeq)>,
    sync_seq: u64,
    ephemeral_seq: u64,
}

impl StreamState {
    fn advance_committed(
        &mut self,
        seq: SpaceSeq,
        leaf: ThreadEntrySeq,
        revision: Option<&RevisionId>,
    ) -> bool {
        self.head.advance_committed(seq, leaf, revision)
    }

    fn advance_redaction(
        &mut self,
        seq: SpaceSeq,
        leaf: Option<ThreadEntrySeq>,
        revision: Option<&RevisionId>,
    ) -> bool {
        self.head.advance_redaction(seq, leaf, revision)
    }

    fn incomplete_step(&self) -> Option<u32> {
        self.ephemeral
            .as_ref()
            .filter(|step| step.has_output())
            .map(|step| step.step)
            .or_else(|| self.aborted_step.map(|(step, _)| step))
    }

    fn snapshot(&self, run: &AgentRunId) -> StreamSnapshot {
        StreamSnapshot {
            run: run.clone(),
            committed_leaf: self.head.leaf,
            revision: self.head.revision.clone(),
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

    fn apply_redaction(&mut self, redaction: &ThreadRedactionState) -> bool {
        let mut changed = false;
        let affects_run = redaction.unbounded_generation > self.base_redaction_gen
            || redaction
                .watermark
                .as_ref()
                .is_none_or(|wm| wm.seq > self.head.base_seq);
        if self.terminal.is_none()
            && redaction.generation > self.base_redaction_gen
            && let Some(wm) = &redaction.watermark
            && wm.seq > self.head.seq
            && self
                .head
                .advance_redaction(wm.seq, wm.leaf, Some(&wm.revision))
        {
            changed = true;
        }
        if redaction.generation > self.observed_redaction_gen {
            self.observed_redaction_gen = redaction.generation;
            if redaction.generation > self.base_redaction_gen && affects_run {
                if let Some(step) = self.ephemeral.take()
                    && step.has_output()
                {
                    self.aborted_step = Some((step.step, step.base_leaf));
                }
                self.redacted = true;
                changed = true;
            }
        }
        if changed {
            self.sync_seq = self.sync_seq.saturating_add(1);
        }
        changed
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
        initial_seq: SpaceSeq,
        taint: BranchTaint,
        redaction: Arc<watch::Sender<ThreadRedactionState>>,
    ) -> Self {
        let base_redaction_gen = redaction.borrow().generation;
        let state = StreamState {
            head: HeadCursor {
                base_seq: initial_seq,
                seq: initial_seq,
                leaf: initial_leaf,
                revision: initial_revision,
            },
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

    fn sync_redaction(&self, state: &mut StreamState) -> bool {
        let redaction = self.redaction.borrow().clone();
        if state.apply_redaction(&redaction) {
            self.changed.send_replace(state.signal());
            return true;
        }
        false
    }

    pub(crate) fn is_redacted(&self) -> bool {
        let mut state = lock(&self.state);
        self.sync_redaction(&mut state);
        state.redacted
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
        let base_leaf = state.head.leaf;
        state.ephemeral = Some(EphemeralStep::new(step, base_leaf));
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
    /// ephemeral step buffer and monotonically advances `(head_seq, committed_leaf, revision)`.
    pub fn committed(
        &self,
        entry: &ChatEntry,
        step: Option<u32>,
        revision: Option<&RevisionId>,
        seq: SpaceSeq,
    ) -> DomainResult<bool> {
        if entry.thread != self.thread || !entry.is_chain_node {
            return Err(invalid_state());
        }
        if step.is_some()
            && (entry.kind != ChatEntryKind::Model || entry.run.as_ref() != Some(&self.run))
        {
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
        let mut changed = false;
        if state.redacted {
            if matches!(entry.kind, ChatEntryKind::Model | ChatEntryKind::Redacted)
                && entry.run.as_ref() == Some(&self.run)
                && state.aborted_step.is_some_and(|(aborted, base_leaf)| {
                    step.is_none_or(|want| aborted == want) && entry.seq > base_leaf
                })
            {
                state.aborted_step = None;
                changed = true;
            }
        } else if let Some(step) = step {
            let matches_ephemeral = state
                .ephemeral
                .as_ref()
                .is_some_and(|current| current.step == step);
            if seq <= state.head.seq && entry.seq <= state.head.leaf && !matches_ephemeral {
                let taint_changed = entry.tainted && !state.entry_tainted;
                state.entry_tainted |= entry.tainted;
                if taint_changed {
                    state.sync_seq = state.sync_seq.saturating_add(1);
                    self.changed.send_replace(state.signal());
                }
                return Ok(taint_changed);
            }
            if !matches_ephemeral {
                return Err(invalid_state());
            }
            state.ephemeral = None;
            state.aborted_step = None;
            changed = true;
        }
        if state.advance_committed(seq, entry.seq, revision) {
            changed = true;
        }
        let taint_changed = entry.tainted && !state.entry_tainted;
        state.entry_tainted |= entry.tainted;
        if changed || taint_changed {
            state.sync_seq = state.sync_seq.saturating_add(1);
            self.changed.send_replace(state.signal());
            return Ok(true);
        }
        Ok(false)
    }

    /// Monotonically reconcile the stream head from a canonical branch read
    /// using the thread's strictly ordered `SpaceSeq`.
    pub fn reconcile_committed(
        &self,
        entry: &ChatEntry,
        revision: Option<&RevisionId>,
        seq: SpaceSeq,
    ) -> DomainResult<bool> {
        if entry.thread != self.thread || !entry.is_chain_node {
            return Err(invalid_state());
        }
        let mut state = lock(&self.state);
        self.sync_redaction(&mut state);
        if state.terminal.is_some() {
            return Ok(false);
        }
        let step_base = state
            .ephemeral
            .as_ref()
            .map(|step| step.base_leaf)
            .or_else(|| state.aborted_step.map(|(_, base_leaf)| base_leaf));
        let clears_own_step = matches!(entry.kind, ChatEntryKind::Model | ChatEntryKind::Redacted)
            && entry.run.as_ref() == Some(&self.run)
            && step_base.is_some_and(|base| entry.seq > base);
        if clears_own_step {
            state.ephemeral = None;
            state.aborted_step = None;
        }
        let head_changed = state.advance_committed(seq, entry.seq, revision);
        let taint_changed = entry.tainted && !state.entry_tainted;
        state.entry_tainted |= entry.tainted;
        if head_changed || clears_own_step || taint_changed {
            state.sync_seq = state.sync_seq.saturating_add(1);
            self.changed.send_replace(state.signal());
            return Ok(true);
        }
        Ok(false)
    }

    /// Monotonically apply a committed redaction's `(SpaceSeq, Option<ThreadEntrySeq>, RevisionId)`
    /// before releasing the redaction hold so concurrent subscribers never
    /// observe a stale pre-redaction revision or lose a concurrently committed leaf.
    pub fn reconcile_redaction(
        &self,
        seq: SpaceSeq,
        leaf: Option<ThreadEntrySeq>,
        revision: &RevisionId,
    ) -> bool {
        let mut state = lock(&self.state);
        let mut changed = self.sync_redaction(&mut state);
        if state.terminal.is_some() {
            return changed;
        }
        if state.advance_redaction(seq, leaf, Some(revision)) {
            state.sync_seq = state.sync_seq.saturating_add(1);
            self.changed.send_replace(state.signal());
            changed = true;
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
            state.aborted_step = Some((step.step, step.base_leaf));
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
                && cursor.committed_leaf == state.head.leaf
                && cursor.revision == state.head.revision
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
            on_contended_state_lock: None,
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
    on_contended_state_lock: Option<std::sync::mpsc::SyncSender<()>>,
}

impl StepSubscription {
    #[cfg(test)]
    pub(crate) fn set_on_contended_state_lock_hook(&mut self, tx: std::sync::mpsc::SyncSender<()>) {
        self.on_contended_state_lock = Some(tx);
    }

    pub(crate) fn taint_bits(&self) -> u32 {
        let mut bits = self.taint.bits();
        if bits == 0 && lock(&self.state).entry_tainted {
            bits = notarium_core::auth::TAINT_EXTERNAL_SPACE;
        }
        bits
    }

    pub async fn next(&mut self) -> StreamRead {
        if self.delivered_terminal {
            return StreamRead::Closed;
        }
        loop {
            let mut paused = false;
            {
                let mut state = {
                    #[cfg(test)]
                    {
                        if let Some(tx) = self.on_contended_state_lock.take() {
                            match self.state.try_lock() {
                                Ok(guard) => guard,
                                Err(std::sync::TryLockError::Poisoned(error)) => error.into_inner(),
                                Err(std::sync::TryLockError::WouldBlock) => {
                                    // Signal strictly inside mutex acquisition once contention is observed,
                                    // guaranteeing any pre-lock read would have already executed before the
                                    // test applies redaction.
                                    let _ = tx.send(());
                                    lock(&self.state)
                                }
                            }
                        } else {
                            lock(&self.state)
                        }
                    }
                    #[cfg(not(test))]
                    {
                        lock(&self.state)
                    }
                };
                let redaction = self.redaction_rx.borrow_and_update().clone();
                if redaction.pending > 0 {
                    paused = true;
                } else {
                    state.apply_redaction(&redaction);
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
                        let redaction = self.redaction_rx.borrow_and_update().clone();
                        if redaction.pending > 0 {
                            continue;
                        }
                        state.apply_redaction(&redaction);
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
mod redaction_watermark_tests {
    use super::*;
    use crate::revocation::RevocationHub;
    use notarium_core::{
        ids::{ChatThreadId, HistoryIncarnation, RevisionId, SpaceId, SpaceSeq, ThreadEntrySeq},
        model::HistoryScope,
    };

    #[test]
    fn stale_pre_fork_redaction_watermark_never_corrupts_forked_run_head() {
        let rev_r2 = RevisionId::from_bytes([2; 16]);
        let rev_r3 = RevisionId::from_bytes([3; 16]);
        let rev_r4 = RevisionId::from_bytes([4; 16]);
        let rev_r5 = RevisionId::from_bytes([5; 16]);
        let hub = RevocationHub::new_local();
        let scope = HistoryScope {
            space_id: SpaceId::from_bytes([0xA1; 16]),
            incarnation: HistoryIncarnation::from_bytes([0xA2; 16]),
        };
        let thread = ChatThreadId::from_bytes([0xB2; 16]);
        let signal = hub.thread_redaction_signal(scope.clone(), thread.clone());
        let rx = signal.subscribe();

        // Drive pre-fork redaction (`seq=105, leaf=10`) through real `ThreadRedactionGuard::Drop`.
        {
            let mut pre_fork_guard = hub.begin_thread_redaction(&scope, &thread);
            pre_fork_guard.record_watermark(
                SpaceSeq::new(105).unwrap(),
                Some(ThreadEntrySeq::new(10).unwrap()),
                rev_r2.clone(),
            );
        }
        let stale = rx.borrow().clone();
        assert_eq!(stale.generation, 1);
        assert_eq!(
            stale.watermark.as_ref().and_then(|w| w.leaf),
            Some(ThreadEntrySeq::new(10).unwrap())
        );

        let mut state = StreamState {
            head: HeadCursor {
                base_seq: SpaceSeq::new(110).unwrap(),
                seq: SpaceSeq::new(110).unwrap(),
                leaf: ThreadEntrySeq::new(3).unwrap(),
                revision: rev_r3.clone(),
            },
            base_redaction_gen: 1,
            observed_redaction_gen: 1,
            redacted: false,
            terminal: None,
            entry_tainted: false,
            last_step: None,
            ephemeral: None,
            aborted_step: None,
            sync_seq: 0,
            ephemeral_seq: 0,
        };
        // Pre-fork watermark from Run 1 (`seq=105, leaf=10, gen=1`) must NOT
        // overwrite Run 2's forked head (`seq=110, leaf=3`), whether delivered
        // via watch (`apply_redaction`), `advance_redaction`, or `advance_committed`.
        assert!(!state.apply_redaction(&stale));
        assert!(!state.advance_redaction(
            SpaceSeq::new(105).unwrap(),
            Some(ThreadEntrySeq::new(10).unwrap()),
            Some(&rev_r2),
        ));
        assert!(!state.advance_committed(
            SpaceSeq::new(105).unwrap(),
            ThreadEntrySeq::new(10).unwrap(),
            Some(&rev_r2),
        ));
        assert_eq!(state.head.leaf, ThreadEntrySeq::new(3).unwrap());
        assert_eq!(state.head.revision, rev_r3);

        // Drive a strictly newer redaction on the forked branch (`seq=115, leaf=None`)
        // through `ThreadRedactionGuard::Drop` and verify it replaces (never carries over)
        // the prior pre-fork `leaf=10`!
        {
            let mut post_fork_none_guard = hub.begin_thread_redaction(&scope, &thread);
            post_fork_none_guard.record_watermark(
                SpaceSeq::new(115).unwrap(),
                None,
                rev_r4.clone(),
            );
        }
        let fresh_none = rx.borrow().clone();
        assert_eq!(fresh_none.generation, 2);
        assert_eq!(
            fresh_none.watermark.as_ref().and_then(|w| w.leaf),
            None,
            "ThreadRedactionGuard::Drop must never carry pre-fork leaf=10 onto strictly newer seq=115"
        );
        assert!(state.apply_redaction(&fresh_none));
        assert!(state.redacted);
        assert_eq!(state.head.seq, SpaceSeq::new(115).unwrap());
        assert_eq!(state.head.leaf, ThreadEntrySeq::new(3).unwrap());
        assert_eq!(state.head.revision, rev_r4);

        // And a subsequent post-fork redaction carrying `leaf=4` advances cleanly via Drop.
        {
            let mut post_fork_leaf_guard = hub.begin_thread_redaction(&scope, &thread);
            post_fork_leaf_guard.record_watermark(
                SpaceSeq::new(120).unwrap(),
                Some(ThreadEntrySeq::new(4).unwrap()),
                rev_r5.clone(),
            );
        }
        let fresh_leaf = rx.borrow().clone();
        assert!(state.apply_redaction(&fresh_leaf));
        assert_eq!(state.head.seq, SpaceSeq::new(120).unwrap());
        assert_eq!(state.head.leaf, ThreadEntrySeq::new(4).unwrap());
        assert_eq!(state.head.revision, rev_r5);

        // A run admitted AT OR AFTER a redaction's committed SpaceSeq (e.g. while
        // the redaction was still waiting on GC before dropping its hold) must
        // NOT be marked `redacted = true` or abort its ephemeral step when that
        // redaction guard later drops and bumps `generation`.
        let mut late_guard = hub.begin_thread_redaction(&scope, &thread);
        let gen_while_pending = rx.borrow().generation;
        let mut post_cut_state = StreamState {
            head: HeadCursor {
                base_seq: SpaceSeq::new(130).unwrap(),
                seq: SpaceSeq::new(130).unwrap(),
                leaf: ThreadEntrySeq::new(5).unwrap(),
                revision: rev_r5.clone(),
            },
            base_redaction_gen: gen_while_pending,
            observed_redaction_gen: gen_while_pending,
            redacted: false,
            terminal: None,
            entry_tainted: false,
            last_step: None,
            ephemeral: Some(EphemeralStep {
                step: 1,
                base_leaf: ThreadEntrySeq::new(5).unwrap(),
                text: "already-post-redaction".into(),
                tool_calls: Vec::new(),
                tool_call_bytes: 0,
            }),
            aborted_step: None,
            sync_seq: 0,
            ephemeral_seq: 0,
        };
        late_guard.record_watermark(
            SpaceSeq::new(130).unwrap(),
            Some(ThreadEntrySeq::new(4).unwrap()),
            rev_r4,
        );
        drop(late_guard);
        let post_drop = rx.borrow().clone();
        assert_eq!(post_drop.generation, gen_while_pending + 1);
        assert!(
            !post_cut_state.apply_redaction(&post_drop),
            "redaction completing at wm.seq <= base_seq must not mark a post-cut run redacted"
        );
        assert!(!post_cut_state.redacted);
        assert!(post_cut_state.ephemeral.is_some());
        assert!(post_cut_state.aborted_step.is_none());

        // Path A (`CommitEffect::Unknown` without a proven post-redaction watermark):
        // even when `state.watermark` still holds an earlier redaction's seq (130 <= base_seq 135),
        // dropping a watermark-less `discard = true` guard must advance `unbounded_generation`
        // and fail closed on the active stream (discarding ephemeral text and setting `redacted = true`).
        let gen_before_unknown = rx.borrow().generation;
        let mut run_after_first = StreamState {
            head: HeadCursor {
                base_seq: SpaceSeq::new(135).unwrap(),
                seq: SpaceSeq::new(135).unwrap(),
                leaf: ThreadEntrySeq::new(6).unwrap(),
                revision: rev_r5.clone(),
            },
            base_redaction_gen: gen_before_unknown,
            observed_redaction_gen: gen_before_unknown,
            redacted: false,
            terminal: None,
            entry_tainted: false,
            last_step: None,
            ephemeral: Some(EphemeralStep {
                step: 1,
                base_leaf: ThreadEntrySeq::new(6).unwrap(),
                text: "sensitive-before-unknown-redaction".into(),
                tool_calls: Vec::new(),
                tool_call_bytes: 0,
            }),
            aborted_step: None,
            sync_seq: 0,
            ephemeral_seq: 0,
        };
        {
            let _unknown_guard = hub.begin_thread_redaction(&scope, &thread);
            // No watermark recorded (`CommitEffect::Unknown` whose probe saw no revision advance).
        }
        let after_unknown = rx.borrow().clone();
        assert_eq!(after_unknown.generation, gen_before_unknown + 1);
        assert_eq!(after_unknown.unbounded_generation, after_unknown.generation);
        assert_eq!(
            after_unknown.watermark.as_ref().map(|w| w.seq),
            Some(SpaceSeq::new(130).unwrap()),
            "older watermark must not mask the newer unbounded_generation"
        );
        assert!(
            run_after_first.apply_redaction(&after_unknown),
            "watermark-less discard guard must fail closed even when prior watermark.seq <= base_seq"
        );
        assert!(run_after_first.redacted);
        assert!(run_after_first.ephemeral.is_none());
        assert_eq!(
            run_after_first.aborted_step,
            Some((1, ThreadEntrySeq::new(6).unwrap()))
        );
    }
}

#[cfg(test)]
mod tests;
