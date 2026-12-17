WITH RECURSIVE subtree(folder_id, locked, is_project) AS (
    SELECT folder_id, (write_lock_json IS NOT NULL)::int, is_project
    FROM folder_heads WHERE space_id = $1 AND folder_id = $2
    UNION ALL
    SELECT child.folder_id, (child.write_lock_json IS NOT NULL)::int, child.is_project
    FROM subtree AS parent
    CROSS JOIN LATERAL (
        SELECT folder_id, write_lock_json, is_project FROM folder_heads
        WHERE space_id = $1 AND parent_folder_id = parent.folder_id
          AND lifecycle_state IN ('active', 'trashed')
        OFFSET 0
    ) AS child
)
SELECT MAX(CASE WHEN folder_id = $2 AND $3 = 0 THEN 0 ELSE locked END),
       MAX(is_project),
       MAX(CASE WHEN folder_id = $2 THEN 0 ELSE is_project END)
FROM subtree
