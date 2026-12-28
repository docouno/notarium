use super::{ProviderService, records::*};
use crate::{
    error::invalid,
    store::{
        ReadTransaction, Transaction, lease::OperationBudget, statements::page_rows, target::*,
    },
};
use notarium_core::{
    DomainError,
    error::{CommitEffect, PortError, ValidationReason},
    ids::*,
    ports::{control::*, *},
};
use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Cursor {
    version: u8,
    owner: PrincipalId,
    kind: String,
    #[serde(deserialize_with = "deserialize_required_option")]
    resource: Option<ProviderResourceId>,
    owner_revision: i64,
    #[serde(deserialize_with = "deserialize_required_option")]
    resource_revision: Option<i64>,
    last: String,
}
pub(crate) const RESOURCE_VISIBLE_SQLITE_SQL: &str = "SELECT CAST(1 AS BIGINT) FROM provider_attachments p INDEXED BY attachment_resource JOIN space_members m ON m.space_id=p.target_space AND m.user_id=$2 JOIN space_admission a ON a.space_id=m.space_id WHERE p.resource_id=$1 AND p.target_space IN (SELECT value FROM json_each($3)) AND m.admission='active' AND a.state='active' AND ((p.target_kind='personal' AND p.target_owner=$2) OR (p.target_kind IN ('space','project') AND p.target_owner IS NULL AND m.role='owner')) LIMIT 1";
pub(crate) const RESOURCE_VISIBLE_POSTGRES_SQL: &str = "SELECT 1::BIGINT FROM v1_control.provider_attachments p JOIN v1_control.space_members m ON m.space_id=p.target_space AND m.user_id=$2 JOIN v1_control.space_admission a ON a.space_id=m.space_id WHERE p.resource_id=$1 AND p.target_space = ANY($3::TEXT[]) AND m.admission='active' AND a.state='active' AND ((p.target_kind='personal' AND p.target_owner=$2) OR (p.target_kind IN ('space','project') AND p.target_owner IS NULL AND m.role='owner')) LIMIT 1";
pub(crate) const LIST_CREDENTIALS_SQLITE_SQL: &str = "SELECT * FROM credentials WHERE owner_id=$1 AND kind='provider-header-v1' AND id>$2 ORDER BY id LIMIT $3";
pub(crate) const LIST_CREDENTIALS_POSTGRES_SQL: &str = "SELECT * FROM v1_control.credentials WHERE owner_id=$1 AND kind='provider-header-v1' AND id>$2 ORDER BY id LIMIT $3";
pub(crate) const LIST_RESOURCES_SQLITE_SQL: &str =
    "SELECT * FROM provider_resources WHERE owner_id=$1 AND id>$2 ORDER BY id LIMIT $3";
pub(crate) const LIST_RESOURCES_POSTGRES_SQL: &str =
    "SELECT * FROM v1_control.provider_resources WHERE owner_id=$1 AND id>$2 ORDER BY id LIMIT $3";

pub(super) async fn resource_visible(
    tx: &mut Transaction,
    auth: &notarium_core::auth::EngineAuthContext,
    owner: &str,
    row: &ProviderResourcesRow,
) -> Result<(), PortError> {
    if row.owner_id == owner && !auth.is_space_narrowed() {
        return Ok(());
    }
    let candidate_spaces: Vec<String> = auth
        .spaces()
        .iter()
        .filter(|(_, grant)| !grant.read_classes.is_empty())
        .map(|(space_id, _)| space_id.as_str().to_owned())
        .collect();
    if candidate_spaces.is_empty() {
        return Err(DomainError::ResourceNotFound.into());
    }
    let visible: Option<(i64,)> = match tx {
        Transaction::Sqlite(conn) => {
            let encoded = serde_json::to_string(&candidate_spaces)
                .map_err(|_| invalid(ValidationReason::InvalidState))?;
            sqlx::query_as::<_, (i64,)>(RESOURCE_VISIBLE_SQLITE_SQL)
                .bind(&row.id)
                .bind(owner)
                .bind(&encoded)
                .fetch_optional(&mut **conn)
                .await
                .map_err(crate::error::database_not_committed)?
        }
        Transaction::Postgres(conn) => sqlx::query_as::<_, (i64,)>(RESOURCE_VISIBLE_POSTGRES_SQL)
            .bind(&row.id)
            .bind(owner)
            .bind(&candidate_spaces)
            .fetch_optional(&mut **conn)
            .await
            .map_err(crate::error::database_not_committed)?,
    };
    if visible.is_some() {
        return Ok(());
    }
    Err(DomainError::ResourceNotFound.into())
}
impl ProviderService {
    async fn inventory(
        &self,
        ctx: &AccountContext,
        kind: &str,
        id: Option<ProviderResourceId>,
        page: &ControlPageRequest,
    ) -> Result<(ReadTransaction, OperationBudget, Cursor), PortError> {
        let old: Option<Cursor> = page.continuation().map(parse_closed).transpose()?;
        let budget = OperationBudget::new(ctx.budget.clone());
        let mut tx = self.control.store.read(budget.clone()).await?;
        let cursor = budget
            .run(
                async {
                    let (_, owner) = self
                        .control
                        .manager_read(tx.inner_mut(), ctx.auth(), ctx.auth().principal())
                        .await?;
                    let resource_revision = if let Some(id) = &id {
                        let row = resource_read(tx.inner_mut(), id.as_str()).await?;
                        resource_visible(tx.inner_mut(), ctx.auth(), &owner.user_id, &row).await?;
                        Some(row.revision)
                    } else {
                        None
                    };
                    let last_valid = |last: &str| match kind {
                        "credentials" => CredentialId::parse_v1(last).is_ok(),
                        "resources" => ProviderResourceId::parse_v1(last).is_ok(),
                        "models" => ModelProfileId::parse_v1(last).is_ok(),
                        "attachments" => RequestId::parse_v1(last).is_ok(),
                        _ => false,
                    };
                    if old.as_ref().is_some_and(|old| {
                        old.version != 1
                            || old.owner != *ctx.auth().principal()
                            || old.kind != kind
                            || old.resource != id
                            || old.owner_revision != owner.revision
                            || old.resource_revision != resource_revision
                            || old.last.is_empty()
                            || old.last.len() > 2048
                            || !last_valid(&old.last)
                    }) {
                        return Err(invalid(ValidationReason::CursorStale));
                    }
                    Ok(Cursor {
                        version: 1,
                        owner: ctx.auth().principal().clone(),
                        kind: kind.into(),
                        resource: id,
                        owner_revision: owner.revision,
                        resource_revision,
                        last: old.map_or_else(String::new, |old| old.last),
                    })
                },
                CommitEffect::NotCommitted,
            )
            .await?;
        Ok((tx, budget, cursor))
    }
    pub async fn list_credentials(
        &self,
        ctx: AccountContext,
        page: ControlPageRequest,
    ) -> Result<ControlPage<ProviderCredentialInfo>, PortError> {
        let (mut tx, budget, cursor) = self.inventory(&ctx, "credentials", None, &page).await?;
        let rows=budget.run(async {page_rows!(tx.inner_mut(),CredentialsRow,TargetTable::Credentials,page.limit(),
            LIST_CREDENTIALS_SQLITE_SQL,
            LIST_CREDENTIALS_POSTGRES_SQL;ctx.auth().principal().as_str(),&cursor.last,i64::from(page.limit())+1)},CommitEffect::NotCommitted).await?;
        let continuation = continuation(
            cursor,
            rows.has_more,
            rows.rows.last().map(|row| row.id.as_str()),
        )?;
        let items = rows
            .rows
            .iter()
            .map(credential_info)
            .collect::<Result<_, _>>()?;
        budget
            .run(tx.rollback(), CommitEffect::NotCommitted)
            .await?;
        Ok(ControlPage {
            items,
            continuation,
        })
    }
    pub async fn list_resources(
        &self,
        ctx: AccountContext,
        page: ControlPageRequest,
    ) -> Result<ControlPage<ProviderResourceInfo>, PortError> {
        let (mut tx, budget, cursor) = self.inventory(&ctx, "resources", None, &page).await?;
        let rows=budget.run(async {page_rows!(tx.inner_mut(),ProviderResourcesRow,TargetTable::ProviderResources,page.limit(),
            LIST_RESOURCES_SQLITE_SQL,
            LIST_RESOURCES_POSTGRES_SQL;ctx.auth().principal().as_str(),&cursor.last,i64::from(page.limit())+1)},CommitEffect::NotCommitted).await?;
        let continuation = continuation(
            cursor,
            rows.has_more,
            rows.rows.last().map(|row| row.id.as_str()),
        )?;
        let items = rows
            .rows
            .iter()
            .map(resource_info)
            .collect::<Result<_, _>>()?;
        budget
            .run(tx.rollback(), CommitEffect::NotCommitted)
            .await?;
        Ok(ControlPage {
            items,
            continuation,
        })
    }
    pub async fn list_models(
        &self,
        ctx: AccountContext,
        id: ProviderResourceId,
        page: ControlPageRequest,
    ) -> Result<ControlPage<ProviderModelInfo>, PortError> {
        let (mut tx, budget, cursor) = self
            .inventory(&ctx, "models", Some(id.clone()), &page)
            .await?;
        let rows=budget.run(async {page_rows!(tx.inner_mut(),ProviderModelsRow,TargetTable::ProviderModels,page.limit(),
            "SELECT * FROM provider_models WHERE resource_id=$1 AND model_id>$2 ORDER BY model_id LIMIT $3",
            "SELECT * FROM v1_control.provider_models WHERE resource_id=$1 AND model_id>$2 ORDER BY model_id LIMIT $3";id.as_str(),&cursor.last,i64::from(page.limit())+1)},CommitEffect::NotCommitted).await?;
        let continuation = continuation(
            cursor,
            rows.has_more,
            rows.rows.last().map(|row| row.model_id.as_str()),
        )?;
        let items = rows.rows.iter().map(model_info).collect::<Result<_, _>>()?;
        budget
            .run(tx.rollback(), CommitEffect::NotCommitted)
            .await?;
        Ok(ControlPage {
            items,
            continuation,
        })
    }
    pub async fn list_attachments(
        &self,
        ctx: AccountContext,
        id: ProviderResourceId,
        page: ControlPageRequest,
    ) -> Result<ControlPage<ProviderAttachmentInfo>, PortError> {
        let (mut tx, budget, cursor) = self
            .inventory(&ctx, "attachments", Some(id.clone()), &page)
            .await?;
        let limit = usize::from(page.limit());
        let (rows, has_more) = budget
            .run(
                async {
                    let resource = resource_read(tx.inner_mut(), id.as_str()).await?;
                    let owns_resource = resource.owner_id == ctx.auth().principal().as_str();
                    let mut after = cursor.last.clone();
                    let mut collected = Vec::with_capacity(limit);
                    let mut has_more = false;
                    let mut scanned = 0usize;
                    const MAX_SCAN: usize = 2048;
                    loop {
                        let batch_size = (limit + 1)
                            .clamp(16, 200)
                            .min((MAX_SCAN + 1).saturating_sub(scanned).max(1));
                        let batch = page_rows!(
                            tx.inner_mut(),
                            ProviderAttachmentsRow,
                            TargetTable::ProviderAttachments,
                            batch_size as u16,
                            "SELECT p.* FROM provider_attachments p JOIN provider_resources r ON r.id=p.resource_id WHERE p.resource_id=$1 AND p.id>$2 AND (r.owner_id=$3 OR EXISTS (SELECT 1 FROM space_members m JOIN space_admission a ON a.space_id=m.space_id WHERE m.space_id=p.target_space AND m.user_id=$3 AND m.admission='active' AND a.state='active' AND ((p.target_kind='personal' AND p.target_owner=$3) OR (p.target_kind IN ('space','project') AND p.target_owner IS NULL AND m.role='owner')))) ORDER BY p.id LIMIT $4",
                            "SELECT p.* FROM v1_control.provider_attachments p JOIN v1_control.provider_resources r ON r.id=p.resource_id WHERE p.resource_id=$1 AND p.id>$2 AND (r.owner_id=$3 OR EXISTS (SELECT 1 FROM v1_control.space_members m JOIN v1_control.space_admission a ON a.space_id=m.space_id WHERE m.space_id=p.target_space AND m.user_id=$3 AND m.admission='active' AND a.state='active' AND ((p.target_kind='personal' AND p.target_owner=$3) OR (p.target_kind IN ('space','project') AND p.target_owner IS NULL AND m.role='owner')))) ORDER BY p.id LIMIT $4";
                            id.as_str(),
                            &after,
                            ctx.auth().principal().as_str(),
                            i64::try_from(batch_size + 1).unwrap_or(201)
                        )?;
                        let batch_len = batch.rows.len();
                        for row in batch.rows {
                            after = row.id.clone();
                            scanned = scanned.saturating_add(1);
                            if scanned > MAX_SCAN {
                                return Err(invalid(ValidationReason::BudgetExceeded));
                            }
                            let space = SpaceId::parse(&row.target_space)?;
                            if (!owns_resource || ctx.auth().is_space_narrowed())
                                && !ctx.auth().spaces().contains_key(&space)
                            {
                                continue;
                            }
                            if collected.len() == limit {
                                has_more = true;
                                break;
                            }
                            collected.push(row);
                        }
                        if has_more || !batch.has_more || batch_len == 0 {
                            break;
                        }
                    }
                    Ok::<_, PortError>((collected, has_more))
                },
                CommitEffect::NotCommitted,
            )
            .await?;
        let continuation = continuation(cursor, has_more, rows.last().map(|row| row.id.as_str()))?;
        let items = rows.iter().map(attachment_info).collect::<Result<_, _>>()?;
        budget
            .run(tx.rollback(), CommitEffect::NotCommitted)
            .await?;
        Ok(ControlPage {
            items,
            continuation,
        })
    }
    pub async fn inspect_attachment(
        &self,
        ctx: AccountContext,
        id: RequestId,
    ) -> Result<ProviderAttachmentReview, PortError> {
        let budget = OperationBudget::new(ctx.budget.clone());
        let mut tx = self.control.store.read(budget.clone()).await?;
        let result = budget
            .run(
                async {
                    let (_, owner) = self
                        .control
                        .manager_read(tx.inner_mut(), ctx.auth(), ctx.auth().principal())
                        .await?;
                    let row = attachment_read(tx.inner_mut(), id.as_str()).await?;
                    let space = SpaceId::parse(&row.target_space)?;
                    let resource = resource_read(tx.inner_mut(), &row.resource_id).await?;
                    if resource.owner_id != owner.user_id {
                        let admitted: Result<(), PortError> = async {
                            super::attachments::check_member(tx.inner_mut(), ctx.auth(), &space)
                                .await?;
                            match row.target_kind.as_str() {
                                "personal" => {
                                    if row.target_owner.as_deref() != Some(owner.user_id.as_str()) {
                                        return Err(DomainError::ResourceNotFound.into());
                                    }
                                }
                                "space" | "project" => {
                                    super::super::spaces::require_owner_read(
                                        tx.inner_mut(),
                                        ctx.auth(),
                                        &space,
                                    )
                                    .await?;
                                }
                                _ => return Err(DomainError::ResourceNotFound.into()),
                            }
                            Ok(())
                        }
                        .await;
                        if let Err(err) = admitted {
                            return Err(match err {
                                PortError::Domain(DomainError::AccessDenied) => {
                                    DomainError::ResourceNotFound.into()
                                }
                                other => other,
                            });
                        }
                    } else if ctx.auth().is_space_narrowed()
                        && !ctx.auth().spaces().contains_key(&space)
                    {
                        return Err(DomainError::ResourceNotFound.into());
                    }
                    let current_credential_consent_epoch = if let Some(id) = &resource.credential_id
                    {
                        Some(credential_read(tx.inner_mut(), id).await?.consent_epoch as u64)
                    } else {
                        None
                    };
                    Ok(ProviderAttachmentReview {
                        attachment: attachment_info(&row)?,
                        resource: resource_info(&resource)?,
                        current_credential_consent_epoch,
                    })
                },
                CommitEffect::NotCommitted,
            )
            .await?;
        budget
            .run(tx.rollback(), CommitEffect::NotCommitted)
            .await?;
        Ok(result)
    }
}
fn continuation(
    mut cursor: Cursor,
    more: bool,
    last: Option<&str>,
) -> Result<Option<String>, PortError> {
    if !more {
        return Ok(None);
    }
    cursor.last = last
        .ok_or_else(|| invalid(ValidationReason::InvalidState))?
        .into();
    Ok(Some(json(&cursor)?))
}
