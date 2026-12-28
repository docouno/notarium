use super::super::{
    authority::*,
    commands::{Command, SavedResult},
    outbox,
    sessions::selected,
};
use super::{OAuthService, invalid_grant, validation};
use crate::store::{
    lease::OperationBudget,
    statements::{execute, page_rows, rows},
    target::*,
};
use notarium_core::{
    DomainError,
    error::{CommitEffect, PortError},
    ids::*,
    ports::{control::*, *},
};
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Cursor {
    version: u8,
    owner: PrincipalId,
    revision: ControlRevision,
    last: OAuthGrantId,
}
impl OAuthService {
    pub(super) async fn grants(
        &self,
        ctx: AccountContext,
        page: ControlPageRequest,
    ) -> Result<ControlPage<OAuthGrantInfo>, PortError> {
        let cursor: Option<Cursor> = page
            .continuation()
            .map(|s| serde_json::from_str(s).map_err(|_| invalid_grant()))
            .transpose()?;
        let budget = OperationBudget::new(ctx.budget.clone());
        let mut rtx = self.control.store.read(budget.clone()).await?;
        let result=budget.run(async {
            let (_,user)=self.control.manager_read(rtx.inner_mut(),ctx.auth(),ctx.auth().principal()).await?;
            if ctx.auth().is_space_narrowed() {return Err(access_denied());}
            if let Some(cursor)=&cursor {
                if cursor.version!=1 || cursor.owner!=*ctx.auth().principal() {return Err(invalid_grant());}
                expect_revision(&user,cursor.revision)?;
            }
            let last=cursor.as_ref().map_or("",|v|v.last.as_str());
            let rows=page_rows!(rtx.inner_mut(),OauthGrantsRow,TargetTable::OauthGrants,page.limit(),"SELECT * FROM oauth_grants WHERE user_id=$1 AND grant_id>$2 ORDER BY grant_id LIMIT $3","SELECT * FROM v1_control.oauth_grants WHERE user_id=$1 AND grant_id>$2 ORDER BY grant_id LIMIT $3";&user.user_id,last,i64::from(page.limit())+1)?;
            let continuation=if rows.has_more {Some(serde_json::to_string(&Cursor {version:1,owner:ctx.auth().principal().clone(),revision:ControlRevision::new(user.revision as u64)?,last:OAuthGrantId::parse_v1(&rows.rows.last().ok_or_else(invalid_grant)?.grant_id)?}).map_err(|_|invalid_grant())?)} else {None};
            let items=rows.rows.into_iter().map(|row|Ok(OAuthGrantInfo {id:OAuthGrantId::parse_v1(&row.grant_id)?,client_id:row.client_id,resource:row.resource_uri,scope:validation::stored_scope(&row.scope)?,ability_write:row.ability_write==1,selected_spaces:selected(row.selected_spaces.as_deref(),self.control.config.max_auth_spaces)?.map(|s|s.into_iter().collect()),revoked_at_ms:row.revoked_at,created_at_ms:row.created_at})).collect::<Result<_,PortError>>()?;
            Ok(ControlPage {items,continuation})
        },CommitEffect::NotCommitted).await?;
        budget.run(rtx.finish(), CommitEffect::NotCommitted).await?;
        Ok(result)
    }
    pub(super) async fn disconnect(
        &self,
        ctx: AccountContext,
        request: AccountMutation<OAuthGrantId>,
    ) -> Result<ControlCommit<()>, PortError> {
        let command = Command::new(request.identity, "revoke-oauth-grant", &request.input)?;
        command.require(ctx.auth().principal(), ctx.auth().principal())?;
        let budget = OperationBudget::new(ctx.budget.clone());
        let mut tx = self.control.store.write(budget.clone()).await?;
        let (revision,to_flush,enqueued,replayed)=budget.run(async {
            let (_,user)=self.control.manager(tx.inner_mut(),ctx.auth(),ctx.auth().principal()).await?;
            if ctx.auth().is_space_narrowed() {return Err(access_denied());}
            OAuthGrantId::parse_v1(request.input.as_str())?;
            let selector=RevocationSelector::OAuthGrant(request.input.clone());
            if let Some((revision,saved))=command.replay::<()>(tx.inner_mut()).await? {
                if outbox::has_event_id(
                    tx.inner_mut(),
                    &command.revocation_event_id(saved.events.len()),
                )
                .await?
                {
                    return Err(notarium_core::DomainError::validation(
                        notarium_core::error::ValidationReason::InvalidState,
                    )
                    .into());
                }
                let mut to_flush = outbox::pending(tx.inner_mut(), selector).await?;
                for event in &saved.events {
                    if !to_flush.contains(event) {
                        to_flush.push(event.clone());
                    }
                }
                return Ok((revision,to_flush,Vec::new(),true));
            }
            expect_revision(&user,command.identity.expected)?;
            let grant = rows!(
                tx.inner_mut(),
                OauthGrantsRow,
                fetch_optional,
                "SELECT * FROM oauth_grants WHERE grant_id=$1 AND user_id=$2",
                "SELECT * FROM v1_control.oauth_grants WHERE grant_id=$1 AND user_id=$2";
                request.input.as_str(),
                &user.user_id
            )?
            .ok_or(DomainError::ResourceNotFound)?;
            let mut to_flush=outbox::pending(tx.inner_mut(),selector.clone()).await?;
            let mut enqueued=Vec::new();
            let now=self.control.clock.now_ms()?;
            let revision=if grant.revoked_at.is_none() {
                let grant_revision=next(grant.revision)?;
                execute!(tx.inner_mut(),"UPDATE oauth_grants SET revoked_at=$1,revision=$2 WHERE grant_id=$3","UPDATE v1_control.oauth_grants SET revoked_at=$1,revision=$2 WHERE grant_id=$3";now,grant_revision,&grant.grant_id)?;
                execute!(tx.inner_mut(),"UPDATE oauth_refresh_families SET revoked_at=$1,reason_code='grant_revoked' WHERE grant_id=$2 AND revoked_at IS NULL","UPDATE v1_control.oauth_refresh_families SET revoked_at=$1,reason_code='grant_revoked' WHERE grant_id=$2 AND revoked_at IS NULL";now,&grant.grant_id)?;
                let revision=next(user.revision)?;
                execute!(tx.inner_mut(),"UPDATE users SET revision=$1 WHERE user_id=$2","UPDATE v1_control.users SET revision=$1 WHERE user_id=$2";revision,&user.user_id)?;
                let event = outbox::enqueue_at(tx.inner_mut(),command.revocation_event_id(0),selector,RevocationReason::CredentialRemoved,grant_revision,now).await?;
                enqueued.push(event.clone());
                to_flush.push(event);
                revision
            } else {user.revision};
            let revision=ControlRevision::new(revision as u64)?;
            let saved=SavedResult {value:(),events:enqueued.clone()};
            command.save(tx.inner_mut(),revision,&saved,now).await?;
            Ok((revision,to_flush,enqueued,false))
        },CommitEffect::NotCommitted).await?;
        if replayed {
            budget.rollback_tx(tx).await;
        } else {
            self.control
                .commit_revocations(tx, &budget, &enqueued)
                .await?;
        }
        self.control
            .flush_pending_events(&budget, &to_flush, &enqueued)
            .await?;
        Ok(ControlCommit {
            revision,
            value: (),
            replayed,
        })
    }
}
