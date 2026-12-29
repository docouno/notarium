//! A skip pointer must follow the actual branch. A sibling at the right
//! depth is not interchangeable. Both inputs arrive in thread and entry order.
use super::*;
use notarium_core::ports::BranchEgressScope;
use std::{collections::VecDeque, sync::Arc};

type Thread = [u8; 32];
type Edges = [Option<i64>; 3];
pub(super) const WINDOW: usize = 4096;
const MAX_SCOPE_CACHE_BYTES: usize = 8 * 1024 * 1024;

#[derive(Default)]
pub(super) struct Branches {
    thread: Option<Thread>,
    seq: i64,
    recent: VecDeque<(Edges, egress::Anchor)>,
    scope_cache: BTreeMap<(Thread, i64), Arc<BranchEgressScope>>,
    scope_cache_order: VecDeque<(Thread, i64, usize)>,
    scope_cache_bytes: usize,
    deferred: BTreeMap<(Thread, i64), Vec<Deferred>>,
    pending: usize,
}

enum Deferred {
    Walk(Walk),
    Inherit(egress::Anchor, bool),
    ResolveOwnParent {
        child: egress::Anchor,
        child_scope: Arc<BranchEgressScope>,
        keeper_append: bool,
    },
    VerifyCovers {
        child_scope: Arc<BranchEgressScope>,
    },
}

struct Walk {
    entry: i64,
    kind: WalkKind,
    target: i64,
}

enum WalkKind {
    Skip { edge: usize, left: u8 },
    Compaction,
}

fn bad_branch() -> PortError {
    invalid(ValidationReason::InvalidArchive)
}

impl Branches {
    pub(super) fn pending(&self) -> usize {
        self.pending
    }

    pub(super) fn rewind(&mut self) {
        self.thread = None;
    }

    fn cache_scope(
        &mut self,
        thread: Thread,
        seq: i64,
        scope: Arc<BranchEgressScope>,
        bytes: usize,
    ) {
        if bytes > MAX_SCOPE_CACHE_BYTES || self.scope_cache.contains_key(&(thread, seq)) {
            return;
        }
        while self.scope_cache_bytes.saturating_add(bytes) > MAX_SCOPE_CACHE_BYTES {
            let Some((old_t, old_s, old_b)) = self.scope_cache_order.pop_front() else {
                break;
            };
            self.scope_cache.remove(&(old_t, old_s));
            self.scope_cache_bytes = self.scope_cache_bytes.saturating_sub(old_b);
        }
        self.scope_cache.insert((thread, seq), scope);
        self.scope_cache_order.push_back((thread, seq, bytes));
        self.scope_cache_bytes = self.scope_cache_bytes.saturating_add(bytes);
    }

    fn resolve_own_parent(
        &mut self,
        thread: Thread,
        child: egress::Anchor,
        parent: egress::Anchor,
        keeper_append: bool,
        child_scope: Arc<BranchEgressScope>,
    ) -> Result<(), PortError> {
        if child.is_keeper_reset(parent, keeper_append) {
            return Ok(());
        }
        let Some(parent_anchor_seq) = parent.seq else {
            return Ok(());
        };
        if let Some(parent_scope) = self.scope_cache.get(&(thread, parent_anchor_seq)) {
            egress::check_monotone(&child_scope, parent_scope)
        } else {
            self.deferred
                .entry((thread, parent_anchor_seq))
                .or_default()
                .push(Deferred::VerifyCovers { child_scope });
            self.pending += 1;
            Ok(())
        }
    }

    fn distance(&self, entry: i64) -> Result<usize, PortError> {
        self.seq
            .checked_sub(entry)
            .and_then(|n| usize::try_from(n).ok())
            .ok_or_else(bad_branch)
    }

    // On each pass the lookup window ends at the deferred entry itself.
    // A further miss therefore moves at least WINDOW positions backwards.
    // An own-scope parent resolution may enqueue one additional pass to fetch
    // the parent's older anchor JSON.
    pub(super) fn replay_limit(&self) -> i64 {
        let base = self
            .deferred
            .keys()
            .map(|(_, seq)| 1 + (seq - 1) / WINDOW as i64)
            .max()
            .unwrap_or(0);
        let extra = i64::from(self.deferred.values().any(|items| {
            items
                .iter()
                .any(|d| matches!(d, Deferred::ResolveOwnParent { .. }))
        }));
        base + extra
    }

    fn follow(
        &mut self,
        thread: Thread,
        mut walk: Walk,
        lookup: &mut impl FnMut(i64) -> Result<Option<Edges>, PortError>,
    ) -> Result<(), PortError> {
        while walk.entry > walk.target {
            let distance = self.distance(walk.entry)?;
            let edges = if let Some((edges, _)) = self.recent.get(distance) {
                *edges
            } else if let Some(edges) = lookup(walk.entry)? {
                edges
            } else {
                // A long fork in a sequential spool. Resume when this
                // earlier row arrives on the next pass over the partition.
                self.deferred
                    .entry((thread, walk.entry))
                    .or_default()
                    .push(Deferred::Walk(walk));
                self.pending += 1;
                return Ok(());
            };
            let next = match &mut walk.kind {
                WalkKind::Skip { edge, left } => {
                    *left = left.checked_sub(1).ok_or_else(bad_branch)?;
                    edges[*edge]
                }
                // Sequence numbers strictly decrease on a branch. Take
                // the longest checked jump that cannot cross the cut.
                WalkKind::Compaction => edges
                    .into_iter()
                    .rev()
                    .flatten()
                    .find(|&seq| seq >= walk.target),
            };
            walk.entry = next
                .filter(|&seq| seq < walk.entry)
                .ok_or_else(bad_branch)?;
        }
        if walk.entry != walk.target || matches!(walk.kind, WalkKind::Skip {left,..} if left != 0) {
            return Err(bad_branch());
        }
        Ok(())
    }

    // Called after pushing the child in its event partition. An old
    // parent is resolved on the same revisit as deferred skip pointers.
    pub(super) fn check_scope(
        &mut self,
        space: &str,
        json: Option<&str>,
        consume: bool,
        keeper: bool,
        human_origin: i64,
    ) -> Result<(), PortError> {
        let &(links, child) = self.recent.front().ok_or_else(bad_branch)?;
        let thread = self.thread.ok_or_else(bad_branch)?;
        let keeper_append = keeper && !consume;
        if let Some(child_scope) = egress::scope(
            space,
            self.seq,
            json,
            child.seq,
            consume,
            human_origin,
            keeper,
        )? {
            let child_arc = Arc::new(child_scope);
            self.cache_scope(
                thread,
                self.seq,
                Arc::clone(&child_arc),
                json.map_or(0, str::len),
            );
            let Some(parent) = links[0] else {
                return Ok(());
            };
            let distance = self.distance(parent)?;
            if let Some(&(_, parent_anchor)) = self.recent.get(distance) {
                self.resolve_own_parent(thread, child, parent_anchor, keeper_append, child_arc)
            } else {
                self.deferred.entry((thread, parent)).or_default().push(
                    Deferred::ResolveOwnParent {
                        child,
                        child_scope: child_arc,
                        keeper_append,
                    },
                );
                self.pending += 1;
                Ok(())
            }
        } else {
            let Some(parent) = links[0] else {
                return child.check(egress::Anchor::default(), keeper_append);
            };
            let distance = self.distance(parent)?;
            if let Some((_, anchor)) = self.recent.get(distance) {
                child.check(*anchor, keeper_append)
            } else {
                self.deferred
                    .entry((thread, parent))
                    .or_default()
                    .push(Deferred::Inherit(child, keeper_append));
                self.pending += 1;
                Ok(())
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn push(
        &mut self,
        thread: Thread,
        seq: i64,
        (links, anchor): (Edges, egress::Anchor),
        own_scope_raw: Option<(&str, &str)>,
        through: Option<i64>,
        check: bool,
        mut lookup: impl FnMut(i64) -> Result<Option<Edges>, PortError>,
    ) -> Result<(), PortError> {
        if self.thread != Some(thread) {
            self.thread = Some(thread);
            self.recent.clear();
            self.seq = 0;
        }
        if self.seq.checked_add(1) != Some(seq) {
            return Err(bad_branch());
        }
        self.seq = seq;
        if self.recent.len() == WINDOW {
            self.recent.pop_back();
        }
        self.recent.push_front((links, anchor));
        if check {
            for (edge, target) in [links[1], links[2]].into_iter().enumerate() {
                if let Some(target) = target {
                    self.follow(
                        thread,
                        Walk {
                            entry: seq,
                            kind: WalkKind::Skip { edge, left: 16 },
                            target,
                        },
                        &mut lookup,
                    )?;
                }
            }
            if let Some(target) = through {
                if target <= 0 || target >= seq {
                    return Err(bad_branch());
                }
                self.follow(
                    thread,
                    Walk {
                        entry: seq,
                        target,
                        kind: WalkKind::Compaction,
                    },
                    &mut lookup,
                )?;
            }
        } else if let Some(walks) = self.deferred.remove(&(thread, seq)) {
            self.pending -= walks.len();
            let mut decoded_here: Option<BranchEgressScope> = None;
            for deferred in walks {
                match deferred {
                    Deferred::Walk(walk) => self.follow(thread, walk, &mut lookup)?,
                    Deferred::Inherit(child, keeper_append) => {
                        child.check(anchor, keeper_append)?
                    }
                    Deferred::ResolveOwnParent {
                        child,
                        child_scope,
                        keeper_append,
                    } => {
                        self.resolve_own_parent(thread, child, anchor, keeper_append, child_scope)?;
                    }
                    Deferred::VerifyCovers { child_scope } => {
                        let parent_scope = match &decoded_here {
                            Some(scope) => scope,
                            None => {
                                let Some((space, raw)) = own_scope_raw else {
                                    return Err(bad_branch());
                                };
                                let parsed = egress::decode_anchor_scope(space, raw)?;
                                decoded_here.insert(parsed)
                            }
                        };
                        egress::check_monotone(&child_scope, parent_scope)?;
                    }
                }
            }
        }
        Ok(())
    }
}
