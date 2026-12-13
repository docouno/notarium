use super::{
    AuthenticationMode, ControlService,
    authority::*,
    commands::{Command, CommandBinding, SavedResult},
    passwords::normalize_account,
    spaces::valid_space_name,
};
use crate::{
    auth::{password, token},
    error::{database, invalid, unavailable},
    store::{
        Transaction,
        lease::OperationBudget,
        statements::{execute, read_rows, rows},
        target::*,
        values::closed_json,
    },
};
use notarium_core::{
    auth::{Space, SpaceKind, SpaceLifecycle},
    error::{CommitEffect, PortError, ValidationReason},
    ids::*,
    model::HistoryScope,
    ports::{control::*, *},
    receipt::{AccountCommandIdentity, ChangeCursor},
};
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize)]
pub(super) struct SpaceReceipt(
    pub(super) Space,
    pub(super) HistoryScope,
    SpaceSeq,
    #[serde(default)] Option<String>,
);

impl SpaceReceipt {
    fn check_cut(&self, cursor: &ChangeCursor) -> Result<(), PortError> {
        if self.1.space_id != cursor.scope.space_id || self.2 > cursor.after {
            return Err(invalid(ValidationReason::InvalidCutoff));
        }
        Ok(())
    }
}

#[cfg(test)]
#[test]
fn old_space_receipts_decode_without_a_slug() {
    let id = SpaceId::from_bytes([1; 16]);
    let history = HistoryScope {
        space_id: id.clone(),
        incarnation: HistoryIncarnation::from_bytes([2; 16]),
    };
    let space = Space {
        id,
        kind: SpaceKind::Shared,
        lifecycle: SpaceLifecycle::Active,
    };
    let raw = serde_json::to_string(&(&space, &history, SpaceSeq::ZERO)).unwrap();
    let SpaceReceipt(stored_space, stored_history, last_seq, slug) =
        serde_json::from_str(&raw).unwrap();
    assert_eq!(stored_space, space);
    assert_eq!(stored_history, history);
    assert_eq!(last_seq, SpaceSeq::ZERO);
    assert!(slug.is_none());
}

pub(super) fn save_space_receipt(value: &CatalogSpace) -> Result<String, PortError> {
    serde_json::to_string(&SpaceReceipt(
        value.space.clone(),
        value.history.clone(),
        value.last_seq,
        Some(value.slug.clone()),
    ))
    .map_err(|_| invalid(ValidationReason::InvalidState))
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct PendingSpace {
    version: u8,
    owner: PrincipalId,
    actor: PrincipalId,
    key: CommandKey,
    hash: ContentDigest,
    expected: ControlRevision,
    space: SpaceId,
    kind: SpaceKind,
    name: String,
}
impl ControlOperationsRow {
    pub(crate) fn validate_operation(&self) -> Result<(), PortError> {
        match self.kind.as_str() {
            "create-space" => self.decode_creation().map(|_| ()),
            "lifecycle" => self.decode_lifecycle().map(|_| ()),
            _ => Err(invalid(ValidationReason::InvalidState)),
        }
    }

    pub(crate) fn check_imported_space(
        &self,
        admission: &SpaceAdmissionRow,
        instance: bool,
        personal_owner: Option<&str>,
        pending_owner: Option<&str>,
    ) -> Result<(), PortError> {
        let kind = match (instance, personal_owner) {
            (true, None) => SpaceKind::Instance,
            (false, Some(_)) => SpaceKind::Personal,
            (false, None) => SpaceKind::Shared,
            (true, Some(_)) => return Err(invalid(ValidationReason::InvalidState)),
        };
        match self.kind.as_str() {
            "create-space" => {
                let (pending, _) = self.decode_creation()?;
                if pending.kind != kind
                    || personal_owner.is_some_and(|owner| owner != pending.owner.as_str())
                {
                    return Err(invalid(ValidationReason::InvalidState));
                }
                if self.state != "committed" {
                    let member = (kind != SpaceKind::Instance).then_some(pending.owner.as_str());
                    if pending_owner != member {
                        return Err(invalid(ValidationReason::InvalidState));
                    }
                    pending.check_admission(admission)?;
                }
                Ok(())
            }
            "lifecycle" => {
                let (pending, receipt) = self.decode_lifecycle()?;
                if receipt.is_some_and(|result| result.0.kind != kind) {
                    return Err(invalid(ValidationReason::InvalidState));
                }
                pending.check_space_kind(kind, personal_owner)?;
                // A retained receipt can precede a later transition.
                if self.state != "committed" {
                    pending.check_admission(admission)?;
                }
                Ok(())
            }
            _ => Err(invalid(ValidationReason::InvalidState)),
        }
    }

    pub(super) fn decode_operation<T: serde::de::DeserializeOwned + Serialize>(
        &self,
        kind: &str,
    ) -> Result<(T, Option<SpaceReceipt>), PortError> {
        let invalid_state = || invalid(ValidationReason::InvalidState);
        if self.kind != kind
            || self.command_key != self.operation_id
            || RequestId::parse(&self.operation_id).is_err()
            || self.payload_hash != blake3::hash(self.payload.as_bytes()).as_bytes()
        {
            return Err(invalid_state());
        }
        let payload = closed_json(&self.payload)?;
        let receipt = match self.canonical_receipt.as_deref() {
            None if self.state == "committed" => return Err(invalid_state()),
            None => None,
            Some(raw) => {
                // Older receipts are three-element tuples without a slug.
                let receipt = closed_json::<SpaceReceipt>(raw).or_else(|_| {
                    closed_json::<(Space, HistoryScope, SpaceSeq)>(raw)
                        .map(|(space, history, seq)| SpaceReceipt(space, history, seq, None))
                })?;
                Some(receipt)
            }
        };
        Ok((payload, receipt))
    }

    fn decode_creation(&self) -> Result<(PendingSpace, Option<SpaceReceipt>), PortError> {
        let (pending, receipt) = self.decode_operation::<PendingSpace>("create-space")?;
        if pending.version != 1
            || pending.space.as_str() != self.target_space
            || !pending.valid_origin()
            || operation_id(&pending.identity(), &pending.space).as_str() != self.operation_id
            || receipt
                .as_ref()
                .is_some_and(|result| !pending.matches_result(&result.0, &result.1))
        {
            return Err(invalid(ValidationReason::InvalidState));
        }
        Ok((pending, receipt))
    }

    pub(crate) fn restored_creation_receipt(
        &self,
        cursor: &ChangeCursor,
    ) -> Result<Option<String>, PortError> {
        let (_, Some(mut receipt)) = self.decode_creation()? else {
            return Err(invalid(ValidationReason::InvalidState));
        };
        receipt.check_cut(cursor)?;
        if receipt.1 == cursor.scope {
            return Ok(None);
        }
        // Keep the original creation result, including its sequence and optional slug.
        receipt.1.incarnation = cursor.scope.incarnation;
        serde_json::to_string(&receipt)
            .map(Some)
            .map_err(|_| invalid(ValidationReason::InvalidState))
    }
}

/// Immutable facts from a verified operation. Only a Personal Space binds
/// the historical owner to the current account. A command may have expired.
#[derive(Debug)]
pub struct BackupOperationLinks {
    /// Position of the matching Canonical Space in the verified cut.
    pub history_index: usize,
    pub kind: SpaceKind,
    pub owner: PrincipalId,
    pub command: Option<ContentDigest>,
}

impl TargetRecord {
    /// Validate one retained Control operation against the paired Canonical
    /// cut, ordered by Space ID. Backup cannot pin unfinished operations.
    pub fn verify_backup_operation(
        self,
        histories: &[ChangeCursor],
    ) -> Result<BackupOperationLinks, PortError> {
        let Self::ControlOperations {
            operation_id,
            command_key,
            kind,
            target_space,
            state,
            payload_hash,
            payload,
            canonical_receipt,
            next_action,
            updated_at,
        } = self
        else {
            return Err(invalid(ValidationReason::InvalidState));
        };
        let row = ControlOperationsRow {
            operation_id,
            command_key,
            kind,
            target_space,
            state,
            payload_hash,
            payload,
            canonical_receipt,
            next_action,
            updated_at,
        };
        if row.state != "committed" {
            return Err(invalid(ValidationReason::InvalidState));
        }
        let (receipt, owner, binding) = match row.kind.as_str() {
            "create-space" => {
                let (pending, receipt) = row.decode_creation()?;
                let binding = pending.command_binding()?;
                (receipt, pending.owner, binding)
            }
            "lifecycle" => {
                let (pending, receipt) = row.decode_lifecycle()?;
                let binding = pending.command_binding()?;
                (receipt, pending.owner, Some(binding))
            }
            _ => return Err(invalid(ValidationReason::InvalidState)),
        };
        let receipt = receipt.ok_or_else(|| invalid(ValidationReason::InvalidState))?;
        let index = histories
            .binary_search_by(|cursor| cursor.scope.space_id.cmp(&receipt.1.space_id))
            .map_err(|_| invalid(ValidationReason::InvalidCutoff))?;
        let cursor = &histories[index];
        // Lifecycle receipts stay bound to the command's original history
        // across restores. Only creation replay exposes the current history.
        if row.kind == "create-space" {
            cursor.scope.check(&receipt.1)?;
        }
        receipt.check_cut(cursor)?;
        Ok(BackupOperationLinks {
            history_index: index,
            kind: receipt.0.kind,
            owner,
            command: binding
                .map(|value| value.digest(&row.operation_id))
                .transpose()?,
        })
    }
}

impl PendingSpace {
    fn valid_origin(&self) -> bool {
        match self.kind {
            SpaceKind::Personal => {
                self.name == "Personal" && self.identity() == identity(&self.owner, &self.space)
            }
            SpaceKind::Instance => {
                self.name == "Instance"
                    && self.identity() == instance_identity(&self.owner, &self.space)
            }
            SpaceKind::Shared => self.actor == self.owner && valid_space_name(&self.name),
        }
    }

    fn check_admission(&self, admission: &SpaceAdmissionRow) -> Result<(), PortError> {
        if admission.space_id != self.space.as_str()
            || admission.state != "pending"
            || admission.revision != 0
            || admission.admission_epoch != 0
        {
            return Err(invalid(ValidationReason::InvalidState));
        }
        Ok(())
    }

    fn matches_result(&self, space: &Space, history: &HistoryScope) -> bool {
        space.id == self.space
            && history.space_id == self.space
            && space.kind == self.kind
            && space.lifecycle == SpaceLifecycle::Active
    }

    fn identity(&self) -> AccountCommandIdentity {
        AccountCommandIdentity {
            owner: self.owner.clone(),
            actor: self.actor.clone(),
            key: self.key.clone(),
            hash: self.hash,
            expected: self.expected,
        }
    }

    pub(super) fn command_binding(&self) -> Result<Option<CommandBinding>, PortError> {
        match self.kind {
            SpaceKind::Personal => {
                if self.identity() != identity(&self.owner, &self.space) {
                    return Err(invalid(ValidationReason::InvalidState));
                }
                Ok(Some(CommandBinding::Personal(
                    self.owner.clone(),
                    self.space.clone(),
                )))
            }
            SpaceKind::Shared => {
                let command = Command::new(
                    self.identity(),
                    "create-space",
                    (&self.space, self.kind, &self.name),
                )?;
                Ok(Some(CommandBinding::Shared(
                    command.into(),
                    self.space.clone(),
                )))
            }
            SpaceKind::Instance => Ok(None),
        }
    }
}

fn identity(user: &PrincipalId, space: &SpaceId) -> AccountCommandIdentity {
    let bytes = token::digest(format!("notarium:personal-space:v1:{user}:{space}").as_bytes());
    AccountCommandIdentity {
        owner: user.clone(),
        actor: user.clone(),
        key: CommandKey::from_bytes(bytes[..16].try_into().expect("digest prefix")),
        hash: ContentDigest::from_bytes(bytes),
        expected: ControlRevision::ZERO,
    }
}
fn instance_identity(user: &PrincipalId, space: &SpaceId) -> AccountCommandIdentity {
    let bytes = token::digest(format!("notarium:instance-space:v1:{user}:{space}").as_bytes());
    AccountCommandIdentity {
        owner: user.clone(),
        actor: user.clone(),
        key: CommandKey::from_bytes(bytes[..16].try_into().expect("digest prefix")),
        hash: ContentDigest::from_bytes(bytes),
        expected: ControlRevision::ZERO,
    }
}
pub(crate) fn personal_space_operation_id(user: &PrincipalId, space: &SpaceId) -> RequestId {
    operation_id(&identity(user, space), space)
}

// Shared Spaces can be created with the same client key after Control
// expires a command. An older operation may still be awaiting cleanup.
fn operation_id(identity: &AccountCommandIdentity, space: &SpaceId) -> RequestId {
    let bytes = token::digest(
        format!(
            "notarium:space-operation:v1:{}:{}:{}:{space}",
            identity.owner, identity.actor, identity.key
        )
        .as_bytes(),
    );
    RequestId::from_bytes(bytes[..16].try_into().expect("digest prefix"))
}

// The catalog keeps receipts beyond the lifetime of a client key. Use
// the durable operation for all attempts, including recovery after a crash.
pub(super) fn catalog_identity(
    id: &RequestId,
    mut identity: AccountCommandIdentity,
) -> AccountCommandIdentity {
    let digest = token::digest(format!("notarium:catalog-operation:v1:{id}").as_bytes());
    identity.key = CommandKey::from_bytes(digest[..16].try_into().expect("digest prefix"));
    identity
}

pub(super) async fn stage_instance(
    tx: &mut Transaction,
    current: &UsersRow,
    space: SpaceId,
    now: i64,
) -> Result<RequestId, PortError> {
    let owner = PrincipalId::parse(&current.user_id)?;
    let identity = instance_identity(&owner, &space);
    let id = operation_id(&identity, &space);
    let data = PendingSpace {
        version: 1,
        owner: identity.owner.clone(),
        actor: identity.actor,
        key: identity.key,
        hash: identity.hash,
        expected: identity.expected,
        space: space.clone(),
        kind: SpaceKind::Instance,
        name: "Instance".into(),
    };
    let payload =
        serde_json::to_string(&data).map_err(|_| invalid(ValidationReason::InvalidState))?;
    let rows = [
        TargetRecord::from(SpaceAdmissionRow {
            space_id: space.to_string(),
            state: "pending".into(),
            admission_epoch: 0,
            revision: 0,
        }),
        TargetRecord::from(InstanceSpaceRow {
            singleton: 1,
            space_id: space.to_string(),
        }),
        TargetRecord::from(ControlOperationsRow {
            operation_id: id.to_string(),
            command_key: id.to_string(),
            kind: "create-space".into(),
            target_space: space.to_string(),
            state: "pending".into(),
            payload_hash: blake3::hash(payload.as_bytes()).as_bytes().to_vec(),
            payload,
            canonical_receipt: None,
            next_action: "ensure-space".into(),
            updated_at: now,
        }),
    ];
    for record in rows {
        record.validate()?;
        record.insert_or_conflict(tx).await?;
    }
    Ok(id)
}
pub(super) async fn stage_personal(
    tx: &mut Transaction,
    current: &UsersRow,
    now: i64,
) -> Result<RequestId, PortError> {
    let owner = PrincipalId::parse(&current.user_id)?;
    let space = SpaceId::parse(
        current
            .personal_space_id
            .as_deref()
            .ok_or_else(|| invalid(ValidationReason::InvalidState))?,
    )?;
    stage_space(
        tx,
        identity(&owner, &space),
        CreateSpace {
            id: space,
            kind: SpaceKind::Personal,
            name: "Personal".into(),
        },
        now,
    )
    .await
}
pub(super) async fn stage_space(
    tx: &mut Transaction,
    identity: AccountCommandIdentity,
    space: CreateSpace,
    now: i64,
) -> Result<RequestId, PortError> {
    let id = operation_id(&identity, &space.id);
    let data = PendingSpace {
        version: 1,
        owner: identity.owner.clone(),
        actor: identity.actor,
        key: identity.key,
        hash: identity.hash,
        expected: identity.expected,
        space: space.id.clone(),
        kind: space.kind,
        name: space.name,
    };
    let payload =
        serde_json::to_string(&data).map_err(|_| invalid(ValidationReason::InvalidState))?;
    let rows = [
        TargetRecord::from(SpaceAdmissionRow {
            space_id: space.id.to_string(),
            state: "pending".into(),
            admission_epoch: 0,
            revision: 0,
        }),
        TargetRecord::from(SpaceMembersRow {
            space_id: space.id.to_string(),
            user_id: identity.owner.to_string(),
            role: "owner".into(),
            admission: "pending".into(),
            revision: 0,
            created_at: now,
        }),
        TargetRecord::from(ControlOperationsRow {
            operation_id: id.to_string(),
            command_key: id.to_string(),
            kind: "create-space".into(),
            target_space: space.id.to_string(),
            state: "pending".into(),
            payload_hash: blake3::hash(payload.as_bytes()).as_bytes().to_vec(),
            payload,
            canonical_receipt: None,
            next_action: "ensure-space".into(),
            updated_at: now,
        }),
    ];
    for record in rows {
        record.validate()?;
        record.insert_or_conflict(tx).await?;
    }
    Ok(id)
}
impl ControlService {
    pub(super) async fn load_space_receipt(
        &self,
        budget: &OperationBudget,
        request: &RequestId,
        receipt: Option<SpaceReceipt>,
    ) -> Result<CatalogSpace, PortError> {
        let SpaceReceipt(space, history, last_seq, slug) =
            receipt.ok_or_else(|| invalid(ValidationReason::InvalidState))?;
        let slug = match slug {
            Some(slug) => slug,
            None => {
                // Historical receipts predate Space slugs in this DTO.
                let current = budget
                    .run(
                        self.catalog
                            .space(budget.context(request.clone()), space.id.clone()),
                        CommitEffect::Unknown,
                    )
                    .await?;
                current.history.check(&history)?;
                current.slug
            }
        };
        Ok(CatalogSpace {
            space,
            slug,
            history,
            last_seq,
        })
    }
    pub(super) async fn resume_pending_spaces(
        &self,
        budget: &OperationBudget,
    ) -> Result<(), PortError> {
        loop {
            let pending=budget.run(async {read_rows!(&self.store.backend,ControlOperationsRow,fetch_optional,
                "SELECT * FROM control_operations WHERE state!='committed' AND kind='create-space' ORDER BY updated_at,operation_id LIMIT 1",
                "SELECT * FROM v1_control.control_operations WHERE state!='committed' AND kind='create-space' ORDER BY updated_at,operation_id LIMIT 1";)
            },CommitEffect::NotCommitted).await?;
            let Some(pending) = pending else {
                break;
            };
            self.finish_space_operation(budget, &RequestId::parse(&pending.operation_id)?)
                .await?;
        }
        // Idempotently provision the singleton Instance Space on upgraded
        // installations that already have an admin account but predate `instance_space`.
        let has_instance: Option<(String,)> = budget
            .run(
                async {
                    read_rows!(
                        &self.store.backend,
                        (String,),
                        fetch_optional,
                        "SELECT space_id FROM instance_space WHERE singleton=1",
                        "SELECT space_id FROM v1_control.instance_space WHERE singleton=1";
                    )
                },
                CommitEffect::NotCommitted,
            )
            .await?;
        if has_instance.is_some() {
            return Ok(());
        }
        let mut tx = self.store.write(budget.clone()).await?;
        let staged = budget
            .run(
                async {
                    if let Transaction::Postgres(inner) = tx.inner_mut() {
                        sqlx::query("SELECT pg_advisory_xact_lock($1)")
                            .bind(0x4e54_424f_4f54_i64)
                            .execute(&mut **inner)
                            .await
                            .map_err(database)?;
                    }
                    let existing: Option<(String,)> = rows!(
                        tx.inner_mut(),
                        (String,),
                        fetch_optional,
                        "SELECT space_id FROM instance_space WHERE singleton=1",
                        "SELECT space_id FROM v1_control.instance_space WHERE singleton=1";
                    )?;
                    if existing.is_some() {
                        return Ok(None);
                    }
                    let admin: Option<UsersRow> = rows!(
                        tx.inner_mut(),
                        UsersRow,
                        fetch_optional,
                        "SELECT * FROM users WHERE is_admin=1 ORDER BY created_at,user_id LIMIT 1",
                        "SELECT * FROM v1_control.users WHERE is_admin=1 ORDER BY created_at,user_id LIMIT 1";
                    )?;
                    let Some(admin) = admin else {
                        return Ok(None);
                    };
                    let space_id = SpaceId::from_bytes(token::random()?);
                    let now = self.clock.now_ms()?;
                    let op = stage_instance(tx.inner_mut(), &admin, space_id, now).await?;
                    Ok(Some(op))
                },
                CommitEffect::NotCommitted,
            )
            .await?;
        budget.commit_tx(tx).await?;
        if let Some(op) = staged {
            self.finish_space_operation(budget, &op).await?;
        }
        Ok(())
    }
    pub(super) async fn finish_space_operation(
        &self,
        budget: &OperationBudget,
        id: &RequestId,
    ) -> Result<CatalogSpace, PortError> {
        let work=async {
            let row=budget.run(async{read_rows!(&self.store.backend,ControlOperationsRow,fetch_one,
                "SELECT * FROM control_operations WHERE operation_id=$1","SELECT * FROM v1_control.control_operations WHERE operation_id=$1";id.as_str())
            },CommitEffect::Unknown).await?;
            let (pending, receipt) = row.decode_creation()?;
            if row.state=="committed" {
                return self.load_space_receipt(budget, id, receipt).await;
            }
            let identity = catalog_identity(id, pending.identity());
            let catalog=budget.run(self.catalog.ensure_space(budget.context(id.clone()),EnsureCatalogSpace{identity,owner:pending.owner.clone(),space:CreateSpace{id:pending.space.clone(),kind:pending.kind,name:pending.name.clone()}}),CommitEffect::Unknown).await?;
            if !pending.matches_result(&catalog.space, &catalog.history) {return Err(invalid(ValidationReason::InvalidState));}
            let receipt=save_space_receipt(&catalog)?;
            let mut tx=self.store.write(budget.clone()).await?;
            budget.run(async {
                // Recheck the durable operation after the external call. A
                // concurrent recovery may already have completed this phase.
                let current=rows!(tx.inner_mut(),ControlOperationsRow,fetch_one,"SELECT * FROM control_operations WHERE operation_id=$1","SELECT * FROM v1_control.control_operations WHERE operation_id=$1 FOR UPDATE";id.as_str())?;
                if current.payload_hash!=row.payload_hash {return Err(invalid(ValidationReason::InvalidState));}
                if current.state=="committed" {return Ok(());}
                let admission = super::spaces::admission(tx.inner_mut(), &pending.space, true).await?;
                pending.check_admission(&admission)?;
                execute!(tx.inner_mut(),"UPDATE space_admission SET state='active' WHERE space_id=$1","UPDATE v1_control.space_admission SET state='active' WHERE space_id=$1";pending.space.as_str())?;
                if pending.kind!=SpaceKind::Instance {
                    let activated = execute!(
                        tx.inner_mut(),
                        "UPDATE space_members SET admission='active' WHERE space_id=$1 AND user_id=$2 AND role='owner' AND admission='pending' AND revision=0",
                        "UPDATE v1_control.space_members SET admission='active' WHERE space_id=$1 AND user_id=$2 AND role='owner' AND admission='pending' AND revision=0";
                        pending.space.as_str(),pending.owner.as_str()
                    )?;
                    if activated != 1 {
                        return Err(invalid(ValidationReason::InvalidState));
                    }
                }
                let updated_at = current.updated_at.max(self.clock.now_ms()?);
                execute!(tx.inner_mut(),"UPDATE control_operations SET state='committed',canonical_receipt=$1,next_action='done',updated_at=$2 WHERE operation_id=$3","UPDATE v1_control.control_operations SET state='committed',canonical_receipt=$1,next_action='done',updated_at=$2 WHERE operation_id=$3";&receipt,updated_at,id.as_str())?;
                Ok(())
            },CommitEffect::Unknown).await?;
            budget.commit_tx(tx).await?;
            Ok(catalog)
        }.await;
        work.map_err(|_: PortError| {
            unavailable("control pending space operation", CommitEffect::Unknown)
        })
    }
    pub async fn bootstrap(
        &self,
        authorization: EmptyRootAuthorization,
        ctx: CallBudget,
        request: BootstrapAccount,
    ) -> Result<BootstrapAccountResult, PortError> {
        if authorization.installation() != &self.installation {
            return Err(access_denied());
        }
        let budget = OperationBudget::new(ctx);
        let (username, email, display_name) =
            normalize_account(request.username, request.email, request.display_name)?;
        let exists = budget
            .run(
                async {
                    read_rows!(&self.store.backend,(i64,),fetch_one,
            "SELECT count(*) FROM (SELECT 1 FROM users LIMIT 1) existing",
            "SELECT count(*) FROM (SELECT 1 FROM v1_control.users LIMIT 1) existing";)
                },
                CommitEffect::NotCommitted,
            )
            .await?
            .0;
        if exists != 0 {
            return Err(access_denied());
        }
        let (id, password_hash) = match &self.config.authentication {
            AuthenticationMode::Password => (
                PrincipalId::from_bytes(token::random()?),
                Some(
                    budget
                        .run(
                            password::hash(request.password.ok_or_else(denied)?),
                            CommitEffect::NotCommitted,
                        )
                        .await?,
                ),
            ),
            AuthenticationMode::TrustedNone { owner } => {
                if request.password.is_some() {
                    return Err(invalid(ValidationReason::InvalidState));
                }
                (owner.clone(), None)
            }
        };
        let mut tx = self.store.write(budget.clone()).await?;
        let (account,operation,instance_operation,auth_version,original_hash)=budget.run(async {
            if let Transaction::Postgres(inner)=tx.inner_mut() {
                sqlx::query("SELECT pg_advisory_xact_lock($1)").bind(0x4e54_424f_4f54_i64).execute(&mut **inner).await.map_err(database)?;
            }
            let count=rows!(tx.inner_mut(),(i64,),fetch_one,"SELECT count(*) FROM (SELECT 1 FROM users LIMIT 1) existing","SELECT count(*) FROM (SELECT 1 FROM v1_control.users LIMIT 1) existing";)?.0;
            if count!=0 {return Err(access_denied());}
            let row=UsersRow{user_id:id.to_string(),username,email,display_name,password_hash,is_admin:1,disabled_at:None,personal_space_id:Some(SpaceId::from_bytes(token::random()?).to_string()),revision:0,metadata_revision:0,auth_version:0,created_at:self.clock.now_ms()?};
            let record=TargetRecord::from(row.clone());
            record.validate()?;
            record.insert_or_conflict(tx.inner_mut()).await?;
            let operation=stage_personal(tx.inner_mut(),&row,row.created_at).await?;
            let instance_space_id=SpaceId::from_bytes(token::random()?);
            let instance_operation=stage_instance(tx.inner_mut(),&row,instance_space_id,row.created_at).await?;
            Ok((account_info(&row)?,operation,instance_operation,row.auth_version,row.password_hash))
        },CommitEffect::NotCommitted).await?;
        budget.commit_tx(tx).await?;
        self.finish_space_operation(&budget, &operation).await?;
        self.finish_space_operation(&budget, &instance_operation)
            .await?;
        let session = if matches!(self.config.authentication, AuthenticationMode::Password) {
            let work = async {
                let mut tx = self.store.write(budget.clone()).await?;
                let issued = budget
                    .run(
                        async {
                            let current = user(tx.inner_mut(), id.as_str()).await?;
                            if current.disabled_at.is_some()
                                || current.auth_version != auth_version
                                || current.password_hash != original_hash
                            {
                                return Err(denied());
                            }
                            mint_session(tx.inner_mut(), &current, self.clock.now_ms()?).await
                        },
                        CommitEffect::Unknown,
                    )
                    .await?;
                budget.commit_tx(tx).await?;
                Ok(issued)
            }
            .await;
            Some(work.map_err(|_: PortError| {
                unavailable("control bootstrap committed", CommitEffect::Unknown)
            })?)
        } else {
            None
        };
        let account = session
            .as_ref()
            .map(|session| session.account.clone())
            .unwrap_or(account);
        Ok(BootstrapAccountResult { account, session })
    }
    pub async fn create_account(
        &self,
        ctx: AccountContext,
        request: AccountMutation<NewAccount>,
    ) -> Result<ControlCommit<AccountInfo>, PortError> {
        let (username, email, display_name) = normalize_account(
            request.input.username,
            request.input.email,
            request.input.display_name,
        )?;
        let command = Command::new(
            request.identity,
            "create-account",
            (&username, &email, &display_name),
        )?;
        command.require(ctx.auth().principal(), ctx.auth().principal())?;
        let budget = OperationBudget::new(ctx.budget.clone());
        let mut tx = self.store.write(budget.clone()).await?;
        let (revision,saved)=budget.run(async {
            let (actor,_)=self.manager(tx.inner_mut(),ctx.auth(),ctx.auth().principal()).await?;
            if actor.is_admin!=1 {return Err(access_denied());}
            if let Some(replay)=command.replay::<AccountInfo>(tx.inner_mut()).await? {return Ok(replay);}
            expect_revision(&actor,command.identity.expected)?;
            let now=self.clock.now_ms()?;
            let row=UsersRow{user_id:PrincipalId::from_bytes(token::random()?).to_string(),username,email,display_name,password_hash:None,is_admin:0,disabled_at:None,personal_space_id:Some(SpaceId::from_bytes(token::random()?).to_string()),revision:0,metadata_revision:0,auth_version:0,created_at:now};
            let record=TargetRecord::from(row.clone());
            record.validate()?;
            record.insert_or_conflict(tx.inner_mut()).await?;
            let operation = stage_personal(tx.inner_mut(),&row,now).await?;
            let revision=next(actor.revision)?;
            execute!(tx.inner_mut(),"UPDATE users SET revision=$1 WHERE user_id=$2","UPDATE v1_control.users SET revision=$1 WHERE user_id=$2";revision,&actor.user_id)?;
            let revision=ControlRevision::new(revision as u64)?;
            let saved=SavedResult{value:account_info(&row)?,events:vec![]};
            command.save_with_operation(tx.inner_mut(),revision,&saved,Some(&operation),now).await?;
            Ok((revision,saved))
        },CommitEffect::NotCommitted).await?;
        budget.commit_tx(tx).await?;
        let space = saved
            .value
            .personal_space
            .as_ref()
            .ok_or_else(|| invalid(ValidationReason::InvalidState))?;
        self.finish_space_operation(
            &budget,
            &personal_space_operation_id(&saved.value.id, space),
        )
        .await?;
        Ok(ControlCommit {
            revision,
            value: saved.value,
        })
    }
}
