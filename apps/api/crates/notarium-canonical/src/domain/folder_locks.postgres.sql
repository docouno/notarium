WITH RECURSIVE subtree(folder_id, depth, locked, is_project) AS (
    SELECT folder_id, 0, (write_lock_json IS NOT NULL)::int, is_project
    FROM folder_heads WHERE space_id = $1 AND folder_id = $2
    UNION ALL
    SELECT child.folder_id, parent.depth + 1, (child.write_lock_json IS NOT NULL)::int, child.is_project
    FROM subtree AS parent
    CROSS JOIN LATERAL (
        SELECT folder_id, write_lock_json, is_project FROM folder_heads
        WHERE space_id = $1 AND parent_folder_id = parent.folder_id
          AND lifecycle_state IN ('active', 'trashed')
        OFFSET 0
    ) AS child
)
SELECT MAX(CASE WHEN depth = 0 AND $3 = 0 THEN 0 ELSE locked END),
       MAX(is_project),
       MAX(CASE WHEN depth = 0 THEN 0 ELSE is_project END),
       MAX(depth)
FROM subtree
