WITH RECURSIVE subtree(folder_id, locked, is_project) AS (
    SELECT folder_id, write_lock_json IS NOT NULL, is_project
    FROM folder_heads WHERE space_id = ?1 AND folder_id = ?2
    UNION ALL
    SELECT child.folder_id, child.write_lock_json IS NOT NULL, child.is_project
    FROM subtree AS parent
    CROSS JOIN folder_heads AS child INDEXED BY idx_folder_heads_parent_lifecycle
    WHERE child.space_id = ?1 AND child.parent_folder_id = parent.folder_id
      AND child.lifecycle_state IN ('active', 'trashed')
)
SELECT MAX(CASE WHEN folder_id = ?2 AND ?3 = 0 THEN 0 ELSE locked END),
       MAX(is_project),
       MAX(CASE WHEN folder_id = ?2 THEN 0 ELSE is_project END)
FROM subtree
