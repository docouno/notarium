use super::super::{EgressTarget, ToolCallContext, session};
use notarium_core::{
    error::PortError,
    ids::{EpisodeId, FolderId, SpaceId, SpaceSeq},
    model::{FolderRef, HistoryScope},
    ports::{AgentEpisode, EpisodeDiagnostic, ProjectInfo},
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

impl ToolCallContext<'_> {
    pub(in crate::mcp) fn is_implicit_chat_project(&self, episode: &AgentEpisode) -> bool {
        self.auth.chat_episode() == Some(&episode.id)
            && !episode
                .diagnostics
                .contains(&EpisodeDiagnostic::ProjectUnavailable)
            && matches!(&self.target, EgressTarget::InAppProvider {
                primary_project: Some(primary), ..
            } if episode.project_hint.as_ref() == Some(primary))
    }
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
    preloaded_episode: Option<&'a AgentEpisode>,
) -> notarium_core::ports::PortFuture<'a, ReadTargets> {
    Box::pin(async move {
        let loaded = match (preloaded_episode, episode) {
            (None, Some(id)) => Some(
                call.registry
                    .control
                    .get_episode(call.account(), id.clone())
                    .await?,
            ),
            _ => None,
        };
        let episode = preloaded_episode.or(loaded.as_ref());
        let implicit_chat_episode_primary =
            episode.is_some_and(|ep| call.is_implicit_chat_project(ep));
        let targeted_project = project.is_some()
            || (!implicit_chat_episode_primary
                && episode.is_some_and(|ep| ep.project_hint.is_some()));
        let target = session::selected_project_for_episode(call, project, episode).await?;
        if let Some(project) = target {
            let info = session::project_for_folder(call, &project).await?;
            return Ok(ReadTargets {
                target: Some(one(call, &project.space_id, Some(info), None).await?),
                targeted_project,
            });
        }
        let Some((id, project_root)) = session::default_space_and_project_pin(call).await? else {
            return Ok(ReadTargets {
                target: None,
                targeted_project: false,
            });
        };
        Ok(ReadTargets {
            target: Some(one(call, &id, None, project_root).await?),
            targeted_project: false,
        })
    })
}

async fn one(
    call: &ToolCallContext<'_>,
    id: &SpaceId,
    selection: Option<ProjectInfo>,
    implicit_project: Option<FolderId>,
) -> Result<ReadTarget, PortError> {
    let space = session::readable_space(call, id).await?;
    let selected_root = selection.as_ref().is_some_and(|project| project.is_root);
    let project = selection.map(|project| project.folder).or_else(|| {
        implicit_project.map(|folder_id| FolderRef {
            space_id: id.clone(),
            folder_id,
        })
    });
    Ok(ReadTarget {
        scope: space.history,
        project,
        selected_root,
        last_seq: space.last_seq,
    })
}
