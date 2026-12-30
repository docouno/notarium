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
    ports::{control::*, telemetry::TelemetrySettings, *},
    receipt::AccountCommandIdentity,
};
use serde::{Deserialize, Serialize};

pub(crate) fn command_revocation_event_id(
    owner: &str,
    actor: &str,
    command_key: &str,
    request_hash: &[u8],
    target: &str,
    index: usize,
) -> RequestId {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"notarium:command-revocation-event:v1:");
    hasher.update(&(target.len() as u64).to_be_bytes());
    hasher.update(target.as_bytes());
    hasher.update(&(owner.len() as u64).to_be_bytes());
    hasher.update(owner.as_bytes());
    hasher.update(&(actor.len() as u64).to_be_bytes());
    hasher.update(actor.as_bytes());
    hasher.update(&(command_key.len() as u64).to_be_bytes());
    hasher.update(command_key.as_bytes());
    hasher.update(&(request_hash.len() as u64).to_be_bytes());
    hasher.update(request_hash);
    hasher.update(&(index as u64).to_be_bytes());
    let digest = hasher.finalize();
    let mut bytes = [0u8; 16];
    bytes.copy_from_slice(&digest.as_bytes()[..16]);
    RequestId::from_bytes(bytes)
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields, bound(deserialize = "T: Deserialize<'de>"))]
pub(super) struct SavedResult<T> {
    #[serde(deserialize_with = "notarium_core::ports::control::deserialize_required")]
    pub value: T,
    pub events: Vec<RequestId>,
}

// A command and its operation need not be adjacent in a backup. Compare the
// same typed fields directly during import and by digest across backup pages.
#[derive(PartialEq, Serialize)]
pub(super) enum CommandBinding {
    Shared(CommandRequest, SpaceId),
    Lifecycle(CommandRequest, i64, Vec<RequestId>),
    Personal(PrincipalId, SpaceId),
}

impl CommandBinding {
    pub(super) fn digest(&self, operation: &str) -> Result<ContentDigest, PortError> {
        let mut hash = blake3::Hasher::new();
        serde_json::to_writer(&mut hash, &(operation, self))
            .map_err(|_| invalid(ValidationReason::InvalidState))?;
        Ok(ContentDigest::from_bytes(*hash.finalize().as_bytes()))
    }
}

#[derive(PartialEq, Serialize)]
pub(super) struct CommandRequest {
    owner: PrincipalId,
    actor: PrincipalId,
    key: CommandKey,
    hash: [u8; 32],
    expected: ControlRevision,
}

impl From<Command> for CommandRequest {
    fn from(command: Command) -> Self {
        Self {
            owner: command.identity.owner,
            actor: command.identity.actor,
            key: command.identity.key,
            hash: command.hash,
            expected: command.identity.expected,
        }
    }
}

struct OperationCommand<'a> {
    owner: &'a str,
    actor: &'a str,
    command_key: &'a str,
    request_hash: &'a [u8],
    target: &'a str,
    expected: i64,
    result_revision: Option<i64>,
    state: &'a str,
    safe_result: Option<&'a str>,
    operation_id: Option<&'a str>,
}

impl OperationCommand<'_> {
    fn committed(&self) -> Result<(CommandKey, i64), PortError> {
        if self.expected < 0 || self.request_hash.len() != 32 {
            return Err(invalid(ValidationReason::InvalidState));
        }
        let revision = next(self.expected)?;
        if self.state != "committed"
            || self.owner != self.actor
            || self.result_revision != Some(revision)
        {
            return Err(invalid(ValidationReason::InvalidState));
        }
        let key = CommandKey::parse(self.command_key)
            .map_err(|_| invalid(ValidationReason::InvalidState))?;
        Ok((key, revision))
    }

    fn binding(&self) -> Result<Option<(RequestId, CommandBinding)>, PortError> {
        let invalid_state = || invalid(ValidationReason::InvalidState);
        if self.operation_id.is_none() {
            return match self.target {
                "create-space" | "change-space-lifecycle" | "create-account" => {
                    Err(invalid_state())
                }
                _ => Ok(None),
            };
        }
        let (key, revision) = self.committed()?;
        let result = self.safe_result.ok_or_else(invalid_state)?;
        let request = || -> Result<CommandRequest, PortError> {
            Ok(CommandRequest {
                owner: PrincipalId::parse(self.owner)?,
                actor: PrincipalId::parse(self.actor)?,
                key,
                hash: self.request_hash.try_into().map_err(|_| invalid_state())?,
                expected: ControlRevision::new(self.expected as u64)?,
            })
        };
        let (operation, binding) = match self.target {
            "create-space" => {
                let saved = closed_json::<SavedResult<CreatedSpace>>(result)?;
                if !saved.events.is_empty() {
                    return Err(invalid_state());
                }
                (
                    saved.value.operation,
                    CommandBinding::Shared(request()?, saved.value.space),
                )
            }
            "change-space-lifecycle" => {
                let saved = closed_json::<SavedResult<ResultOperation>>(result)?;
                let expected_event = command_revocation_event_id(
                    self.owner,
                    self.actor,
                    self.command_key,
                    self.request_hash,
                    self.target,
                    0,
                );
                if saved.events.as_slice() != [expected_event] {
                    return Err(invalid_state());
                }
                (
                    saved.value.operation,
                    CommandBinding::Lifecycle(request()?, revision, saved.events),
                )
            }
            "create-account" => {
                let saved = closed_json::<SavedResult<AccountInfo>>(result)?;
                let account = saved.value;
                if !saved.events.is_empty()
                    || account.revision != ControlRevision::ZERO
                    || account.is_admin
                    || account.disabled
                {
                    return Err(invalid_state());
                }
                // The command belongs to the admin, but provisioning uses the
                // new account's deterministic Personal Space identity.
                let space = account.personal_space.ok_or_else(invalid_state)?;
                (
                    personal_space_operation_id(&account.id, &space),
                    CommandBinding::Personal(account.id, space),
                )
            }
            _ => return Err(invalid_state()),
        };
        if self.operation_id != Some(operation.as_str()) {
            return Err(invalid_state());
        }
        Ok(Some((operation, binding)))
    }
}

impl TargetRecord {
    /// Compare a retained command with the operation of the same ID. Commands
    /// without a Space operation do not participate in this check.
    pub fn backup_command_binding(&self) -> Result<Option<ContentDigest>, PortError> {
        let Self::ControlCommands {
            owner,
            actor,
            command_key,
            request_hash,
            target,
            expected,
            result_revision,
            state,
            safe_result,
            operation_id,
            ..
        } = self
        else {
            return Err(invalid(ValidationReason::InvalidState));
        };
        let command = OperationCommand {
            owner,
            actor,
            command_key,
            request_hash,
            target,
            expected: *expected,
            result_revision: *result_revision,
            state,
            safe_result: safe_result.as_deref(),
            operation_id: operation_id.as_deref(),
        };
        command
            .binding()?
            .map(|(id, binding)| binding.digest(id.as_str()))
            .transpose()
    }
}

pub(crate) fn validate_command_operation_ref(
    row: &ControlCommandsRow,
    payload: Option<&str>,
) -> Result<(), PortError> {
    let invalid_state = || invalid(ValidationReason::InvalidState);
    let reference = OperationCommand {
        owner: &row.owner,
        actor: &row.actor,
        command_key: &row.command_key,
        request_hash: &row.request_hash,
        target: &row.target,
        expected: row.expected,
        result_revision: row.result_revision,
        state: &row.state,
        safe_result: row.safe_result.as_deref(),
        operation_id: row.operation_id.as_deref(),
    };
    if matches!(
        reference.target,
        "create-schedule" | "update-schedule" | "delete-schedule"
    ) {
        if reference.operation_id.is_some() {
            return Err(invalid_state());
        }
        row.check_schedule_receipt(reference.safe_result.ok_or_else(invalid_state)?)?;
        reference.committed()?;
        return Ok(());
    }
    let Some((_, command)) = reference.binding()? else {
        let result_revision = reference.result_revision.ok_or_else(invalid_state)?;
        if reference.state != "committed"
            || row.expected < 0
            || result_revision < 0
            || row.request_hash.len() != 32
        {
            return Err(invalid_state());
        }
        let _ = PrincipalId::parse(&row.actor).map_err(|_| invalid_state())?;
        let _ = CommandKey::parse(&row.command_key).map_err(|_| invalid_state())?;
        let result = reference.safe_result.ok_or_else(invalid_state)?;
        let expected_event = |idx: usize| {
            command_revocation_event_id(
                &row.owner,
                &row.actor,
                &row.command_key,
                &row.request_hash,
                reference.target,
                idx,
            )
        };
        match reference.target {
            "set-account-disabled" => {
                let saved = closed_json::<SavedResult<AccountInfo>>(result)?;
                let changed = result_revision != row.expected;
                let events_match = if changed {
                    if saved.value.disabled {
                        saved.events.as_slice() == [expected_event(0)]
                    } else {
                        !saved.events.is_empty()
                            && saved
                                .events
                                .iter()
                                .enumerate()
                                .all(|(idx, event)| *event == expected_event(idx))
                    }
                } else {
                    saved.events.is_empty()
                };
                if row.owner == row.actor
                    || saved.value.id.as_str() != row.owner
                    || saved.value.revision.get() as i64 != result_revision
                    || (changed && result_revision != next(row.expected)?)
                    || !events_match
                {
                    return Err(invalid_state());
                }
            }
            "update-episode" => {
                let saved = closed_json::<SavedResult<EpisodeId>>(result)?;
                if row.owner != row.actor || result_revision < 1 || !saved.events.is_empty() {
                    return Err(invalid_state());
                }
            }
            "start-episode" => {
                let saved = closed_json::<SavedResult<super::episodes::Started>>(result)?;
                if row.owner != row.actor || result_revision < 1 || !saved.events.is_empty() {
                    return Err(invalid_state());
                }
            }
            "put-context-set" => {
                if row.owner != row.actor || result_revision != next(row.expected)? {
                    return Err(invalid_state());
                }
                let saved = closed_json::<
                    SavedResult<super::context_state::sets::SavedContextSetMeta>,
                >(result)?;
                if saved.value.revision == ControlRevision::ZERO || !saved.events.is_empty() {
                    return Err(invalid_state());
                }
            }
            "set-context-attachment" | "set-context-pin" | "set-context-order" => {
                if row.owner != row.actor || result_revision != next(row.expected)? {
                    return Err(invalid_state());
                }
                let saved = closed_json::<SavedResult<ContextScopeInfo>>(result)?;
                if saved.value.revision == ControlRevision::ZERO || !saved.events.is_empty() {
                    return Err(invalid_state());
                }
            }
            "change-membership" => {
                if row.owner != row.actor || result_revision != next(row.expected)? {
                    return Err(invalid_state());
                }
                let saved = closed_json::<SavedResult<MembershipResult>>(result)?;
                if saved.events.as_slice() != [expected_event(0)] {
                    return Err(invalid_state());
                }
            }
            "telemetry-settings" => {
                let saved = closed_json::<SavedResult<TelemetrySettings>>(result)?;
                if row.owner != row.actor
                    || result_revision != next(row.expected)?
                    || saved.value.revision == ControlRevision::ZERO
                    || !super::telemetry::valid_retention(&saved.value)
                    || !saved.events.is_empty()
                {
                    return Err(invalid_state());
                }
            }
            "set-ability-mute" => {
                let valid_rev = if row.expected == 0 {
                    result_revision >= 1
                } else {
                    result_revision == next(row.expected)?
                };
                if row.owner != row.actor || !valid_rev {
                    return Err(invalid_state());
                }
                let saved = closed_json::<SavedResult<SetAbilityMute>>(result)?;
                if let AbilityIdentity::System { name } = &saved.value.ability
                    && !AbilityIdentity::validate_system_name(name)
                {
                    return Err(invalid_state());
                }
                if let Some(expected) = &saved.value.expected {
                    validate_ability_identity_scope(&saved.value.ability, &expected.scope)?;
                }
                if !saved.events.is_empty() {
                    return Err(invalid_state());
                }
            }
            "bind-oidc" => {
                let saved = closed_json::<SavedResult<OidcIdentity>>(result)?;
                let valid_rev =
                    result_revision == row.expected || result_revision == next(row.expected)?;
                if saved.value.account.as_str() != row.owner
                    || !valid_rev
                    || !saved.events.is_empty()
                {
                    return Err(invalid_state());
                }
            }
            "link-oidc" => {
                let saved = closed_json::<SavedResult<OidcIdentity>>(result)?;
                let valid_rev =
                    result_revision == row.expected || result_revision == next(row.expected)?;
                if row.owner != row.actor
                    || saved.value.account.as_str() != row.owner
                    || !valid_rev
                    || !saved.events.is_empty()
                {
                    return Err(invalid_state());
                }
            }
            "create-provider-credential" => {
                if row.owner != row.actor || result_revision != next(row.expected)? {
                    return Err(invalid_state());
                }
                let saved = closed_json::<SavedResult<ProviderCredentialInfo>>(result)?;
                if saved.value.revision != ControlRevision::ZERO
                    || saved.value.consent_epoch != 1
                    || !saved.events.is_empty()
                {
                    return Err(invalid_state());
                }
            }
            "update-provider-credential" => {
                if row.owner != row.actor || result_revision != next(row.expected)? {
                    return Err(invalid_state());
                }
                let saved = closed_json::<SavedResult<ProviderCredentialInfo>>(result)?;
                if saved.value.revision == ControlRevision::ZERO
                    || saved.value.consent_epoch == 0
                    || saved.events.as_slice() != [expected_event(0)]
                {
                    return Err(invalid_state());
                }
            }
            "create-provider-resource" => {
                if row.owner != row.actor || result_revision != next(row.expected)? {
                    return Err(invalid_state());
                }
                let saved = closed_json::<SavedResult<ProviderResourceInfo>>(result)?;
                if saved.value.owner.as_str() != row.owner
                    || saved.value.revision != ControlRevision::ZERO
                    || saved.value.consent_epoch != 1
                    || !saved.events.is_empty()
                {
                    return Err(invalid_state());
                }
            }
            "update-provider-resource" => {
                if row.owner != row.actor || result_revision != next(row.expected)? {
                    return Err(invalid_state());
                }
                let saved = closed_json::<SavedResult<ProviderResourceInfo>>(result)?;
                if saved.value.owner.as_str() != row.owner
                    || saved.value.revision == ControlRevision::ZERO
                    || saved.value.consent_epoch == 0
                    || saved.events.as_slice() != [expected_event(0)]
                {
                    return Err(invalid_state());
                }
            }
            "put-provider-model" => {
                if row.owner != row.actor || result_revision != next(row.expected)? {
                    return Err(invalid_state());
                }
                let saved = closed_json::<SavedResult<ProviderModelInfo>>(result)?;
                if saved.events.as_slice() != [expected_event(0)] {
                    return Err(invalid_state());
                }
            }
            "request-provider-attachment" => {
                if row.owner != row.actor || result_revision != next(row.expected)? {
                    return Err(invalid_state());
                }
                let saved = closed_json::<SavedResult<ProviderAttachmentInfo>>(result)?;
                let state_ok = match &saved.value.target {
                    ProviderAttachmentTarget::Personal { owner, .. } => {
                        saved.value.state == ProviderAttachmentState::Approved
                            && owner.as_str() == row.owner
                    }
                    ProviderAttachmentTarget::Space(_) | ProviderAttachmentTarget::Project(_) => {
                        saved.value.state == ProviderAttachmentState::Pending
                    }
                };
                let disclosure_ok = !saved.value.disclosure.classes.is_empty()
                    && !saved
                        .value
                        .disclosure
                        .classes
                        .contains(&notarium_core::classes::DocClass::EncryptedNote);
                let epochs_ok = saved.value.resource_consent_epoch >= 1
                    && saved
                        .value
                        .credential_consent_epoch
                        .is_none_or(|epoch| epoch >= 1);
                let valid_events = match &saved.value.target {
                    ProviderAttachmentTarget::Personal { .. } => {
                        saved.events.as_slice() == [expected_event(0)]
                            || saved.events.as_slice() == [expected_event(0), expected_event(1)]
                    }
                    ProviderAttachmentTarget::Space(_) | ProviderAttachmentTarget::Project(_) => {
                        saved.events.as_slice() == [expected_event(0)]
                    }
                };
                if !state_ok || !disclosure_ok || !epochs_ok || !valid_events {
                    return Err(invalid_state());
                }
            }
            "approve-provider-attachment" => {
                if row.owner != row.actor || result_revision != next(row.expected)? {
                    return Err(invalid_state());
                }
                let saved = closed_json::<SavedResult<ProviderAttachmentInfo>>(result)?;
                let personal_owner_ok = match &saved.value.target {
                    ProviderAttachmentTarget::Personal { owner, .. } => owner.as_str() == row.owner,
                    ProviderAttachmentTarget::Space(_) | ProviderAttachmentTarget::Project(_) => {
                        true
                    }
                };
                let disclosure_ok = !saved.value.disclosure.classes.is_empty()
                    && !saved
                        .value
                        .disclosure
                        .classes
                        .contains(&notarium_core::classes::DocClass::EncryptedNote);
                let epochs_ok = saved.value.resource_consent_epoch >= 1
                    && saved
                        .value
                        .credential_consent_epoch
                        .is_none_or(|epoch| epoch >= 1);
                let valid_events = saved.events.as_slice() == [expected_event(0)]
                    || saved.events.as_slice() == [expected_event(0), expected_event(1)];
                if saved.value.state != ProviderAttachmentState::Approved
                    || saved.value.revision == ControlRevision::ZERO
                    || !personal_owner_ok
                    || !disclosure_ok
                    || !epochs_ok
                    || !valid_events
                {
                    return Err(invalid_state());
                }
            }
            "revoke-provider-attachment" => {
                if row.owner != row.actor || result_revision != next(row.expected)? {
                    return Err(invalid_state());
                }
                let saved = closed_json::<
                    SavedResult<super::provider::attachments::RevokedAttachmentReplay>,
                >(result)?;
                let personal_owner_ok = match &saved.value.target {
                    ProviderAttachmentTarget::Personal { owner, .. } => {
                        row.owner == saved.value.resource_owner.as_str()
                            || row.owner == owner.as_str()
                    }
                    ProviderAttachmentTarget::Space(_) | ProviderAttachmentTarget::Project(_) => {
                        true
                    }
                };
                if !personal_owner_ok || saved.events.as_slice() != [expected_event(0)] {
                    return Err(invalid_state());
                }
            }
            "set-provider-preference" => {
                if row.owner != row.actor || result_revision != next(row.expected)? {
                    return Err(invalid_state());
                }
                let saved = closed_json::<SavedResult<SetProviderPreference>>(result)?;
                let valid_events = match saved.value.kind {
                    PreferenceModelKind::Completion => saved.events.is_empty(),
                    PreferenceModelKind::Embedding => {
                        saved.events.is_empty() || saved.events.as_slice() == [expected_event(0)]
                    }
                };
                if !valid_events {
                    return Err(invalid_state());
                }
            }
            "delete-provider-credential" | "delete-provider-resource" | "delete-provider-model" => {
                if row.owner != row.actor || result_revision != next(row.expected)? {
                    return Err(invalid_state());
                }
                let saved = closed_json::<SavedResult<()>>(result)?;
                if saved.events.as_slice() != [expected_event(0)] {
                    return Err(invalid_state());
                }
            }
            "revoke-pat" => {
                let saved = closed_json::<SavedResult<()>>(result)?;
                let valid = if result_revision == row.expected {
                    saved.events.is_empty()
                } else if result_revision == next(row.expected)? {
                    saved.events.as_slice() == [expected_event(0)]
                } else {
                    false
                };
                if !valid {
                    return Err(invalid_state());
                }
            }
            "revoke-oauth-grant" => {
                if row.owner != row.actor {
                    return Err(invalid_state());
                }
                let saved = closed_json::<SavedResult<()>>(result)?;
                let valid = if result_revision == row.expected {
                    saved.events.is_empty()
                } else if result_revision == next(row.expected)? {
                    saved.events.as_slice() == [expected_event(0)]
                } else {
                    false
                };
                if !valid {
                    return Err(invalid_state());
                }
            }
            "delete-context-set" | "set-favorite" => {
                if row.owner != row.actor || result_revision != next(row.expected)? {
                    return Err(invalid_state());
                }
                let saved = closed_json::<SavedResult<()>>(result)?;
                if !saved.events.is_empty() {
                    return Err(invalid_state());
                }
            }
            "unlink-oidc" => {
                if result_revision != next(row.expected)? {
                    return Err(invalid_state());
                }
                let saved = closed_json::<SavedResult<()>>(result)?;
                if !saved.events.is_empty() {
                    return Err(invalid_state());
                }
            }
            _ => return Err(invalid_state()),
        }
        return Ok(());
    };
    if let Some(payload) = payload {
        let operation = match row.target.as_str() {
            "change-space-lifecycle" => {
                Some(closed_json::<PendingLifecycle>(payload)?.command_binding()?)
            }
            _ => closed_json::<PendingSpace>(payload)?.command_binding()?,
        };
        if operation != Some(command) {
            return Err(invalid_state());
        }
    }
    Ok(())
}

pub(super) struct Command {
    pub identity: AccountCommandIdentity,
    pub operation: &'static str,
    pub(super) hash: [u8; 32],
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
        CommandKey::parse(identity.key.as_str())?;
        let bytes = serde_json::to_vec(&(1, operation, identity.hash, identity.expected, payload))
            .map_err(|_| invalid(ValidationReason::InvalidQuery))?;
        if bytes.len() > max_bytes {
            return Err(invalid(ValidationReason::InvalidLimit));
        }
        Ok(Self {
            identity,
            operation,
            hash: *blake3::hash(&bytes).as_bytes(),
        })
    }
    pub(super) fn revocation_event_id(&self, index: usize) -> RequestId {
        command_revocation_event_id(
            self.identity.owner.as_str(),
            self.identity.actor.as_str(),
            self.identity.key.as_str(),
            &self.hash,
            self.operation,
            index,
        )
    }
    pub fn require(&self, actor: &PrincipalId, owner: &PrincipalId) -> Result<(), PortError> {
        if &self.identity.actor != actor || &self.identity.owner != owner {
            return Err(DomainError::AccessDenied.into());
        }
        Ok(())
    }
    fn matches(&self, row: &ControlCommandsRow) -> bool {
        row.owner == self.identity.owner.as_str()
            && row.actor == self.identity.actor.as_str()
            && row.command_key == self.identity.key.as_str()
            && row.request_hash == self.hash
            && row.target == self.operation
            && row.expected == self.identity.expected.get() as i64
    }

    pub async fn replay<T: serde::de::DeserializeOwned + Serialize>(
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
            let result = closed_json::<SavedResult<T>>(
                row.safe_result
                    .as_deref()
                    .ok_or_else(|| invalid(ValidationReason::InvalidState))?,
            )?;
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
            request_hash: self.hash.to_vec(),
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
