WITH RECURSIVE subtree(folder_id) AS (
    SELECT ?2 WHERE NOT ?3 OR EXISTS (
        SELECT 1 FROM note_heads INDEXED BY idx_note_heads_non_user_docs
        WHERE space_id = ?1 AND lifecycle_state <> 'purged' AND doc_class <> 'user-doc'
    )
    UNION ALL
    SELECT child.folder_id FROM subtree AS parent
    CROSS JOIN folder_heads AS child INDEXED BY idx_folder_heads_parent_lifecycle
    WHERE child.space_id = ?1 AND child.parent_folder_id = parent.folder_id
      AND child.lifecycle_state IN ('active', 'trashed')
)
SELECT DISTINCT n.doc_class
FROM subtree AS s CROSS JOIN note_heads AS n INDEXED BY idx_note_heads_non_user_docs
WHERE n.space_id = ?1 AND n.parent_folder_id = s.folder_id
  AND n.lifecycle_state <> 'purged' AND n.doc_class <> 'user-doc'
UNION ALL
SELECT 'user-doc' WHERE NOT ?3 AND EXISTS (
    SELECT 1 FROM subtree AS s
    CROSS JOIN note_heads AS n INDEXED BY idx_note_heads_parent_lifecycle
    WHERE n.space_id = ?1 AND n.parent_folder_id = s.folder_id
      AND n.lifecycle_state IN ('active', 'trashed') AND n.doc_class = 'user-doc'
)
