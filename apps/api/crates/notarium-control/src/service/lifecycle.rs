use super::{
    ControlService,
    authority::*,
    commands::{Command, CommandBinding, SavedResult},
    provisioning::{SpaceReceipt, catalog_identity, save_space_receipt},
    spaces::{admission, expect_space, require_owner_for_lifecycle},
};
use crate::{
    auth::token,
    error::{invalid, unavailable},
    store::{
        lease::OperationBudget,
        statements::{execute, read_rows, rows},
        target::*,
    },
};
use notarium_core::{
    auth::*,
    error::{CommitEffect, PortError, ValidationReason},
    ids::*,
    model::HistoryScope,
    ports::{control::*, *},
    receipt::AccountCommandIdentity,
};
use serde::{Deserialize, Serialize};
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct PendingLifecycle {
    version: u8,
    pub(super) owner: PrincipalId,
    key: CommandKey,
    hash: ContentDigest,
    expected: ControlRevision,
    scope: HistoryScope,
    lifecycle: SpaceLifecycle,
    revision: i64,
    epoch: i64,
    event: RequestId,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ResultOperation {
    pub(super) operation: RequestId,
}
fn lifecycle_digest(
    scope: &HistoryScope,
    lifecycle: SpaceLifecycle,
) -> Result<ContentDigest, PortError> {
    let payload = serde_json::to_vec(&(scope, lifecycle))
        .map_err(|_| invalid(ValidationReason::InvalidQuery))?;
    Ok(ContentDigest::from_bytes(
        *blake3::hash(&payload).as_bytes(),
    ))
}

fn allows_lifecycle(kind: SpaceKind, lifecycle: SpaceLifecycle) -> bool {
    // Instance has no owner membership to authorize a lifecycle transition.
    match kind {
        SpaceKind::Shared => lifecycle != SpaceLifecycle::Closing,
        SpaceKind::Personal => lifecycle == SpaceLifecycle::Active,
        SpaceKind::Instance => false,
    }
}

impl ControlOperationsRow {
    pub(super) fn decode_lifecycle(
        &self,
    ) -> Result<(PendingLifecycle, Option<SpaceReceipt>), PortError> {
        let (pending, receipt) = self.decode_operation::<PendingLifecycle>("lifecycle")?;
        if pending.version != 1
            || !pending.key.is_v1()
            || !pending.event.is_v1()
            || pending.scope.space_id.as_str() != self.target_space
            || pending.lifecycle == SpaceLifecycle::Closing
            || pending.revision != next(pending.expected.get() as i64)?
            || pending.epoch <= 0
            || pending.hash != lifecycle_digest(&pending.scope, pending.lifecycle)?
            || receipt
                .as_ref()
                .is_some_and(|result| !pending.matches_result(&result.0, &result.1))
        {
            return Err(invalid(ValidationReason::InvalidState));
        }
        let command = Command::new(
            pending.identity(),
            "change-space-lifecycle",
            (&pending.scope, pending.lifecycle),
        )?;
        if pending.event != command.revocation_event_id(0) {
            return Err(invalid(ValidationReason::InvalidState));
        }
        Ok((pending, receipt))
    }
}

impl PendingLifecycle {
    fn matches_result(&self, space: &Space, history: &HistoryScope) -> bool {
        history == &self.scope
            && space.id == self.scope.space_id
            && space.lifecycle == self.lifecycle
            && allows_lifecycle(space.kind, space.lifecycle)
    }

    pub(super) fn check_space_kind(
        &self,
        kind: SpaceKind,
        personal_owner: Option<&str>,
    ) -> Result<(), PortError> {
        if !allows_lifecycle(kind, self.lifecycle)
            || personal_owner.is_some_and(|owner| owner != self.owner.as_str())
        {
            return Err(invalid(ValidationReason::InvalidState));
        }
        Ok(())
    }

    pub(super) fn check_admission(&self, current: &SpaceAdmissionRow) -> Result<(), PortError> {
        if current.state != "closing"
            || current.revision != self.revision
            || current.admission_epoch != self.epoch
        {
            return Err(invalid(ValidationReason::InvalidState));
        }
        Ok(())
    }

    fn identity(&self) -> AccountCommandIdentity {
        AccountCommandIdentity {
            owner: self.owner.clone(),
            actor: self.owner.clone(),
            key: self.key.clone(),
            hash: self.hash,
            expected: self.expected,
        }
    }

    pub(super) fn command_binding(&self) -> Result<CommandBinding, PortError> {
        let command = Command::new(
            self.identity(),
            "change-space-lifecycle",
            (&self.scope, self.lifecycle),
        )?;
        Ok(CommandBinding::Lifecycle(
            command.into(),
            self.revision,
            vec![self.event.clone()],
        ))
    }
}

impl ControlService {
    pub async fn change_space_lifecycle(
        &self,
        ctx: SpaceContext,
        request: SpaceLifecycleChange,
    ) -> Result<ControlCommit<AccessibleSpace>, PortError> {
        if request.lifecycle == SpaceLifecycle::Closing {
            return Err(access_denied());
        }
        if ctx.auth().inactive_management_space().is_some() {
            ctx.auth()
                .authorize_inactive_space_lifecycle(&ctx.scope().space_id)?;
        } else {
            ctx.auth().authorize_human_management()?;
        }
        require_unpinned_project(ctx.auth())?;
        let digest = lifecycle_digest(ctx.scope(), request.lifecycle)?;
        let command = Command::new(
            AccountCommandIdentity {
                owner: ctx.auth().principal().clone(),
                actor: ctx.auth().principal().clone(),
                key: request.command,
                hash: digest,
                expected: request.expected,
            },
            "change-space-lifecycle",
            (ctx.scope(), request.lifecycle),
        )?;
        let budget = OperationBudget::new(ctx.budget.clone());
        let mut rtx = self.store.read(budget.clone()).await?;
        let observed = budget
            .run(
                async {
                    let actor = user_read(rtx.inner_mut(), ctx.auth().principal().as_str()).await?;
                    self.live_human(rtx.inner_mut(), ctx.auth(), &actor).await?;
                    let observed = admission(rtx.inner_mut(), &ctx.scope().space_id, false).await?;
                    if command
                        .replay::<ResultOperation>(rtx.inner_mut())
                        .await?
                        .is_none()
                    {
                        require_owner_for_lifecycle(
                            rtx.inner_mut(),
                            ctx.auth(),
                            &ctx.scope().space_id,
                            &observed.state,
                        )
                        .await?;
                    }
                    Ok(observed)
                },
                CommitEffect::NotCommitted,
            )
            .await?;
        budget.run(rtx.finish(), CommitEffect::NotCommitted).await?;
        let catalog = budget
            .run(
                self.catalog.space(
                    budget.context(ctx.budget.request.clone()),
                    ctx.scope().space_id.clone(),
                ),
                CommitEffect::NotCommitted,
            )
            .await?;
        ctx.check_current(&catalog.history)?;
        if catalog.space.id != ctx.scope().space_id {
            return Err(invalid(ValidationReason::InvalidState));
        }
        if !allows_lifecycle(catalog.space.kind, request.lifecycle) {
            return Err(access_denied());
        }
        let mut tx = self.store.write(budget.clone()).await?;
        let (revision,saved,enqueued,replayed)=budget.run(async {
            let actor=user(tx.inner_mut(),ctx.auth().principal().as_str()).await?;
            self.live_human(tx.inner_mut(),ctx.auth(),&actor).await?;
            if let Some((revision,saved))=command.replay::<ResultOperation>(tx.inner_mut()).await? {return Ok((revision,saved,Vec::new(),true));}
            let current=admission(tx.inner_mut(),&ctx.scope().space_id,true).await?;
            expect_space(&current,request.expected)?;
            require_owner_for_lifecycle(tx.inner_mut(),ctx.auth(),&ctx.scope().space_id,&current.state).await?;
            if current.admission_epoch!=observed.admission_epoch || !matches!(current.state.as_str(),"active"|"archived") {return Err(invalid(ValidationReason::InvalidState));}
            let now=self.clock.now_ms()?;
            let revision=next(current.revision)?;
            let epoch=next(current.admission_epoch)?;
            let event=super::outbox::enqueue_at(tx.inner_mut(),command.revocation_event_id(0),RevocationSelector::Space(ctx.scope().space_id.clone()),RevocationReason::SpaceClosed,epoch,now).await?;
            execute!(tx.inner_mut(),"UPDATE space_admission SET state='closing',revision=$1,admission_epoch=$2 WHERE space_id=$3","UPDATE v1_control.space_admission SET state='closing',revision=$1,admission_epoch=$2 WHERE space_id=$3";revision,epoch,ctx.scope().space_id.as_str())?;
            let id=RequestId::from_bytes(token::random()?);
            let pending=PendingLifecycle{version:1,owner:ctx.auth().principal().clone(),key:command.identity.key.clone(),hash:digest,expected:request.expected,scope:ctx.scope().clone(),lifecycle:request.lifecycle,revision,epoch,event:event.clone()};
            let payload=serde_json::to_string(&pending).map_err(|_|invalid(ValidationReason::InvalidState))?;
            let row=TargetRecord::from(ControlOperationsRow{operation_id:id.to_string(),command_key:id.to_string(),kind:"lifecycle".into(),target_space:ctx.scope().space_id.to_string(),state:"pending".into(),payload_hash:blake3::hash(payload.as_bytes()).as_bytes().to_vec(),payload,canonical_receipt:None,next_action:"revoke-then-canonical".into(),updated_at:now});
            row.validate()?;row.insert(tx.inner_mut()).await?;
            let revision=ControlRevision::new(revision as u64)?;
            let enqueued = vec![event.clone()];
            let saved=SavedResult{value:ResultOperation{operation:id.clone()},events:vec![event]};
            command.save_with_operation(tx.inner_mut(),revision,&saved,Some(&id),now).await?;
            Ok((revision,saved,enqueued,false))
        },CommitEffect::NotCommitted).await?;
        let delivered_locally = !enqueued.is_empty();
        if replayed {
            budget.rollback_tx(tx).await;
        } else {
            self.commit_revocations(tx, &budget, &enqueued).await?;
        }
        let current =
            Box::pin(self.finish_lifecycle(&budget, &saved.value.operation, delivered_locally))
                .await?;
        // A replay can predate later lifecycle changes. Its Space identity
        // and kind must still match the catalog consulted for this request.
        if current.history != catalog.history || current.space.kind != catalog.space.kind {
            return Err(unavailable(
                "control lifecycle receipt mismatch",
                CommitEffect::Unknown,
            ));
        }
        Ok(ControlCommit {
            revision,
            value: AccessibleSpace {
                space: current.space,
                slug: current.slug,
                role: SpaceRole::Owner,
                history: current.history,
                last_seq: current.last_seq,
            },
            replayed,
        })
    }
    pub(super) async fn resume_pending_lifecycles(
        &self,
        budget: &OperationBudget,
    ) -> Result<(), PortError> {
        loop {
            let pending=budget.run(async{read_rows!(&self.store.backend,ControlOperationsRow,fetch_optional,
                "SELECT * FROM control_operations WHERE kind='lifecycle' AND state!='committed' ORDER BY updated_at,operation_id LIMIT 1",
                "SELECT * FROM v1_control.control_operations WHERE kind='lifecycle' AND state!='committed' ORDER BY updated_at,operation_id LIMIT 1";)
            },CommitEffect::Unknown).await?;
            let Some(pending) = pending else {
                return Ok(());
            };
            Box::pin(self.finish_lifecycle(
                budget,
                &RequestId::parse_v1(&pending.operation_id)?,
                false,
            ))
            .await?;
        }
    }
    async fn finish_lifecycle(
        &self,
        budget: &OperationBudget,
        id: &RequestId,
        delivered_locally: bool,
    ) -> Result<CatalogSpace, PortError> {
        let work=async {
            let row=budget.run(async{read_rows!(&self.store.backend,ControlOperationsRow,fetch_one,"SELECT * FROM control_operations WHERE operation_id=$1","SELECT * FROM v1_control.control_operations WHERE operation_id=$1";id.as_str())},CommitEffect::Unknown).await?;
            let (pending, receipt) = row.decode_lifecycle()?;
            if row.state=="committed" {
                return Self::load_space_receipt(receipt);
            }
            let flushed_now = self.flush_event(budget, &pending.event).await?;
            if pending.lifecycle == SpaceLifecycle::Archived && !delivered_locally && !flushed_now {
                let authority_version = u64::try_from(pending.epoch)
                    .map_err(|_| invalid(ValidationReason::InvalidState))?;
                self.redrive_local_revocation(
                    budget,
                    pending.event.clone(),
                    RevocationSelector::Space(pending.scope.space_id.clone()),
                    authority_version,
                    RevocationReason::SpaceClosed,
                )
                .await?;
            }
            let identity = catalog_identity(id, pending.identity());
            let result=budget.run(self.catalog.change_lifecycle(budget.context(id.clone()),identity,pending.scope.clone(),pending.lifecycle),CommitEffect::Unknown).await?;
            if !pending.matches_result(&result.space, &result.history) {return Err(invalid(ValidationReason::InvalidState));}
            let receipt=save_space_receipt(&result)?;
            let mut tx=self.store.write(budget.clone()).await?;
            budget.run(async {
                let current=rows!(tx.inner_mut(),ControlOperationsRow,fetch_one,"SELECT * FROM control_operations WHERE operation_id=$1","SELECT * FROM v1_control.control_operations WHERE operation_id=$1 FOR UPDATE";id.as_str())?;
                if current.payload_hash!=row.payload_hash {return Err(invalid(ValidationReason::InvalidState));}
                if current.state=="committed" {return Ok(());}
                let op_updated_at = current.updated_at;
                let current=admission(tx.inner_mut(),&pending.scope.space_id,true).await?;
                pending.check_admission(&current)?;
                let state=if pending.lifecycle==SpaceLifecycle::Active {"active"} else {"archived"};
                execute!(tx.inner_mut(),"UPDATE space_admission SET state=$1 WHERE space_id=$2","UPDATE v1_control.space_admission SET state=$1 WHERE space_id=$2";state,pending.scope.space_id.as_str())?;
                let updated_at = op_updated_at.max(self.clock.now_ms()?);
                execute!(tx.inner_mut(),"UPDATE control_operations SET state='committed',canonical_receipt=$1,next_action='done',updated_at=$2 WHERE operation_id=$3","UPDATE v1_control.control_operations SET state='committed',canonical_receipt=$1,next_action='done',updated_at=$2 WHERE operation_id=$3";&receipt,updated_at,id.as_str())?;
                Ok(())
            },CommitEffect::Unknown).await?;
            budget.commit_tx(tx).await?;
            Ok(result)
        }.await;
        work.map_err(|_: PortError| {
            unavailable("control pending lifecycle operation", CommitEffect::Unknown)
        })
    }
}
