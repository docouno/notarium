mod capture;
mod handoff;
mod versioned;

pub use capture::{
    ExportChat, ExportChatBody, ExportChatEntry, ExportChatHeader, ExportCut, ExportData,
    ExportEntry,
};
pub use handoff::{
    CommittedExport, ExpiredExport, ExportChunkPermit, ExportPublication, StoredExport,
};
pub use versioned::VersionedChatEntries;

pub(super) use handoff::insert_export_pointer_tx;

use std::time::Duration;

use notarium_core::{
    DomainError,
    auth::EngineAuthContext,
    error::{PortError, ValidationReason},
    ids::{BackupId, ContentDigest, SpaceId, SpaceSeq},
    model::HistoryScope,
    ports::{BackupHold, CallBudget},
};

use crate::{
    CanonicalStore,
    domain::common::CommandDeadline,
    sql_exec::{BackendConn, on_backend},
};

const CUT_LIMIT: Duration = Duration::from_millis(50);
const MAX_EXPORT_ITEMS: i64 = 200_000;
const MAX_EXPORT_METADATA_BYTES: usize = 64 * 1024 * 1024;
const EXPORT_TTL_MS: i64 = 7 * 24 * 60 * 60 * 1_000;
const SCHEMA_PATH: &str = ".notarium/fields/schema.yaml";

type ExportManifest = (SpaceSeq, u64, Vec<ExportEntry>, Duration);

struct ExportHold {
    id: BackupId,
    guard: Box<dyn BackupHold>,
}

impl ExportHold {
    async fn acquire(
        store: &CanonicalStore,
        scope: &HistoryScope,
        budget: ExportBudget<'_>,
    ) -> Result<Self, PortError> {
        let id = BackupId::from_bytes(crate::codec::ordered_id_16()?);
        let remaining = budget.limited(budget.call.remaining)?;
        let guard = store
            .export_cas_hold(scope.clone(), &remaining, id.clone())
            .await?;
        Ok(Self { id, guard })
    }
}

#[derive(Clone, Copy)]
struct ExportBudget<'a> {
    call: &'a CallBudget,
    deadline: CommandDeadline,
    max_files: i64,
}

impl<'a> ExportBudget<'a> {
    fn start(call: &'a CallBudget, operation: &'static str) -> Self {
        Self {
            call,
            deadline: CommandDeadline::start(call, operation),
            max_files: MAX_EXPORT_ITEMS,
        }
    }

    fn limited(self, limit: Duration) -> Result<CallBudget, PortError> {
        Ok(CallBudget {
            remaining: self.deadline.remaining(self.call)?.min(limit),
            ..self.call.clone()
        })
    }
}

async fn privacy_generation_tx(
    tx: &mut BackendConn<'_>,
    space: &SpaceId,
) -> Result<u64, PortError> {
    const SQL: &str = "SELECT generation FROM archive_privacy WHERE space_id=$1";
    let value: Option<i64> = on_backend!(tx, |conn| {
        sqlx::query_scalar(SQL)
            .bind(space.as_str())
            .fetch_optional(&mut **conn)
            .await
    })
    .map_err(sql_error)?;
    u64::try_from(value.unwrap_or(0)).map_err(|_| invalid(ValidationReason::InvalidState))
}

fn authorize_job_write_for_export(
    auth: &EngineAuthContext,
    space: &crate::SpaceRecord,
) -> Result<(), PortError> {
    super::authorize_job_write_on_space(auth, &space.space, None)?;
    Ok(())
}

fn digest(bytes: Vec<u8>) -> Result<ContentDigest, PortError> {
    Ok(ContentDigest::from_bytes(
        bytes
            .try_into()
            .map_err(|_| invalid(ValidationReason::InvalidDigest))?,
    ))
}

fn unsigned(value: i64) -> Result<u64, PortError> {
    u64::try_from(value).map_err(|_| invalid(ValidationReason::InvalidState))
}

fn sql_error(err: sqlx::Error) -> PortError {
    crate::runtime::pg_read_error("capture_archive_export", err)
}

fn invalid(reason: ValidationReason) -> PortError {
    DomainError::validation(reason).into()
}
