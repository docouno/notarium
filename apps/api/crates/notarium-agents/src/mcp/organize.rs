mod folders;
pub(super) mod links;

use notarium_core::error::{PortError, ValidationReason};
use serde_json::Value;

pub(super) use links::{
    LinkArgs, LinkProposalContext, ProposalLink as LinkPlan, apply_links, describe_links,
    format_link_line, has_journaled_direct_link_for_space, is_valid_link_item, plan_links,
    resolve_target, validate_link_proposal_input, validated_link_line,
};

use super::{ToolCallContext, ToolName, invalid};

pub(super) async fn handle(
    call: &mut ToolCallContext<'_>,
    name: ToolName,
    args: Value,
) -> Result<Value, PortError> {
    match name {
        ToolName::MoveFolder | ToolName::RenameFolder | ToolName::RenameProject => {
            Box::pin(folders::handle(call, name, args)).await
        }
        ToolName::Link | ToolName::LinkMany => Box::pin(links::handle(call, name, args)).await,
        _ => Err(invalid(ValidationReason::InvalidQuery)),
    }
}
