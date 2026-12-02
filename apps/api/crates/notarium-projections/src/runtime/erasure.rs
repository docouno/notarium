use std::sync::{Arc, atomic::Ordering};

use notarium_canonical::ProjectionErasures;
use notarium_core::{
    epoch::DataRoot,
    error::PortError,
    ids::{ProjectionGeneration, SpaceSeq},
    model::HistoryScope,
};

use crate::{
    derived::{DerivedStore, PostgresCacheOwner},
    mmap::{
        BaseIndexHandle, CheckpointRange, IndexIdentity, parse_checkpoint_seq,
        sweep_erased_checkpoint,
    },
};

use super::{ProjectionEngine, PublishedCut, checkpoint_error};

type Maintenance = Arc<tokio::sync::OwnedMutexGuard<()>>;

impl ProjectionEngine {
    pub(super) async fn reclaim_superseded_checkpoints(
        &self,
        current: &PublishedCut,
    ) -> Result<(), PortError> {
        let identity = current.base.identity().clone();
        if identity.seq == SpaceSeq::ZERO {
            return Ok(());
        }
        let maintenance = Arc::clone(&self.generation_cleanup).lock_owned().await;
        let root = self.cache_root.clone();
        let pool = self.pool.clone();
        let cache_owner = self.postgres_cache_owner.clone();
        let generation_lease = current.store.cache_lease()?;
        tokio::task::spawn_blocking(move || {
            let _maintenance = maintenance;
            let _cache_owner = cache_owner;
            let _generation_lease = generation_lease;
            let directory =
                root.space_fast_index_dir(identity.generation, &identity.scope.space_id);
            BaseIndexHandle::retire_superseded(&directory, &identity, &pool)
                .map_err(checkpoint_error)?;
            sweep_checkpoint_files(
                &root,
                identity.generation,
                &CheckpointRange::exact(&identity.scope, identity.seq),
                Sweep::Superseded,
            )
        })
        .await
        .map_err(checkpoint_error)?
    }

    pub(super) async fn erase_purged_checkpoints(
        &self,
        store: &DerivedStore,
        scope: &HistoryScope,
        through: SpaceSeq,
    ) -> Result<(), PortError> {
        let maintenance = Arc::new(Arc::clone(&self.generation_cleanup).lock_owned().await);
        erase_scoped_checkpoints(
            &self.cache_root,
            store.generation(),
            &CheckpointRange::exact(scope, through),
            self.postgres_cache_owner.as_ref(),
            true,
            &maintenance,
        )
        .await
    }

    /// Reconciles canonical purge/redaction markers for the exact generation
    /// and history being hydrated asynchronously.
    pub(super) async fn hydrate_erasure(
        &self,
        store: &DerivedStore,
        erasures: &ProjectionErasures,
    ) -> Result<(), PortError> {
        if !erasures.purged.is_empty() || !erasures.redacted.is_empty() {
            self.scrub_space_events(&erasures.scope, erasures.through);
        }
        if !erasures.purged.is_empty()
            && store.generation() == self.generation.load().store.generation()
        {
            self.reads
                .invalidate_history_before(&erasures.scope, erasures.through);
        }
        let maintenance = Arc::new(Arc::clone(&self.generation_cleanup).lock_owned().await);
        let redacted = erasures
            .redacted
            .iter()
            .map(|row| (row.thread.clone(), row.entry))
            .collect::<Vec<_>>();
        store
            .erase_visibility(
                &erasures.scope,
                erasures.through,
                &erasures.purged,
                &redacted,
            )
            .await?;
        if !erasures.purged.is_empty() {
            let slot = self.generation_slot(store.generation(), &erasures.scope.space_id);
            let sweep = slot
                .as_ref()
                .is_some_and(|slot| !slot.ever_published.load(Ordering::Acquire));
            erase_scoped_checkpoints(
                &self.cache_root,
                store.generation(),
                &CheckpointRange::exact(&erasures.scope, erasures.through),
                self.postgres_cache_owner.as_ref(),
                sweep,
                &maintenance,
            )
            .await?;
        }
        Ok(())
    }
}

async fn erase_scoped_checkpoints(
    root: &DataRoot,
    generation: ProjectionGeneration,
    range: &CheckpointRange,
    cache_owner: Option<&Arc<PostgresCacheOwner>>,
    sweep: bool,
    maintenance: &Maintenance,
) -> Result<(), PortError> {
    let root = root.clone();
    let range = range.clone();
    let cache_owner = cache_owner.cloned();
    let maintenance = Arc::clone(maintenance);
    tokio::task::spawn_blocking(move || {
        let _maintenance = maintenance;
        let _cache_owner = cache_owner;
        retire_registered(&root, generation, &range)?;
        if sweep {
            sweep_checkpoint_files(&root, generation, &range, Sweep::Purged)?;
        }
        Ok(())
    })
    .await
    .map_err(checkpoint_error)?
}

fn retire_registered(
    root: &DataRoot,
    generation: ProjectionGeneration,
    range: &CheckpointRange,
) -> Result<(), PortError> {
    let directory = root.space_fast_index_dir(generation, &range.scope.space_id);
    BaseIndexHandle::purge_registered(&directory, generation, range).map_err(checkpoint_error)
}

enum Sweep {
    Superseded,
    Purged,
}

fn sweep_checkpoint_files(
    root: &DataRoot,
    generation: ProjectionGeneration,
    range: &CheckpointRange,
    sweep: Sweep,
) -> Result<(), PortError> {
    let directory = root.space_fast_index_dir(generation, &range.scope.space_id);
    let paths = match std::fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(checkpoint_error(error)),
    };
    for entry in paths {
        let entry = entry.map_err(checkpoint_error)?;
        let name = entry.file_name();
        let seq = name.to_str().and_then(parse_checkpoint_seq);
        if !range.include_replaced && seq.is_some_and(|seq| seq >= range.through) {
            continue;
        }
        let path = entry.path();
        if matches!(sweep, Sweep::Superseded)
            && let Some(seq) = seq
        {
            let identity = IndexIdentity {
                generation,
                scope: range.scope.clone(),
                seq,
            };
            BaseIndexHandle::discard_unleased_matching(&path, &identity)
                .map_err(checkpoint_error)?;
        } else {
            sweep_erased_checkpoint(&path, generation, range, seq, false)
                .map_err(checkpoint_error)?;
        }
    }
    Ok(())
}
