use super::invalid;
use notarium_core::{
    error::{PortError, ValidationReason},
    ids::PrincipalId,
};
use std::{
    collections::VecDeque,
    future::Future,
    sync::Mutex,
    time::{Duration, Instant},
};

const CURSOR_TTL: Duration = Duration::from_secs(15 * 60);
const MAX_CURSORS: usize = 512;
const MAX_CURSORS_PER_PRINCIPAL: usize = 64;

/// Bounded per-instance opaque continuation store shared by paginated MCP tools
/// (`list_notes`, `list_abilities`). Tokens carry no plaintext internal IDs and
/// isolate per-principal quotas inside the global cap.
pub(super) struct ContinuationStore<T> {
    prefix: &'static str,
    entries: Mutex<VecDeque<CursorEntry<T>>>,
}

struct CursorEntry<T> {
    id: u128,
    principal: PrincipalId,
    opened: Instant,
    cursor: T,
}

impl<T: Clone> ContinuationStore<T> {
    pub(super) const fn new(prefix: &'static str) -> Self {
        Self {
            prefix,
            entries: Mutex::new(VecDeque::new()),
        }
    }

    pub(super) fn insert(&self, principal: PrincipalId, cursor: T) -> Result<String, PortError> {
        let mut bytes = [0_u8; 16];
        getrandom::fill(&mut bytes).map_err(|_| invalid(ValidationReason::InvalidState))?;
        let id = u128::from_be_bytes(bytes);
        let mut entries = self.entries.lock().unwrap_or_else(|err| err.into_inner());
        entries.retain(|entry| entry.opened.elapsed() < CURSOR_TTL);
        if entries.iter().any(|entry| entry.id == id) {
            return Err(invalid(ValidationReason::InvalidState));
        }
        let mut owned = entries
            .iter()
            .filter(|entry| entry.principal == principal)
            .count();
        while owned >= MAX_CURSORS_PER_PRINCIPAL {
            if let Some(pos) = entries
                .iter()
                .position(|entry| entry.principal == principal)
            {
                entries.remove(pos);
                owned -= 1;
            } else {
                break;
            }
        }
        if entries.len() == MAX_CURSORS {
            entries.pop_front();
        }
        entries.push_back(CursorEntry {
            id,
            principal,
            opened: Instant::now(),
            cursor,
        });
        Ok(format!("{}{id:032x}", self.prefix))
    }

    pub(super) fn open(&self, principal: &PrincipalId, token: &str) -> Result<T, PortError> {
        let stale = || invalid(ValidationReason::CursorStale);
        let key = token.strip_prefix(self.prefix).ok_or_else(stale)?;
        if key.len() != 32 || !key.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
            return Err(stale());
        }
        let id = u128::from_str_radix(key, 16).map_err(|_| stale())?;
        let entries = self.entries.lock().unwrap_or_else(|err| err.into_inner());
        entries
            .iter()
            .find(|entry| {
                entry.id == id
                    && &entry.principal == principal
                    && entry.opened.elapsed() < CURSOR_TTL
            })
            .map(|entry| entry.cursor.clone())
            .ok_or_else(stale)
    }
}

/// Paginated result whose `overflow` proof can ONLY be populated after an
/// `(limit + 1)`-th candidate passes live admission and egress witnessing.
pub(super) struct WitnessedPage<T, K = ()> {
    pub items: Vec<T>,
    last_key: Option<K>,
    overflow: Option<K>,
}

impl<T, K> WitnessedPage<T, K> {
    pub(super) fn has_more(&self) -> bool {
        self.overflow.is_some()
    }

    pub(super) fn last_key(&self) -> Option<&K> {
        self.last_key.as_ref()
    }

    pub(super) fn overflow_key(&self) -> Option<&K> {
        self.overflow.as_ref()
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum Step {
    Continue,
    Stop,
}

/// Enforces by construction that `has_more` / `nextCursor` is never emitted
/// without admitting and egress-witnessing the `(limit + 1)`-th visible item.
pub(super) struct PageWitnesser<T, K = ()> {
    limit: usize,
    items: Vec<T>,
    last_key: Option<K>,
    overflow: Option<K>,
}

impl<T, K> PageWitnesser<T, K> {
    pub(super) fn new(limit: usize) -> Self {
        Self {
            limit,
            items: Vec::with_capacity(limit.min(128)),
            last_key: None,
            overflow: None,
        }
    }

    /// Runs `admit_and_witness` on EVERY candidate, including past `limit`.
    /// Hidden candidates (`Ok(None)`) are skipped without setting `overflow`;
    /// the first admitted candidate past `limit` witnesses overflow and stops.
    pub(super) async fn push_candidate<V, A, AFut, R>(
        &mut self,
        key: K,
        admit_and_witness: A,
        render: R,
    ) -> Result<Step, PortError>
    where
        A: FnOnce() -> AFut,
        AFut: Future<Output = Result<Option<V>, PortError>>,
        R: FnOnce(V) -> Result<T, PortError>,
    {
        let Some(admitted) = admit_and_witness().await? else {
            return Ok(Step::Continue);
        };
        if self.items.len() >= self.limit {
            self.overflow = Some(key);
            return Ok(Step::Stop);
        }
        let rendered = render(admitted)?;
        self.last_key = Some(key);
        self.items.push(rendered);
        Ok(Step::Continue)
    }

    pub(super) fn finish(self) -> WitnessedPage<T, K> {
        WitnessedPage {
            items: self.items,
            last_key: self.last_key,
            overflow: self.overflow,
        }
    }
}
