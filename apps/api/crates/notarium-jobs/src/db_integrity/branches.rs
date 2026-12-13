//! A skip pointer must follow the actual branch. A sibling at the right
//! depth is not interchangeable. Both inputs arrive in thread and entry order.
use super::*;
use std::collections::VecDeque;

type Thread = [u8; 32];
type Edges = [Option<i64>; 2];
pub(super) const WINDOW: usize = 4096;

#[derive(Default)]
pub(super) struct Branches {
    thread: Option<Thread>,
    seq: i64,
    recent: VecDeque<Edges>,
    deferred: BTreeMap<(Thread, i64), Vec<Walk>>,
    pending: usize,
}

struct Walk {
    entry: i64,
    edge: usize,
    left: u8,
    target: i64,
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

    // Advance a 16-step walk using either parents or verified 16-step
    // links. Depth and presence checks are independent of this comparison.
    fn follow(
        &mut self,
        thread: Thread,
        mut walk: Walk,
        lookup: &mut impl FnMut(i64) -> Result<Option<Edges>, PortError>,
    ) -> Result<(), PortError> {
        while walk.left > 0 {
            let distance = self
                .seq
                .checked_sub(walk.entry)
                .and_then(|n| usize::try_from(n).ok())
                .ok_or_else(bad_branch)?;
            let edges = if let Some(edges) = self.recent.get(distance) {
                *edges
            } else if let Some(edges) = lookup(walk.entry)? {
                edges
            } else {
                // A long fork in a sequential spool. Resume when this
                // earlier row arrives on the next pass over the partition.
                self.deferred
                    .entry((thread, walk.entry))
                    .or_default()
                    .push(walk);
                self.pending += 1;
                return Ok(());
            };
            walk.entry = edges[walk.edge].ok_or_else(bad_branch)?;
            walk.left -= 1;
        }
        if walk.entry != walk.target {
            return Err(bad_branch());
        }
        Ok(())
    }

    pub(super) fn push(
        &mut self,
        thread: Thread,
        seq: i64,
        links: [Option<i64>; 3],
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
        self.recent.push_front([links[0], links[1]]);
        if check {
            for (edge, target) in [links[1], links[2]].into_iter().enumerate() {
                if let Some(target) = target {
                    self.follow(
                        thread,
                        Walk {
                            entry: seq,
                            edge,
                            left: 16,
                            target,
                        },
                        &mut lookup,
                    )?;
                }
            }
        } else if let Some(walks) = self.deferred.remove(&(thread, seq)) {
            self.pending -= walks.len();
            for walk in walks {
                self.follow(thread, walk, &mut lookup)?;
            }
        }
        Ok(())
    }
}
