use super::{
    authority::next,
    lifecycle::{PendingLifecycle, ResultOperation},
    provisioning::{PendingSpace, personal_space_operation_id},
    spaces::CreatedSpace,
};
use crate::{
    error::invalid,
    store::{
        Transaction,
        statements::rows,
        target::{ControlCommandsRow, TargetRecord},
        values::closed_json,
    },
};
use notarium_core::{
    DomainError,
    error::{PortError, ValidationReason},
    ids::*,
    ports::AccountInfo,
    receipt::AccountCommandIdentity,
};
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SavedResult<T> {
    pub value: T,
    pub events: Vec<RequestId>,
}

pub(crate) fn validate_command_operation_ref(
    row: &ControlCommandsRow,
    payload: Option<&str>,
) -> Result<(), PortError> {
    let invalid_state = || invalid(ValidationReason::InvalidState);
    let result = || row.safe_result.as_deref().ok_or_else(invalid_state);
    let operation = match row.target.as_str() {
        "create-space" => {
            let saved = closed_json::<SavedResult<CreatedSpace>>(result()?)?;
            if !saved.events.is_empty() {
                return Err(invalid_state());
            }
            if let Some(payload) = payload {
                closed_json::<PendingSpace>(payload)?.check_command(
                    row,
                    &saved.value.space,
                    None,
                )?;
            }
            Some(saved.value.operation)
        }
        "change-space-lifecycle" => {
            let saved = closed_json::<SavedResult<ResultOperation>>(result()?)?;
            if let Some(payload) = payload {
                closed_json::<PendingLifecycle>(payload)?.check_command(row, &saved.events)?;
            }
            Some(saved.value.operation)
        }
        "create-account" => {
            let saved = closed_json::<SavedResult<AccountInfo>>(result()?)?;
            let account = saved.value;
            if !saved.events.is_empty()
                || account.revision != ControlRevision::ZERO
                || account.is_admin
                || account.disabled
            {
                return Err(invalid_state());
            }
            let space = account.personal_space.as_ref().ok_or_else(invalid_state)?;
            if let Some(payload) = payload {
                closed_json::<PendingSpace>(payload)?.check_command(
                    row,
                    space,
                    Some(&account.id),
                )?;
            }
            Some(personal_space_operation_id(&account.id, space))
        }
        "create-schedule" | "update-schedule" | "delete-schedule" => {
            row.check_schedule_receipt(result()?)?;
            None
        }
        _ if row.operation_id.is_none() => return Ok(()),
        _ => return Err(invalid_state()),
    };
    if row.operation_id.as_deref() != operation.as_ref().map(RequestId::as_str)
        || row.state != "committed"
        || row.owner != row.actor
        || CommandKey::parse(&row.command_key).is_err()
        || row.result_revision != Some(next(row.expected)?)
    {
        return Err(invalid_state());
    }
    Ok(())
}

pub(super) struct Command {
    pub identity: AccountCommandIdentity,
    pub operation: &'static str,
    hash: Vec<u8>,
}
impl Command {
    /// The persisted fingerprint binds both the supplied digest and the actual
    /// normalized non-secret payload. A dishonest digest cannot hide key reuse.
    pub fn new(
        identity: AccountCommandIdentity,
        operation: &'static str,
        payload: impl Serialize,
    ) -> Result<Self, PortError> {
        Self::new_with_limit(identity, operation, payload, 65536)
    }
    pub fn new_with_limit(
        identity: AccountCommandIdentity,
        operation: &'static str,
        payload: impl Serialize,
        max_bytes: usize,
    ) -> Result<Self, PortError> {
        let bytes = serde_json::to_vec(&(1, operation, identity.hash, identity.expected, payload))
            .map_err(|_| invalid(ValidationReason::InvalidQuery))?;
        if bytes.len() > max_bytes {
            return Err(invalid(ValidationReason::InvalidLimit));
        }
        Ok(Self {
            identity,
            operation,
            hash: blake3::hash(&bytes).as_bytes().to_vec(),
        })
    }
    pub fn require(&self, actor: &PrincipalId, owner: &PrincipalId) -> Result<(), PortError> {
        if &self.identity.actor != actor || &self.identity.owner != owner {
            return Err(DomainError::AccessDenied.into());
        }
        Ok(())
    }
    pub(super) fn matches(&self, row: &ControlCommandsRow) -> bool {
        row.owner == self.identity.owner.as_str()
            && row.actor == self.identity.actor.as_str()
            && row.command_key == self.identity.key.as_str()
            && row.request_hash == self.hash
            && row.target == self.operation
            && row.expected == self.identity.expected.get() as i64
    }

    pub async fn replay<T: serde::de::DeserializeOwned>(
        &self,
        tx: &mut Transaction,
    ) -> Result<Option<(ControlRevision, SavedResult<T>)>, PortError> {
        let row = rows!(tx,ControlCommandsRow,fetch_optional,
            "SELECT * FROM control_commands WHERE owner=$1 AND actor=$2 AND command_key=$3",
            "SELECT * FROM v1_control.control_commands WHERE owner=$1 AND actor=$2 AND command_key=$3";self.identity.owner.as_str(),self.identity.actor.as_str(),self.identity.key.as_str())?;
        row.map(|row| {
            if !self.matches(&row) {
                return Err(DomainError::IdempotencyKeyReused.into());
            }
            validate_command_operation_ref(&row, None)?;
            let result = serde_json::from_str(
                row.safe_result
                    .as_deref()
                    .ok_or_else(|| invalid(ValidationReason::InvalidState))?,
            )
            .map_err(|_| invalid(ValidationReason::InvalidState))?;
            let revision = ControlRevision::new(
                row.result_revision
                    .ok_or_else(|| invalid(ValidationReason::InvalidState))? as u64,
            )?;
            Ok((revision, result))
        })
        .transpose()
    }
    pub async fn save<T: Serialize>(
        &self,
        tx: &mut Transaction,
        revision: ControlRevision,
        result: &SavedResult<T>,
        now: i64,
    ) -> Result<(), PortError> {
        self.save_with_operation(tx, revision, result, None, now)
            .await
    }
    pub async fn save_with_operation<T: Serialize>(
        &self,
        tx: &mut Transaction,
        revision: ControlRevision,
        result: &SavedResult<T>,
        operation_id: Option<&RequestId>,
        now: i64,
    ) -> Result<(), PortError> {
        let value =
            serde_json::to_string(result).map_err(|_| invalid(ValidationReason::InvalidState))?;
        if value.len() > 65536 {
            return Err(invalid(ValidationReason::InvalidLimit));
        }
        let record = TargetRecord::from(ControlCommandsRow {
            owner: self.identity.owner.to_string(),
            actor: self.identity.actor.to_string(),
            command_key: self.identity.key.to_string(),
            request_hash: self.hash.clone(),
            target: self.operation.into(),
            expected: self.identity.expected.get() as i64,
            result_revision: Some(revision.get() as i64),
            state: "committed".into(),
            safe_result: Some(value),
            operation_id: operation_id.map(ToString::to_string),
            expires_at: now
                .checked_add(30 * 24 * 60 * 60 * 1000)
                .ok_or_else(|| invalid(ValidationReason::InvalidTimestamp))?,
        });
        record.validate()?;
        record.insert(tx).await
    }
}
