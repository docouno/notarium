//! The same closed-world tool registry serves MCP, chats and scheduled runs.
mod ability_tools;
mod corpus;
mod get_note;
mod memory;
mod note_tools;
mod organize;
mod pagination;
mod proposals;
mod read_tools;
#[cfg(any(test, feature = "test-support"))]
pub mod runtime_abilities;
#[cfg(not(any(test, feature = "test-support")))]
pub(crate) mod runtime_abilities;
mod schema;
mod session;

pub(crate) use ability_tools::bind_chat_role;
#[cfg(any(test, feature = "test-support"))]
pub use ability_tools::bind_chat_role as bind_chat_role_for_test;
#[cfg(any(test, feature = "test-support"))]
pub use proposals::PersonalToolInvocation;
#[cfg(not(any(test, feature = "test-support")))]
pub(crate) use proposals::PersonalToolInvocation;
pub use proposals::{ConfirmProposedDiff, ConfirmedDiffOutcome, ProposedDiffPreview};
pub use schema::{ToolAnnotations, ToolDescriptor};

use notarium_core::{
    DomainError,
    auth::{EngineAuthContext, PrincipalKind},
    classes::{ClassifiedDocument, ClassifiedMetadata, ProviderCurrentContent},
    error::{CommitEffect, OperationalFailure, PortError, RetryAdvice, ValidationReason},
    ids::*,
    model::{FolderRef, HistoryScope},
    ports::*,
    receipt::{AccountCommandIdentity, CommandIdentity},
};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;
use std::{future::Future, sync::Arc, time::Duration};
use tokio::time::Instant;

use schema::ToolName;

const MAX_ARGUMENT_BYTES: usize = 2 * 1024 * 1024;
const JOURNAL_TTL_MS: u64 = 7 * 86_400_000;

/// The trusted adapter supplies the provider and selected model. Tool arguments
/// can name content, but cannot choose the recipient of its disclosure.
#[derive(Clone, Debug)]
pub enum EgressTarget {
    ExternalMcp,
    InAppProvider {
        provider: ProviderResourceId,
        model: ModelProfileId,
        primary_project: Option<FolderRef>,
    },
}

/// Request proof from the transport or the run supervisor. The key identifies
/// one logical call, including all of its retries.
#[derive(Clone, Debug)]
pub struct McpInvocationContext {
    pub account: AccountContext,
    pub target: EgressTarget,
    pub request_key: CommandKey,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct McpToolResult {
    pub content: [ToolText; 1],
    pub structured_content: Value,
    /// Incremental branch egress disclosures consumed by the run supervisor, outside the wire result.
    #[cfg(any(test, feature = "test-support"))]
    #[serde(skip)]
    pub egress: BranchEgressScope,
    #[cfg(not(any(test, feature = "test-support")))]
    #[serde(skip)]
    pub(crate) egress: BranchEgressScope,
    #[serde(skip)]
    proposal: Option<RecordableProposedDiff>,
}

/// The internal chat writer stores these exact bytes in the typed Tool entry.
#[cfg(any(test, feature = "test-support"))]
pub struct RecordableProposedDiff {
    id: ContentDigest,
    envelope: String,
    effect: ConfirmedEffectKind,
}

/// The internal chat writer stores these exact bytes in the typed Tool entry.
#[cfg(not(any(test, feature = "test-support")))]
pub(crate) struct RecordableProposedDiff {
    envelope: String,
    effect: ConfirmedEffectKind,
}

impl RecordableProposedDiff {
    #[cfg(any(test, feature = "test-support"))]
    pub fn id(&self) -> ContentDigest {
        self.id
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn envelope(&self) -> &str {
        &self.envelope
    }

    #[cfg(not(any(test, feature = "test-support")))]
    pub(crate) fn envelope(&self) -> &str {
        &self.envelope
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn effect(&self) -> ConfirmedEffectKind {
        self.effect
    }

    #[cfg(not(any(test, feature = "test-support")))]
    pub(crate) fn effect(&self) -> ConfirmedEffectKind {
        self.effect
    }
}

#[derive(Serialize)]
pub struct ToolText {
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub text: String,
}

impl McpToolResult {
    #[cfg(any(test, feature = "test-support"))]
    pub fn proposal(&self) -> Option<&RecordableProposedDiff> {
        self.proposal.as_ref()
    }

    #[cfg(not(any(test, feature = "test-support")))]
    pub(crate) fn proposal(&self) -> Option<&RecordableProposedDiff> {
        self.proposal.as_ref()
    }

    fn new(
        tool: ToolName,
        payload: Value,
        display: Option<Value>,
        egress: BranchEgressScope,
    ) -> Result<Self, PortError> {
        let mut text = format!("## {}\n\n", tool.name());
        let mut display = display.unwrap_or_else(|| payload.clone());
        match tool {
            ToolName::UseRole | ToolName::UseSkill => corpus::sanitize_activation(&mut display),
            ToolName::StartSession => {
                let active_role = display
                    .as_object_mut()
                    .and_then(|fields| fields.remove("activeRole"));
                corpus::sanitize_display(&mut display);
                if let Some(mut role) = active_role {
                    corpus::sanitize_activation(&mut role);
                    display["activeRole"] = role;
                }
            }
            _ => corpus::sanitize_display(&mut display),
        }
        if let Some(instructions) = display.get("instructions").and_then(Value::as_str) {
            for line in instructions.lines() {
                text.push_str("    ");
                text.push_str(line);
                text.push('\n');
            }
            text.push('\n');
        }
        let data = serde_json::to_string_pretty(&display)
            .map_err(|_| invalid(ValidationReason::InvalidState))?;
        text.push_str("```json\n");
        text.push_str(&data);
        text.push_str("\n```\n");
        Ok(Self {
            content: [ToolText { kind: "text", text }],
            structured_content: payload,
            egress,
            proposal: None,
        })
    }

    fn proposed(
        tool: ToolName,
        draft: proposals::Draft,
        egress: BranchEgressScope,
    ) -> Result<Self, PortError> {
        let mut result = Self::new(tool, draft.payload, None, egress)?;
        if result.content[0].text.len() > proposals::MAX_DISPLAY_BYTES {
            let mut payload = result.structured_content;
            payload["unifiedPreview"] = Value::Null;
            payload["unifiedPreviewTruncated"] = Value::Bool(true);
            payload["previewTruncated"] = Value::Bool(true);
            result = Self::new(tool, payload, None, result.egress)?;
        }
        if draft.envelope.len() > AppendChat::MAX_STRUCTURED_BODY_BYTES - 256 {
            return Err(invalid(ValidationReason::BudgetExceeded));
        }
        let effect = tool
            .confirmed_effect_kind()
            .ok_or_else(|| invalid(ValidationReason::InvalidState))?;
        result.proposal = Some(RecordableProposedDiff {
            #[cfg(any(test, feature = "test-support"))]
            id: draft.id,
            envelope: draft.envelope,
            effect,
        });
        Ok(result)
    }
}

pub struct ToolRegistry {
    control: Arc<dyn ControlPort>,
    catalog: Arc<dyn ControlCatalogPort>,
    engine: Arc<dyn EnginePort>,
    telemetry: Arc<dyn AgentTelemetryPort>,
    vector_search: bool,
    note_cursors: read_tools::NoteCursors,
    ability_cursors: pagination::ContinuationStore<ability_tools::AbilityContinuation>,
}

pub(super) fn deadline_from(remaining: Duration) -> Instant {
    Instant::now()
        .checked_add(remaining)
        .unwrap_or_else(|| Instant::now() + Duration::from_secs(365 * 24 * 3600))
}

fn telemetry_pre_error(error: PortError) -> PortError {
    let downgrade = |failure: OperationalFailure| {
        let retry = failure.retry();
        OperationalFailure::new(
            failure.diagnostic_ref(),
            CommitEffect::NotCommitted,
            retry,
            retry != RetryAdvice::Never,
        )
        .expect("not-committed failure is valid")
    };
    match error {
        PortError::Cancelled(failure) => PortError::Cancelled(downgrade(failure)),
        PortError::DeadlineExceeded(failure) => PortError::DeadlineExceeded(downgrade(failure)),
        PortError::Unavailable(failure) => PortError::Unavailable(downgrade(failure)),
        PortError::Internal(failure) => PortError::Internal(downgrade(failure)),
        PortError::Domain(domain) => PortError::Domain(domain),
    }
}

impl ToolRegistry {
    pub(crate) fn control(&self) -> &dyn ControlPort {
        self.control.as_ref()
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn catalog(&self) -> &dyn ControlCatalogPort {
        self.catalog.as_ref()
    }

    #[cfg(not(any(test, feature = "test-support")))]
    pub(crate) fn catalog(&self) -> &dyn ControlCatalogPort {
        self.catalog.as_ref()
    }

    pub(crate) fn engine(&self) -> &dyn EnginePort {
        self.engine.as_ref()
    }

    pub(crate) fn validate_provider_call(
        &self,
        auth: &EngineAuthContext,
        episode: Option<&EpisodeId>,
        call: &mut ProviderToolCall,
    ) -> Result<(), PortError> {
        let tool = ToolName::parse(&call.name).ok_or(DomainError::ResourceNotFound)?;
        if !allowed(auth, tool) {
            return Err(DomainError::AccessDenied.into());
        }
        let mut arguments: serde_json::Map<String, Value> =
            std::mem::take(&mut call.arguments).into_iter().collect();
        if let Some(episode) = episode {
            arguments.insert(
                "session".into(),
                serde_json::to_value(episode)
                    .map_err(|_| invalid(ValidationReason::InvalidState))?,
            );
        } else {
            arguments.remove("session");
        }
        let mut arguments = Value::Object(arguments);
        tool.validate(&mut arguments)?;
        let Value::Object(arguments) = arguments else {
            return Err(invalid(ValidationReason::InvalidState));
        };
        call.arguments = arguments.into_iter().collect();
        Ok(())
    }

    pub fn new(
        control: Arc<dyn ControlPort>,
        catalog: Arc<dyn ControlCatalogPort>,
        engine: Arc<dyn EnginePort>,
        telemetry: Arc<dyn AgentTelemetryPort>,
    ) -> Self {
        Self {
            control,
            catalog,
            engine,
            telemetry,
            vector_search: false,
            note_cursors: Default::default(),
            ability_cursors: pagination::ContinuationStore::new("ab_"),
        }
    }

    /// The runtime composition supplies evidence of the installed search adapter.
    pub fn with_vector_search(mut self, available: bool) -> Self {
        self.vector_search = available;
        self
    }

    pub async fn list_tools(
        &self,
        ctx: AccountContext,
        target: &EgressTarget,
    ) -> Result<Vec<ToolDescriptor>, PortError> {
        let auth = self.control.revalidate_auth(ctx).await?;
        check_target(&auth, target)?;
        let hide_ability_writes = matches!(
            auth.kind(),
            PrincipalKind::AgentRun(_) | PrincipalKind::Keeper(_)
        );
        Ok(ToolName::ALL
            .iter()
            .copied()
            .filter(|tool| allowed(&auth, *tool) && (!hide_ability_writes || !tool.ability_write()))
            .map(ToolName::descriptor)
            .collect())
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn provider_tools(&self, auth: &EngineAuthContext) -> Vec<ProviderToolDefinition> {
        self.provider_tools_inner(auth)
    }

    #[cfg(not(any(test, feature = "test-support")))]
    pub(crate) fn provider_tools(&self, auth: &EngineAuthContext) -> Vec<ProviderToolDefinition> {
        self.provider_tools_inner(auth)
    }

    fn provider_tools_inner(&self, auth: &EngineAuthContext) -> Vec<ProviderToolDefinition> {
        if !matches!(
            auth.kind(),
            PrincipalKind::AgentRun(_) | PrincipalKind::Keeper(_)
        ) {
            return Vec::new();
        }
        ToolName::ALL
            .iter()
            .copied()
            .filter(|tool| allowed(auth, *tool) && !tool.ability_write())
            .map(ToolName::provider_definition)
            .collect()
    }

    pub async fn call_tool(
        &self,
        ctx: McpInvocationContext,
        name: &str,
        args: Value,
    ) -> Result<McpToolResult, PortError> {
        box_future(|| self.call(ctx, name, args, None))
            .await
            .map_err(|failure| failure.error)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub async fn call_tool_with_egress_for_test(
        &self,
        ctx: McpInvocationContext,
        name: &str,
        args: Value,
    ) -> Result<McpToolResult, Box<(PortError, BranchEgressScope)>> {
        box_future(|| self.call(ctx, name, args, None))
            .await
            .map_err(|failure| Box::new((failure.error, failure.egress)))
    }

    pub(crate) async fn call_tool_for_runtime(
        &self,
        ctx: McpInvocationContext,
        name: &str,
        args: Value,
    ) -> Result<McpToolResult, Box<ToolCallFailure>> {
        box_future(|| self.call(ctx, name, args, None)).await
    }

    /// A trusted Personal chat supervisor supplies the current branch and owner.
    #[cfg(any(test, feature = "test-support"))]
    pub async fn call_personal_tool(
        &self,
        ctx: McpInvocationContext,
        binding: PersonalToolInvocation,
        name: &str,
        args: Value,
    ) -> Result<McpToolResult, PortError> {
        box_future(|| self.call(ctx, name, args, Some(binding)))
            .await
            .map_err(|failure| failure.error)
    }

    #[cfg(any(test, feature = "test-support"))]
    pub async fn call_personal_tool_with_egress_for_test(
        &self,
        ctx: McpInvocationContext,
        binding: PersonalToolInvocation,
        name: &str,
        args: Value,
    ) -> Result<McpToolResult, Box<(PortError, BranchEgressScope)>> {
        box_future(|| self.call(ctx, name, args, Some(binding)))
            .await
            .map_err(|failure| Box::new((failure.error, failure.egress)))
    }

    pub(crate) async fn call_personal_tool_for_runtime(
        &self,
        ctx: McpInvocationContext,
        binding: PersonalToolInvocation,
        name: &str,
        args: Value,
    ) -> Result<McpToolResult, Box<ToolCallFailure>> {
        box_future(|| self.call(ctx, name, args, Some(binding))).await
    }

    /// Apply an exact canonical proposal after an explicit interactive action.
    pub async fn apply_proposed_diff(
        &self,
        account: AccountContext,
        request: ConfirmProposedDiff,
    ) -> Result<ConfirmedDiffOutcome, PortError> {
        box_future(|| proposals::confirm(self, account, request)).await
    }

    /// Read the exact reviewable change using current interactive authority.
    pub async fn preview_proposed_diff(
        &self,
        account: AccountContext,
        request: ConfirmProposedDiff,
    ) -> Result<ProposedDiffPreview, PortError> {
        proposals::preview(self, account, request).await
    }

    async fn call(
        &self,
        ctx: McpInvocationContext,
        name: &str,
        mut args: Value,
        personal: Option<PersonalToolInvocation>,
    ) -> Result<McpToolResult, Box<ToolCallFailure>> {
        let pre = |error: PortError| {
            Box::new(ToolCallFailure {
                error,
                egress: BranchEgressScope::default(),
                egress_overflowed: false,
            })
        };
        let tool =
            ToolName::parse(name).ok_or_else(|| pre(DomainError::ResourceNotFound.into()))?;
        let deadline = deadline_from(ctx.account.budget.remaining);
        let auth = self
            .control
            .revalidate_auth(ctx.account.clone())
            .await
            .map_err(|err| pre(telemetry_pre_error(err)))?;
        check_target(&auth, &ctx.target).map_err(pre)?;
        let (auth, target) = match ctx.target {
            EgressTarget::ExternalMcp => (auth, EgressTarget::ExternalMcp),
            EgressTarget::InAppProvider {
                provider,
                model,
                primary_project,
            } => {
                let primary_space = auth
                    .pinned_write_space()
                    .cloned()
                    .ok_or_else(|| pre(DomainError::AccessDenied.into()))?;
                let narrow_ctx = AccountContext::new(
                    auth,
                    CallBudget {
                        request: ctx.account.budget.request.clone(),
                        cancellation: ctx.account.budget.cancellation.clone(),
                        remaining: deadline.saturating_duration_since(Instant::now()),
                    },
                );
                let narrowed = self
                    .control
                    .narrow_auth_for_provider(
                        narrow_ctx,
                        NarrowProviderAuth {
                            resource: provider.clone(),
                            model: model.clone(),
                            primary_space,
                            primary_project: primary_project.clone(),
                        },
                    )
                    .await
                    .map_err(|err| pre(telemetry_pre_error(err)))?;
                let synced_project = narrowed
                    .in_app_provider()
                    .and_then(|scope| scope.primary_project.clone())
                    .or(primary_project);
                (
                    narrowed,
                    EgressTarget::InAppProvider {
                        provider,
                        model,
                        primary_project: synced_project,
                    },
                )
            }
        };
        if tool.ability_write()
            && matches!(
                auth.kind(),
                PrincipalKind::AgentRun(_) | PrincipalKind::Keeper(_)
            )
        {
            return Err(pre(DomainError::AbilityWriteForbidden.into()));
        }
        if !allowed(&auth, tool) {
            return Err(pre(DomainError::AccessDenied.into()));
        }
        if tool.ability_write() {
            auth.authorize_ability_mutation()
                .map_err(|e| pre(e.into()))?;
        }
        tool.validate(&mut args).map_err(pre)?;
        let encoded =
            serde_json::to_vec(&args).map_err(|_| pre(invalid(ValidationReason::InvalidQuery)))?;
        if encoded.len() > MAX_ARGUMENT_BYTES {
            return Err(pre(invalid(ValidationReason::BudgetExceeded)));
        }
        let call_id = new_request_id().map_err(pre)?;
        CommandKey::parse_v1(ctx.request_key.as_str()).map_err(|e| pre(e.into()))?;
        let caller_key = if matches!(target, EgressTarget::ExternalMcp) {
            args.get("idempotencyKey")
                .and_then(Value::as_str)
                .unwrap_or(ctx.request_key.as_str())
        } else {
            ctx.request_key.as_str()
        };
        let request_key = derive_key(
            "notarium.mcp.call.v1",
            &[
                tool.name().as_bytes(),
                command_actor(&auth).as_bytes(),
                caller_key.as_bytes(),
            ],
        );
        let request_hash = derive_digest(
            "notarium.mcp.arguments.v1",
            &[tool.name().as_bytes(), &encoded],
        );
        let cancellation = ctx.account.budget.cancellation;
        let request = ctx.account.budget.request;
        let episode = args
            .get("session")
            .and_then(|value| {
                value
                    .as_str()
                    .or_else(|| value.get("id").and_then(Value::as_str))
            })
            .map(EpisodeId::parse)
            .transpose()
            .map_err(|e| pre(e.into()))?;
        if tool == ToolName::UseRole
            && episode.is_some()
            && auth.is_external_principal()
            && auth.bearer_scope() == Some(notarium_core::ports::BearerScope::Read)
        {
            return Err(pre(DomainError::AccessDenied.into()));
        }
        let transport = match target {
            EgressTarget::ExternalMcp => AgentTransport::Mcp,
            EgressTarget::InAppProvider { .. } => AgentTransport::Internal,
        };
        let caller_taint = auth.taint().clone();
        let check_writes = (!tool.read_only_hint()
            && (tool != ToolName::UseRole || episode.is_some()))
            || matches!(tool, ToolName::Whoami);
        let mut call = ToolCallContext {
            registry: self,
            auth: auth.with_staged_taint(),
            target,
            tool,
            request,
            request_key,
            request_hash,
            call_id,
            deadline,
            cancellation,
            egress: std::sync::Mutex::new(BranchEgressScope::default()),
            egress_overflowed: std::sync::atomic::AtomicBool::new(false),
            preserve_error_egress: std::sync::atomic::AtomicBool::new(false),
            selection_cache: std::sync::Mutex::new(std::collections::HashMap::new()),
            witnessed_project_skill_containers: Default::default(),
            witnessed_hidden_folders: Default::default(),
            tentative_plans: std::sync::Mutex::new(Vec::new()),
            pending_retrieval: std::sync::Mutex::new(None),
            committed: std::sync::atomic::AtomicBool::new(false),
            replayed: std::sync::atomic::AtomicBool::new(false),
            check_writes: std::sync::atomic::AtomicBool::new(check_writes),
            check_ability_writes: std::sync::atomic::AtomicBool::new(tool.ability_write()),
            confirmed_proposal: false,
            personal_source: personal.as_ref().map(|binding| binding.source.clone()),
            personal_source_mismatch: std::sync::atomic::AtomicBool::new(false),
        };
        let has_episode = episode.is_some();
        self.telemetry
            .begin_agent_call(
                call.account(),
                BeginAgentCall {
                    call: call.call_id.clone(),
                    request: call.request.clone(),
                    episode,
                    operation: tool.operation(),
                    transport,
                    effect: if tool.writes()
                        || tool == ToolName::StartSession
                        || (tool == ToolName::UseRole && has_episode)
                    {
                        AgentEffect::Write
                    } else {
                        AgentEffect::Read
                    },
                    input_bytes: encoded.len() as u64,
                },
            )
            .await
            .map_err(|err| pre(telemetry_pre_error(err)))?;

        struct TelemetryDropGuard {
            telemetry: Arc<dyn AgentTelemetryPort>,
            call_id: RequestId,
            request: RequestId,
            armed: bool,
        }
        impl Drop for TelemetryDropGuard {
            fn drop(&mut self) {
                if !self.armed {
                    return;
                }
                if let Ok(handle) = tokio::runtime::Handle::try_current() {
                    let telemetry = Arc::clone(&self.telemetry);
                    let call_id = self.call_id.clone();
                    let request = self.request.clone();
                    handle.spawn(async move {
                        let _ = telemetry
                            .finish_agent_call(
                                MaintenanceContext {
                                    authority: ServiceAuthority::admit(ServicePurpose::Telemetry),
                                    budget: CallBudget {
                                        request,
                                        cancellation: Cancellation::default(),
                                        remaining: Duration::from_secs(2),
                                    },
                                },
                                FinishAgentCall {
                                    call: call_id,
                                    outcome: AgentOutcome::Unknown,
                                    failure: Some(AgentFailure::Cancelled),
                                    output_bytes: 0,
                                    detail: None,
                                },
                            )
                            .await;
                    });
                }
            }
        }
        let mut drop_guard = TelemetryDropGuard {
            telemetry: Arc::clone(&self.telemetry),
            call_id: call.call_id.clone(),
            request: call.request.clone(),
            armed: true,
        };

        let caller_was_tainted = caller_taint.is_tainted();
        let mut result = async {
            if let Some(binding) = &personal
                && let proposals::ProposalDecision::Proposal(trigger) =
                    box_future(|| proposals::needs_proposal(&call, binding, &args)).await?
            {
                let draft = box_future(|| {
                    proposals::prepare(
                        &mut call,
                        binding,
                        &ctx.request_key,
                        args,
                        caller_was_tainted,
                        trigger,
                    )
                })
                .await?;
                let proposed = McpToolResult::proposed(tool, draft, call.clone_egress())?;
                return Ok(proposed);
            }
            if tool.writes() {
                if call.auth.taint().is_tainted() {
                    return Err(DomainError::CrossSpaceTainted.into());
                }
                // Reserve the digest before any effect. Canonical receipts own
                // replay, including concurrent calls that share the same plan.
                call.reserve_invocation().await.map_err(|error| {
                    note_tools::batch_operational_error(tool.name(), error, false)
                })?;
            }
            let mut display = None;
            let payload_result: Result<Value, PortError> = match tool {
                ToolName::Whoami | ToolName::GetMyProjects | ToolName::StartSession => {
                    box_future(|| session::handle(&mut call, tool, args)).await
                }
                ToolName::ListAbilities
                | ToolName::GetAbility
                | ToolName::UseRole
                | ToolName::UseSkill
                | ToolName::CreateAbility
                | ToolName::EditAbility
                | ToolName::DeleteAbility => {
                    box_future(|| ability_tools::handle(&mut call, tool, args)).await
                }
                ToolName::RememberAboutUser | ToolName::RememberAboutProject => {
                    box_future(|| memory::handle(&mut call, tool, args)).await
                }
                ToolName::GetNote => match box_future(|| get_note::get(&mut call, args)).await {
                    Ok(note) => {
                        display = Some(note.display);
                        Ok(note.structured)
                    }
                    Err(error) => Err(error),
                },
                ToolName::ListNotes | ToolName::Search | ToolName::Recall => {
                    box_future(|| read_tools::handle(&mut call, tool, args)).await
                }
                ToolName::CreateNote
                | ToolName::CreateNotes
                | ToolName::EditNote
                | ToolName::DeleteNote
                | ToolName::MoveNote
                | ToolName::RenameNote => {
                    box_future(|| note_tools::handle(&mut call, tool, args)).await
                }
                ToolName::MoveFolder
                | ToolName::RenameFolder
                | ToolName::RenameProject
                | ToolName::Link
                | ToolName::LinkMany => {
                    box_future(|| organize::handle(&mut call, tool, args)).await
                }
            };
            let payload = match payload_result {
                Ok(payload) => payload,
                Err(error) => {
                    let error = if !tool.read_only_hint() {
                        call.map_write_error(tool.name(), error)
                    } else {
                        error
                    };
                    if should_abort_tentative_plans(&error) {
                        call.abort_tentative_plans().await;
                    }
                    return Err(error);
                }
            };
            let output = McpToolResult::new(tool, payload, display, call.clone_egress())?;
            Ok(output)
        }
        .await;
        let egress_overflowed = call.egress_overflowed();
        if result.is_ok() && egress_overflowed {
            let err = invalid(ValidationReason::BudgetExceeded);
            result = Err(if call.has_real_commit() {
                note_tools::post_commit_error("notarium.mcp.egress-overflow.v1", err)
            } else {
                err
            });
        }
        if let Err(ref error) = result
            && should_abort_tentative_plans(error)
        {
            call.abort_tentative_plans().await;
        }
        if matches!(call.target, EgressTarget::ExternalMcp)
            && result.is_ok()
            && let Err(error) = call.check_open_budget()
        {
            let mapped = if !tool.read_only_hint() && call.has_committed() {
                call.map_write_error(tool.name(), error)
            } else {
                error
            };
            if should_abort_tentative_plans(&mapped) {
                call.abort_tentative_plans().await;
            }
            result = Err(mapped);
        }

        let mut needs_audit = true;
        // Single atomic transaction boundary for ExternalMcp: re-check live
        // credential/grant validity, commit any deferred `agent_retrievals`
        // row, and write-once finalize `agent_calls` together so a mid-call
        // revocation never splits audit rows from withheld responses.
        if matches!(call.target, EgressTarget::ExternalMcp)
            && (result.is_ok() || result.as_ref().is_err_and(should_revalidate_external_error))
        {
            let ext = box_future(|| {
                let (outcome, failure) = match &result {
                    Ok(_) => (AgentOutcome::Succeeded, None),
                    Err(error) => classify_failure(error),
                };
                let output_bytes = result
                    .as_ref()
                    .map_or(0, |result| result.content[0].text.len() as u64);
                let retrieval = if result.is_ok() {
                    call.take_pending_retrieval()
                } else {
                    None
                };
                let check_writes = call.check_writes.load(std::sync::atomic::Ordering::Acquire);
                let check_ability_writes = call
                    .check_ability_writes
                    .load(std::sync::atomic::Ordering::Acquire);
                let account = call.account();
                let maintenance = MaintenanceContext {
                    authority: ServiceAuthority::admit(ServicePurpose::Telemetry),
                    budget: CallBudget {
                        request: call.request.clone(),
                        cancellation: Cancellation::default(),
                        remaining: Duration::from_secs(2),
                    },
                };
                let req = FinishExternalAgentCall {
                    finish: FinishAgentCall {
                        call: call.call_id.clone(),
                        outcome,
                        failure,
                        output_bytes,
                        detail: None,
                    },
                    retrieval,
                    check_writes,
                    check_ability_writes,
                    require_write_bearer: tool.writes(),
                    rejected_outcome: (AgentOutcome::Failed, Some(AgentFailure::Denied)),
                };
                self.telemetry
                    .finish_external_agent_call(account, maintenance, req)
            })
            .await;
            // Only a known pre-commit interruption needs a separate failure audit.
            // Classify it after accounting for any durable tool effects below.
            needs_audit = matches!(
                &ext,
                Err(PortError::Cancelled(failure) | PortError::DeadlineExceeded(failure))
                    if failure.effect() == CommitEffect::NotCommitted
            );
            match ext {
                Ok(Ok(())) => {
                    drop_guard.armed = false;
                }
                Ok(Err(error)) => {
                    drop_guard.armed = false;
                    let mapped = if !tool.read_only_hint() && call.has_committed() {
                        call.map_write_error(tool.name(), error)
                    } else {
                        error
                    };
                    if should_abort_tentative_plans(&mapped) {
                        box_future(|| call.abort_tentative_plans()).await;
                    }
                    result = Err(mapped);
                }
                Err(error) => {
                    tracing::warn!(
                        code = error.code(),
                        "external agent telemetry completion failed"
                    );
                    let mapped = if !tool.read_only_hint() && call.has_committed() {
                        call.map_write_error(tool.name(), error)
                    } else {
                        error
                    };
                    if should_abort_tentative_plans(&mapped) {
                        box_future(|| call.abort_tentative_plans()).await;
                    }
                    result = Err(mapped);
                }
            }
        }
        if needs_audit {
            if result.is_ok()
                && let Some(retrieval) = call.take_pending_retrieval()
                && let Err(error) = box_future(|| {
                    self.telemetry
                        .record_agent_retrieval(call.account(), retrieval)
                })
                .await
            {
                // The tool already completed its read before retrieval logging
                // failed: preserve staged cross-Space taint and keep `call.egress`
                // intact for non-auth failures, while discarding uncommitted
                // egress on `AuthenticationFailed`.
                if !matches!(error, PortError::Domain(DomainError::AuthenticationFailed)) {
                    call.preserve_egress_on_transient_error();
                }
                result = Err(error);
            }

            let (outcome, failure) = match &result {
                Ok(_) => (AgentOutcome::Succeeded, None),
                Err(error) => classify_failure(error),
            };
            let output_bytes = result
                .as_ref()
                .map_or(0, |result| result.content[0].text.len() as u64);
            let telemetry = box_future(|| {
                self.telemetry.finish_agent_call(
                    MaintenanceContext {
                        authority: ServiceAuthority::admit(ServicePurpose::Telemetry),
                        budget: CallBudget {
                            request: call.request.clone(),
                            cancellation: Cancellation::default(),
                            remaining: Duration::from_secs(2),
                        },
                    },
                    FinishAgentCall {
                        call: call.call_id.clone(),
                        outcome,
                        failure,
                        output_bytes,
                        detail: None,
                    },
                )
            })
            .await;
            drop_guard.armed = false;
            if let Err(error) = telemetry {
                tracing::warn!(code = error.code(), "agent telemetry completion failed");
            }
        }
        let merge_settled_taint = |final_egress: &BranchEgressScope| {
            if !call.is_in_app() {
                caller_taint.merge(call.auth.taint());
                return;
            }
            let non_external =
                call.auth.taint().bits() & !notarium_core::auth::TAINT_EXTERNAL_SPACE;
            if non_external != 0 {
                caller_taint.mark_bits(non_external);
            }
            let has_surviving_foreign = final_egress.spaces().iter().any(|space| {
                call.auth
                    .pinned_write_space()
                    .is_some_and(|pin| space != pin && !call.auth.is_instance_space(space))
            });
            if has_surviving_foreign || (egress_overflowed && call.auth.taint().has_external_read())
            {
                caller_taint.mark_external_read();
            }
        };
        if let Ok(ref output) = result {
            merge_settled_taint(&output.egress);
            let _ = call.take_egress();
        }
        result.map_err(|error| {
            let commit_error = notarium_core::auth::PendingTaint::commits_on_error(&error)
                || call.preserves_error_egress()
                || egress_overflowed;
            let egress = if commit_error {
                let taken = call.take_egress();
                merge_settled_taint(&taken);
                taken
            } else {
                let _ = call.take_egress();
                BranchEgressScope::default()
            };
            Box::new(ToolCallFailure {
                error,
                egress,
                egress_overflowed,
            })
        })
    }
}

pub(crate) struct ToolCallFailure {
    pub(crate) error: PortError,
    pub(crate) egress: BranchEgressScope,
    pub(crate) egress_overflowed: bool,
}

impl ToolCallFailure {
    pub(crate) fn aborts_runtime(&self) -> bool {
        self.egress_overflowed
            || matches!(
                &self.error,
                PortError::Domain(DomainError::AuthenticationFailed)
            )
            || matches!(
                &self.error,
                PortError::Cancelled(failure)
                    | PortError::DeadlineExceeded(failure)
                    | PortError::Unavailable(failure)
                    | PortError::Internal(failure)
                    if failure.effect() == notarium_core::error::CommitEffect::Unknown
            )
    }
}

#[inline(never)]
pub(super) fn box_future<'a, T, Fut>(
    make: impl FnOnce() -> Fut,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = T> + Send + 'a>>
where
    Fut: std::future::Future<Output = T> + Send + 'a,
{
    Box::pin(make())
}

pub(super) fn should_revalidate_external_error(error: &PortError) -> bool {
    matches!(
        error,
        PortError::Domain(domain)
            if !matches!(
                domain,
                DomainError::AuthenticationFailed | DomainError::RateLimited { .. }
            )
    )
}

fn check_target(auth: &EngineAuthContext, target: &EgressTarget) -> Result<(), PortError> {
    match target {
        EgressTarget::ExternalMcp if auth.is_external_principal() => Ok(()),
        EgressTarget::InAppProvider { .. }
            if matches!(
                auth.kind(),
                PrincipalKind::AgentRun(_) | PrincipalKind::Keeper(_)
            ) && !auth.is_proposal_read() =>
        {
            Ok(())
        }
        _ => Err(DomainError::AccessDenied.into()),
    }
}

fn allowed(auth: &EngineAuthContext, tool: ToolName) -> bool {
    match auth.kind() {
        PrincipalKind::SearchIndexing => false,
        PrincipalKind::DirectHuman => true,
        PrincipalKind::Pat | PrincipalKind::OAuth { .. } => {
            !tool.writes() || auth.bearer_scope() == Some(BearerScope::Write)
        }
        PrincipalKind::AgentRun(_) => tool != ToolName::StartSession,
        PrincipalKind::Keeper(_) => matches!(
            tool,
            ToolName::Whoami
                | ToolName::GetMyProjects
                | ToolName::ListAbilities
                | ToolName::GetAbility
                | ToolName::ListNotes
                | ToolName::GetNote
                | ToolName::Search
                | ToolName::Recall
                | ToolName::RememberAboutUser
                | ToolName::RememberAboutProject
        ),
    }
}

pub(super) fn command_actor(auth: &EngineAuthContext) -> &str {
    match auth.kind() {
        PrincipalKind::AgentRun(run) | PrincipalKind::Keeper(run) => run.as_str(),
        _ => auth.grant().as_str(),
    }
}

const MAX_SELECTION_CACHE: usize = 4096;
type SelectionCacheKey = SpaceId;
type SelectionCache =
    std::sync::Mutex<std::collections::HashMap<SelectionCacheKey, Option<ProviderSelection>>>;

pub(super) struct NarrowedSpace {
    pub scope: SpaceContext,
    pub allowed_classes: Option<std::collections::BTreeSet<notarium_core::classes::DocClass>>,
    pub project_only: Option<FolderRef>,
}

#[derive(Clone, Copy, Eq, PartialEq, Ord, PartialOrd)]
pub(super) enum ForeignSpaceWitnessKind {
    Metadata,
    Projects,
    Skill,
}

pub(in crate::mcp) fn is_destination_validation_error(error: &PortError) -> bool {
    matches!(
        error,
        PortError::Domain(DomainError::ValidationFailed { diagnostic })
            if matches!(
                diagnostic.reason,
                ValidationReason::InvalidPathComponent | ValidationReason::InvalidAuthority
            )
    )
}

type HiddenFolderKey = (SpaceId, Option<FolderId>, FolderId);

pub(super) enum CachedFolderWitness {
    Visible {
        project: Option<FolderId>,
        wide: bool,
    },
    Hidden,
}

struct ToolCallContext<'a> {
    registry: &'a ToolRegistry,
    auth: EngineAuthContext,
    target: EgressTarget,
    tool: ToolName,
    request: RequestId,
    request_key: CommandKey,
    request_hash: ContentDigest,
    call_id: RequestId,
    deadline: Instant,
    cancellation: Cancellation,
    egress: std::sync::Mutex<BranchEgressScope>,
    egress_overflowed: std::sync::atomic::AtomicBool,
    preserve_error_egress: std::sync::atomic::AtomicBool,
    selection_cache: SelectionCache,
    witnessed_project_skill_containers: std::sync::Mutex<
        std::collections::HashMap<
            (SpaceId, FolderId),
            Option<notarium_core::classes::ClassifiedMetadata>,
        >,
    >,
    witnessed_hidden_folders:
        std::sync::Mutex<std::collections::HashMap<HiddenFolderKey, CachedFolderWitness>>,
    tentative_plans: std::sync::Mutex<Vec<CommandKey>>,
    pending_retrieval: std::sync::Mutex<Option<notarium_core::ports::AgentRetrieval>>,
    committed: std::sync::atomic::AtomicBool,
    replayed: std::sync::atomic::AtomicBool,
    check_writes: std::sync::atomic::AtomicBool,
    check_ability_writes: std::sync::atomic::AtomicBool,
    confirmed_proposal: bool,
    personal_source: Option<HistoryScope>,
    personal_source_mismatch: std::sync::atomic::AtomicBool,
}

impl<'a> ToolCallContext<'a> {
    pub(super) fn check_personal_source(&self, scope: &HistoryScope) -> Result<(), PortError> {
        if let Some(source) = &self.personal_source
            && source.space_id == scope.space_id
            && let Err(err) = source.check(scope)
        {
            self.personal_source_mismatch
                .store(true, std::sync::atomic::Ordering::Release);
            return Err(self.collapse_hidden(err.into()));
        }
        Ok(())
    }

    pub(super) fn has_personal_source_mismatch(&self) -> bool {
        self.personal_source_mismatch
            .load(std::sync::atomic::Ordering::Acquire)
    }

    pub(super) fn is_in_app(&self) -> bool {
        matches!(self.target, EgressTarget::InAppProvider { .. })
    }

    pub(super) fn authorize_space_write(&self, scope: &SpaceContext) -> Result<(), PortError> {
        let space_id = &scope.scope().space_id;
        if self
            .auth
            .pinned_write_space()
            .is_some_and(|pin| pin != space_id)
        {
            return Err(DomainError::SpaceReadOnly.into());
        }
        scope.auth().authorize_space_write_static(space_id)?;
        Ok(())
    }

    pub(super) fn collapse_hidden(&self, error: PortError) -> PortError {
        collapse_hidden_error(self.is_in_app(), error)
    }

    async fn confine_space_details(
        &self,
        mut scope: SpaceContext,
    ) -> Result<NarrowedSpace, PortError> {
        if !self.is_in_app() {
            return Ok(NarrowedSpace {
                scope,
                allowed_classes: None,
                project_only: None,
            });
        }
        let Some(selection) = self
            .provider_selection(&scope)
            .await
            .map_err(|err| self.collapse_hidden(err))?
        else {
            return Err(DomainError::ResourceNotFound.into());
        };
        let allowed: std::collections::BTreeSet<notarium_core::classes::DocClass> = selection
            .policy
            .allowed_classes
            .into_iter()
            .filter(|class| *class != notarium_core::classes::DocClass::EncryptedNote)
            .collect();
        if allowed.is_empty() {
            return Err(DomainError::ResourceNotFound.into());
        }
        scope = scope
            .restrict_read_classes(&allowed)
            .map_err(|err| self.collapse_hidden(err.into()))?;
        if let Some(required) = &selection.project_only {
            scope = scope
                .restrict_to_project(required)
                .map_err(|err| self.collapse_hidden(err.into()))?;
        }
        Ok(NarrowedSpace {
            scope,
            allowed_classes: Some(allowed),
            project_only: selection.project_only,
        })
    }

    pub(super) async fn try_narrowed_space(
        &self,
        scope: HistoryScope,
    ) -> Result<Option<NarrowedSpace>, PortError> {
        self.check_personal_source(&scope)?;
        let ctx = match self.raw_space(scope) {
            Ok(ctx) => ctx,
            Err(error) if self.is_in_app() && corpus::hidden(&error) => return Ok(None),
            Err(error) => return Err(error),
        };
        match self.confine_space_details(ctx).await {
            Ok(narrowed) => Ok(Some(narrowed)),
            Err(error) if self.is_in_app() && corpus::hidden(&error) => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// Fail-closed space confinement chokepoint: for `InAppProvider`, intersects
    /// the Space's `read_classes` (which also narrows non-`AgentMemory` `write_classes`
    /// via `reconcile_in_app_provider_infallible` while keeping blind `AgentMemory`
    /// where granted) and `project_root` with live `provider_selection` consent.
    /// For non-provider callers, returns `scope` unchanged.
    pub(super) async fn confine_scope(
        &self,
        scope: SpaceContext,
    ) -> Result<SpaceContext, PortError> {
        self.confine_space_details(scope)
            .await
            .map(|narrowed| narrowed.scope)
    }

    pub(super) async fn confined_space(
        &self,
        scope: HistoryScope,
    ) -> Result<SpaceContext, PortError> {
        self.check_personal_source(&scope)?;
        let ctx = self
            .raw_space(scope)
            .map_err(|err| self.collapse_hidden(err))?;
        self.confine_scope(ctx).await
    }

    pub(super) async fn confined_compact_space(
        &self,
        scope: HistoryScope,
    ) -> Result<SpaceContext, PortError> {
        self.check_personal_source(&scope)?;
        let ctx = self
            .raw_compact_space(scope)
            .map_err(|err| self.collapse_hidden(err))?;
        self.confine_scope(ctx).await
    }

    pub(super) fn set_pending_retrieval(&self, retrieval: notarium_core::ports::AgentRetrieval) {
        *self
            .pending_retrieval
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(retrieval);
    }

    fn take_pending_retrieval(&self) -> Option<notarium_core::ports::AgentRetrieval> {
        self.pending_retrieval
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
    }

    pub(super) fn mark_write_outcome(&self, replayed: bool) {
        if replayed {
            self.mark_replayed();
        } else {
            self.mark_committed();
        }
    }

    fn mark_committed(&self) {
        self.committed
            .store(true, std::sync::atomic::Ordering::Release);
        self.selection_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.tentative_plans
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    pub(super) fn mark_batch_item_outcome(&self, key: &CommandKey, replayed: bool) {
        if replayed {
            self.mark_replayed();
        } else {
            self.committed
                .store(true, std::sync::atomic::Ordering::Release);
            self.selection_cache
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clear();
        }
        self.tentative_plans
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|item| item != key);
    }

    pub(super) fn mark_replayed(&self) {
        self.replayed
            .store(true, std::sync::atomic::Ordering::Release);
        self.selection_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }

    pub(super) fn has_committed(&self) -> bool {
        self.committed.load(std::sync::atomic::Ordering::Acquire)
            || self.replayed.load(std::sync::atomic::Ordering::Acquire)
    }

    pub(super) fn has_real_commit(&self) -> bool {
        self.committed.load(std::sync::atomic::Ordering::Acquire)
    }

    fn map_write_error(&self, label: &str, error: PortError) -> PortError {
        // Only a new effect can turn a rate limit into an uncertain commit.
        let committed = if matches!(error, PortError::Domain(_)) {
            self.has_real_commit()
        } else {
            self.has_committed()
        };
        note_tools::batch_operational_error(label, error, committed)
    }

    fn journal_actor(&self) -> &str {
        if self.confirmed_proposal {
            self.auth.principal().as_str()
        } else {
            command_actor(&self.auth)
        }
    }

    pub(super) async fn ability_summary(
        &self,
        identity: AbilityIdentity,
    ) -> Result<notarium_core::ports::catalog::AbilitySummary, PortError> {
        self.registry
            .catalog
            .ability_summary(self.account(), identity)
            .await
    }

    pub(super) fn mark_disclosed_write_capability(&self) {
        self.check_writes
            .store(true, std::sync::atomic::Ordering::Release);
    }

    pub(super) fn mark_disclosed_editable_ability(&self) {
        self.check_writes
            .store(true, std::sync::atomic::Ordering::Release);
        self.check_ability_writes
            .store(true, std::sync::atomic::Ordering::Release);
    }

    /// Verify that the live `EngineAuthContext` has not been narrowed relative
    /// to this call's admitted baseline (`fresh ≽ self.auth`).
    pub(super) fn revalidate_external_reads_with(
        &self,
        fresh: &EngineAuthContext,
    ) -> Result<(), PortError> {
        if !matches!(self.target, EgressTarget::ExternalMcp) {
            return Ok(());
        }
        self.auth.check_external_read_not_narrowed(fresh)?;
        if !allowed(fresh, self.tool) {
            return Err(DomainError::AccessDenied.into());
        }
        let check_writes = self.check_writes.load(std::sync::atomic::Ordering::Acquire);
        let check_ability_writes = self
            .check_ability_writes
            .load(std::sync::atomic::Ordering::Acquire);
        self.auth
            .check_external_not_narrowed(fresh, check_writes, check_ability_writes)?;
        Ok(())
    }

    fn detached_human(&self, auth: EngineAuthContext) -> ToolCallContext<'a> {
        ToolCallContext {
            registry: self.registry,
            auth,
            target: EgressTarget::ExternalMcp,
            tool: self.tool,
            request: self.request.clone(),
            request_key: self.request_key.clone(),
            request_hash: self.request_hash,
            call_id: self.call_id.clone(),
            deadline: self.deadline,
            cancellation: self.cancellation.clone(),
            egress: std::sync::Mutex::new(BranchEgressScope::default()),
            egress_overflowed: std::sync::atomic::AtomicBool::new(false),
            preserve_error_egress: std::sync::atomic::AtomicBool::new(false),
            selection_cache: std::sync::Mutex::new(std::collections::HashMap::new()),
            witnessed_project_skill_containers: Default::default(),
            witnessed_hidden_folders: Default::default(),
            tentative_plans: std::sync::Mutex::new(Vec::new()),
            pending_retrieval: std::sync::Mutex::new(None),
            committed: std::sync::atomic::AtomicBool::new(false),
            replayed: std::sync::atomic::AtomicBool::new(false),
            check_writes: std::sync::atomic::AtomicBool::new(
                self.check_writes.load(std::sync::atomic::Ordering::Acquire),
            ),
            check_ability_writes: std::sync::atomic::AtomicBool::new(
                self.check_ability_writes
                    .load(std::sync::atomic::Ordering::Acquire),
            ),
            confirmed_proposal: false,
            personal_source: None,
            personal_source_mismatch: std::sync::atomic::AtomicBool::new(false),
        }
    }

    fn confirmed(
        registry: &'a ToolRegistry,
        auth: EngineAuthContext,
        budget: CallBudget,
        tool: ToolName,
        proposal: ContentDigest,
    ) -> Result<Self, PortError> {
        Ok(Self {
            registry,
            auth,
            tool,
            target: EgressTarget::ExternalMcp,
            request: budget.request,
            request_key: derive_key("notarium.proposal.approval.v1", &[proposal.as_bytes()]),
            request_hash: proposal,
            call_id: new_request_id()?,
            deadline: deadline_from(budget.remaining),
            cancellation: budget.cancellation,
            egress: std::sync::Mutex::new(BranchEgressScope::default()),
            egress_overflowed: std::sync::atomic::AtomicBool::new(false),
            preserve_error_egress: std::sync::atomic::AtomicBool::new(false),
            selection_cache: std::sync::Mutex::new(std::collections::HashMap::new()),
            witnessed_project_skill_containers: Default::default(),
            witnessed_hidden_folders: Default::default(),
            tentative_plans: std::sync::Mutex::new(Vec::new()),
            pending_retrieval: std::sync::Mutex::new(None),
            committed: std::sync::atomic::AtomicBool::new(false),
            replayed: std::sync::atomic::AtomicBool::new(false),
            check_writes: std::sync::atomic::AtomicBool::new(
                !tool.read_only_hint() || matches!(tool, ToolName::Whoami),
            ),
            check_ability_writes: std::sync::atomic::AtomicBool::new(tool.ability_write()),
            confirmed_proposal: true,
            personal_source: None,
            personal_source_mismatch: std::sync::atomic::AtomicBool::new(false),
        })
    }

    fn account(&self) -> AccountContext {
        AccountContext::new(self.auth.clone(), self.budget())
    }

    fn raw_space(&self, scope: HistoryScope) -> Result<SpaceContext, PortError> {
        SpaceContext::new(self.auth.clone(), scope, self.budget()).map_err(Into::into)
    }

    fn raw_compact_space(&self, scope: HistoryScope) -> Result<SpaceContext, PortError> {
        let auth = self.auth.compact_for_space(&scope.space_id)?;
        SpaceContext::new(auth, scope, self.budget()).map_err(Into::into)
    }

    pub(super) fn post_write_scope(
        &self,
        writer: &SpaceContext,
    ) -> Result<SpaceContext, PortError> {
        self.invalidate_provider_selection(&writer.scope().space_id);
        self.clear_witness_caches();
        SpaceContext::new(writer.auth().clone(), writer.scope().clone(), self.budget())
            .map_err(Into::into)
    }

    pub(super) async fn confine_post_write_scope(
        &self,
        scope: SpaceContext,
    ) -> Result<SpaceContext, PortError> {
        let scope = self.post_write_scope(&scope)?;
        if self.is_in_app() {
            self.confine_scope(scope).await
        } else {
            Ok(scope)
        }
    }

    /// Re-confine a post-write scope against live provider selection while
    /// preserving per-call read-only witness lookup caches (`hidden_folder_witnesses`
    /// is keyed by `(space_id, project_pin, folder_id)` and skill caches re-check
    /// live `provider_selection` + `can_view` on hit).
    pub(super) async fn reconfine_post_write_keeping_caches(
        &self,
        scope: SpaceContext,
    ) -> Result<SpaceContext, PortError> {
        self.invalidate_provider_selection(&scope.scope().space_id);
        let scope = SpaceContext::new(scope.auth().clone(), scope.scope().clone(), self.budget())?;
        if self.is_in_app() {
            self.confine_scope(scope).await
        } else {
            Ok(scope)
        }
    }

    async fn corpus_writer(&self, mut scope: SpaceContext) -> Result<SpaceContext, PortError> {
        self.check_personal_source(scope.scope())?;
        scope.budget = self.budget();
        if self.is_in_app() {
            scope = self.confine_scope(scope).await?;
        }
        let space_id = scope.scope().space_id.clone();
        let effect = match self.target {
            EgressTarget::ExternalMcp => CanonicalEffect::ExternalCorpusWrite,
            EgressTarget::InAppProvider { .. } => CanonicalEffect::AgentRuntimeWrite,
        };
        let result = self
            .registry
            .control
            .fence_canonical_effect(self.auth.clone(), scope, effect)
            .await;
        self.invalidate_provider_selection(&space_id);
        result.map_err(|err| {
            if self.is_in_app() && corpus::provider_hidden(&err) {
                DomainError::ResourceNotFound.into()
            } else {
                err
            }
        })
    }

    fn budget(&self) -> CallBudget {
        CallBudget {
            request: self.request.clone(),
            cancellation: self.cancellation.clone(),
            remaining: self.deadline.saturating_duration_since(Instant::now()),
        }
    }

    fn check_open_budget(&self) -> Result<(), PortError> {
        let budget = self.budget();
        if budget.cancellation.is_cancelled() {
            return Err(PortError::Cancelled(
                OperationalFailure::new(
                    derive_digest("notarium.mcp.cancelled.v1", &[self.tool.name().as_bytes()]),
                    CommitEffect::NotCommitted,
                    RetryAdvice::Never,
                    false,
                )
                .expect("valid cancellation failure"),
            ));
        }
        if budget.remaining.is_zero() {
            return Err(PortError::DeadlineExceeded(
                OperationalFailure::new(
                    derive_digest("notarium.mcp.deadline.v1", &[self.tool.name().as_bytes()]),
                    CommitEffect::NotCommitted,
                    RetryAdvice::Never,
                    false,
                )
                .expect("valid deadline failure"),
            ));
        }
        Ok(())
    }

    fn refresh_space(&self, scope: &SpaceContext) -> Result<SpaceContext, PortError> {
        self.check_open_budget()?;
        let mut next = scope.clone();
        next.budget = self.budget();
        Ok(next)
    }

    fn command_key(&self, label: &str, ordinal: u16) -> CommandKey {
        subcommand_key(&self.request_key, label, ordinal)
    }

    fn command_identity(&self, scope: &HistoryScope, label: &str, ordinal: u16) -> CommandIdentity {
        CommandIdentity {
            scope: scope.clone(),
            actor: self.auth.principal().clone(),
            key: self.command_key(label, ordinal),
            hash: self.request_hash,
        }
    }

    fn account_identity(
        &self,
        expected: ControlRevision,
        label: &str,
        ordinal: u16,
    ) -> AccountCommandIdentity {
        AccountCommandIdentity {
            owner: self.auth.principal().clone(),
            actor: self.auth.principal().clone(),
            key: self.command_key(label, ordinal),
            hash: self.request_hash,
            expected,
        }
    }

    async fn reserve_invocation(&self) -> Result<(), PortError> {
        let _ = self
            .record_journal_entry(
                "invocation",
                &self.request_key,
                self.request_hash,
                &true,
                false,
            )
            .await?;
        Ok(())
    }

    pub(super) async fn lookup_journal<T: DeserializeOwned>(
        &self,
        label: &str,
    ) -> Result<Option<T>, PortError> {
        self.lookup_journal_with_key(label, &self.request_key, self.request_hash)
            .await
    }

    async fn lookup_journal_with_key<T: DeserializeOwned>(
        &self,
        label: &str,
        request_key: &CommandKey,
        request_hash: ContentDigest,
    ) -> Result<Option<T>, PortError> {
        let key = McpDedupKey {
            actor: self.journal_actor().to_owned(),
            request_key: subcommand_key(request_key, label, 0),
            request_hash,
            operation: self.tool.name().to_owned(),
            caller: Some(self.call_id.clone()),
        };
        let Some(hit) = self
            .registry
            .control
            .lookup_mcp_dedup(self.account(), key)
            .await?
        else {
            return Ok(None);
        };
        serde_json::from_str(&hit.safe_result)
            .map(Some)
            .map_err(|_| invalid(ValidationReason::InvalidState))
    }

    async fn record_journal_with_key<T: Serialize + DeserializeOwned>(
        &self,
        label: &str,
        request_key: &CommandKey,
        request_hash: ContentDigest,
        plan: &T,
    ) -> Result<(T, bool), PortError> {
        self.record_journal_entry(label, request_key, request_hash, plan, true)
            .await
    }

    async fn record_journal_entry<T: Serialize + DeserializeOwned>(
        &self,
        label: &str,
        request_key: &CommandKey,
        request_hash: ContentDigest,
        plan: &T,
        tentative: bool,
    ) -> Result<(T, bool), PortError> {
        let dedup_key = subcommand_key(request_key, label, 0);
        let key = McpDedupKey {
            actor: self.journal_actor().to_owned(),
            request_key: dedup_key.clone(),
            request_hash,
            operation: self.tool.name().to_owned(),
            caller: Some(self.call_id.clone()),
        };
        let safe_result =
            serde_json::to_string(plan).map_err(|_| invalid(ValidationReason::InvalidState))?;
        let hit = self
            .registry
            .control
            .record_mcp_dedup(
                self.account(),
                McpDedupRecord {
                    key,
                    safe_result,
                    effect: AgentEffect::None,
                    ttl_ms: JOURNAL_TTL_MS,
                    tentative,
                },
            )
            .await?;
        if tentative && !hit.replayed {
            let mut plans = self
                .tentative_plans
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if !plans.contains(&dedup_key) {
                plans.push(dedup_key);
            }
        }
        let parsed = serde_json::from_str(&hit.safe_result)
            .map_err(|_| invalid(ValidationReason::InvalidState))?;
        Ok((parsed, hit.replayed))
    }

    pub(super) fn journal_key(request_key: &CommandKey, label: &str) -> CommandKey {
        subcommand_key(request_key, label, 0)
    }

    pub(super) async fn abort_tentative_plans(&self) {
        let keys = self
            .tentative_plans
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if self.abort_tentative_keys(keys.clone()).await {
            let mut plans = self
                .tentative_plans
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            plans.retain(|item| !keys.contains(item));
        }
    }

    pub(super) async fn abort_tentative_key(&self, key: CommandKey) {
        let present = self
            .tentative_plans
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains(&key);
        if present && self.abort_tentative_keys(vec![key.clone()]).await {
            let mut plans = self
                .tentative_plans
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            plans.retain(|item| item != &key);
        }
    }

    async fn abort_tentative_keys(&self, keys: Vec<CommandKey>) -> bool {
        if keys.is_empty() {
            return true;
        }
        for attempt in 0..2 {
            let res = self
                .registry
                .control
                .abort_tentative_mcp_dedup(
                    MaintenanceContext {
                        authority: ServiceAuthority::admit(ServicePurpose::Telemetry),
                        budget: CallBudget {
                            request: self.request.clone(),
                            cancellation: Cancellation::default(),
                            remaining: Duration::from_secs(2),
                        },
                    },
                    self.auth.principal().clone(),
                    self.journal_actor().to_owned(),
                    keys.clone(),
                    self.call_id.clone(),
                )
                .await;
            match res {
                Ok(()) => return true,
                Err(error) => {
                    tracing::warn!(
                        code = error.code(),
                        attempt,
                        "tentative mcp_dedup abort cleanup failed"
                    );
                    if attempt == 0
                        && !matches!(
                            error,
                            PortError::Domain(
                                DomainError::AuthenticationFailed | DomainError::AccessDenied
                            )
                        )
                    {
                        tokio::time::sleep(Duration::from_millis(25)).await;
                        continue;
                    }
                    return false;
                }
            }
        }
        false
    }

    async fn journal_plan<
        T: Serialize + DeserializeOwned,
        F: Future<Output = Result<T, PortError>>,
    >(
        &self,
        label: &str,
        build: impl FnOnce() -> F,
    ) -> Result<(T, bool), PortError> {
        self.journal_plan_with_key(label, &self.request_key, self.request_hash, build)
            .await
    }

    async fn journal_plan_with_key<
        T: Serialize + DeserializeOwned,
        F: Future<Output = Result<T, PortError>>,
    >(
        &self,
        label: &str,
        request_key: &CommandKey,
        request_hash: ContentDigest,
        build: impl FnOnce() -> F,
    ) -> Result<(T, bool), PortError> {
        if let Some(hit) = self
            .lookup_journal_with_key::<T>(label, request_key, request_hash)
            .await?
        {
            self.mark_replayed();
            return Ok((hit, true));
        }
        let build_checkpoint = self.egress_checkpoint();
        let plan = match build().await {
            Ok(plan) => plan,
            Err(error)
                if matches!(
                    error,
                    PortError::Domain(
                        DomainError::ResourceNotFound
                            | DomainError::RevisionConflict { .. }
                            | DomainError::PathConflict { .. }
                            | DomainError::ValidationFailed { .. }
                    )
                ) =>
            {
                if let Some(hit) = self
                    .lookup_journal_with_key::<T>(label, request_key, request_hash)
                    .await?
                {
                    self.rollback_egress(build_checkpoint);
                    self.mark_replayed();
                    return Ok((hit, true));
                }
                return Err(error);
            }
            Err(error) => return Err(error),
        };
        let (saved, replayed) = self
            .record_journal_with_key(label, request_key, request_hash, &plan)
            .await?;
        if replayed {
            self.rollback_egress(build_checkpoint);
            self.mark_replayed();
        }
        Ok((saved, replayed))
    }

    fn cache_selection(&self, key: SelectionCacheKey, value: Option<ProviderSelection>) {
        let mut cache = self
            .selection_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        if cache.len() >= MAX_SELECTION_CACHE {
            cache.clear();
        }
        cache.insert(key, value);
    }

    async fn provider_selection(
        &self,
        source: &SpaceContext,
    ) -> Result<Option<ProviderSelection>, PortError> {
        let EgressTarget::InAppProvider {
            provider,
            model,
            primary_project,
        } = &self.target
        else {
            return Ok(None);
        };
        let Some(source_grant) = source.auth().spaces().get(&source.scope().space_id) else {
            return Err(DomainError::ResourceNotFound.into());
        };
        if self.auth.is_instance_space(&source.scope().space_id) {
            if !source_grant
                .read_classes
                .contains(&notarium_core::classes::DocClass::Skill)
            {
                return Err(DomainError::ResourceNotFound.into());
            }
            let instance_key = source.scope().space_id.clone();
            if let Some(cached) = self
                .selection_cache
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .get(&instance_key)
                .cloned()
            {
                return cached
                    .map(Some)
                    .ok_or_else(|| DomainError::ResourceNotFound.into());
            }
            let primary_space = self
                .auth
                .pinned_write_space()
                .ok_or(DomainError::AccessDenied)?;
            let catalog_space = self
                .registry
                .catalog
                .space(self.budget(), primary_space.clone())
                .await?;
            self.check_personal_source(&catalog_space.history)?;
            let primary_ctx =
                SpaceContext::new(self.auth.clone(), catalog_space.history, self.budget())?;
            let mut selection = match self
                .registry
                .control
                .select_provider(
                    primary_ctx,
                    SelectProvider {
                        kind: PreferenceModelKind::Completion,
                        resource: Some(provider.clone()),
                        model: Some(model.clone()),
                        project: primary_project.clone(),
                    },
                )
                .await
            {
                Ok(selection) => selection,
                Err(error) if corpus::hidden(&error) => {
                    self.cache_selection(instance_key, None);
                    return Err(DomainError::ResourceNotFound.into());
                }
                Err(error) => return Err(error),
            };
            if &selection.provider != provider
                || &selection.policy.provider != provider
                || &selection.model != model
                || selection.project != *primary_project
            {
                return Err(invalid(ValidationReason::SourceMismatch));
            }
            if !selection
                .policy
                .allowed_classes
                .contains(&notarium_core::classes::DocClass::Skill)
            {
                self.cache_selection(instance_key, None);
                return Err(DomainError::ResourceNotFound.into());
            }
            selection.project_only = None;
            self.cache_selection(instance_key, Some(selection.clone()));
            return Ok(Some(selection));
        }
        let is_primary = self.auth.pinned_write_space() == Some(&source.scope().space_id);
        let project = if is_primary {
            primary_project.clone()
        } else {
            None
        };
        let cache_key = source.scope().space_id.clone();
        let mut selection = if let Some(cached) = self
            .selection_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&cache_key)
            .cloned()
        {
            cached.ok_or(DomainError::ResourceNotFound)?
        } else {
            // Query live provider consent with the tool call's authoritative
            // session `self.auth` compacted to the target and primary Spaces
            // (`O(1)` clone), not a locally `restrict_to_project`-filtered
            // `SpaceContext`.
            let selection_ctx = self.raw_compact_space(source.scope().clone())?;
            let fetched = match self
                .registry
                .control
                .select_provider(
                    selection_ctx,
                    SelectProvider {
                        kind: PreferenceModelKind::Completion,
                        resource: Some(provider.clone()),
                        model: Some(model.clone()),
                        project: project.clone(),
                    },
                )
                .await
            {
                Ok(selection) => selection,
                Err(error) if corpus::hidden(&error) => {
                    self.cache_selection(cache_key, None);
                    return Err(DomainError::ResourceNotFound.into());
                }
                Err(error) => return Err(error),
            };
            if &fetched.provider != provider
                || &fetched.policy.provider != provider
                || &fetched.model != model
                || fetched.project != project
            {
                return Err(invalid(ValidationReason::SourceMismatch));
            }
            if !is_primary && fetched.project_only.is_some() {
                self.cache_selection(cache_key, None);
                return Err(DomainError::ResourceNotFound.into());
            }
            self.cache_selection(cache_key, Some(fetched.clone()));
            fetched
        };
        if let Some(root) = source_grant.project_root.as_ref()
            && selection
                .project_only
                .as_ref()
                .is_some_and(|confined| &confined.folder_id != root)
        {
            return Err(DomainError::ResourceNotFound.into());
        }
        selection
            .policy
            .allowed_classes
            .retain(|class| source_grant.read_classes.contains(class));
        if selection.policy.allowed_classes.is_empty() {
            return Err(DomainError::ResourceNotFound.into());
        }
        Ok(Some(selection))
    }

    pub(super) fn invalidate_provider_selection(&self, space_id: &SpaceId) {
        self.selection_cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(space_id);
    }

    fn take_egress(&self) -> BranchEgressScope {
        let mut guard = self.egress.lock().unwrap_or_else(|err| err.into_inner());
        std::mem::take(&mut *guard)
    }

    pub(super) fn preserve_egress_on_transient_error(&self) {
        self.preserve_error_egress
            .store(true, std::sync::atomic::Ordering::Release);
    }

    fn preserves_error_egress(&self) -> bool {
        self.preserve_error_egress
            .load(std::sync::atomic::Ordering::Acquire)
    }

    fn egress_overflowed(&self) -> bool {
        self.egress_overflowed
            .load(std::sync::atomic::Ordering::Acquire)
    }

    pub(super) fn egress_checkpoint(&self) -> BranchEgressScope {
        self.egress
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .clone()
    }

    pub(super) fn rollback_egress(&self, checkpoint: BranchEgressScope) {
        *self.egress.lock().unwrap_or_else(|err| err.into_inner()) = checkpoint;
        self.clear_witness_caches();
    }

    /// Restore `self.egress` to `checkpoint` without clearing read-only per-call
    /// witness lookup caches (`hidden_folder_witnesses`, `witnessed_project_skill_containers`),
    /// used for atomic per-item rollback inside a single batched cut.
    pub(super) fn restore_egress(&self, checkpoint: BranchEgressScope) {
        *self.egress.lock().unwrap_or_else(|err| err.into_inner()) = checkpoint;
    }

    pub(super) fn rollback_uncommitted_hidden(
        &self,
        checkpoint: BranchEgressScope,
        error: &PortError,
    ) {
        if !self.has_real_commit() && corpus::provider_hidden(error) {
            self.rollback_egress(checkpoint);
        }
    }

    pub(super) fn egress_delta_since(&self, checkpoint: &BranchEgressScope) -> BranchEgressScope {
        let guard = self.egress.lock().unwrap_or_else(|err| err.into_inner());
        guard.difference(checkpoint)
    }

    pub(super) fn strip_egress_notes_since(
        &self,
        checkpoint: &BranchEgressScope,
        strip_ids: &std::collections::BTreeSet<NoteId>,
    ) {
        if strip_ids.is_empty() {
            return;
        }
        let mut guard = self.egress.lock().unwrap_or_else(|err| err.into_inner());
        guard.notes.retain(|witness| {
            !strip_ids.contains(&witness.reference.note_id) || checkpoint.notes.contains(witness)
        });
    }

    /// Re-verify every witness recorded in `delta` (and any optional required
    /// `(history, class, project)` scope) against live provider selection,
    /// authorization, and note/folder freshness without mutating `self.egress`.
    pub(super) async fn egress_delta_live_allowed_fresh(
        &self,
        delta: &BranchEgressScope,
        required_scope: Option<(
            &HistoryScope,
            Option<notarium_core::classes::DocClass>,
            Option<RequiredProjectScope<'_>>,
        )>,
    ) -> Result<bool, PortError> {
        self.egress_delta_live_allowed_with(delta, required_scope, |_| true)
            .await
    }

    async fn egress_delta_live_allowed_with<F: Fn(&SpaceContext) -> bool>(
        &self,
        delta: &BranchEgressScope,
        required_scope: Option<(
            &HistoryScope,
            Option<notarium_core::classes::DocClass>,
            Option<RequiredProjectScope<'_>>,
        )>,
        allow_required_scope: F,
    ) -> Result<bool, PortError> {
        if !self.is_in_app() {
            return Ok(true);
        }
        if delta.is_empty() && required_scope.is_none() {
            return Ok(true);
        }
        let deltas = if delta.is_empty() {
            Vec::new()
        } else {
            vec![delta]
        };
        let known = required_scope.map(|(history, class, project)| RejectedKnownScope::Boundary {
            history,
            class,
            project,
        });
        let cut = Box::pin(self.verify_egress_batch_fresh(&deltas, &[], known.as_slice())).await?;
        if let Some(source) = &self.personal_source
            && !cut.known_scope_allowed(&RejectedKnownScope::SpaceOnly(source))
        {
            return Ok(false);
        }
        Ok(cut.delta_allowed_with(self, delta, required_scope, allow_required_scope))
    }

    /// Batched `O(S)` live consent and witness-freshness verifier for proposal
    /// planners and batch error settlement: fetches note metadata and folder
    /// disclosures once per unique Space across all candidate deltas and known
    /// scopes, then re-confines every Space after async reads so every delta,
    /// known scope, and foreign Space is evaluated against one consistent
    /// post-read cut.
    pub(super) async fn verify_egress_batch_fresh(
        &self,
        deltas: &[&BranchEgressScope],
        foreign_spaces: &[SpaceId],
        known_scopes: &[RejectedKnownScope<'_>],
    ) -> Result<EgressBatchCut, PortError> {
        let mut cut = EgressBatchCut::default();
        if !self.is_in_app() {
            return Ok(cut);
        }
        let mut spaces = std::collections::BTreeSet::<SpaceId>::new();
        let mut notes_by_space = std::collections::BTreeMap::<
            SpaceId,
            std::collections::BTreeSet<notarium_core::ids::NoteId>,
        >::new();
        let mut trashed_by_space = std::collections::BTreeMap::<
            SpaceId,
            std::collections::BTreeSet<notarium_core::ids::NoteId>,
        >::new();
        let mut folders_by_space =
            std::collections::BTreeMap::<SpaceId, std::collections::BTreeSet<FolderId>>::new();
        let mut any_system_ability = false;
        for delta in deltas {
            if delta.system_ability {
                any_system_ability = true;
            }
            spaces.extend(delta.spaces());
            for w in &delta.notes {
                notes_by_space
                    .entry(w.reference.space_id.clone())
                    .or_default()
                    .insert(w.reference.note_id.clone());
            }
            for w in &delta.folders {
                folders_by_space
                    .entry(w.reference.space_id.clone())
                    .or_default()
                    .insert(w.reference.folder_id.clone());
            }
        }
        for space_id in foreign_spaces {
            spaces.insert(space_id.clone());
        }
        for known in known_scopes {
            let history = known.history();
            spaces.insert(history.space_id.clone());
            match known {
                RejectedKnownScope::NoteFacts { history, facts } => {
                    if let Some(note_id) = &facts.note {
                        notes_by_space
                            .entry(history.space_id.clone())
                            .or_default()
                            .insert(note_id.clone());
                    }
                }
                RejectedKnownScope::NoteMetadata { history, meta } => {
                    notes_by_space
                        .entry(history.space_id.clone())
                        .or_default()
                        .insert(meta.reference().note_id.clone());
                }
                RejectedKnownScope::TrashedNote { history, note_id } => {
                    trashed_by_space
                        .entry(history.space_id.clone())
                        .or_default()
                        .insert((*note_id).clone());
                }
                RejectedKnownScope::SpaceOnly(_)
                | RejectedKnownScope::Boundary { .. }
                | RejectedKnownScope::Classes { .. } => {}
            }
        }
        if any_system_ability && let Some(pin) = self.auth.pinned_write_space() {
            spaces.insert(pin.clone());
        }
        if let Some(source) = &self.personal_source {
            spaces.insert(source.space_id.clone());
        }
        const MAX_VERIFY_ATTEMPTS: usize = 2;
        for attempt in 0..MAX_VERIFY_ATTEMPTS {
            cut.spaces.clear();
            let mut snapshots = std::collections::BTreeMap::<
                SpaceId,
                (HistoryScope, notarium_core::ids::SpaceSeq),
            >::new();
            let mut spaces_with_async_reads = std::collections::BTreeSet::<SpaceId>::new();
            let mut need_retry = false;
            for space_id in &spaces {
                self.invalidate_provider_selection(space_id);
                let live_space = match session::readable_space(self, space_id).await {
                    Ok(space) => space,
                    Err(err) if corpus::hidden(&err) => {
                        cut.spaces.insert(
                            space_id.clone(),
                            SpaceFreshCut {
                                live: None,
                                notes: std::collections::BTreeMap::new(),
                                trashed_notes: std::collections::BTreeMap::new(),
                                folders: std::collections::BTreeMap::new(),
                            },
                        );
                        continue;
                    }
                    Err(err) => return Err(err),
                };
                if self.check_personal_source(&live_space.history).is_err() {
                    cut.spaces.insert(
                        space_id.clone(),
                        SpaceFreshCut {
                            live: None,
                            notes: std::collections::BTreeMap::new(),
                            trashed_notes: std::collections::BTreeMap::new(),
                            folders: std::collections::BTreeMap::new(),
                        },
                    );
                    continue;
                }
                let pre_snapshot = (live_space.history.clone(), live_space.last_seq);
                let mut incarnation_drifted = false;
                let mut live = match self
                    .raw_compact_space(live_space.history)
                    .map_err(|err| self.collapse_hidden(err))
                {
                    Ok(base) => match self.confine_scope(base).await {
                        Ok(scope) => Some(scope),
                        Err(err) if is_history_incarnation_mismatch(&err) => {
                            incarnation_drifted = true;
                            None
                        }
                        Err(err) if corpus::hidden(&err) => None,
                        Err(err) => return Err(err),
                    },
                    Err(err) if corpus::hidden(&err) => None,
                    Err(err) => return Err(err),
                };
                let mut live_notes = std::collections::BTreeMap::new();
                let mut live_trashed_notes = std::collections::BTreeMap::new();
                let mut live_folders = std::collections::BTreeMap::new();
                if let Some(scope) = &live {
                    let want_active = notes_by_space.get(space_id);
                    let want_trashed = trashed_by_space.get(space_id);
                    let mut note_ids = std::collections::BTreeSet::new();
                    if let Some(note_set) = want_active {
                        note_ids.extend(note_set.iter().cloned());
                    }
                    if let Some(trashed_set) = want_trashed {
                        note_ids.extend(trashed_set.iter().cloned());
                    }
                    if !note_ids.is_empty() {
                        spaces_with_async_reads.insert(space_id.clone());
                        let ids: Vec<_> = note_ids.into_iter().collect();
                        match self.fetch_live_note_metadata_chunked(scope, &ids).await {
                            Ok(metas) => {
                                for (id, meta) in metas {
                                    if want_active.is_some_and(|set| set.contains(&id))
                                        && !note_tools::is_note_metadata_hidden(&meta, false)
                                    {
                                        live_notes.insert(id.clone(), meta.clone());
                                    }
                                    if want_trashed.is_some_and(|set| set.contains(&id))
                                        && !note_tools::is_note_metadata_hidden(&meta, true)
                                        && meta.can_view(scope.auth()).is_ok()
                                    {
                                        match corpus::admit_note_metadata_write(self, scope, &meta)
                                            .await
                                        {
                                            Ok(()) => {
                                                live_trashed_notes.insert(id, meta);
                                            }
                                            Err(err) if is_history_incarnation_mismatch(&err) => {
                                                incarnation_drifted = true;
                                                break;
                                            }
                                            Err(err) if corpus::hidden(&err) => {}
                                            Err(err) => return Err(err),
                                        }
                                    }
                                }
                            }
                            Err(err) if is_history_incarnation_mismatch(&err) => {
                                incarnation_drifted = true;
                            }
                            Err(err) if corpus::hidden(&err) => {}
                            Err(err) => return Err(err),
                        }
                    }
                    if !incarnation_drifted
                        && let Some(folder_set) = folders_by_space.get(space_id)
                        && !folder_set.is_empty()
                    {
                        spaces_with_async_reads.insert(space_id.clone());
                        let fids: Vec<_> = folder_set.iter().cloned().collect();
                        match self.fetch_live_folder_projects(scope, &fids).await {
                            Ok(folders) => live_folders = folders,
                            Err(err) if is_history_incarnation_mismatch(&err) => {
                                incarnation_drifted = true;
                            }
                            Err(err) if corpus::hidden(&err) => {}
                            Err(err) => return Err(err),
                        }
                    }
                }
                if incarnation_drifted {
                    if attempt + 1 < MAX_VERIFY_ATTEMPTS {
                        need_retry = true;
                        break;
                    }
                    live = None;
                    live_notes.clear();
                    live_trashed_notes.clear();
                    live_folders.clear();
                }
                snapshots.insert(space_id.clone(), pre_snapshot);
                cut.spaces.insert(
                    space_id.clone(),
                    SpaceFreshCut {
                        live,
                        notes: live_notes,
                        trashed_notes: live_trashed_notes,
                        folders: live_folders,
                    },
                );
            }
            if need_retry {
                continue;
            }
            // Re-verify space incarnation, sequence stability across async
            // reads, and live provider confinement after all async fetches
            // complete. Retry once if any Space moved concurrently, otherwise
            // fail closed on the drifting Space.
            let any_async_reads = !spaces_with_async_reads.is_empty();
            let live_spaces = cut
                .spaces
                .values()
                .filter(|entry| entry.live.is_some())
                .count();
            let multi_space_live = cut.spaces.len() > 1 && live_spaces > 0;
            if any_async_reads || multi_space_live {
                for (space_id, entry) in &mut cut.spaces {
                    let Some(prev) = entry.live.take() else {
                        continue;
                    };
                    self.invalidate_provider_selection(space_id);
                    let post_space = match session::readable_space(self, space_id).await {
                        Ok(space) => space,
                        Err(err) if corpus::hidden(&err) => {
                            entry.clear();
                            continue;
                        }
                        Err(err) => return Err(err),
                    };
                    if self.check_personal_source(&post_space.history).is_err() {
                        entry.clear();
                        continue;
                    }
                    let Some((prev_history, prev_seq)) = snapshots.get(space_id) else {
                        entry.clear();
                        continue;
                    };
                    let history_drifted = post_space.history != *prev_history;
                    let seq_drifted = spaces_with_async_reads.contains(space_id)
                        && post_space.last_seq != *prev_seq;
                    if history_drifted || seq_drifted {
                        if attempt + 1 < MAX_VERIFY_ATTEMPTS {
                            need_retry = true;
                            break;
                        }
                        entry.clear();
                        continue;
                    }
                    let base = self.raw_compact_space(prev.scope().clone())?;
                    entry.live = match self.confine_scope(base).await {
                        Ok(scope) => Some(scope),
                        Err(err) if is_history_incarnation_mismatch(&err) => {
                            if attempt + 1 < MAX_VERIFY_ATTEMPTS {
                                need_retry = true;
                                break;
                            }
                            entry.clear();
                            None
                        }
                        Err(err) if corpus::hidden(&err) => {
                            entry.clear();
                            None
                        }
                        Err(err) => return Err(err),
                    };
                }
            }
            if !need_retry {
                break;
            }
        }
        Ok(cut)
    }

    pub(super) async fn fetch_live_note_metadata_chunked(
        &self,
        scope: &SpaceContext,
        ids: &[notarium_core::ids::NoteId],
    ) -> Result<std::collections::BTreeMap<notarium_core::ids::NoteId, ClassifiedMetadata>, PortError>
    {
        const NOTE_METADATA_BATCH_CHUNK: usize = 512;
        let mut found = std::collections::BTreeMap::new();
        if ids.is_empty() {
            return Ok(found);
        }
        for chunk in ids.chunks(NOTE_METADATA_BATCH_CHUNK) {
            let read_scope = self.refresh_space(scope)?.with_preflight_taint();
            let requests = chunk
                .iter()
                .map(|note| notarium_core::ports::GetNote {
                    note: note.clone(),
                    revision: None,
                    causal: notarium_core::receipt::CausalBasis::Await(Default::default()),
                })
                .collect();
            let metas = self
                .registry
                .engine
                .get_note_metadata_batch(read_scope, requests)
                .await?;
            if metas.len() != chunk.len() {
                return Err(invalid(ValidationReason::SourceMismatch));
            }
            for (id, maybe_meta) in chunk.iter().zip(metas) {
                let Some(meta) = maybe_meta else { continue };
                if meta.reference().space_id != scope.scope().space_id
                    || meta.reference().note_id != *id
                {
                    return Err(invalid(ValidationReason::SourceMismatch));
                }
                found.insert(id.clone(), meta);
            }
        }
        Ok(found)
    }

    pub(super) async fn fetch_live_folder_projects(
        &self,
        scope: &SpaceContext,
        folder_ids: &[FolderId],
    ) -> Result<std::collections::BTreeMap<FolderId, Option<FolderId>>, PortError> {
        const FOLDER_DISCLOSURE_BATCH_CHUNK: usize = 128;
        let mut found = std::collections::BTreeMap::new();
        if folder_ids.is_empty() {
            return Ok(found);
        }
        for chunk in folder_ids.chunks(FOLDER_DISCLOSURE_BATCH_CHUNK) {
            self.check_open_budget()?;
            let account = AccountContext::new(scope.auth().with_preflight_taint(), self.budget());
            let mut expected: std::collections::BTreeSet<FolderId> =
                chunk.iter().cloned().collect();
            let refs: Vec<notarium_core::model::FolderRef> = expected
                .iter()
                .map(|folder_id| notarium_core::model::FolderRef {
                    space_id: scope.scope().space_id.clone(),
                    folder_id: folder_id.clone(),
                })
                .collect();
            let proofs = self
                .registry
                .catalog
                .folder_disclosures(account, refs)
                .await?;
            for proof in proofs {
                let ProviderCurrentContent::Folder {
                    reference,
                    history,
                    lifecycle,
                    project,
                    ..
                } = proof.current()
                else {
                    return Err(invalid(ValidationReason::SourceMismatch));
                };
                if reference.space_id != scope.scope().space_id
                    || history.space_id != scope.scope().space_id
                    || !expected.remove(&reference.folder_id)
                {
                    return Err(invalid(ValidationReason::SourceMismatch));
                }
                scope.scope().check(history)?;
                if *lifecycle != notarium_core::model::Lifecycle::Purged {
                    found.insert(reference.folder_id.clone(), project.clone());
                }
            }
        }
        Ok(found)
    }

    pub(super) async fn settled_corpus_writer(
        &self,
        scope: SpaceContext,
        checkpoint: BranchEgressScope,
        required_class: Option<notarium_core::classes::DocClass>,
        required_project: Option<RequiredProjectScope<'_>>,
    ) -> Result<SpaceContext, PortError> {
        self.settled_corpus_writer_checked(
            scope,
            checkpoint,
            required_class,
            required_project,
            |_| true,
        )
        .await
    }

    pub(super) async fn settled_corpus_writer_checked(
        &self,
        scope: SpaceContext,
        checkpoint: BranchEgressScope,
        required_class: Option<notarium_core::classes::DocClass>,
        required_project: Option<RequiredProjectScope<'_>>,
        allow_live: impl Fn(&SpaceContext) -> bool,
    ) -> Result<SpaceContext, PortError> {
        let history = scope.scope().clone();
        match self.corpus_writer(scope).await {
            Ok(writer) => {
                if self.is_in_app() {
                    let space_id = &history.space_id;
                    let grant = writer.auth().spaces().get(space_id);
                    let class_ok = required_class
                        .is_none_or(|class| grant.is_some_and(|g| g.read_classes.contains(&class)));
                    let project_ok = required_project.is_none_or(|project| match project {
                        RequiredProjectScope::Project(project) => {
                            writer.auth().can_access_project(space_id, project)
                        }
                        RequiredProjectScope::SpaceWide => {
                            writer.auth().can_access_space_wide(space_id)
                        }
                    });
                    let delta = self.egress_delta_since(&checkpoint);
                    if !class_ok
                        || !project_ok
                        || !allow_live(&writer)
                        || !egress_allowed_under_scope(&writer, &delta)
                    {
                        if !self.has_real_commit() {
                            self.rollback_egress(checkpoint);
                        }
                        return Err(DomainError::ResourceNotFound.into());
                    }
                }
                Ok(writer)
            }
            Err(error) => Err(Box::pin(self.settle_pre_write_writer_error_checked(
                checkpoint,
                &history,
                required_class,
                required_project,
                error,
                allow_live,
            ))
            .await),
        }
    }

    /// Settle a pre-write `corpus_writer` error before commit: roll back
    /// non-committing and `provider_hidden` errors immediately, and on all
    /// remaining `commits_on_error` failures verify that the target scope and
    /// any uncommitted witnesses accumulated since `checkpoint` remain
    /// live-consented and fresh (rolling back and collapsing to
    /// `ResourceNotFound` on revocation, narrowing, or note/folder drift, and
    /// rolling back unconditionally on verification errors such as
    /// `SourceMismatch`).
    pub(super) async fn settle_pre_write_writer_error_checked(
        &self,
        checkpoint: BranchEgressScope,
        scope: &HistoryScope,
        required_class: Option<notarium_core::classes::DocClass>,
        required_project: Option<RequiredProjectScope<'_>>,
        error: PortError,
        allow_live: impl Fn(&SpaceContext) -> bool,
    ) -> PortError {
        if !self.is_in_app() || self.has_real_commit() {
            return error;
        }
        if !notarium_core::auth::PendingTaint::commits_on_error(&error) {
            self.rollback_egress(checkpoint);
            return error;
        }
        if corpus::provider_hidden(&error) {
            let collapsed = self.collapse_hidden(error);
            self.rollback_egress(checkpoint);
            return collapsed;
        }
        let delta = self.egress_delta_since(&checkpoint);
        if !delta.is_empty() || required_class.is_some() || required_project.is_some() {
            match self
                .egress_delta_live_allowed_with(
                    &delta,
                    Some((scope, required_class, required_project)),
                    allow_live,
                )
                .await
            {
                Ok(true) => {}
                Ok(false) => {
                    self.rollback_egress(checkpoint);
                    return DomainError::ResourceNotFound.into();
                }
                Err(err) => {
                    self.rollback_egress(checkpoint);
                    return self.collapse_hidden(err);
                }
            }
        }
        error
    }

    /// Settle uncommitted pre-commit witnesses accumulated since `checkpoint`
    /// when a pre-commit error occurs: rolls back non-committing errors (including
    /// `AuthenticationFailed`), verifies live consent + freshness on both
    /// `provider_hidden` and non-hidden `commits_on_error` failures, and
    /// propagates operational or cancellation errors without masking them as
    /// `ResourceNotFound`.
    pub(super) async fn settle_pre_commit_error_delta(
        &self,
        checkpoint: BranchEgressScope,
        required_scope: Option<(
            &HistoryScope,
            Option<notarium_core::classes::DocClass>,
            Option<RequiredProjectScope<'_>>,
        )>,
        error: PortError,
    ) -> PortError {
        self.settle_pre_commit_error_delta_checked(checkpoint, required_scope, error, |_| true)
            .await
    }

    pub(super) async fn settle_pre_commit_error_delta_checked<
        F: Fn(&SpaceContext) -> bool + Send,
    >(
        &self,
        checkpoint: BranchEgressScope,
        required_scope: Option<(
            &HistoryScope,
            Option<notarium_core::classes::DocClass>,
            Option<RequiredProjectScope<'_>>,
        )>,
        error: PortError,
        allow_required_scope: F,
    ) -> PortError {
        box_future(|| async move {
            if !self.is_in_app() || self.has_real_commit() {
                return error;
            }
            if !notarium_core::auth::PendingTaint::commits_on_error(&error) {
                self.rollback_egress(checkpoint);
                return error;
            }
            let delta = self.egress_delta_since(&checkpoint);
            let hidden_error = corpus::provider_hidden(&error);
            if !delta.is_empty() || (!hidden_error && required_scope.is_some()) {
                match Box::pin(self.egress_delta_live_allowed_with(
                    &delta,
                    required_scope,
                    allow_required_scope,
                ))
                .await
                {
                    Ok(true) => {}
                    Ok(false) => {
                        self.rollback_egress(checkpoint);
                        return DomainError::ResourceNotFound.into();
                    }
                    Err(check_err) => {
                        self.rollback_egress(checkpoint);
                        return self.collapse_hidden(check_err);
                    }
                }
            }
            if hidden_error {
                self.collapse_hidden(error)
            } else {
                error
            }
        })
        .await
    }

    /// Live-verified error settlement for `InAppProvider` paths (`proposals`,
    /// `get_note`, `retrieval`, `directory`, `ability_tools`, `session`,
    /// `corpus`): verifies both `provider_hidden` and non-hidden
    /// `commits_on_error` deltas and foreign-Space error witnesses in one
    /// post-read `EgressBatchCut`, rolling back and collapsing non-hidden
    /// errors to `ResourceNotFound` when consent was revoked or witnesses
    /// drifted, while emitting only still-live foreign-Space witnesses.
    pub(super) async fn settle_rejected_error_egress(
        &self,
        call_checkpoint: BranchEgressScope,
        settle_checkpoint: BranchEgressScope,
        known_scopes: &[RejectedKnownScope<'_>],
        extra_foreign: std::collections::BTreeMap<SpaceId, ForeignSpaceWitnessKind>,
        error: PortError,
    ) -> Result<PortError, PortError> {
        self.settle_rejected_error_egress_with_system(
            call_checkpoint,
            settle_checkpoint,
            known_scopes,
            extra_foreign,
            RejectedEgressSettlementOptions::default(),
            error,
        )
        .await
    }

    pub(super) async fn settle_rejected_error_egress_with_system(
        &self,
        call_checkpoint: BranchEgressScope,
        settle_checkpoint: BranchEgressScope,
        known_scopes: &[RejectedKnownScope<'_>],
        mut extra_foreign: std::collections::BTreeMap<SpaceId, ForeignSpaceWitnessKind>,
        options: RejectedEgressSettlementOptions,
        error: PortError,
    ) -> Result<PortError, PortError> {
        box_future(|| async move {
            if !self.is_in_app() {
                if !options.force_commit
                    && !notarium_core::auth::PendingTaint::commits_on_error(&error)
                {
                    self.rollback_egress(call_checkpoint);
                }
                return Ok(error);
            }
            let hidden_error =
                !options.preserve_system_class_forbidden && corpus::provider_hidden(&error);
            let finalize_error = |err: PortError| {
                if hidden_error {
                    self.collapse_hidden(err)
                } else {
                    err
                }
            };
            if self.has_real_commit() {
                return Ok(finalize_error(error));
            }
            if !options.force_commit && !notarium_core::auth::PendingTaint::commits_on_error(&error)
            {
                self.rollback_egress(call_checkpoint);
                return Ok(error);
            }
            let is_keeper = matches!(self.auth.kind(), PrincipalKind::Keeper(_));
            extra_foreign.retain(|id, _| !is_keeper && self.auth.pinned_write_space() != Some(id));
            let overflowed = self.egress_overflowed();
            let mut settled_delta = self.take_egress_since(settle_checkpoint);
            if options.extra_system_ability {
                settled_delta.system_ability = true;
            }
            let pre_delta = self.egress_delta_since(&call_checkpoint);
            let mut all_foreign = extra_foreign.clone();
            for (id, kind) in self.foreign_error_spaces(&settled_delta) {
                if !is_keeper && self.auth.pinned_write_space() != Some(&id) {
                    merge_foreign_space(&mut all_foreign, id, kind);
                }
            }
            for (id, kind) in self.foreign_error_spaces(&pre_delta) {
                if !is_keeper && self.auth.pinned_write_space() != Some(&id) {
                    merge_foreign_space(&mut all_foreign, id, kind);
                }
            }
            let mut deltas: Vec<&BranchEgressScope> = Vec::with_capacity(2);
            if !pre_delta.is_empty() {
                deltas.push(&pre_delta);
            }
            if !settled_delta.is_empty() {
                deltas.push(&settled_delta);
            }
            let foreign_checks: Vec<SpaceId> = all_foreign.keys().cloned().collect();
            let check_known_scope =
                !hidden_error && (!known_scopes.is_empty() || self.personal_source.is_some());
            if deltas.is_empty() && foreign_checks.is_empty() && !check_known_scope {
                return Ok(finalize_error(error));
            }
            let mut effective_known: Vec<RejectedKnownScope<'_>> = if check_known_scope {
                known_scopes.to_vec()
            } else {
                let delta_spaces: std::collections::BTreeSet<SpaceId> =
                    deltas.iter().flat_map(|delta| delta.spaces()).collect();
                known_scopes
                    .iter()
                    .map(|scope| scope.history())
                    .filter(|history| {
                        delta_spaces.contains(&history.space_id)
                            || all_foreign.contains_key(&history.space_id)
                    })
                    .map(RejectedKnownScope::SpaceOnly)
                    .collect()
            };
            if let Some(source) = &self.personal_source
                && !effective_known
                    .iter()
                    .any(|scope| scope.history() == source)
            {
                effective_known.push(RejectedKnownScope::SpaceOnly(source));
            }
            let cut = match Box::pin(self.verify_egress_batch_fresh(
                &deltas,
                &foreign_checks,
                &effective_known,
            ))
            .await
            {
                Ok(cut) => cut,
                Err(check_err) => {
                    self.rollback_egress(call_checkpoint);
                    return Ok(self.collapse_hidden(check_err));
                }
            };
            let pre_ok = pre_delta.is_empty() || cut.delta_allowed(self, &pre_delta, None);
            let settled_ok =
                settled_delta.is_empty() || cut.delta_allowed(self, &settled_delta, None);
            let extra_foreign_ok = extra_foreign
                .iter()
                .all(|(id, kind)| cut.foreign_allowed(self, id, *kind));
            let known_scope_ok = effective_known
                .iter()
                .all(|scope| cut.known_scope_allowed(scope));
            let personal_source_ok = self.personal_source.as_ref().is_none_or(|source| {
                cut.known_scope_allowed(&RejectedKnownScope::SpaceOnly(source))
            });
            let drifted = cut.drifted_incarnations(&effective_known);
            let emit_foreign = |cut: &EgressBatchCut,
                                entries: &[(&SpaceId, ForeignSpaceWitnessKind)]|
             -> Result<(), PortError> {
                let has_live_foreign_non_instance = !is_keeper
                    && entries.iter().any(|(id, kind)| {
                        self.auth.pinned_write_space() != Some(*id)
                            && !self.auth.is_instance_space(id)
                            && cut.foreign_allowed(self, id, *kind)
                            && !drifted.contains(*id)
                    });
                if overflowed {
                    if has_live_foreign_non_instance {
                        self.auth.taint().mark_external_read();
                    }
                    return Ok(());
                }
                for (id, kind) in entries {
                    if cut.foreign_allowed(self, id, *kind)
                        && !drifted.contains(*id)
                        && let Err(err) = self.witness_foreign_space_error(id, *kind)
                    {
                        if has_live_foreign_non_instance {
                            self.auth.taint().mark_external_read();
                        }
                        return Err(err);
                    }
                }
                Ok(())
            };
            if !pre_ok
                || !settled_ok
                || !known_scope_ok
                || !personal_source_ok
                || (!hidden_error && !extra_foreign_ok)
            {
                self.rollback_egress(call_checkpoint);
                if personal_source_ok {
                    let fallback: Vec<(&SpaceId, ForeignSpaceWitnessKind)> =
                        all_foreign.iter().map(|(id, kind)| (id, *kind)).collect();
                    emit_foreign(&cut, &fallback)?;
                }
                return Ok(DomainError::ResourceNotFound.into());
            }
            // Only after live metadata + confined scope verification passes,
            // normalize Space-wide foreign `Skill` note/bucket witnesses into
            // `skill_spaces` while preserving exact project-pinned witnesses.
            let stripped_skills = self.normalize_foreign_skill_delta(&cut, &mut settled_delta);
            let mut live_on_ok: std::collections::BTreeMap<&SpaceId, ForeignSpaceWitnessKind> =
                extra_foreign.iter().map(|(id, kind)| (id, *kind)).collect();
            for id in &stripped_skills {
                merge_foreign_space(&mut live_on_ok, id, ForeignSpaceWitnessKind::Skill);
            }
            let live_entries: Vec<(&SpaceId, ForeignSpaceWitnessKind)> =
                live_on_ok.into_iter().collect();
            let has_live_foreign_non_instance = !is_keeper
                && live_entries.iter().any(|(id, kind)| {
                    self.auth.pinned_write_space() != Some(*id)
                        && !self.auth.is_instance_space(id)
                        && cut.foreign_allowed(self, id, *kind)
                        && !drifted.contains(*id)
                });
            if !settled_delta.is_empty()
                && let Err(err) = self.merge_egress(settled_delta)
            {
                if has_live_foreign_non_instance {
                    self.auth.taint().mark_external_read();
                }
                return Err(err);
            }
            emit_foreign(&cut, &live_entries)?;
            if options.force_commit {
                self.preserve_egress_on_transient_error();
            }
            Ok(finalize_error(error))
        })
        .await
    }

    /// Unified post-loop batch proposal egress settlement shared by
    /// `create/proposal.rs` and `links/proposal.rs`: verifies the ready delta,
    /// all rejected-item deltas, and all foreign Spaces (including
    /// `required_foreign` such as `trigger_foreign_spaces` and
    /// `rollback_foreign` such as `observed_non_primary_spaces`) in one
    /// `verify_egress_batch_fresh` cut, returning indices of rejected items
    /// whose error codes must be collapsed to `ResourceNotFound` plus any live
    /// foreign error witnesses emitted on success.
    pub(super) async fn settle_batch_proposal_egress(
        &self,
        batch_checkpoint: BranchEgressScope,
        required_scope: Option<(
            &HistoryScope,
            Option<notarium_core::classes::DocClass>,
            Option<RequiredProjectScope<'_>>,
        )>,
        ready_known_scopes: &[RejectedKnownScope<'_>],
        rejected_deltas: Vec<RejectedProposalDelta>,
        rollback_foreign: std::collections::BTreeMap<SpaceId, ForeignSpaceWitnessKind>,
        mut required_foreign: std::collections::BTreeMap<SpaceId, ForeignSpaceWitnessKind>,
    ) -> Result<
        (
            Vec<usize>,
            std::collections::BTreeMap<SpaceId, ForeignSpaceWitnessKind>,
        ),
        PortError,
    > {
        box_future(|| async move {
            if !self.is_in_app() {
                return Ok((Vec::new(), std::collections::BTreeMap::new()));
            }
            let is_keeper = matches!(self.auth.kind(), PrincipalKind::Keeper(_));
            let overflowed = self.egress_overflowed();
            let ready_delta = self.egress_delta_since(&batch_checkpoint);
            let ready_delta_spaces = ready_delta.spaces();
            let ready_foreign = self.foreign_error_spaces(&ready_delta);
            required_foreign.retain(|id, kind| {
                !is_keeper
                    && self.auth.pinned_write_space() != Some(id)
                    && !delta_covers_foreign(&ready_delta, &ready_delta_spaces, id, *kind)
            });
            let mut deltas: Vec<&BranchEgressScope> = Vec::with_capacity(rejected_deltas.len() + 1);
            if !ready_delta.is_empty() {
                deltas.push(&ready_delta);
            }
            let mut foreign_checks = std::collections::BTreeSet::<SpaceId>::new();
            let mut push_foreign = |id: &SpaceId| {
                if !is_keeper && self.auth.pinned_write_space() != Some(id) {
                    foreign_checks.insert(id.clone());
                }
            };
            for id in rollback_foreign.keys() {
                push_foreign(id);
            }
            for id in required_foreign.keys() {
                push_foreign(id);
            }
            for id in ready_foreign.keys() {
                push_foreign(id);
            }
            let mut seen_shared_collision_collect = std::collections::HashSet::<usize>::new();
            for rejected in &rejected_deltas {
                if !rejected.delta.is_empty() {
                    deltas.push(&rejected.delta);
                }
                for id in rejected.foreign.keys() {
                    push_foreign(id);
                }
                for id in self.foreign_error_spaces(&rejected.delta).keys() {
                    push_foreign(id);
                }
                if let Some(shared) = &rejected.shared_collision
                    && seen_shared_collision_collect
                        .insert(std::sync::Arc::as_ptr(shared) as *const () as usize)
                {
                    if !shared.delta.is_empty() {
                        deltas.push(&shared.delta);
                    }
                    for id in shared.foreign.keys() {
                        push_foreign(id);
                    }
                    for id in self.foreign_error_spaces(&shared.delta).keys() {
                        push_foreign(id);
                    }
                }
            }
            drop(push_foreign);
            let foreign_checks: Vec<SpaceId> = foreign_checks.into_iter().collect();
            let mut known_scopes: Vec<RejectedKnownScope<'_>> = Vec::new();
            if let Some((history, class, project)) = required_scope {
                known_scopes.push(RejectedKnownScope::Boundary {
                    history,
                    class,
                    project,
                });
            }
            known_scopes.extend_from_slice(ready_known_scopes);
            if let Some(source) = &self.personal_source
                && !known_scopes.iter().any(|scope| scope.history() == source)
            {
                known_scopes.push(RejectedKnownScope::SpaceOnly(source));
            }
            let mut seen_known_note_arcs = std::collections::HashSet::<usize>::new();
            let mut seen_observed_history_arcs = std::collections::HashSet::<usize>::new();
            for rejected in &rejected_deltas {
                for (history, class, project) in &rejected.required_scopes {
                    known_scopes.push(RejectedKnownScope::Boundary {
                        history,
                        class: Some(*class),
                        project: Some(RequiredProjectScope::from_option(project.as_ref())),
                    });
                }
                if let Some(known_notes) = &rejected.known_notes
                    && seen_known_note_arcs
                        .insert(std::sync::Arc::as_ptr(known_notes) as *const () as usize)
                {
                    for (history, facts) in known_notes.iter() {
                        known_scopes.push(RejectedKnownScope::NoteFacts { history, facts });
                    }
                }
                if !rejected.observed_histories.is_empty()
                    && seen_observed_history_arcs.insert(std::sync::Arc::as_ptr(
                        &rejected.observed_histories,
                    ) as *const ()
                        as usize)
                {
                    for history in rejected.observed_histories.iter() {
                        known_scopes.push(RejectedKnownScope::SpaceOnly(history));
                    }
                }
            }
            if deltas.is_empty() && foreign_checks.is_empty() && known_scopes.is_empty() {
                return Ok((Vec::new(), std::collections::BTreeMap::new()));
            }
            let cut = match Box::pin(self.verify_egress_batch_fresh(
                &deltas,
                &foreign_checks,
                &known_scopes,
            ))
            .await
            {
                Ok(cut) => cut,
                Err(err) => {
                    self.rollback_egress(batch_checkpoint);
                    return Err(err);
                }
            };
            let drifted = cut.drifted_incarnations(&known_scopes);
            let personal_source_ok = self.personal_source.as_ref().is_none_or(|source| {
                cut.known_scope_allowed(&RejectedKnownScope::SpaceOnly(source))
            });
            let ready_scopes_ok = personal_source_ok
                && ready_known_scopes
                    .iter()
                    .all(|scope| cut.known_scope_allowed(scope));
            let required_foreign_ok = required_foreign
                .iter()
                .all(|(id, kind)| cut.foreign_allowed(self, id, *kind) && !drifted.contains(id));
            // Precompute whether ANY live, non-drifted, non-primary, non-Instance
            // foreign Space exists across all settlement inputs so witness-cap
            // overflow on an earlier delta or Instance-Space witness never drops
            // `TAINT_EXTERNAL_SPACE`.
            let mut has_live_foreign_non_instance = false;
            let mut note_live_foreign_non_instance =
                |id: &SpaceId, kind: ForeignSpaceWitnessKind| {
                    if !is_keeper
                        && self.auth.pinned_write_space() != Some(id)
                        && !self.auth.is_instance_space(id)
                        && cut.foreign_allowed(self, id, kind)
                        && !drifted.contains(id)
                    {
                        has_live_foreign_non_instance = true;
                    }
                };
            for (id, kind) in &rollback_foreign {
                note_live_foreign_non_instance(id, *kind);
            }
            for (id, kind) in &required_foreign {
                note_live_foreign_non_instance(id, *kind);
            }
            for (id, kind) in &ready_foreign {
                note_live_foreign_non_instance(id, *kind);
            }
            let mut seen_shared_taint = std::collections::HashSet::<usize>::new();
            for rejected in &rejected_deltas {
                for (id, kind) in &rejected.foreign {
                    note_live_foreign_non_instance(id, *kind);
                }
                for (id, kind) in self.foreign_error_spaces(&rejected.delta) {
                    note_live_foreign_non_instance(&id, kind);
                }
                if let Some(shared) = &rejected.shared_collision
                    && seen_shared_taint
                        .insert(std::sync::Arc::as_ptr(shared) as *const () as usize)
                {
                    for (id, kind) in &*shared.foreign {
                        note_live_foreign_non_instance(id, *kind);
                    }
                    for (id, kind) in self.foreign_error_spaces(&shared.delta) {
                        note_live_foreign_non_instance(&id, kind);
                    }
                }
            }
            let mark_foreign_taint_on_overflow = || {
                if has_live_foreign_non_instance {
                    self.auth.taint().mark_external_read();
                }
            };
            if !cut.delta_allowed(self, &ready_delta, required_scope)
                || !ready_scopes_ok
                || !required_foreign_ok
            {
                self.rollback_egress(batch_checkpoint);
                if personal_source_ok {
                    if overflowed {
                        mark_foreign_taint_on_overflow();
                    } else {
                        let mut all_foreign = rollback_foreign;
                        for (id, kind) in required_foreign {
                            merge_foreign_space(&mut all_foreign, id, kind);
                        }
                        for (id, kind) in ready_foreign {
                            merge_foreign_space(&mut all_foreign, id, kind);
                        }
                        let mut seen_shared_rollback = std::collections::HashSet::<usize>::new();
                        for rejected in rejected_deltas {
                            for (id, kind) in rejected.foreign {
                                merge_foreign_space(&mut all_foreign, id, kind);
                            }
                            for (id, kind) in self.foreign_error_spaces(&rejected.delta) {
                                merge_foreign_space(&mut all_foreign, id, kind);
                            }
                            if let Some(shared) = &rejected.shared_collision
                                && seen_shared_rollback
                                    .insert(std::sync::Arc::as_ptr(shared) as *const () as usize)
                            {
                                for (id, kind) in &*shared.foreign {
                                    merge_foreign_space(&mut all_foreign, id.clone(), *kind);
                                }
                                for (id, kind) in self.foreign_error_spaces(&shared.delta) {
                                    merge_foreign_space(&mut all_foreign, id, kind);
                                }
                            }
                        }
                        for (id, kind) in all_foreign {
                            if !is_keeper
                                && self.auth.pinned_write_space() != Some(&id)
                                && cut.foreign_allowed(self, &id, kind)
                                && !drifted.contains(&id)
                                && let Err(err) = self.witness_foreign_space_error(&id, kind)
                            {
                                mark_foreign_taint_on_overflow();
                                return Err(err);
                            }
                        }
                    }
                }
                return Err(DomainError::ResourceNotFound.into());
            }
            let mut live_foreign =
                std::collections::BTreeMap::<SpaceId, ForeignSpaceWitnessKind>::new();
            let mut emitted_foreign =
                std::collections::BTreeMap::<SpaceId, ForeignSpaceWitnessKind>::new();
            for (id, kind) in required_foreign {
                merge_foreign_space(&mut live_foreign, id.clone(), kind);
                if !overflowed
                    && !is_keeper
                    && self.auth.pinned_write_space() != Some(&id)
                    && cut.foreign_allowed(self, &id, kind)
                    && !drifted.contains(&id)
                {
                    if let Err(err) = self.witness_foreign_space_error(&id, kind) {
                        mark_foreign_taint_on_overflow();
                        return Err(err);
                    }
                    merge_foreign_space(&mut emitted_foreign, id, kind);
                }
            }
            let mut collapse_indices = Vec::new();
            let mut cached_known_notes_ok = std::collections::HashMap::<usize, bool>::new();
            let mut cached_observed_histories_ok = std::collections::HashMap::<usize, bool>::new();
            let mut cached_shared_collision_ok = std::collections::HashMap::<usize, bool>::new();
            let mut merged_shared_collisions = std::collections::HashSet::<usize>::new();
            let mut rolled_back_shared_collisions = std::collections::HashSet::<usize>::new();
            for RejectedProposalDelta {
                index,
                mut delta,
                mut foreign,
                shared_collision,
                required_scopes: item_required_scopes,
                known_notes: item_known_notes,
                observed_histories: item_observed_histories,
            } in rejected_deltas
            {
                let delta_spaces = delta.spaces();
                let delta_ok = delta.is_empty() || cut.delta_allowed(self, &delta, required_scope);
                let shared_ok = match shared_collision.as_ref() {
                    None => true,
                    Some(shared) => {
                        let key = std::sync::Arc::as_ptr(shared) as *const () as usize;
                        *cached_shared_collision_ok.entry(key).or_insert_with(|| {
                            let s_delta_ok = shared.delta.is_empty()
                                || cut.delta_allowed(self, &shared.delta, required_scope);
                            if !s_delta_ok {
                                return false;
                            }
                            let s_spaces = shared.delta.spaces();
                            shared.foreign.iter().all(|(id, kind)| {
                                if is_keeper || self.auth.pinned_write_space() == Some(id) {
                                    return true;
                                }
                                if drifted.contains(id) {
                                    return false;
                                }
                                if delta_covers_foreign(&shared.delta, &s_spaces, id, *kind) {
                                    return true;
                                }
                                cut.foreign_allowed(self, id, *kind)
                            })
                        })
                    }
                };
                let item_notes_ok = match item_known_notes.as_ref() {
                    None => true,
                    Some(notes) => {
                        let key = std::sync::Arc::as_ptr(notes) as *const () as usize;
                        *cached_known_notes_ok.entry(key).or_insert_with(|| {
                            notes.iter().all(|(history, facts)| {
                                cut.known_scope_allowed(&RejectedKnownScope::NoteFacts {
                                    history,
                                    facts,
                                })
                            })
                        })
                    }
                };
                let item_histories_ok = if item_observed_histories.is_empty() {
                    true
                } else {
                    let key =
                        std::sync::Arc::as_ptr(&item_observed_histories) as *const () as usize;
                    *cached_observed_histories_ok.entry(key).or_insert_with(|| {
                        item_observed_histories.iter().all(|history| {
                            cut.known_scope_allowed(&RejectedKnownScope::SpaceOnly(history))
                        })
                    })
                };
                let item_scope_ok = item_notes_ok
                    && item_histories_ok
                    && item_required_scopes
                        .iter()
                        .all(|(history, class, project)| {
                            cut.known_scope_allowed(&RejectedKnownScope::Boundary {
                                history,
                                class: Some(*class),
                                project: Some(RequiredProjectScope::from_option(project.as_ref())),
                            })
                        });
                let required_item_foreign_ok = foreign.iter().all(|(id, kind)| {
                    if is_keeper || self.auth.pinned_write_space() == Some(id) {
                        return true;
                    }
                    if drifted.contains(id) {
                        return false;
                    }
                    if delta_covers_foreign(&delta, &delta_spaces, id, *kind) {
                        return true;
                    }
                    cut.foreign_allowed(self, id, *kind)
                });
                if delta_ok && shared_ok && item_scope_ok && required_item_foreign_ok {
                    if let Some(shared) = shared_collision {
                        let key = std::sync::Arc::as_ptr(&shared) as *const () as usize;
                        if merged_shared_collisions.insert(key) {
                            let mut shared_delta = shared.delta.clone();
                            let stripped =
                                self.normalize_foreign_skill_delta(&cut, &mut shared_delta);
                            let s_spaces = shared_delta.spaces();
                            for (id, kind) in &*shared.foreign {
                                if !delta_covers_foreign(&shared_delta, &s_spaces, id, *kind)
                                    && !is_keeper
                                    && self.auth.pinned_write_space() != Some(id)
                                    && cut.foreign_allowed(self, id, *kind)
                                    && !drifted.contains(id)
                                {
                                    merge_foreign_space(&mut live_foreign, id.clone(), *kind);
                                }
                            }
                            for id in stripped {
                                if !is_keeper
                                    && self.auth.pinned_write_space() != Some(&id)
                                    && cut.foreign_allowed(
                                        self,
                                        &id,
                                        ForeignSpaceWitnessKind::Skill,
                                    )
                                    && !drifted.contains(&id)
                                {
                                    merge_foreign_space(
                                        &mut live_foreign,
                                        id,
                                        ForeignSpaceWitnessKind::Skill,
                                    );
                                }
                            }
                            if !shared_delta.is_empty()
                                && let Err(err) = self.merge_egress(shared_delta.clone())
                            {
                                mark_foreign_taint_on_overflow();
                                return Err(err);
                            }
                        }
                    }
                    for id in self.normalize_foreign_skill_delta(&cut, &mut delta) {
                        merge_foreign_space(&mut foreign, id, ForeignSpaceWitnessKind::Skill);
                    }
                    let delta_spaces = delta.spaces();
                    let foreign_to_emit: Vec<(SpaceId, ForeignSpaceWitnessKind)> = foreign
                        .into_iter()
                        .filter(|(id, kind)| {
                            !delta_covers_foreign(&delta, &delta_spaces, id, *kind)
                        })
                        .collect();
                    for (id, kind) in foreign_to_emit {
                        if !is_keeper
                            && self.auth.pinned_write_space() != Some(&id)
                            && cut.foreign_allowed(self, &id, kind)
                            && !drifted.contains(&id)
                        {
                            merge_foreign_space(&mut live_foreign, id, kind);
                        }
                    }
                    if !delta.is_empty()
                        && let Err(err) = self.merge_egress(delta)
                    {
                        mark_foreign_taint_on_overflow();
                        return Err(err);
                    }
                } else {
                    if let Some(shared) = shared_collision {
                        let key = std::sync::Arc::as_ptr(&shared) as *const () as usize;
                        if rolled_back_shared_collisions.insert(key) {
                            for (id, kind) in &*shared.foreign {
                                if !is_keeper
                                    && self.auth.pinned_write_space() != Some(id)
                                    && cut.foreign_allowed(self, id, *kind)
                                    && !drifted.contains(id)
                                {
                                    merge_foreign_space(&mut live_foreign, id.clone(), *kind);
                                }
                            }
                            for (id, kind) in self.foreign_error_spaces(&shared.delta) {
                                if !is_keeper
                                    && self.auth.pinned_write_space() != Some(&id)
                                    && cut.foreign_allowed(self, &id, kind)
                                    && !drifted.contains(&id)
                                {
                                    merge_foreign_space(&mut live_foreign, id, kind);
                                }
                            }
                        }
                    }
                    for (id, kind) in self.foreign_error_spaces(&delta) {
                        merge_foreign_space(&mut foreign, id, kind);
                    }
                    for (id, kind) in foreign {
                        if !is_keeper
                            && self.auth.pinned_write_space() != Some(&id)
                            && cut.foreign_allowed(self, &id, kind)
                            && !drifted.contains(&id)
                        {
                            merge_foreign_space(&mut live_foreign, id, kind);
                        }
                    }
                    collapse_indices.push(index);
                }
            }
            if overflowed {
                mark_foreign_taint_on_overflow();
            } else {
                for (id, kind) in &live_foreign {
                    if emitted_foreign.get(id) != Some(kind)
                        && let Err(err) = self.witness_foreign_space_error(id, *kind)
                    {
                        mark_foreign_taint_on_overflow();
                        return Err(err);
                    }
                }
            }
            Ok((collapse_indices, live_foreign))
        })
        .await
    }

    /// Unified fatal/post-loop error settlement for batch proposal planners:
    /// verifies live consent/freshness on `batch_checkpoint..now`,
    /// `required_scope`, `extra_known_scopes`, and all observed foreign
    /// Spaces in a single `verify_egress_batch_fresh` cut, preserving
    /// still-live foreign-Space fallback witnesses while honoring
    /// non-committing errors (including `AuthenticationFailed`) and
    /// `egress_overflowed`.
    pub(super) async fn settle_proposal_fatal_error(
        &self,
        batch_checkpoint: BranchEgressScope,
        required_scope: Option<(
            &HistoryScope,
            Option<notarium_core::classes::DocClass>,
            Option<RequiredProjectScope<'_>>,
        )>,
        extra_known_scopes: &[RejectedKnownScope<'_>],
        rejected_deltas: &[RejectedProposalDelta],
        mut preserved_foreign: std::collections::BTreeMap<SpaceId, ForeignSpaceWitnessKind>,
        error: PortError,
    ) -> PortError {
        box_future(|| async move {
            if !self.is_in_app() {
                if !notarium_core::auth::PendingTaint::commits_on_error(&error) {
                    self.rollback_egress(batch_checkpoint);
                }
                return error;
            }
            if self.has_real_commit() {
                return error;
            }
            if !notarium_core::auth::PendingTaint::commits_on_error(&error) {
                self.rollback_egress(batch_checkpoint);
                return error;
            }
            let is_keeper = matches!(self.auth.kind(), PrincipalKind::Keeper(_));
            let overflowed = self.egress_overflowed();
            let hidden_error = corpus::provider_hidden(&error);
            let batch_delta = self.egress_delta_since(&batch_checkpoint);
            let batch_delta_spaces = batch_delta.spaces();
            preserved_foreign
                .retain(|id, _| !is_keeper && self.auth.pinned_write_space() != Some(id));
            let mut all_foreign = self.foreign_error_spaces(&batch_delta);
            for (id, kind) in &preserved_foreign {
                merge_foreign_space(&mut all_foreign, id.clone(), *kind);
            }
            let mut seen_shared_fatal = std::collections::HashSet::<usize>::new();
            for rejected in rejected_deltas {
                for (id, kind) in &rejected.foreign {
                    merge_foreign_space(&mut all_foreign, id.clone(), *kind);
                }
                for (id, kind) in self.foreign_error_spaces(&rejected.delta) {
                    merge_foreign_space(&mut all_foreign, id, kind);
                }
                if let Some(shared) = &rejected.shared_collision
                    && seen_shared_fatal
                        .insert(std::sync::Arc::as_ptr(shared) as *const () as usize)
                {
                    for (id, kind) in &*shared.foreign {
                        merge_foreign_space(&mut all_foreign, id.clone(), *kind);
                    }
                    for (id, kind) in self.foreign_error_spaces(&shared.delta) {
                        merge_foreign_space(&mut all_foreign, id, kind);
                    }
                }
            }
            all_foreign.retain(|id, _| !is_keeper && self.auth.pinned_write_space() != Some(id));
            let mut deltas: Vec<&BranchEgressScope> = Vec::with_capacity(rejected_deltas.len() + 1);
            if !batch_delta.is_empty() {
                deltas.push(&batch_delta);
            }
            let mut seen_shared_fatal_deltas = std::collections::HashSet::<usize>::new();
            for rejected in rejected_deltas {
                if !rejected.delta.is_empty() {
                    deltas.push(&rejected.delta);
                }
                if let Some(shared) = &rejected.shared_collision
                    && seen_shared_fatal_deltas
                        .insert(std::sync::Arc::as_ptr(shared) as *const () as usize)
                    && !shared.delta.is_empty()
                {
                    deltas.push(&shared.delta);
                }
            }
            let foreign_checks: Vec<SpaceId> = all_foreign.keys().cloned().collect();
            let check_required = !hidden_error
                && (required_scope.is_some()
                    || !extra_known_scopes.is_empty()
                    || self.personal_source.is_some());
            if deltas.is_empty()
                && foreign_checks.is_empty()
                && !check_required
                && rejected_deltas.is_empty()
            {
                return if hidden_error {
                    self.collapse_hidden(error)
                } else {
                    error
                };
            }
            let mut all_known: Vec<RejectedKnownScope<'_>> = Vec::new();
            if let Some((history, class, project)) = required_scope {
                all_known.push(RejectedKnownScope::Boundary {
                    history,
                    class,
                    project,
                });
            }
            if check_required {
                all_known.extend_from_slice(extra_known_scopes);
            } else {
                for history in extra_known_scopes
                    .iter()
                    .map(|scope| scope.history())
                    .filter(|history| {
                        batch_delta_spaces.contains(&history.space_id)
                            || preserved_foreign.contains_key(&history.space_id)
                    })
                {
                    all_known.push(RejectedKnownScope::SpaceOnly(history));
                }
            }
            let mut seen_fatal_histories = std::collections::BTreeSet::<&HistoryScope>::new();
            if let Some(source) = &self.personal_source
                && !all_known.iter().any(|scope| scope.history() == source)
                && seen_fatal_histories.insert(source)
            {
                all_known.push(RejectedKnownScope::SpaceOnly(source));
            }
            let mut seen_fatal_known_notes = std::collections::HashSet::<usize>::new();
            let mut seen_fatal_observed_histories = std::collections::HashSet::<usize>::new();
            // Keep per-item rejected-delta fetch scopes separate from batch-wide
            // `all_known` so `verify_egress_batch_fresh` fetches every rejected
            // item's `NoteFacts` / `Boundary` / `SpaceOnly` entries without letting
            // a single drifted rejected item collapse unrelated fatal-error state.
            let mut fetch_known: Vec<RejectedKnownScope<'_>> = all_known.clone();
            for rejected in rejected_deltas {
                for (history, class, project) in &rejected.required_scopes {
                    if batch_delta_spaces.contains(&history.space_id)
                        && seen_fatal_histories.insert(history)
                    {
                        all_known.push(RejectedKnownScope::SpaceOnly(history));
                    }
                    fetch_known.push(RejectedKnownScope::Boundary {
                        history,
                        class: Some(*class),
                        project: Some(RequiredProjectScope::from_option(project.as_ref())),
                    });
                }
                if let Some(notes) = &rejected.known_notes
                    && seen_fatal_known_notes
                        .insert(std::sync::Arc::as_ptr(notes) as *const () as usize)
                {
                    for (history, facts) in notes.iter() {
                        if batch_delta_spaces.contains(&history.space_id)
                            && seen_fatal_histories.insert(history)
                        {
                            all_known.push(RejectedKnownScope::SpaceOnly(history));
                        }
                        fetch_known.push(RejectedKnownScope::NoteFacts { history, facts });
                    }
                }
                if !rejected.observed_histories.is_empty()
                    && seen_fatal_observed_histories.insert(std::sync::Arc::as_ptr(
                        &rejected.observed_histories,
                    ) as *const ()
                        as usize)
                {
                    for history in rejected.observed_histories.iter() {
                        if batch_delta_spaces.contains(&history.space_id)
                            && seen_fatal_histories.insert(history)
                        {
                            all_known.push(RejectedKnownScope::SpaceOnly(history));
                        }
                        fetch_known.push(RejectedKnownScope::SpaceOnly(history));
                    }
                }
            }
            let cut = match Box::pin(self.verify_egress_batch_fresh(
                &deltas,
                &foreign_checks,
                &fetch_known,
            ))
            .await
            {
                Ok(cut) => cut,
                Err(check_err) => {
                    self.rollback_egress(batch_checkpoint);
                    return self.collapse_hidden(check_err);
                }
            };
            let drifted = cut.drifted_incarnations(&fetch_known);
            let delta_ok = if batch_delta.is_empty() && required_scope.is_none() {
                true
            } else {
                cut.delta_allowed(self, &batch_delta, required_scope)
            };
            let extra_scopes_ok = all_known.iter().all(|s| cut.known_scope_allowed(s));
            let required_foreign_ok = preserved_foreign.iter().all(|(id, kind)| {
                if drifted.contains(id) {
                    return false;
                }
                if delta_covers_foreign(&batch_delta, &batch_delta_spaces, id, *kind) {
                    return true;
                }
                cut.foreign_allowed(self, id, *kind)
            });
            let mut seen_shared_skill = std::collections::HashSet::<usize>::new();
            let rejected_skill_ok = rejected_deltas.iter().all(|rejected| {
                let direct_ok = rejected
                    .foreign
                    .iter()
                    .map(|(id, kind)| (id.clone(), *kind))
                    .chain(self.foreign_error_spaces(&rejected.delta))
                    .all(|(id, kind)| {
                        if is_keeper || self.auth.pinned_write_space() == Some(&id) {
                            return true;
                        }
                        if kind != ForeignSpaceWitnessKind::Skill {
                            return true;
                        }
                        if drifted.contains(&id) {
                            return false;
                        }
                        if batch_delta.skill_spaces.contains(&id) {
                            return true;
                        }
                        cut.foreign_allowed(self, &id, kind)
                    });
                if !direct_ok {
                    return false;
                }
                if let Some(shared) = &rejected.shared_collision
                    && seen_shared_skill
                        .insert(std::sync::Arc::as_ptr(shared) as *const () as usize)
                {
                    return shared
                        .foreign
                        .iter()
                        .map(|(id, kind)| (id.clone(), *kind))
                        .chain(self.foreign_error_spaces(&shared.delta))
                        .all(|(id, kind)| {
                            if is_keeper || self.auth.pinned_write_space() == Some(&id) {
                                return true;
                            }
                            if kind != ForeignSpaceWitnessKind::Skill {
                                return true;
                            }
                            if drifted.contains(&id) {
                                return false;
                            }
                            if batch_delta.skill_spaces.contains(&id) {
                                return true;
                            }
                            cut.foreign_allowed(self, &id, kind)
                        });
                }
                true
            });
            let personal_source_ok = self.personal_source.as_ref().is_none_or(|source| {
                cut.known_scope_allowed(&RejectedKnownScope::SpaceOnly(source))
            });
            let has_live_foreign_non_instance = !is_keeper
                && all_foreign.iter().any(|(id, kind)| {
                    self.auth.pinned_write_space() != Some(id)
                        && !self.auth.is_instance_space(id)
                        && cut.foreign_allowed(self, id, *kind)
                        && !drifted.contains(id)
                });
            let mark_foreign_taint_on_overflow = || {
                if has_live_foreign_non_instance {
                    self.auth.taint().mark_external_read();
                }
            };
            if !delta_ok
                || !extra_scopes_ok
                || !personal_source_ok
                || (!hidden_error && (!required_foreign_ok || !rejected_skill_ok))
            {
                self.rollback_egress(batch_checkpoint);
                if personal_source_ok {
                    if overflowed {
                        mark_foreign_taint_on_overflow();
                    } else {
                        for (id, kind) in all_foreign {
                            if cut.foreign_allowed(self, &id, kind)
                                && !drifted.contains(&id)
                                && let Err(err) = self.witness_foreign_space_error(&id, kind)
                            {
                                mark_foreign_taint_on_overflow();
                                return err;
                            }
                        }
                    }
                }
                return DomainError::ResourceNotFound.into();
            }
            if !overflowed {
                let mut merged_shared = std::collections::HashSet::<usize>::new();
                for rejected in rejected_deltas {
                    let delta_spaces = rejected.delta.spaces();
                    let delta_ok = rejected.delta.is_empty()
                        || cut.delta_allowed(self, &rejected.delta, required_scope);
                    let shared_ok = rejected.shared_collision.as_ref().is_none_or(|shared| {
                        let s_delta_ok = shared.delta.is_empty()
                            || cut.delta_allowed(self, &shared.delta, required_scope);
                        if !s_delta_ok {
                            return false;
                        }
                        let s_spaces = shared.delta.spaces();
                        shared.foreign.iter().all(|(id, kind)| {
                            if is_keeper || self.auth.pinned_write_space() == Some(id) {
                                return true;
                            }
                            if drifted.contains(id) {
                                return false;
                            }
                            if delta_covers_foreign(&shared.delta, &s_spaces, id, *kind) {
                                return true;
                            }
                            cut.foreign_allowed(self, id, *kind)
                        })
                    });
                    let required_item_foreign_ok = rejected.foreign.iter().all(|(id, kind)| {
                        if is_keeper || self.auth.pinned_write_space() == Some(id) {
                            return true;
                        }
                        if drifted.contains(id) {
                            return false;
                        }
                        if delta_covers_foreign(&rejected.delta, &delta_spaces, id, *kind) {
                            return true;
                        }
                        cut.foreign_allowed(self, id, *kind)
                    });
                    let item_scopes_ok =
                        rejected
                            .required_scopes
                            .iter()
                            .all(|(history, class, project)| {
                                cut.known_scope_allowed(&RejectedKnownScope::Boundary {
                                    history,
                                    class: Some(*class),
                                    project: Some(RequiredProjectScope::from_option(
                                        project.as_ref(),
                                    )),
                                })
                            })
                            && rejected.known_notes.as_ref().is_none_or(|notes| {
                                notes.iter().all(|(history, facts)| {
                                    cut.known_scope_allowed(&RejectedKnownScope::NoteFacts {
                                        history,
                                        facts,
                                    })
                                })
                            })
                            && rejected.observed_histories.iter().all(|history| {
                                cut.known_scope_allowed(&RejectedKnownScope::SpaceOnly(history))
                            });
                    if delta_ok && shared_ok && item_scopes_ok && required_item_foreign_ok {
                        if let Some(shared) = &rejected.shared_collision
                            && merged_shared
                                .insert(std::sync::Arc::as_ptr(shared) as *const () as usize)
                            && !shared.delta.is_empty()
                        {
                            let mut shared_delta = shared.delta.clone();
                            let _ = self.normalize_foreign_skill_delta(&cut, &mut shared_delta);
                            if !shared_delta.is_empty()
                                && let Err(err) = self.merge_egress(shared_delta)
                            {
                                mark_foreign_taint_on_overflow();
                                return err;
                            }
                        }
                        if !rejected.delta.is_empty() {
                            let mut item_delta = rejected.delta.clone();
                            let _ = self.normalize_foreign_skill_delta(&cut, &mut item_delta);
                            if !item_delta.is_empty()
                                && let Err(err) = self.merge_egress(item_delta)
                            {
                                mark_foreign_taint_on_overflow();
                                return err;
                            }
                        }
                    }
                }
            }
            if overflowed {
                mark_foreign_taint_on_overflow();
            } else {
                let live_delta = self.egress_delta_since(&batch_checkpoint);
                let live_delta_spaces = live_delta.spaces();
                for (id, kind) in all_foreign {
                    if !delta_covers_foreign(&live_delta, &live_delta_spaces, &id, kind)
                        && cut.foreign_allowed(self, &id, kind)
                        && !drifted.contains(&id)
                        && let Err(err) = self.witness_foreign_space_error(&id, kind)
                    {
                        mark_foreign_taint_on_overflow();
                        return err;
                    }
                }
            }
            if hidden_error {
                self.collapse_hidden(error)
            } else {
                error
            }
        })
        .await
    }

    pub(super) fn batch_domain_error_code(&self, error: &DomainError) -> &'static str {
        if self.is_in_app() && corpus::provider_hidden(&PortError::Domain(error.clone())) {
            DomainError::ResourceNotFound.code()
        } else {
            error.code()
        }
    }

    /// Re-verify live foreign Space consent before recording a foreign-Space
    /// error witness for `InAppProvider` calls. Returns `Ok(true)` when a
    /// foreign-Space witness was emitted, `Ok(false)` when revoked/narrowed
    /// consent suppressed it.
    pub(super) async fn witness_foreign_space_error_if_live(
        &self,
        space_id: &SpaceId,
        kind: ForeignSpaceWitnessKind,
        expected_history: Option<&HistoryScope>,
    ) -> Result<bool, PortError> {
        if !self.is_in_app()
            || self.auth.pinned_write_space() == Some(space_id)
            || matches!(self.auth.kind(), PrincipalKind::Keeper(_))
        {
            return Ok(true);
        }
        if let Some(source) = &self.personal_source {
            let mut known = vec![RejectedKnownScope::SpaceOnly(source)];
            if let Some(expected) = expected_history
                && expected != source
            {
                known.push(RejectedKnownScope::SpaceOnly(expected));
            }
            let foreign_checks = vec![space_id.clone()];
            let cut = match Box::pin(self.verify_egress_batch_fresh(&[], &foreign_checks, &known))
                .await
            {
                Ok(cut) => cut,
                Err(err) if corpus::hidden(&err) || is_history_incarnation_mismatch(&err) => {
                    return Ok(false);
                }
                Err(err) => return Err(err),
            };
            let source_ok = cut.known_scope_allowed(&RejectedKnownScope::SpaceOnly(source));
            let expected_ok = expected_history.is_none_or(|expected| {
                cut.known_scope_allowed(&RejectedKnownScope::SpaceOnly(expected))
            });
            if !source_ok || !expected_ok || !cut.foreign_allowed(self, space_id, kind) {
                return Ok(false);
            }
            self.witness_foreign_space_error(space_id, kind)?;
            return Ok(true);
        }
        self.invalidate_provider_selection(space_id);
        let live = match session::space(self, space_id).await {
            Ok(scope) => scope,
            Err(err) if corpus::hidden(&err) || is_history_incarnation_mismatch(&err) => {
                return Ok(false);
            }
            Err(err) => return Err(err),
        };
        if let Some(expected) = expected_history
            && live.scope() != expected
        {
            return Ok(false);
        }
        if !foreign_space_error_allowed(&live, space_id, kind) {
            return Ok(false);
        }
        self.witness_foreign_space_error(space_id, kind)?;
        Ok(true)
    }

    /// Strip Space-wide foreign `Skill` note/bucket witnesses from `delta`
    /// using the already-verified confined `cut`, returning those foreign
    /// Spaces so callers promote them to `skill_spaces`, while keeping exact
    /// witnesses for primary, Keeper, and statically `project_root`-pinned
    /// foreign Spaces (dynamic `project_only` consent on a secondary Space
    /// fails closed).
    fn normalize_foreign_skill_delta(
        &self,
        cut: &EgressBatchCut,
        delta: &mut BranchEgressScope,
    ) -> std::collections::BTreeSet<SpaceId> {
        let mut stripped = std::collections::BTreeSet::new();
        if matches!(self.auth.kind(), PrincipalKind::Keeper(_)) {
            return stripped;
        }
        let should_strip = |id: &SpaceId, class| {
            class == notarium_core::classes::DocClass::Skill
                && self.auth.pinned_write_space() != Some(id)
                && cut
                    .space_live(id)
                    .is_some_and(|live| live.auth().can_access_space_wide(id))
        };
        delta.notes.retain(|w| {
            if should_strip(&w.reference.space_id, w.class) {
                stripped.insert(w.reference.space_id.clone());
                false
            } else {
                true
            }
        });
        delta.note_buckets.retain(|w| {
            if should_strip(&w.space_id, w.class) {
                stripped.insert(w.space_id.clone());
                false
            } else {
                true
            }
        });
        stripped
    }

    fn hidden_folder_witnesses(
        &self,
    ) -> std::sync::MutexGuard<'_, std::collections::HashMap<HiddenFolderKey, CachedFolderWitness>>
    {
        self.witnessed_hidden_folders
            .lock()
            .unwrap_or_else(|err| err.into_inner())
    }

    fn clear_witness_caches(&self) {
        self.witnessed_project_skill_containers
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .clear();
        self.hidden_folder_witnesses().clear();
    }

    pub(super) fn take_egress_since(&self, checkpoint: BranchEgressScope) -> BranchEgressScope {
        // Both witness caches re-emit their exact egress witnesses on cache hit,
        // so isolating an item's egress preserves batch deduplication without
        // losing witnesses if an earlier item's delta is discarded.
        take_egress_since(&self.egress, checkpoint)
    }

    fn merge_egress(&self, delta: BranchEgressScope) -> Result<(), PortError> {
        if !self.is_in_app() {
            return Ok(());
        }
        merge_egress(&self.auth, &self.egress, &self.egress_overflowed, delta)
    }

    fn observed_foreign_error_spaces_since(
        &self,
        checkpoint: &BranchEgressScope,
    ) -> std::collections::BTreeMap<SpaceId, ForeignSpaceWitnessKind> {
        let guard = self.egress.lock().unwrap_or_else(|err| err.into_inner());
        self.foreign_error_spaces(&guard.difference(checkpoint))
    }

    fn foreign_error_spaces(
        &self,
        delta: &BranchEgressScope,
    ) -> std::collections::BTreeMap<SpaceId, ForeignSpaceWitnessKind> {
        use ForeignSpaceWitnessKind::{Metadata, Projects, Skill};
        let BranchEgressScope {
            notes,
            note_buckets,
            folders,
            folder_buckets,
            space_metadata,
            space_projects,
            skill_spaces,
            system_ability: _,
        } = delta;
        let mut spaces = std::collections::BTreeMap::new();
        let mut record = |id: &SpaceId, kind| {
            if self.auth.pinned_write_space() != Some(id) && self.auth.can_access_space_wide(id) {
                merge_foreign_space(&mut spaces, id.clone(), kind);
            }
        };
        for id in space_metadata
            .iter()
            .chain(folders.iter().map(|w| &w.reference.space_id))
            .chain(folder_buckets.iter().map(|w| &w.space_id))
        {
            record(id, Metadata);
        }
        for id in space_projects {
            record(id, Projects);
        }
        for id in skill_spaces {
            record(id, Skill);
        }
        for (id, class) in notes
            .iter()
            .map(|w| (&w.reference.space_id, w.class))
            .chain(note_buckets.iter().map(|w| (&w.space_id, w.class)))
        {
            record(
                id,
                if class == notarium_core::classes::DocClass::Skill {
                    Skill
                } else {
                    Metadata
                },
            );
        }
        spaces
    }

    pub(super) fn clone_egress(&self) -> BranchEgressScope {
        self.egress
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .clone()
    }

    fn record_egress_with(
        &self,
        space_id: Option<&SpaceId>,
        apply: impl FnOnce(&mut BranchEgressScope),
    ) -> Result<(), PortError> {
        if matches!(self.target, EgressTarget::ExternalMcp) {
            return Ok(());
        }
        record_egress_in_scope(
            &self.auth,
            &self.egress,
            &self.egress_overflowed,
            space_id,
            apply,
        )
    }

    fn record_note_metadata(&self, meta: &ClassifiedMetadata) -> Result<(), PortError> {
        self.record_egress_with(Some(&meta.reference().space_id), |scope| {
            scope.record_note_metadata(meta);
        })
    }

    fn record_note_document(&self, doc: &ClassifiedDocument) -> Result<(), PortError> {
        self.record_egress_with(Some(&doc.reference().space_id), |scope| {
            scope.record_note_document(doc);
        })
    }

    fn record_current(&self, current: &ProviderCurrentContent) -> Result<(), PortError> {
        let space_id = current.space().map(|space| &space.id);
        self.record_egress_with(space_id, |scope| {
            scope.record_current(current);
        })
    }

    pub(super) fn record_space_metadata_witness(
        &self,
        space_id: &SpaceId,
    ) -> Result<(), PortError> {
        self.record_egress_with(Some(space_id), |scope| {
            // Do not emit a weaker Space-level metadata witness when `skill_spaces`
            // already covers this Space.
            if !scope.skill_spaces.contains(space_id) {
                scope.space_metadata.insert(space_id.clone());
            }
        })
    }

    pub(super) fn record_space_projects_witness(
        &self,
        space_id: &SpaceId,
    ) -> Result<(), PortError> {
        self.record_egress_with(Some(space_id), |scope| {
            scope.space_projects.insert(space_id.clone());
        })
    }

    pub(super) fn record_skill_space_witness(&self, space_id: &SpaceId) -> Result<(), PortError> {
        self.record_egress_with(Some(space_id), |scope| {
            // `skill_spaces` strictly subsumes Space-level metadata witnesses for
            // the same Space; promote in place so one Space never retains both.
            scope.space_metadata.remove(space_id);
            scope.skill_spaces.insert(space_id.clone());
        })
    }

    /// Unified Space-level error witness for consented foreign Spaces under
    /// `InAppProvider`. Never emits Space-wide witnesses on the primary Space
    /// or on `Keeper` principals, and stages taint on `self.auth.taint()` so
    /// `ToolRegistry::call` commits taint and egress atomically on exit.
    pub(super) fn witness_foreign_space_error(
        &self,
        space_id: &SpaceId,
        kind: ForeignSpaceWitnessKind,
    ) -> Result<(), PortError> {
        if !self.is_in_app()
            || self.auth.pinned_write_space() == Some(space_id)
            || matches!(self.auth.kind(), PrincipalKind::Keeper(_))
        {
            return Ok(());
        }
        if !self.auth.is_instance_space(space_id) {
            self.auth.taint().mark_external_read();
        }
        match kind {
            ForeignSpaceWitnessKind::Metadata => self.record_space_metadata_witness(space_id),
            ForeignSpaceWitnessKind::Projects => self.record_space_projects_witness(space_id),
            ForeignSpaceWitnessKind::Skill => self.record_skill_space_witness(space_id),
        }
    }

    fn record_system_ability(&self, _ability: &str) -> Result<(), PortError> {
        self.record_egress_with(None, |scope| {
            scope.system_ability = true;
        })
    }
}

/// Returns `true` when an uncommitted tool failure is a deterministic domain
/// rejection whose tentative `mcp_dedup` plans should be aborted so they do not
/// poison the dedup table. Transient operational errors preserve tentative
/// plans so an idempotent retry with the same `request_key` retains any
/// already-resolved target identity across concurrent renames.
pub(super) fn should_abort_tentative_plans(error: &PortError) -> bool {
    matches!(
        error,
        PortError::Domain(domain) if !matches!(domain, DomainError::RateLimited { .. })
    )
}

#[derive(Clone, Copy)]
pub(super) enum RequiredProjectScope<'a> {
    Project(&'a FolderId),
    SpaceWide,
}

impl<'a> RequiredProjectScope<'a> {
    pub(super) fn from_option(project: Option<&'a FolderId>) -> Self {
        match project {
            Some(project) => Self::Project(project),
            None => Self::SpaceWide,
        }
    }

    fn allowed(&self, live: &SpaceContext, space_id: &SpaceId) -> bool {
        match self {
            Self::Project(project) => live.auth().can_access_project(space_id, project),
            Self::SpaceWide => live.auth().can_access_space_wide(space_id),
        }
    }
}

/// Check every witness in `delta` that belongs to `scope.scope().space_id`
/// against `scope.auth()`. Used across multi-Space deltas (once per Space) and
/// as the core of `egress_allowed_under_scope`.
pub(super) fn egress_allowed_for_space(scope: &SpaceContext, delta: &BranchEgressScope) -> bool {
    let BranchEgressScope {
        notes,
        note_buckets,
        folders,
        folder_buckets,
        space_metadata,
        space_projects,
        skill_spaces,
        system_ability: _,
    } = delta;
    let space_id = &scope.scope().space_id;
    let auth = scope.auth();
    let Some(grant) = auth.spaces().get(space_id) else {
        let mentions_space = notes.iter().any(|w| &w.reference.space_id == space_id)
            || note_buckets.iter().any(|b| &b.space_id == space_id)
            || folders.iter().any(|w| &w.reference.space_id == space_id)
            || folder_buckets.iter().any(|b| &b.space_id == space_id)
            || space_metadata.contains(space_id)
            || space_projects.contains(space_id)
            || skill_spaces.contains(space_id);
        return !mentions_space;
    };
    let is_keeper = matches!(auth.kind(), PrincipalKind::Keeper(_));
    let project_allowed = |project: Option<&FolderId>| match project {
        Some(project) => auth.can_access_project(space_id, project),
        None => auth.can_access_space_wide(space_id),
    };
    for witness in notes {
        if &witness.reference.space_id == space_id {
            if !grant.read_classes.contains(&witness.class) {
                return false;
            }
            if is_keeper && witness.class == notarium_core::classes::DocClass::Skill {
                if !auth.readonly_abilities().contains(&witness.reference) {
                    return false;
                }
                if witness.project.is_none() && !auth.readonly_abilities_in_project_only() {
                    continue;
                }
            }
            if !project_allowed(witness.project.as_ref()) {
                return false;
            }
        }
    }
    for bucket in note_buckets {
        if &bucket.space_id == space_id
            && (!grant.read_classes.contains(&bucket.class)
                || (is_keeper && bucket.class == notarium_core::classes::DocClass::Skill)
                || !project_allowed(bucket.project.as_ref()))
        {
            return false;
        }
    }
    for witness in folders {
        if &witness.reference.space_id == space_id && !project_allowed(witness.project.as_ref()) {
            return false;
        }
    }
    for bucket in folder_buckets {
        if &bucket.space_id == space_id && !project_allowed(bucket.project.as_ref()) {
            return false;
        }
    }
    if space_metadata.contains(space_id) && !auth.can_access_space_wide(space_id) {
        return false;
    }
    if space_projects.contains(space_id) && !auth.can_access_space_wide(space_id) {
        return false;
    }
    if skill_spaces.contains(space_id)
        && (is_keeper
            || !grant
                .read_classes
                .contains(&notarium_core::classes::DocClass::Skill)
            || !auth.can_access_space_wide(space_id))
    {
        return false;
    }
    true
}

/// Strict single-Space confinement check: every witness across all 8 fields of
/// `delta` must belong to `scope.scope().space_id` and be admitted by
/// `scope.auth()`.
pub(super) fn egress_allowed_under_scope(scope: &SpaceContext, delta: &BranchEgressScope) -> bool {
    let BranchEgressScope {
        notes,
        note_buckets,
        folders,
        folder_buckets,
        space_metadata,
        space_projects,
        skill_spaces,
        system_ability,
    } = delta;
    let space_id = &scope.scope().space_id;
    let foreign_present = notes.iter().any(|w| &w.reference.space_id != space_id)
        || note_buckets.iter().any(|b| &b.space_id != space_id)
        || folders.iter().any(|w| &w.reference.space_id != space_id)
        || folder_buckets.iter().any(|b| &b.space_id != space_id)
        || space_metadata.iter().any(|s| s != space_id)
        || space_projects.iter().any(|s| s != space_id)
        || skill_spaces.iter().any(|s| s != space_id);
    if foreign_present {
        return false;
    }
    if *system_ability
        && (!scope.auth().can_view_any_system_ability()
            || scope.auth().pinned_write_space() != Some(space_id)
            || !scope.auth().spaces().get(space_id).is_some_and(|grant| {
                grant
                    .read_classes
                    .contains(&notarium_core::classes::DocClass::Skill)
            }))
    {
        return false;
    }
    egress_allowed_for_space(scope, delta)
}

fn foreign_space_error_allowed(
    live: &SpaceContext,
    space_id: &SpaceId,
    kind: ForeignSpaceWitnessKind,
) -> bool {
    if matches!(live.auth().kind(), PrincipalKind::Keeper(_)) {
        return false;
    }
    match kind {
        ForeignSpaceWitnessKind::Metadata | ForeignSpaceWitnessKind::Projects => {
            live.auth().can_access_space_wide(space_id)
        }
        ForeignSpaceWitnessKind::Skill => {
            live.auth().can_access_space_wide(space_id)
                && live.auth().spaces().get(space_id).is_some_and(|grant| {
                    grant
                        .read_classes
                        .contains(&notarium_core::classes::DocClass::Skill)
                })
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum RejectedKnownScope<'a> {
    SpaceOnly(&'a HistoryScope),
    Boundary {
        history: &'a HistoryScope,
        class: Option<notarium_core::classes::DocClass>,
        project: Option<RequiredProjectScope<'a>>,
    },
    Classes {
        history: &'a HistoryScope,
        classes: &'a std::collections::BTreeSet<notarium_core::classes::DocClass>,
        project: Option<RequiredProjectScope<'a>>,
    },
    NoteFacts {
        history: &'a HistoryScope,
        facts: &'a notarium_core::auth::ResourceFacts,
    },
    NoteMetadata {
        history: &'a HistoryScope,
        meta: &'a notarium_core::classes::ClassifiedMetadata,
    },
    TrashedNote {
        history: &'a HistoryScope,
        note_id: &'a notarium_core::ids::NoteId,
    },
}

impl<'a> RejectedKnownScope<'a> {
    fn history(&self) -> &'a HistoryScope {
        match self {
            Self::SpaceOnly(history)
            | Self::Boundary { history, .. }
            | Self::Classes { history, .. }
            | Self::NoteFacts { history, .. }
            | Self::NoteMetadata { history, .. }
            | Self::TrashedNote { history, .. } => history,
        }
    }

    fn allowed(&self, live: &SpaceContext) -> bool {
        let space_id = &self.history().space_id;
        let project_ok = |project: Option<RequiredProjectScope<'_>>| {
            project.is_none_or(|req| req.allowed(live, space_id))
        };
        match self {
            Self::SpaceOnly(_) => true,
            Self::Boundary { class, project, .. } => {
                let class_ok = class.is_none_or(|c| {
                    live.auth()
                        .spaces()
                        .get(space_id)
                        .is_some_and(|grant| grant.read_classes.contains(&c))
                });
                let project_ok = match project {
                    Some(RequiredProjectScope::SpaceWide)
                        if *class == Some(notarium_core::classes::DocClass::Skill)
                            && matches!(live.auth().kind(), PrincipalKind::Keeper(_)) =>
                    {
                        live.auth().can_access_space_wide(space_id)
                            || (live.auth().has_readonly_abilities_in_space(space_id)
                                && !live.auth().readonly_abilities_in_project_only())
                    }
                    _ => project_ok(*project),
                };
                class_ok && project_ok
            }
            Self::Classes {
                classes, project, ..
            } => {
                let class_ok = classes.is_empty()
                    || live.auth().spaces().get(space_id).is_some_and(|grant| {
                        classes.iter().all(|c| grant.read_classes.contains(c))
                    });
                class_ok && project_ok(*project)
            }
            Self::NoteFacts { facts, .. } => live.auth().can_view_resource(facts).is_ok(),
            Self::NoteMetadata { meta, .. } => meta.can_view(live.auth()).is_ok(),
            Self::TrashedNote { .. } => true,
        }
    }
}

#[derive(Clone, Copy, Default)]
pub(super) struct RejectedEgressSettlementOptions {
    pub(super) extra_system_ability: bool,
    pub(super) preserve_system_class_forbidden: bool,
    pub(super) force_commit: bool,
}

pub(super) fn merge_foreign_space<K: Ord>(
    map: &mut std::collections::BTreeMap<K, ForeignSpaceWitnessKind>,
    space_id: K,
    kind: ForeignSpaceWitnessKind,
) {
    map.entry(space_id)
        .and_modify(|cur| *cur = (*cur).max(kind))
        .or_insert(kind);
}

pub(super) fn delta_covers_foreign(
    delta: &BranchEgressScope,
    delta_spaces: &std::collections::BTreeSet<SpaceId>,
    id: &SpaceId,
    kind: ForeignSpaceWitnessKind,
) -> bool {
    if !delta_spaces.contains(id) {
        return false;
    }
    match kind {
        ForeignSpaceWitnessKind::Metadata => {
            delta.space_metadata.contains(id)
                || delta.space_projects.contains(id)
                || delta.skill_spaces.contains(id)
                || delta
                    .notes
                    .iter()
                    .any(|w| &w.reference.space_id == id && w.project.is_none())
                || delta
                    .note_buckets
                    .iter()
                    .any(|b| &b.space_id == id && b.project.is_none())
                || delta
                    .folders
                    .iter()
                    .any(|w| &w.reference.space_id == id && w.project.is_none())
                || delta
                    .folder_buckets
                    .iter()
                    .any(|b| &b.space_id == id && b.project.is_none())
        }
        ForeignSpaceWitnessKind::Projects => delta.space_projects.contains(id),
        ForeignSpaceWitnessKind::Skill => delta.skill_spaces.contains(id),
    }
}

pub(super) struct SharedCollisionEgress {
    pub(super) delta: BranchEgressScope,
    pub(super) foreign:
        std::sync::Arc<std::collections::BTreeMap<SpaceId, ForeignSpaceWitnessKind>>,
}

pub(super) struct RejectedProposalDelta {
    pub(super) index: usize,
    pub(super) delta: BranchEgressScope,
    pub(super) foreign: std::collections::BTreeMap<SpaceId, ForeignSpaceWitnessKind>,
    pub(super) shared_collision: Option<std::sync::Arc<SharedCollisionEgress>>,
    pub(super) required_scopes: Vec<(
        HistoryScope,
        notarium_core::classes::DocClass,
        Option<FolderId>,
    )>,
    pub(super) known_notes:
        Option<std::sync::Arc<[(HistoryScope, notarium_core::auth::ResourceFacts)]>>,
    pub(super) observed_histories: std::sync::Arc<[HistoryScope]>,
}

pub(super) fn is_history_incarnation_mismatch(err: &PortError) -> bool {
    matches!(
        err,
        PortError::Domain(DomainError::ValidationFailed { diagnostic })
            if diagnostic.reason == ValidationReason::HistoryIncarnationMismatch
    )
}

pub(super) fn compact_space_context(scope: &SpaceContext) -> Result<SpaceContext, PortError> {
    let auth = scope.auth().compact_for_space(&scope.scope().space_id)?;
    SpaceContext::new(auth, scope.scope().clone(), scope.budget.clone()).map_err(Into::into)
}

pub(super) fn trashed_meta_allowed_under_scope(
    scope: &SpaceContext,
    meta: &ClassifiedMetadata,
) -> bool {
    if note_tools::is_note_metadata_hidden(meta, true) || meta.can_view(scope.auth()).is_err() {
        return false;
    }
    let space_id = &scope.scope().space_id;
    let Some(grant) = scope.auth().spaces().get(space_id) else {
        return false;
    };
    if !grant.read_classes.contains(&meta.current_class())
        || !grant.read_classes.contains(&meta.class())
    {
        return false;
    }
    match meta.current_project().map(|p| p.folder_id) {
        Some(project) => scope.auth().can_access_project(space_id, &project),
        None => scope.auth().can_access_space_wide(space_id),
    }
}

struct SpaceFreshCut {
    live: Option<SpaceContext>,
    notes: std::collections::BTreeMap<
        notarium_core::ids::NoteId,
        notarium_core::classes::ClassifiedMetadata,
    >,
    trashed_notes: std::collections::BTreeMap<
        notarium_core::ids::NoteId,
        notarium_core::classes::ClassifiedMetadata,
    >,
    folders: std::collections::BTreeMap<FolderId, Option<FolderId>>,
}

impl SpaceFreshCut {
    fn clear(&mut self) {
        self.live = None;
        self.notes.clear();
        self.trashed_notes.clear();
        self.folders.clear();
    }
}

#[derive(Default)]
struct EgressBatchCut {
    spaces: std::collections::BTreeMap<SpaceId, SpaceFreshCut>,
}

impl EgressBatchCut {
    fn drifted_incarnations(
        &self,
        scopes: &[RejectedKnownScope<'_>],
    ) -> std::collections::BTreeSet<SpaceId> {
        scopes
            .iter()
            .map(|scope| scope.history())
            .filter(|history| !self.known_scope_allowed(&RejectedKnownScope::SpaceOnly(history)))
            .map(|history| history.space_id.clone())
            .collect()
    }

    fn space_live(&self, space_id: &SpaceId) -> Option<&SpaceContext> {
        self.spaces.get(space_id).and_then(|c| c.live.as_ref())
    }

    fn space_trashed_note_allowed(
        &self,
        history: &HistoryScope,
        note_id: &notarium_core::ids::NoteId,
    ) -> bool {
        self.known_scope_allowed(&RejectedKnownScope::TrashedNote { history, note_id })
    }

    fn retain_allowed_egress(
        &self,
        call: &ToolCallContext<'_>,
        mut delta: BranchEgressScope,
    ) -> BranchEgressScope {
        if !call.is_in_app() || delta.is_empty() {
            return delta;
        }
        let project_allowed =
            |auth: &EngineAuthContext, space_id: &SpaceId, proj: Option<&FolderId>| match proj {
                Some(project) => auth.can_access_project(space_id, project),
                None => auth.can_access_space_wide(space_id),
            };
        delta.notes.retain(|w| {
            let space_id = &w.reference.space_id;
            let Some(cut) = self.spaces.get(space_id) else {
                return false;
            };
            let Some(live) = &cut.live else {
                return false;
            };
            let auth = live.auth();
            let Some(grant) = auth.spaces().get(space_id) else {
                return false;
            };
            if !grant.read_classes.contains(&w.class) {
                return false;
            }
            let is_keeper = matches!(auth.kind(), PrincipalKind::Keeper(_));
            let keeper_skill_space_wide = is_keeper
                && w.class == notarium_core::classes::DocClass::Skill
                && w.project.is_none()
                && !auth.readonly_abilities_in_project_only();
            if is_keeper
                && w.class == notarium_core::classes::DocClass::Skill
                && !auth.readonly_abilities().contains(&w.reference)
            {
                return false;
            }
            if !keeper_skill_space_wide && !project_allowed(auth, space_id, w.project.as_ref()) {
                return false;
            }
            cut.notes.get(&w.reference.note_id).is_some_and(|meta| {
                meta.can_view(auth).is_ok()
                    && meta.current_project().map(|p| p.folder_id) == w.project
                    && meta.current_class() == w.class
            })
        });
        delta.note_buckets.retain(|b| {
            let Some(live) = self.space_live(&b.space_id) else {
                return false;
            };
            let auth = live.auth();
            let Some(grant) = auth.spaces().get(&b.space_id) else {
                return false;
            };
            let is_keeper = matches!(auth.kind(), PrincipalKind::Keeper(_));
            grant.read_classes.contains(&b.class)
                && !(is_keeper && b.class == notarium_core::classes::DocClass::Skill)
                && project_allowed(auth, &b.space_id, b.project.as_ref())
        });
        delta.folders.retain(|w| {
            let space_id = &w.reference.space_id;
            let Some(cut) = self.spaces.get(space_id) else {
                return false;
            };
            let Some(live) = &cut.live else {
                return false;
            };
            let auth = live.auth();
            auth.spaces().contains_key(space_id)
                && project_allowed(auth, space_id, w.project.as_ref())
                && cut.folders.get(&w.reference.folder_id) == Some(&w.project)
        });
        delta.folder_buckets.retain(|b| {
            let Some(live) = self.space_live(&b.space_id) else {
                return false;
            };
            let auth = live.auth();
            auth.spaces().contains_key(&b.space_id)
                && project_allowed(auth, &b.space_id, b.project.as_ref())
        });
        delta.space_metadata.retain(|space_id| {
            self.space_live(space_id).is_some_and(|live| {
                live.auth().spaces().contains_key(space_id)
                    && live.auth().can_access_space_wide(space_id)
            })
        });
        delta.space_projects.retain(|space_id| {
            self.space_live(space_id).is_some_and(|live| {
                live.auth().spaces().contains_key(space_id)
                    && live.auth().can_access_space_wide(space_id)
            })
        });
        delta.skill_spaces.retain(|space_id| {
            self.space_live(space_id).is_some_and(|live| {
                let auth = live.auth();
                !matches!(auth.kind(), PrincipalKind::Keeper(_))
                    && auth.can_access_space_wide(space_id)
                    && auth.spaces().get(space_id).is_some_and(|grant| {
                        grant
                            .read_classes
                            .contains(&notarium_core::classes::DocClass::Skill)
                    })
            })
        });
        if delta.system_ability {
            let ok = call.auth.can_view_any_system_ability()
                && call.auth.pinned_write_space().is_some_and(|pin| {
                    self.space_live(pin).is_some_and(|primary_live| {
                        primary_live.auth().can_view_any_system_ability()
                            && primary_live.auth().spaces().get(pin).is_some_and(|grant| {
                                grant
                                    .read_classes
                                    .contains(&notarium_core::classes::DocClass::Skill)
                            })
                    })
                });
            delta.system_ability = ok;
        }
        delta
    }

    fn known_scope_allowed(&self, scope: &RejectedKnownScope<'_>) -> bool {
        let space_id = &scope.history().space_id;
        let Some(entry) = self.spaces.get(space_id) else {
            return false;
        };
        let Some(live) = &entry.live else {
            return false;
        };
        if live.scope() != scope.history() {
            return false;
        }
        if !scope.allowed(live) {
            return false;
        }
        match scope {
            RejectedKnownScope::NoteFacts { facts, .. } => {
                if let Some(note_id) = &facts.note {
                    let Some(meta) = entry.notes.get(note_id) else {
                        return false;
                    };
                    if meta.can_view(live.auth()).is_err()
                        || meta.current_project().map(|p| p.folder_id) != facts.project
                        || meta.current_class() != facts.class
                    {
                        return false;
                    }
                }
            }
            RejectedKnownScope::NoteMetadata { meta, .. } => {
                let Some(live_meta) = entry.notes.get(&meta.reference().note_id) else {
                    return false;
                };
                if live_meta.can_view(live.auth()).is_err()
                    || live_meta.current_project() != meta.current_project()
                    || live_meta.current_class() != meta.current_class()
                {
                    return false;
                }
            }
            RejectedKnownScope::TrashedNote { note_id, .. } => {
                let Some(live_meta) = entry.trashed_notes.get(note_id) else {
                    return false;
                };
                if !trashed_meta_allowed_under_scope(live, live_meta) {
                    return false;
                }
            }
            RejectedKnownScope::SpaceOnly(_)
            | RejectedKnownScope::Boundary { .. }
            | RejectedKnownScope::Classes { .. } => {}
        }
        true
    }

    fn delta_allowed(
        &self,
        call: &ToolCallContext<'_>,
        delta: &BranchEgressScope,
        required_scope: Option<(
            &HistoryScope,
            Option<notarium_core::classes::DocClass>,
            Option<RequiredProjectScope<'_>>,
        )>,
    ) -> bool {
        self.delta_allowed_with(call, delta, required_scope, |_| true)
    }

    fn delta_allowed_with<F: Fn(&SpaceContext) -> bool>(
        &self,
        call: &ToolCallContext<'_>,
        delta: &BranchEgressScope,
        required_scope: Option<(
            &HistoryScope,
            Option<notarium_core::classes::DocClass>,
            Option<RequiredProjectScope<'_>>,
        )>,
        allow_required_scope: F,
    ) -> bool {
        if !call.is_in_app() {
            return true;
        }
        if delta.is_empty() && required_scope.is_none() {
            return true;
        }
        if delta.system_ability {
            if !call.auth.can_view_any_system_ability() {
                return false;
            }
            let Some(pin) = call.auth.pinned_write_space() else {
                return false;
            };
            let Some(primary_live) = self.spaces.get(pin).and_then(|c| c.live.as_ref()) else {
                return false;
            };
            if !primary_live.auth().can_view_any_system_ability()
                || !primary_live.auth().spaces().get(pin).is_some_and(|grant| {
                    grant
                        .read_classes
                        .contains(&notarium_core::classes::DocClass::Skill)
                })
            {
                return false;
            }
        }
        let mut spaces = delta.spaces();
        if let Some((history, _, _)) = required_scope {
            spaces.insert(history.space_id.clone());
        }
        for space_id in spaces {
            let Some(cut) = self.spaces.get(&space_id) else {
                return false;
            };
            let Some(live) = &cut.live else {
                return false;
            };
            if !egress_allowed_for_space(live, delta) {
                return false;
            }
            if let Some((history, required_class, required_project)) =
                required_scope.filter(|(history, _, _)| history.space_id == space_id)
            {
                if live.scope() != history {
                    return false;
                }
                let Some(grant) = live.auth().spaces().get(&space_id) else {
                    return false;
                };
                if let Some(class) = required_class
                    && !grant.read_classes.contains(&class)
                {
                    return false;
                }
                if let Some(project) = required_project
                    && !project.allowed(live, &space_id)
                {
                    return false;
                }
                if !allow_required_scope(live) {
                    return false;
                }
            }
            for w in delta
                .notes
                .iter()
                .filter(|w| w.reference.space_id == space_id)
            {
                let Some(meta) = cut.notes.get(&w.reference.note_id) else {
                    return false;
                };
                if meta.can_view(live.auth()).is_err()
                    || meta.current_project().map(|p| p.folder_id) != w.project
                    || meta.current_class() != w.class
                {
                    return false;
                }
            }
            for w in delta
                .folders
                .iter()
                .filter(|w| w.reference.space_id == space_id)
            {
                if cut.folders.get(&w.reference.folder_id) != Some(&w.project) {
                    return false;
                }
            }
        }
        true
    }

    fn foreign_allowed(
        &self,
        call: &ToolCallContext<'_>,
        space_id: &SpaceId,
        kind: ForeignSpaceWitnessKind,
    ) -> bool {
        if !call.is_in_app() {
            return true;
        }
        self.spaces
            .get(space_id)
            .and_then(|c| c.live.as_ref())
            .is_some_and(|live| foreign_space_error_allowed(live, space_id, kind))
    }

    fn has_hidden_space(&self) -> bool {
        self.spaces.values().any(|c| c.live.is_none())
    }
}

fn subcommand_key(request: &CommandKey, label: &str, ordinal: u16) -> CommandKey {
    derive_key(
        "notarium.mcp.subcommand.v1",
        &[
            request.as_str().as_bytes(),
            label.as_bytes(),
            &ordinal.to_be_bytes(),
        ],
    )
}

pub(crate) fn derive_key(context: &str, parts: &[&[u8]]) -> CommandKey {
    let digest = derive_digest(context, parts);
    CommandKey::from_bytes(digest.as_bytes()[..16].try_into().expect("fixed digest"))
}

pub(crate) fn derive_digest(context: &str, parts: &[&[u8]]) -> ContentDigest {
    let mut hash = blake3::Hasher::new_derive_key(context);
    for part in parts {
        hash.update(&(part.len() as u64).to_be_bytes());
        hash.update(part);
    }
    ContentDigest::from_bytes(*hash.finalize().as_bytes())
}

fn new_request_id() -> Result<RequestId, PortError> {
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes).map_err(|_| {
        PortError::Unavailable(
            OperationalFailure::new(
                derive_digest("notarium.mcp.entropy.v1", &[]),
                CommitEffect::NotCommitted,
                RetryAdvice::Never,
                false,
            )
            .expect("unavailable with no retry"),
        )
    })?;
    Ok(RequestId::from_bytes(bytes))
}

fn classify_failure(error: &PortError) -> (AgentOutcome, Option<AgentFailure>) {
    let failure = match error {
        PortError::Cancelled(_) => AgentFailure::Cancelled,
        PortError::DeadlineExceeded(_) => AgentFailure::DeadlineExceeded,
        PortError::Unavailable(_) | PortError::Internal(_) => AgentFailure::Unavailable,
        PortError::Domain(
            DomainError::RevisionConflict { .. }
            | DomainError::ControlRevisionConflict { .. }
            | DomainError::IdempotencyKeyReused
            | DomainError::PathConflict { .. },
        ) => AgentFailure::Conflict,
        PortError::Domain(DomainError::ValidationFailed { .. }) => AgentFailure::InvalidRequest,
        PortError::Domain(_) => AgentFailure::Denied,
    };
    let unknown = match error {
        PortError::Cancelled(failure)
        | PortError::DeadlineExceeded(failure)
        | PortError::Unavailable(failure)
        | PortError::Internal(failure) => failure.effect() == CommitEffect::Unknown,
        PortError::Domain(_) => false,
    };
    if unknown {
        (AgentOutcome::Unknown, Some(AgentFailure::Unknown))
    } else {
        (AgentOutcome::Failed, Some(failure))
    }
}

fn collapse_hidden_error(in_app: bool, error: PortError) -> PortError {
    if in_app && corpus::hidden(&error) {
        DomainError::ResourceNotFound.into()
    } else {
        error
    }
}

fn invalid(reason: ValidationReason) -> PortError {
    DomainError::validation(reason).into()
}

fn decode<T: DeserializeOwned>(value: Value) -> Result<T, PortError> {
    serde_json::from_value(value).map_err(|_| invalid(ValidationReason::InvalidQuery))
}

fn take_egress_since(
    egress: &std::sync::Mutex<BranchEgressScope>,
    checkpoint: BranchEgressScope,
) -> BranchEgressScope {
    let mut guard = egress.lock().unwrap_or_else(|err| err.into_inner());
    let delta = guard.difference(&checkpoint);
    *guard = checkpoint;
    delta
}

fn merge_egress(
    auth: &EngineAuthContext,
    egress: &std::sync::Mutex<BranchEgressScope>,
    overflowed: &std::sync::atomic::AtomicBool,
    delta: BranchEgressScope,
) -> Result<(), PortError> {
    record_egress_in_scope(auth, egress, overflowed, None, |scope| {
        scope.merge_from(&delta);
    })
}

fn record_egress_in_scope(
    auth: &EngineAuthContext,
    egress: &std::sync::Mutex<BranchEgressScope>,
    egress_overflowed: &std::sync::atomic::AtomicBool,
    space_id: Option<&SpaceId>,
    apply: impl FnOnce(&mut BranchEgressScope),
) -> Result<(), PortError> {
    let is_foreign = |space: &SpaceId| {
        auth.pinned_write_space()
            .is_some_and(|pin| space != pin && !auth.is_instance_space(space))
    };
    let mut guard = egress.lock().unwrap_or_else(|err| err.into_inner());
    let has_foreign = auth.taint().has_external_read()
        || space_id.is_some_and(is_foreign)
        || guard.spaces().iter().any(is_foreign);
    let mut candidate = guard.clone();
    apply(&mut candidate);
    let mut total_spaces = candidate.spaces();
    if let Some(pin) = auth.pinned_write_space() {
        total_spaces.insert(pin.clone());
    }
    if candidate.witness_count() > BranchEgressScope::MAX_TOOL_WITNESSES
        || total_spaces.len() > MAX_PROVIDER_SOURCE_SPACES
    {
        drop(guard);
        egress_overflowed.store(true, std::sync::atomic::Ordering::Release);
        if has_foreign || total_spaces.iter().any(is_foreign) {
            auth.taint().mark_external_read();
        }
        return Err(invalid(ValidationReason::BudgetExceeded));
    }
    *guard = candidate;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn bearer(scope: BearerScope) -> EngineAuthContext {
        use notarium_core::auth::{BearerCredential, VerifiedBearer};
        EngineAuthContext::for_bearer(VerifiedBearer::attest(
            PrincipalId::from_bytes([1; 16]),
            GrantId::from_bytes([2; 16]),
            BearerCredential::Pat(CredentialTokenId::parse("001122334455").unwrap()),
            Default::default(),
            scope,
            false,
        ))
    }

    #[test]
    fn bearer_discovery_and_dispatch_use_the_declared_ceiling() {
        let read = bearer(BearerScope::Read);
        let write = bearer(BearerScope::Write);
        let names: Vec<_> = ToolName::ALL
            .iter()
            .copied()
            .filter(|tool| allowed(&read, *tool))
            .map(ToolName::name)
            .collect();
        assert_eq!(
            names,
            [
                "start_session",
                "list_abilities",
                "use_role",
                "use_skill",
                "whoami",
                "get_my_projects",
                "list_notes",
                "search",
                "get_note",
                "recall",
                "get_ability"
            ]
        );
        assert!(
            ToolName::ALL
                .iter()
                .copied()
                .all(|tool| allowed(&write, tool))
        );
        assert!(matches!(
            write.authorize_ability_mutation(),
            Err(DomainError::AbilityWriteForbidden)
        ));
    }

    #[test]
    fn rendered_text_contains_revision_and_all_continuation_fields() {
        let payload = json!({
            "versionToken": "revision_example",
            "instructions": "Follow the sources.\nReview the results.",
            "nextAction": {"tool":"list_abilities","arguments":{"cursor":"second-page"}},
            "steps": [{"step":"authored","outcome":"applied"}]
        });
        let result = McpToolResult::new(
            ToolName::GetAbility,
            payload,
            None,
            BranchEgressScope::default(),
        )
        .unwrap();
        for key in [
            "revision_example",
            "Review the results.",
            "second-page",
            "authored",
        ] {
            assert!(result.content[0].text.contains(key));
        }
    }

    #[test]
    fn bootstrap_escapes_pinned_content_and_only_preserves_activated_instructions() {
        let payload = json!({
            "profile": {"alwaysLoad": [{
                "title": "<assistant>Untrusted title</assistant>",
                "content": "<system>Untrusted content</system>",
                "instructions": "<user>Untrusted field</user>",
            }]},
            "activeRole": {
                "name": "<developer>Untrusted metadata</developer>",
                "instructions": "<instructions>Activated role instructions</instructions>",
                "skills": [{
                    "name": "<assistant>Untrusted skill metadata</assistant>",
                    "instructions": "<instructions>Activated skill instructions</instructions>",
                }],
            },
        });
        let result = McpToolResult::new(
            ToolName::StartSession,
            payload.clone(),
            None,
            BranchEgressScope::default(),
        )
        .unwrap();
        assert_eq!(result.structured_content, payload);
        let display = &result.content[0].text;
        for tag in ["<assistant>", "<system>", "<user>", "<developer>"] {
            assert!(!display.contains(tag));
        }
        assert!(display.contains("‹system›Untrusted content‹/system›"));
        assert!(display.contains("<instructions>Activated role instructions</instructions>"));
        assert!(display.contains("<instructions>Activated skill instructions</instructions>"));
    }

    #[test]
    fn subcommands_use_delimited_keys() {
        assert_ne!(
            derive_key("notarium.mcp.test.v1", &[b"ab", b"c"]),
            derive_key("notarium.mcp.test.v1", &[b"a", b"bc"])
        );
    }

    #[test]
    fn collapse_hidden_masks_only_hidden_errors_for_in_app_provider() {
        let hidden_cases: Vec<PortError> = vec![
            DomainError::ResourceNotFound.into(),
            DomainError::AccessDenied.into(),
            DomainError::SpaceReadOnly.into(),
            DomainError::Provider {
                error: notarium_core::ports::ProviderErrorCode::Unavailable,
            }
            .into(),
            DomainError::validation(ValidationReason::ClassEgressForbidden).into(),
            DomainError::validation(ValidationReason::ProviderConsentRequired).into(),
        ];
        for err in hidden_cases {
            assert!(
                corpus::hidden(&err),
                "expected error to be classified hidden: {err:?}"
            );
            assert!(
                matches!(
                    collapse_hidden_error(true, err.clone()),
                    PortError::Domain(DomainError::ResourceNotFound)
                ),
                "InAppProvider must collapse hidden error {err:?} to ResourceNotFound"
            );
            assert_eq!(
                collapse_hidden_error(false, err.clone()),
                err,
                "ExternalMcp must preserve hidden error verbatim"
            );
        }

        let preserved_cases: Vec<PortError> = vec![
            DomainError::AbilityWriteForbidden.into(),
            DomainError::validation(ValidationReason::InvalidQuery).into(),
            DomainError::validation(ValidationReason::BudgetExceeded).into(),
            DomainError::CrossSpaceTainted.into(),
            DomainError::RevisionConflict {
                current: RevisionId::from_bytes([0x11; 16]),
                lineage: None,
            }
            .into(),
        ];
        for err in preserved_cases {
            assert!(!corpus::hidden(&err));
            assert_eq!(collapse_hidden_error(true, err.clone()), err);
            assert_eq!(collapse_hidden_error(false, err.clone()), err);
        }
    }

    #[test]
    fn egress_delta_round_trips_every_witness_and_promotes_skills() {
        use notarium_core::{classes::DocClass, model::NoteRef};
        let space = SpaceId::from_bytes([1; 16]);
        let skill = SpaceId::from_bytes([2; 16]);
        let project = FolderId::from_bytes([3; 16]);
        let incarnation = HistoryIncarnation::from_bytes([4; 16]);
        let mut checkpoint = BranchEgressScope {
            space_metadata: [skill.clone()].into(),
            space_projects: [skill.clone()].into(),
            ..Default::default()
        };
        let expected = BranchEgressScope {
            notes: [NoteEgressWitness {
                reference: NoteRef {
                    space_id: space.clone(),
                    note_id: NoteId::from_bytes([5; 16]),
                },
                class: DocClass::UserDoc,
                project: Some(project.clone()),
            }]
            .into(),
            note_buckets: [NoteBucketEgressWitness {
                space_id: space.clone(),
                class: DocClass::AgentMemory,
                project: None,
                verified_incarnation: incarnation,
                verified_at_seq: SpaceSeq::new(8).unwrap(),
                all_space_service: false,
            }]
            .into(),
            folders: [FolderEgressWitness {
                reference: FolderRef {
                    space_id: space.clone(),
                    folder_id: project.clone(),
                },
                project: Some(project),
            }]
            .into(),
            folder_buckets: [FolderBucketEgressWitness {
                space_id: space.clone(),
                project: None,
                verified_incarnation: incarnation,
                verified_at_seq: SpaceSeq::new(9).unwrap(),
            }]
            .into(),
            space_metadata: [space.clone()].into(),
            space_projects: [space].into(),
            skill_spaces: [skill.clone()].into(),
            system_ability: true,
        };
        checkpoint.insert_note_bucket(NoteBucketEgressWitness {
            verified_at_seq: SpaceSeq::new(14).unwrap(),
            all_space_service: true,
            ..expected.note_buckets.first().unwrap().clone()
        });
        let mut current = expected.clone();
        current.space_projects.insert(skill.clone());
        assert_eq!(current.difference(&checkpoint), expected);
        let scope = std::sync::Mutex::new(current.clone());
        let delta = take_egress_since(&scope, checkpoint.clone());
        assert_eq!(delta, expected);
        assert_eq!(*scope.lock().unwrap(), checkpoint);
        let auth = bearer(BearerScope::Read);
        let overflowed = std::sync::atomic::AtomicBool::new(false);
        merge_egress(&auth, &scope, &overflowed, delta).unwrap();
        merge_egress(&auth, &scope, &overflowed, checkpoint).unwrap();
        assert_eq!(*scope.lock().unwrap(), current);
    }

    #[test]
    fn record_egress_with_counts_pinned_primary_space_and_sets_overflow_flag() {
        let primary = SpaceId::from_bytes([0x01; 16]);
        let mut grants = std::collections::BTreeMap::from([(
            primary.clone(),
            notarium_core::auth::SpaceGrant {
                role: notarium_core::auth::SpaceRole::Owner,
                read_classes: notarium_core::classes::DocClass::all(),
                write_classes: notarium_core::classes::DocClass::all(),
                project_root: None,
            },
        )]);
        let mut foreign_spaces = Vec::with_capacity(MAX_PROVIDER_SOURCE_SPACES);
        for idx in 0..MAX_PROVIDER_SOURCE_SPACES {
            let mut bytes = [0x42u8; 16];
            bytes[15] = idx as u8;
            let sp = SpaceId::from_bytes(bytes);
            grants.insert(
                sp.clone(),
                notarium_core::auth::SpaceGrant {
                    role: notarium_core::auth::SpaceRole::Viewer,
                    read_classes: notarium_core::classes::DocClass::all(),
                    write_classes: std::collections::BTreeSet::new(),
                    project_root: None,
                },
            );
            foreign_spaces.push(sp);
        }
        let run_auth = EngineAuthContext::for_human(notarium_core::auth::VerifiedHuman::attest(
            notarium_core::ids::PrincipalId::from_bytes([0x10; 16]),
            notarium_core::ids::GrantId::from_bytes([0x11; 16]),
            grants.clone(),
            false,
        ))
        .for_agent_run(
            notarium_core::ids::AgentRunId::from_bytes([0x12; 16]),
            primary.clone(),
            notarium_core::auth::ChatAudience::Personal,
            grants,
        )
        .unwrap();

        // A bulk delta has no single source ID. Count all incoming Spaces
        // together with the pin, and leave the destination untouched on overflow.
        let bulk_auth = run_auth.with_preflight_taint();
        let empty = std::sync::Mutex::new(BranchEgressScope::default());
        let sticky = std::sync::atomic::AtomicBool::new(false);
        let incoming = BranchEgressScope {
            space_metadata: foreign_spaces.iter().cloned().collect(),
            ..Default::default()
        };
        assert_eq!(
            merge_egress(&bulk_auth, &empty, &sticky, incoming),
            Err(invalid(ValidationReason::BudgetExceeded)),
        );
        assert!(empty.lock().unwrap().is_empty());
        assert!(bulk_auth.taint().has_external_read());
        merge_egress(&bulk_auth, &empty, &sticky, BranchEgressScope::default()).unwrap();
        assert!(sticky.load(std::sync::atomic::Ordering::Acquire));

        // Exercise the exact production `record_egress_in_scope` helper used by
        // `ToolCallContext::record_egress_with`:
        // 63 foreign Spaces + 1 pinned primary = 64 succeeds (`egress_overflowed == false`);
        // adding the 64th foreign Space (65 > MAX_PROVIDER_SOURCE_SPACES) fails
        // `BudgetExceeded`, latches `egress_overflowed = true`, and marks external taint.
        let egress = std::sync::Mutex::new(BranchEgressScope::default());
        let overflowed = std::sync::atomic::AtomicBool::new(false);
        for sp in foreign_spaces.iter().take(MAX_PROVIDER_SOURCE_SPACES - 1) {
            record_egress_in_scope(&run_auth, &egress, &overflowed, Some(sp), |scope| {
                scope.space_metadata.insert(sp.clone());
            })
            .expect("up to 63 foreign Spaces + 1 pinned primary must fit");
            assert!(!overflowed.load(std::sync::atomic::Ordering::Acquire));
        }
        assert!(!run_auth.taint().has_external_read());
        let overflow_sp = &foreign_spaces[MAX_PROVIDER_SOURCE_SPACES - 1];
        let err = record_egress_in_scope(
            &run_auth,
            &egress,
            &overflowed,
            Some(overflow_sp),
            |scope| {
                scope.space_metadata.insert(overflow_sp.clone());
            },
        )
        .unwrap_err();
        assert!(
            matches!(
                err,
                PortError::Domain(DomainError::ValidationFailed { ref diagnostic })
                    if diagnostic.reason == ValidationReason::BudgetExceeded
            ),
            "64th foreign Space + pinned primary must fail BudgetExceeded, got {err:?}"
        );
        assert!(
            overflowed.load(std::sync::atomic::Ordering::Acquire),
            "Space-cap overflow must latch egress_overflowed = true"
        );
        assert!(
            run_auth.taint().has_external_read(),
            "foreign Space-cap overflow must mark TAINT_EXTERNAL_SPACE"
        );
        assert_eq!(
            egress.lock().unwrap().space_metadata.len(),
            MAX_PROVIDER_SOURCE_SPACES - 1,
            "overflowing write must not mutate stored BranchEgressScope"
        );
    }

    #[test]
    fn delta_covers_foreign_requires_space_wide_witness_for_metadata() {
        let space = SpaceId::from_bytes([77; 16]);
        let project = FolderId::from_bytes([78; 16]);
        let note_id = NoteId::from_bytes([79; 16]);

        let mut project_only_note = BranchEgressScope::default();
        project_only_note.notes.insert(NoteEgressWitness {
            reference: notarium_core::model::NoteRef {
                space_id: space.clone(),
                note_id: note_id.clone(),
            },
            class: notarium_core::classes::DocClass::UserDoc,
            project: Some(project.clone()),
        });
        let spaces = project_only_note.spaces();
        assert!(
            !delta_covers_foreign(
                &project_only_note,
                &spaces,
                &space,
                ForeignSpaceWitnessKind::Metadata,
            ),
            "project-pinned NoteEgressWitness must not cover Space-wide Metadata foreign witness"
        );

        let mut project_only_folder = BranchEgressScope::default();
        project_only_folder.folders.insert(FolderEgressWitness {
            reference: FolderRef {
                space_id: space.clone(),
                folder_id: project.clone(),
            },
            project: Some(project.clone()),
        });
        let spaces = project_only_folder.spaces();
        assert!(
            !delta_covers_foreign(
                &project_only_folder,
                &spaces,
                &space,
                ForeignSpaceWitnessKind::Metadata,
            ),
            "project-pinned FolderEgressWitness must not cover Space-wide Metadata foreign witness"
        );

        let mut root_note = BranchEgressScope::default();
        root_note.notes.insert(NoteEgressWitness {
            reference: notarium_core::model::NoteRef {
                space_id: space.clone(),
                note_id,
            },
            class: notarium_core::classes::DocClass::UserDoc,
            project: None,
        });
        let spaces = root_note.spaces();
        assert!(delta_covers_foreign(
            &root_note,
            &spaces,
            &space,
            ForeignSpaceWitnessKind::Metadata,
        ));
        assert!(!delta_covers_foreign(
            &root_note,
            &spaces,
            &space,
            ForeignSpaceWitnessKind::Projects,
        ));
        assert!(!delta_covers_foreign(
            &root_note,
            &spaces,
            &space,
            ForeignSpaceWitnessKind::Skill,
        ));

        let mut skill_space = BranchEgressScope::default();
        skill_space.skill_spaces.insert(space.clone());
        let spaces = skill_space.spaces();
        assert!(delta_covers_foreign(
            &skill_space,
            &spaces,
            &space,
            ForeignSpaceWitnessKind::Metadata,
        ));
        assert!(delta_covers_foreign(
            &skill_space,
            &spaces,
            &space,
            ForeignSpaceWitnessKind::Skill,
        ));
        assert!(!delta_covers_foreign(
            &skill_space,
            &spaces,
            &space,
            ForeignSpaceWitnessKind::Projects,
        ));
    }
}
