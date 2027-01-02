//! Shared RNG, auth context, mutation, and branched chat seeding helpers for `d3_benchmarks`.

use std::{
    collections::{BTreeMap, BTreeSet, VecDeque},
    sync::atomic::{AtomicU64, Ordering},
    time::Duration,
};

use notarium_canonical::CanonicalStore;
use notarium_core::{
    auth::{ChatAudience, EngineAuthContext, SpaceGrant, SpaceRole, VerifiedHuman},
    classes::DocClass,
    ids::{
        AgentRunId, ChatThreadId, CommandKey, ContentDigest, GrantId, PrincipalId, RequestId,
        ThreadEntrySeq,
    },
    model::HistoryScope,
    ports::{
        AppendChat, CallBudget, Cancellation, ChatEntryKind, ChatInputBody, ChatPort,
        ChatRunRequest, ClaimChatRun, ClaimChatRunOutcome, FinishChatRunOutcome, Mutation,
        Preconditions, SpaceContext,
    },
    receipt::CommandIdentity,
};

pub(crate) const CHAT_WINDOW: usize = 50;

fn fill_buffered_rng(dst: &mut [u8]) {
    struct RngBuf {
        buf: [u8; 512],
        pos: usize,
    }
    thread_local! {
        static RNG: std::cell::RefCell<RngBuf> = const {
            std::cell::RefCell::new(RngBuf {
                buf: [0u8; 512],
                pos: 512,
            })
        };
    }
    RNG.with(|cell| {
        let mut r = cell.borrow_mut();
        let mut written = 0usize;
        while written < dst.len() {
            if r.pos >= r.buf.len() {
                getrandom::fill(&mut r.buf).unwrap();
                r.pos = 0;
            }
            let avail = r.buf.len() - r.pos;
            let take = avail.min(dst.len() - written);
            dst[written..written + take].copy_from_slice(&r.buf[r.pos..r.pos + take]);
            r.pos += take;
            written += take;
        }
    });
}

pub(crate) fn random_16() -> [u8; 16] {
    let mut b = [0u8; 16];
    fill_buffered_rng(&mut b);
    b
}

pub(crate) fn make_budget() -> CallBudget {
    CallBudget {
        request: RequestId::from_bytes(random_16()),
        remaining: Duration::from_secs(30),
        cancellation: Cancellation::default(),
    }
}

pub(crate) fn build_owner_auth(scope: &HistoryScope, principal: PrincipalId) -> EngineAuthContext {
    owner_auth(scope, principal, DocClass::all(), false)
}

pub(crate) fn owner_auth(
    scope: &HistoryScope,
    principal: PrincipalId,
    write_classes: BTreeSet<DocClass>,
    management: bool,
) -> EngineAuthContext {
    let grant = SpaceGrant {
        role: SpaceRole::Owner,
        read_classes: DocClass::all(),
        write_classes,
        project_root: None,
    };
    let verified = VerifiedHuman::attest(
        principal,
        GrantId::from_bytes([7u8; 16]),
        BTreeMap::from([(scope.space_id.clone(), grant)]),
        true,
    );
    EngineAuthContext::for_human(verified.with_human_management(management))
}

pub(crate) fn fast_space_ctx(auth: &EngineAuthContext, scope: &HistoryScope) -> SpaceContext {
    SpaceContext::new(auth.clone(), scope.clone(), make_budget()).expect("owner SpaceContext")
}

pub(crate) fn owner_ctx(scope: &HistoryScope, principal: PrincipalId) -> SpaceContext {
    let auth = build_owner_auth(scope, principal);
    fast_space_ctx(&auth, scope)
}

pub(crate) fn agent_run_ctx(base_human: &SpaceContext, run: AgentRunId) -> SpaceContext {
    let auth = base_human
        .auth()
        .for_agent_run(
            run,
            base_human.scope().space_id.clone(),
            ChatAudience::Personal,
            base_human.auth().spaces().clone(),
        )
        .expect("for_agent_run");
    SpaceContext::new(auth, base_human.scope().clone(), make_budget()).expect("run SpaceContext")
}

fn ordered_16() -> [u8; 16] {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let mut b = [0u8; 16];
    fill_buffered_rng(&mut b[8..16]);
    let ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let ms_be = ms.to_be_bytes();
    b[0..6].copy_from_slice(&ms_be[2..8]);
    let s = (SEQ.fetch_add(1, Ordering::Relaxed) as u16).to_be_bytes();
    b[6..8].copy_from_slice(&s);
    b
}

pub(crate) fn next_mutation<T>(scope: &HistoryScope, actor: &PrincipalId, input: T) -> Mutation<T> {
    let kb = ordered_16();
    Mutation {
        identity: CommandIdentity {
            scope: scope.clone(),
            actor: actor.clone(),
            key: CommandKey::from_bytes(kb),
            hash: ContentDigest::from_bytes(*blake3::hash(&kb).as_bytes()),
        },
        preconditions: Preconditions::default(),
        input,
    }
}

// Remember the expected parent path from append receipts before any reads.
// Rotating runs of 16 on nine branches leave 128 foreign turns in each gap.
pub(crate) async fn seed_chat_windows(
    store: &CanonicalStore,
    scope: &HistoryScope,
    owner: &PrincipalId,
    thread: &ChatThreadId,
    turns: usize,
    branches: usize,
) -> Vec<VecDeque<ThreadEntrySeq>> {
    let mut windows = vec![VecDeque::with_capacity(CHAT_WINDOW); branches];
    for turn in 0..turns {
        let branch = (turn.saturating_sub(CHAT_WINDOW) / 16) % branches;
        let parent = windows[branch]
            .back()
            .copied()
            .unwrap_or(ThreadEntrySeq::ZERO);
        let human_ctx = owner_ctx(scope, owner.clone());
        let result = if turn % 2 == 0 {
            store
                .append_chat(
                    human_ctx,
                    next_mutation(
                        scope,
                        owner,
                        AppendChat {
                            tool_calls: Vec::new(),
                            compacts_through: None,
                            egress_delta: None,
                            interruption: None,
                            proposed_diff: None,
                            proposed_effect: None,
                            thread: thread.clone(),
                            parent,
                            kind: ChatEntryKind::Human,
                            body: ChatInputBody::Text(format!("turn {turn}")),
                            referenced_notes: Vec::new(),
                            tainted: false,
                        },
                    ),
                )
                .await
                .unwrap()
        } else {
            let run_id = AgentRunId::from_bytes(ordered_16());
            let run_ctx = agent_run_ctx(&human_ctx, run_id.clone());
            let claimed = store
                .claim_active_run(
                    run_ctx.clone(),
                    ClaimChatRun {
                        thread: thread.clone(),
                        run: run_id.clone(),
                        expected_leaf: parent,
                        previous_run: None,
                    },
                )
                .await
                .unwrap();
            assert_eq!(claimed, ClaimChatRunOutcome::Claimed);
            let appended = store
                .append_chat(
                    run_ctx.clone(),
                    next_mutation(
                        scope,
                        owner,
                        AppendChat {
                            tool_calls: Vec::new(),
                            compacts_through: None,
                            egress_delta: None,
                            interruption: None,
                            proposed_diff: None,
                            proposed_effect: None,
                            thread: thread.clone(),
                            parent,
                            kind: ChatEntryKind::Model,
                            body: ChatInputBody::Text(format!("turn {turn}")),
                            referenced_notes: Vec::new(),
                            tainted: false,
                        },
                    ),
                )
                .await
                .unwrap();
            let finished = store
                .finish_run_if_queue_empty(
                    run_ctx,
                    ChatRunRequest {
                        thread: thread.clone(),
                        expected_run: run_id,
                    },
                )
                .await
                .unwrap();
            assert_eq!(finished.outcome, FinishChatRunOutcome::Cleared);
            appended
        };
        let paths = if turn < CHAT_WINDOW {
            0..branches
        } else {
            branch..branch + 1
        };
        for path in &mut windows[paths] {
            if path.len() == CHAT_WINDOW {
                path.pop_front();
            }
            path.push_back(result.value.seq);
        }
    }
    windows
}
