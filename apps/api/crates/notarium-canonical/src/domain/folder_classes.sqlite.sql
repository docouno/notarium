WITH RECURSIVE subtree(folder_id, depth) AS MATERIALIZED (
    SELECT ?2, 0 WHERE NOT ?3 OR EXISTS (
        SELECT 1 FROM note_heads INDEXED BY idx_note_heads_non_user_docs
        WHERE space_id = ?1 AND lifecycle_state <> 'purged' AND doc_class <> 'user-doc'
    )
    UNION ALL
    SELECT child.folder_id, parent.depth + 1 FROM subtree AS parent
    CROSS JOIN folder_heads AS child INDEXED BY idx_folder_heads_parent_lifecycle
    WHERE child.space_id = ?1 AND child.parent_folder_id = parent.folder_id
      AND child.lifecycle_state IN ('active', 'trashed')
      AND parent.depth < 257
)
SELECT 'encrypted-note' WHERE EXISTS (
    SELECT 1 FROM subtree AS s
    CROSS JOIN note_heads AS n INDEXED BY idx_note_heads_non_user_docs
    WHERE n.space_id = ?1 AND n.parent_folder_id = s.folder_id
      AND n.doc_class = 'encrypted-note' AND n.doc_class <> 'user-doc'
      AND n.lifecycle_state <> 'purged'
)
UNION ALL
SELECT 'agent-memory' WHERE EXISTS (
    SELECT 1 FROM subtree AS s
    CROSS JOIN note_heads AS n INDEXED BY idx_note_heads_non_user_docs
    WHERE n.space_id = ?1 AND n.parent_folder_id = s.folder_id
      AND n.doc_class = 'agent-memory' AND n.doc_class <> 'user-doc'
      AND n.lifecycle_state <> 'purged'
)
UNION ALL
SELECT 'skill' WHERE EXISTS (
    SELECT 1 FROM subtree AS s
    CROSS JOIN note_heads AS n INDEXED BY idx_note_heads_non_user_docs
    WHERE n.space_id = ?1 AND n.parent_folder_id = s.folder_id
      AND n.doc_class = 'skill' AND n.doc_class <> 'user-doc'
      AND n.lifecycle_state <> 'purged'
)
UNION ALL
SELECT 'profile' WHERE EXISTS (
    SELECT 1 FROM subtree AS s
    CROSS JOIN note_heads AS n INDEXED BY idx_note_heads_non_user_docs
    WHERE n.space_id = ?1 AND n.parent_folder_id = s.folder_id
      AND n.doc_class = 'profile' AND n.doc_class <> 'user-doc'
      AND n.lifecycle_state <> 'purged'
)
UNION ALL
SELECT 'user-doc' WHERE NOT ?3 AND EXISTS (
    SELECT 1 FROM subtree AS s
    CROSS JOIN note_heads AS n INDEXED BY idx_note_heads_parent_lifecycle
    WHERE n.space_id = ?1 AND n.parent_folder_id = s.folder_id
      AND n.lifecycle_state IN ('active', 'trashed') AND n.doc_class = 'user-doc'
)
UNION ALL
SELECT NULL WHERE EXISTS (SELECT 1 FROM subtree WHERE depth >= 257)
