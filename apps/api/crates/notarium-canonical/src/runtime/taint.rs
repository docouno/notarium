//! Shared monotonic boundary-taint collector for canonical read and write flows.
use std::sync::{
    Arc,
    atomic::{AtomicU32, Ordering},
};

use notarium_core::{
    auth::{EngineAuthContext, PendingTaint},
    error::PortError,
    ports::CallBudget,
};

use crate::domain::common::CommandDeadline;

/// Monotonic, shareable collector of boundary taint bits staged during a
/// canonical operation (including across async write-coordinator closures and
/// `ReplayPolicy::Chat` verification).
///
/// Passive on `Drop`: callers resolve the outcome once at the operation exit
/// via [`finish`], [`finish_with_deadline`], [`finish_err`], or
/// [`finish_err_with_deadline`].
#[derive(Clone, Debug, Default)]
pub(crate) struct BoundaryTaint {
    bits: Arc<AtomicU32>,
}

impl BoundaryTaint {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn stage(&self, taint: PendingTaint) {
        let bits = taint.bits();
        if bits != 0 {
            self.bits.fetch_or(bits, Ordering::Release);
        }
        taint.discard();
    }

    pub(crate) fn stage_bits(&self, bits: u32) {
        if bits != 0 {
            self.bits.fetch_or(bits, Ordering::Release);
        }
    }

    pub(crate) fn bits(&self) -> u32 {
        self.bits.load(Ordering::Acquire)
    }

    pub(crate) fn to_pending(&self) -> PendingTaint {
        PendingTaint::from_bits(self.bits())
    }

    pub(crate) fn finish<T>(
        &self,
        auth: &EngineAuthContext,
        result: Result<T, PortError>,
    ) -> Result<T, PortError> {
        self.to_pending().finish_boundary(auth, result)
    }

    pub(crate) fn finish_with_deadline<T>(
        &self,
        auth: &EngineAuthContext,
        deadline: &CommandDeadline,
        budget: &CallBudget,
        result: Result<T, PortError>,
    ) -> Result<T, PortError> {
        match result {
            Ok(val) => {
                self.to_pending().commit(auth);
                Ok(val)
            }
            Err(err) => self.finish_err_with_deadline(auth, deadline, budget, err),
        }
    }

    pub(crate) fn finish_err<T>(
        &self,
        auth: &EngineAuthContext,
        err: PortError,
    ) -> Result<T, PortError> {
        self.to_pending().finish_boundary(auth, Err(err))
    }

    pub(crate) fn finish_err_with_deadline<T>(
        &self,
        auth: &EngineAuthContext,
        deadline: &CommandDeadline,
        budget: &CallBudget,
        err: PortError,
    ) -> Result<T, PortError> {
        // Check the budget before disclosing a domain result. Operational
        // failures already carry the writer's commit effect and retry advice.
        if matches!(err, PortError::Domain(_)) {
            deadline.remaining(budget)?;
        }
        self.finish_err(auth, err)
    }
}
