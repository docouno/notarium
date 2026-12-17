use super::super::{ToolCallContext, session};
use notarium_core::{
    error::PortError,
    ids::{EpisodeId, SpaceId, SpaceSeq},
    model::{FolderRef, HistoryScope},
    ports::ProjectInfo,
    receipt::{AwaitWatermarks, CausalBasis},
};

pub(super) struct ReadTarget {
    pub scope: HistoryScope,
    pub project: Option<FolderRef>,
    pub selected_root: bool,
    pub last_seq: SpaceSeq,
}

impl ReadTarget {
    pub(super) fn causal(&self) -> CausalBasis {
        CausalBasis::Await(AwaitWatermarks::at(self.scope.clone(), self.last_seq))
    }
}

pub(super) struct ReadTargets {
    pub target: Option<ReadTarget>,
    pub targeted_project: bool,
}

#[inline(never)]
pub(super) fn targets<'a>(
    call: &'a ToolCallContext<'_>,
    project: Option<&'a str>,
    episode: Option<&'a EpisodeId>,
) -> notarium_core::ports::PortFuture<'a, ReadTargets> {
    targets_with_episode(call, project, episode, None)
}

#[inline(never)]
pub(super) fn targets_with_episode<'a>(
    call: &'a ToolCallContext<'_>,
    project: Option<&'a str>,
    episode: Option<&'a EpisodeId>,
    preloaded_episode: Option<&'a notarium_core::ports::AgentEpisode>,
) -> notarium_core::ports::PortFuture<'a, ReadTargets> {
    Box::pin(async move {
        let target = if preloaded_episode.is_some() {
            session::selected_project_for_episode(call, project, preloaded_episode).await?
        } else {
            session::selected_project(call, project, episode).await?
        };
        if let Some(project) = target {
            let info = session::project_for_folder(call, &project).await?;
            return Ok(ReadTargets {
                target: Some(one(call, &project.space_id, Some(info)).await?),
                targeted_project: true,
            });
        }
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
                target: None,
                targeted_project: false,
            });
        };
        Ok(ReadTargets {
            target: Some(one(call, &id, None).await?),
            targeted_project: false,
        })
    })
}

async fn one(
    call: &ToolCallContext<'_>,
    id: &SpaceId,
    selection: Option<ProjectInfo>,
) -> Result<ReadTarget, PortError> {
    let space = session::readable_space(call, id).await?;
    let selected_root = selection.as_ref().is_some_and(|project| project.is_root);
    let project = selection.map(|project| project.folder).or_else(|| {
        call.auth
            .spaces()
            .get(id)
            .and_then(|grant| grant.project_root.as_ref())
            .map(|root| FolderRef {
                space_id: id.clone(),
                folder_id: root.clone(),
            })
    });
    Ok(ReadTarget {
        scope: space.history,
        project,
        selected_root,
        last_seq: space.last_seq,
    })
}
