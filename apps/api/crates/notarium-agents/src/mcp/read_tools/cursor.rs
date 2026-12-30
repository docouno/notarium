use super::super::pagination::ContinuationStore;
use notarium_core::{
    error::PortError,
    ids::{ContentDigest, NoteId, PrincipalId, RevisionId},
    model::{FolderRef, HistoryScope},
    ports::ChildFoldersCursor,
    query::KeysetCursor,
};

const CURSOR_PREFIX: &str = "notes_";
#[cfg(test)]
const MAX_CURSORS: usize = 512;

/// A continuation can point past a row that was omitted by an egress fence.
/// Keep both storage cursor positions server-side so their contents stay private.
pub(in super::super) struct NoteCursors {
    store: ContinuationStore<NoteContinuation>,
}

impl Default for NoteCursors {
    fn default() -> Self {
        Self {
            store: ContinuationStore::new(CURSOR_PREFIX),
        }
    }
}

pub(super) type CoverVersion = (NoteId, RevisionId);

#[derive(Clone)]
pub(super) struct NoteContinuation {
    pub folder: FolderRef,
    pub scope: HistoryScope,
    pub static_fingerprint: ContentDigest,
    pub fingerprint: ContentDigest,
    pub placement: ContentDigest,
    pub notes: Option<KeysetCursor>,
    pub folders: Option<ChildFoldersCursor>,
    pub total: Option<u64>,
    pub cover: Option<CoverVersion>,
}

impl NoteCursors {
    pub(super) fn insert(
        &self,
        principal: PrincipalId,
        cursor: NoteContinuation,
    ) -> Result<String, PortError> {
        self.store.insert(principal, cursor)
    }

    pub(super) fn open(
        &self,
        principal: &PrincipalId,
        token: &str,
    ) -> Result<NoteContinuation, PortError> {
        self.store.open(principal, token)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use notarium_core::{
        error::ValidationReason,
        ids::{FolderId, HistoryIncarnation, SpaceId, SpaceSeq},
        ports::ChildFolderContent,
    };

    #[test]
    fn continuation_replays_only_against_the_registering_instance() {
        let cursors = NoteCursors::default();
        let space_id = SpaceId::from_bytes([1; 16]);
        let scope = HistoryScope {
            space_id: space_id.clone(),
            incarnation: HistoryIncarnation::from_bytes([2; 16]),
        };
        let folder = FolderRef {
            space_id,
            folder_id: FolderId::from_bytes([3; 16]),
        };
        let child = FolderId::from_bytes([4; 16]);
        let principal = PrincipalId::from_bytes([9; 16]);
        let token = cursors
            .insert(
                principal.clone(),
                NoteContinuation {
                    folder: folder.clone(),
                    scope: scope.clone(),
                    static_fingerprint: ContentDigest::from_bytes([4; 32]),
                    fingerprint: ContentDigest::from_bytes([5; 32]),
                    placement: ContentDigest::from_bytes([7; 32]),
                    notes: None,
                    folders: Some(ChildFoldersCursor {
                        scope: scope.clone(),
                        folder: folder.folder_id.clone(),
                        content: ChildFolderContent::Project,
                        after: child.clone(),
                        cut_seq: SpaceSeq::new(1).unwrap(),
                    }),
                    total: None,
                    cover: Some((NoteId::from_bytes([6; 16]), RevisionId::from_bytes([7; 16]))),
                },
            )
            .unwrap();

        assert!(!token.contains(child.as_str()));
        assert!(cursors.open(&principal, &format!("{token}0")).is_err());
        assert!(NoteCursors::default().open(&principal, &token).is_err());
        for _ in 0..2 {
            let cursor = cursors.open(&principal, &token).unwrap();
            assert_eq!(cursor.folder, folder);
            assert_eq!(
                cursor.cover,
                Some((NoteId::from_bytes([6; 16]), RevisionId::from_bytes([7; 16])))
            );
            assert_eq!(
                cursor.folders.as_ref().map(|cursor| &cursor.after),
                Some(&child)
            );
        }

        // Per-principal quota prevents one noisy principal from evicting another,
        // and cross-principal cursor lookups fail uniformly with CursorStale.
        let noisy = PrincipalId::from_bytes([10; 16]);
        assert!(matches!(
            cursors.open(&noisy, &token),
            Err(PortError::Domain(
                notarium_core::DomainError::ValidationFailed { diagnostic }
            )) if diagnostic.reason == ValidationReason::CursorStale
        ));
        let mut noisy_tokens = Vec::with_capacity(MAX_CURSORS + 16);
        for _ in 0..(MAX_CURSORS + 16) {
            let t = cursors
                .insert(
                    noisy.clone(),
                    NoteContinuation {
                        folder: folder.clone(),
                        scope: scope.clone(),
                        static_fingerprint: ContentDigest::from_bytes([4; 32]),
                        fingerprint: ContentDigest::from_bytes([6; 32]),
                        placement: ContentDigest::from_bytes([7; 32]),
                        notes: None,
                        folders: None,
                        total: None,
                        cover: None,
                    },
                )
                .unwrap();
            noisy_tokens.push(t);
        }
        // Per-principal quota evicts `noisy`'s oldest cursor once it exceeds
        // `MAX_CURSORS_PER_PRINCIPAL`, while even exceeding the global cap
        // (`MAX_CURSORS = 512`) never evicts another principal's cursor.
        assert!(matches!(
            cursors.open(&noisy, &noisy_tokens[0]),
            Err(PortError::Domain(
                notarium_core::DomainError::ValidationFailed { diagnostic }
            )) if diagnostic.reason == ValidationReason::CursorStale
        ));
        assert!(
            cursors.open(&noisy, noisy_tokens.last().unwrap()).is_ok(),
            "newest cursor for noisy principal must stay live"
        );
        assert!(
            cursors.open(&principal, &token).is_ok(),
            "other principal's cursor must survive noisy inserts past global cap {MAX_CURSORS}"
        );
    }
}
