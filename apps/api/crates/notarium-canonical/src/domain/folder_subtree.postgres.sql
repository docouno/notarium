WITH RECURSIVE subtree(folder_id, depth) AS (
    SELECT $2::text, 0::bigint
    UNION ALL
    SELECT child.folder_id, parent.depth + 1
    FROM subtree AS parent
    CROSS JOIN LATERAL (
        SELECT folder_id FROM folder_heads
        WHERE space_id = $1 AND parent_folder_id = parent.folder_id
          AND lifecycle_state IN ('active', 'trashed')
        ORDER BY lifecycle_state, folder_id COLLATE "C"
        OFFSET 0
    ) AS child
    WHERE parent.depth < $3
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
SELECT EXISTS (SELECT 1 FROM subtree WHERE depth = $3)
