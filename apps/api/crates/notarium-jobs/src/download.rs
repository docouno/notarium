use bytes::Bytes;
use notarium_canonical::peers::archive_export::CommittedExport;
use notarium_core::{
    DomainError,
    auth::{BranchTaint, JobDelegation},
    error::{PortError, ValidationReason},
    ids::{ArtifactId, ContentDigest},
    ports::{CallBudget, Cancellation, RegisteredArchiveReaders, SpaceContext},
};
use tokio::sync::{Mutex, mpsc};

use crate::{ArchiveJobs, artifacts::DownloadSource, request_deadline::RequestDeadline};

#[derive(Clone, Debug)]
pub struct ArchiveDownloadMetadata {
    pub id: ArtifactId,
    pub etag: ContentDigest,
    pub bytes: u64,
    pub expires_at_ms: i64,
}

/// Each read returns a bounded range after checking current authorization, the
/// committed pointer and privacy generation. The underlying file stays private.
pub struct ArchiveDownload {
    jobs: ArchiveJobs,
    pointer: CommittedExport,
    readers: RegisteredArchiveReaders,
    revocation_cancel: Cancellation,
    reader: BranchTaint,
    file: Mutex<DownloadSource>,
}

impl ArchiveJobs {
    pub async fn open_export(
        &self,
        ctx: SpaceContext,
        artifact: &ArtifactId,
    ) -> Result<ArchiveDownload, PortError> {
        let request = Self::archive_request(&ctx)?;
        let caller =
            JobDelegation::capture(ctx.auth(), ctx.scope()).ok_or(DomainError::AccessDenied)?;
        let mut live = request
            .wait(
                self.control()
                    .refresh_archive_job(request.remaining()?, &caller),
            )
            .await?;
        live.budget = request.remaining()?;
        let pointer = request
            .wait(
                self.store()
                    .open_committed_export(live, artifact, async |origin| {
                        self.control()
                            .refresh_archive_job(request.remaining()?, origin)
                            .await
                    }),
            )
            .await?;
        // Register both caller and origin readers once for the lifetime of the
        // download on a dedicated revocation token, so per-chunk reads require
        // no ControlStore write.
        let revocation_cancel = Cancellation::default();
        let mut reg_budget = request.remaining()?;
        reg_budget.cancellation = revocation_cancel.clone();
        let readers = request
            .wait(self.control().register_archive_readers(
                reg_budget,
                pointer.caller(),
                pointer.origin(),
            ))
            .await
            .map_err(|err| {
                if matches!(err, PortError::Cancelled(_))
                    && !request.budget.cancellation.is_cancelled()
                {
                    DomainError::AuthenticationFailed.into()
                } else {
                    err
                }
            })?;
        check_revocation(readers.lease.as_ref(), &revocation_cancel)?;
        let file = request
            .wait(
                self.artifacts()
                    .open_download(pointer.object(), &request.budget.cancellation),
            )
            .await?;
        request.check()?;
        check_revocation(readers.lease.as_ref(), &revocation_cancel)?;
        Ok(ArchiveDownload {
            jobs: self.clone(),
            pointer,
            readers,
            revocation_cancel,
            reader: ctx.auth().taint().clone(),
            file: Mutex::new(file),
        })
    }
}

impl ArchiveDownload {
    pub const MAX_CHUNK_BYTES: usize = 256 * 1024;

    pub fn metadata(&self) -> ArchiveDownloadMetadata {
        ArchiveDownloadMetadata {
            id: self.pointer.object().id.clone(),
            etag: self.pointer.object().digest,
            bytes: self.pointer.object().bytes,
            expires_at_ms: self.pointer.expires_at_ms(),
        }
    }

    /// Reads at most [`Self::MAX_CHUNK_BYTES`] and may stop on a storage segment
    /// boundary. Callers begin the next chunk at `offset + chunk.len() as u64`.
    pub async fn read_chunk(
        &self,
        budget: CallBudget,
        offset: u64,
        bytes: usize,
    ) -> Result<Bytes, PortError> {
        let (output, mut ready) = tokio::sync::oneshot::channel();
        self.deliver_chunk(budget, offset, bytes, move |bytes| {
            output
                .send(bytes)
                .map_err(|_| PortError::from(DomainError::ResourceNotFound))
        })
        .await?;
        let bytes = ready
            .try_recv()
            .map_err(|_| DomainError::ResourceNotFound)?;
        if !bytes.is_empty() {
            self.reader.mark_bits(self.pointer.chat_taint_mask());
        }
        Ok(bytes)
    }

    /// Hand a chunk directly to a bounded transport queue and return the
    /// delivered byte count so the caller can advance its read offset across
    /// storage segment boundaries. Reserve the slot before calling this method
    /// so a slow consumer holds no admission fence.
    pub async fn read_chunk_into(
        &self,
        budget: CallBudget,
        offset: u64,
        bytes: usize,
        output: mpsc::OwnedPermit<Bytes>,
    ) -> Result<usize, PortError> {
        // Only the original reader receives the data and inherits its mask.
        let reader = self.reader.clone();
        let mask = self.pointer.chat_taint_mask();
        self.deliver_chunk(budget, offset, bytes, move |bytes| {
            if !bytes.is_empty() {
                reader.mark_bits(mask);
            }
            output.send(bytes);
            Ok(())
        })
        .await
    }

    async fn deliver_chunk(
        &self,
        budget: CallBudget,
        offset: u64,
        bytes: usize,
        output: impl FnOnce(Bytes) -> Result<(), PortError> + Send + 'static,
    ) -> Result<usize, PortError> {
        if bytes == 0 || bytes > Self::MAX_CHUNK_BYTES {
            return Err(DomainError::validation(ValidationReason::InvalidRange).into());
        }
        let caller_cancel = budget.cancellation.clone();
        let request = RequestDeadline::new(budget)?;
        self.check_not_revoked()?;
        let auth_budget = request.remaining()?;
        let permit = tokio::select! {
            biased;
            () = self.revocation_cancel.cancelled() => {
                self.check_not_revoked()?;
                return Err(DomainError::AuthenticationFailed.into());
            }
            result = request.wait(self.jobs.store().authorize_export_chunk(
                &self.pointer,
                &auth_budget,
                &self.readers,
            )) => result.map_err(|err| self.map_revocation_err(err, &caller_cancel))?,
        };
        self.check_not_revoked()?;
        let io_cancel = request.budget.cancellation.child();
        let data = tokio::select! {
            biased;
            () = self.revocation_cancel.cancelled() => {
                io_cancel.cancel();
                self.check_not_revoked()?;
                return Err(DomainError::AuthenticationFailed.into());
            }
            result = request.wait(async {
                let mut file = self.file.lock().await;
                self.jobs
                    .artifacts()
                    .download_chunk(
                        self.pointer.object(),
                        &mut file,
                        offset,
                        bytes,
                        &io_cancel,
                    )
                    .await
            }) => result?,
        };
        self.check_not_revoked()?;
        let mut handoff_budget = request.remaining()?;
        handoff_budget.cancellation = caller_cancel.clone();
        let revocation_cancel = self.revocation_cancel.clone();
        let delivered = data.len();
        self.jobs
            .store()
            .handoff_export_chunk(&handoff_budget, permit, move || {
                // Canonical checked the registration just before the ZIP
                // expiry. Never wait on the registry again after that cut.
                if revocation_cancel.is_cancelled() {
                    return Err(notarium_canonical::codec::cancelled_not_committed(
                        "archive_download",
                        "reader registration ended",
                    ));
                }
                request.check()?;
                output(data)
            })
            .await
            .map_err(|err| self.map_revocation_err(err, &caller_cancel))?;
        Ok(delivered)
    }

    fn map_revocation_err(&self, err: PortError, caller_cancel: &Cancellation) -> PortError {
        if matches!(err, PortError::Cancelled(_)) && !caller_cancel.is_cancelled() {
            self.check_not_revoked().err().unwrap_or(err)
        } else {
            err
        }
    }

    fn check_not_revoked(&self) -> Result<(), PortError> {
        check_revocation(self.readers.lease.as_ref(), &self.revocation_cancel)
    }
}

/// Classify the active revocation registration before checking the raw token so
/// transient authority loss (`PortError::Unavailable`) is never misclassified
/// as `DomainError::AuthenticationFailed`.
fn check_revocation(
    lease: &dyn notarium_core::ports::ArchiveRevocationLease,
    revocation_cancel: &Cancellation,
) -> Result<(), PortError> {
    lease.check().map_err(|err| {
        if matches!(err, PortError::Cancelled(_)) {
            DomainError::AuthenticationFailed.into()
        } else {
            err
        }
    })?;
    if revocation_cancel.is_cancelled() {
        return Err(DomainError::AuthenticationFailed.into());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use notarium_canonical::codec::{cancelled_not_committed, unavailable_retryable};
    use notarium_core::ports::{ArchiveRevocationLease, PortFuture, RevocationLease};
    use std::time::Duration;

    struct StubLease(fn() -> Result<(), PortError>);

    impl RevocationLease for StubLease {
        fn check(&self) -> Result<(), PortError> {
            (self.0)()
        }
    }

    impl ArchiveRevocationLease for StubLease {
        fn revalidate_archive(&self) -> PortFuture<'_, ()> {
            Box::pin(async { self.check() })
        }
    }

    #[test]
    fn check_revocation_preserves_unavailable_on_authority_loss_and_maps_revocation() {
        let cancel = Cancellation::default();
        let live = StubLease(|| Ok(()));
        assert!(check_revocation(&live, &cancel).is_ok());

        // Real revocation checked before token flips still maps to AuthenticationFailed.
        let revoked = StubLease(|| Err(cancelled_not_committed("revoked", "session revoked")));
        assert!(matches!(
            check_revocation(&revoked, &cancel),
            Err(PortError::Domain(DomainError::AuthenticationFailed))
        ));

        // Transient authority loss cancels the token AND marks the lease Unavailable.
        cancel.cancel();
        let lost = StubLease(|| {
            Err(unavailable_retryable(
                "authority_lost",
                "revocation authority lost",
                Duration::from_millis(50),
            ))
        });
        assert!(matches!(
            check_revocation(&lost, &cancel),
            Err(PortError::Unavailable(_))
        ));
        assert!(matches!(
            check_revocation(&revoked, &cancel),
            Err(PortError::Domain(DomainError::AuthenticationFailed))
        ));
    }
}
