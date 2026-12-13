//! A skip pointer must follow the actual branch. A sibling at the right
//! depth is not interchangeable. Both inputs arrive in thread and entry order.
use super::*;
use std::collections::VecDeque;

type Thread = [u8; 32];
type Edges = [Option<i64>; 3];
pub(super) const WINDOW: usize = 4096;

#[derive(Default)]
pub(super) struct Branches {
    thread: Option<Thread>,
    seq: i64,
    recent: VecDeque<(Edges, egress::Anchor)>,
    deferred: BTreeMap<(Thread, i64), Vec<Deferred>>,
    pending: usize,
}

enum Deferred {
    Walk(Walk),
    Inherit(egress::Anchor, bool),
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

    fn distance(&self, entry: i64) -> Result<usize, PortError> {
        self.seq
            .checked_sub(entry)
            .and_then(|n| usize::try_from(n).ok())
            .ok_or_else(bad_branch)
    }

    // On each pass the lookup window ends at the deferred entry itself.
    // A further miss therefore moves at least WINDOW positions backwards.
    pub(super) fn replay_limit(&self) -> i64 {
        self.deferred
            .keys()
            .map(|(_, seq)| 1 + (seq - 1) / WINDOW as i64)
            .max()
            .unwrap_or(0)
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
    ) -> Result<(), PortError> {
        let &(links, child) = self.recent.front().ok_or_else(bad_branch)?;
        egress::scope(space, self.seq, json, child.seq, consume)?;
        if json.is_some() {
            return Ok(());
        }
        let keeper_append = keeper && !consume;
        let Some(parent) = links[0] else {
            return child.check(egress::Anchor::default(), keeper_append);
        };
        let distance = self.distance(parent)?;
        if let Some((_, anchor)) = self.recent.get(distance) {
            child.check(*anchor, keeper_append)
        } else {
            self.deferred
                .entry((self.thread.ok_or_else(bad_branch)?, parent))
                .or_default()
                .push(Deferred::Inherit(child, keeper_append));
            self.pending += 1;
            Ok(())
        }
    }

    pub(super) fn push(
        &mut self,
        thread: Thread,
        seq: i64,
        (links, anchor): (Edges, egress::Anchor),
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
            for deferred in walks {
                match deferred {
                    Deferred::Walk(walk) => self.follow(thread, walk, &mut lookup)?,
                    Deferred::Inherit(child, keeper_append) => {
                        child.check(anchor, keeper_append)?
                    }
                }
            }
        }
        Ok(())
    }
}
