use super::super::{ToolCallContext, invalid, session};
use notarium_core::{
    auth::SpaceKind,
    error::{PortError, ValidationReason},
    ids::{EpisodeId, SpaceId, SpaceSeq},
    model::{FolderRef, HistoryScope},
    receipt::{AwaitWatermarks, CausalBasis},
};

pub(super) struct ReadTarget {
    pub scope: HistoryScope,
    pub slug: String,
    pub project: Option<FolderRef>,
    pub last_seq: SpaceSeq,
}

impl ReadTarget {
    pub(super) fn causal(&self) -> CausalBasis {
        CausalBasis::Await(AwaitWatermarks::at(self.scope.clone(), self.last_seq))
    }
}

pub(super) struct ReadTargets {
    pub targets: Vec<ReadTarget>,
    pub targeted_project: bool,
}

#[inline(never)]
pub(super) fn targets<'a>(
    call: &'a ToolCallContext<'_>,
    project: Option<&'a str>,
    episode: Option<&'a EpisodeId>,
    all_spaces: bool,
) -> notarium_core::ports::PortFuture<'a, ReadTargets> {
    targets_with_episode(call, project, episode, None, all_spaces)
}

#[inline(never)]
pub(super) fn targets_with_episode<'a>(
    call: &'a ToolCallContext<'_>,
    project: Option<&'a str>,
    episode: Option<&'a EpisodeId>,
    preloaded_episode: Option<&'a notarium_core::ports::AgentEpisode>,
    all_spaces: bool,
) -> notarium_core::ports::PortFuture<'a, ReadTargets> {
    Box::pin(async move {
        let target = if preloaded_episode.is_some() {
            session::selected_project_for_episode(call, project, preloaded_episode).await?
        } else {
            session::selected_project(call, project, episode).await?
        };
        if let Some(project) = target {
            session::project_for_folder(call, &project).await?;
            return Ok(ReadTargets {
                targets: vec![one(call, &project.space_id, Some(project.clone())).await?],
                targeted_project: true,
            });
        }
        if all_spaces {
            const MAX_READ_TARGETS: usize = 4096;
            let mut out = Vec::new();
            for space in session::readable_spaces(call).await?.into_values() {
                if space.space.kind == SpaceKind::Instance {
                    continue;
                }
                let grant_project = call
                    .auth
                    .spaces()
                    .get(&space.space.id)
                    .and_then(|grant| grant.project_root.as_ref())
                    .map(|root| FolderRef {
                        space_id: space.space.id.clone(),
                        folder_id: root.clone(),
                    });
                if out.len() >= MAX_READ_TARGETS {
                    return Err(invalid(ValidationReason::BudgetExceeded));
                }
                out.push(ReadTarget {
                    scope: space.history,
                    slug: space.slug,
                    project: grant_project,
                    last_seq: space.last_seq,
                });
            }
            Ok(ReadTargets {
                targets: out,
                targeted_project: false,
            })
        } else {
            let id = if let Some(id) = call.auth.pinned_write_space() {
                Some(id.clone())
            } else {
                call.registry
                    .control
                    .whoami(call.account())
                    .await?
                    .personal_space
            };
            let Some(id) = id else {
                return Ok(ReadTargets {
                    targets: Vec::new(),
                    targeted_project: false,
                });
            };
            let project = call
                .auth
                .spaces()
                .get(&id)
                .and_then(|grant| grant.project_root.as_ref())
                .map(|root| FolderRef {
                    space_id: id.clone(),
                    folder_id: root.clone(),
                });
            Ok(ReadTargets {
                targets: vec![one(call, &id, project).await?],
                targeted_project: false,
            })
        }
    })
}

async fn one(
    call: &ToolCallContext<'_>,
    id: &SpaceId,
    project: Option<FolderRef>,
) -> Result<ReadTarget, PortError> {
    let space = session::readable_space(call, id).await?;
    Ok(ReadTarget {
        scope: space.history,
        slug: space.slug,
        project,
        last_seq: space.last_seq,
    })
}
