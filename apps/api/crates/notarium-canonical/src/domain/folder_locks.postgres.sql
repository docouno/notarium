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
        ORDER BY lifecycle_state, folder_id COLLATE "C"
        OFFSET 0
    ) AS child
    WHERE parent.depth < 257
      AND (EXISTS (
          SELECT 1 FROM folder_heads p
          WHERE p.space_id = $1 AND p.parent_folder_id = parent.folder_id
            AND p.lifecycle_state = 'active'
          ORDER BY p.folder_id COLLATE "C" LIMIT 1 OFFSET 0
      ) OR EXISTS (
          SELECT 1 FROM folder_heads p
          WHERE p.space_id = $1 AND p.parent_folder_id = parent.folder_id
            AND p.lifecycle_state = 'trashed'
          ORDER BY p.folder_id COLLATE "C" LIMIT 1 OFFSET 0
      ))
)
SELECT MAX(CASE WHEN depth = 0 AND $3 = 0 THEN 0 ELSE locked END),
       MAX(is_project),
       MAX(depth)
FROM subtree
